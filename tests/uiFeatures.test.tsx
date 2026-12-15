// @vitest-environment jsdom
// tests/uiFeatures.test.tsx — toasts and confirms, favorites, keyboard grid navigation, windowing,
// the per-display "Shows" picker, playlists, backup & restore, offline retry and Workshop changes.
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

/** theme.css read relative to THIS test file (never process.cwd()), so the
 *  stylesheet pins below pass regardless of the directory vitest runs from.
 *  (`import.meta.dirname` is the vite-node filesystem directory of this
 *  module; `import.meta.url` under jsdom is an http URL and unusable.) */
const readThemeCss = () => readFileSync(join(dirname(fileURLToPath(import.meta.url)), '../src/styles/theme.css'), 'utf8');
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { invoke } from '@tauri-apps/api/core';
import { installBrowserPreviewMocksIfNeeded } from '../src/dev/mockTauri';
import { App } from '../src/App';
import { TrayApp } from '../src/tray/TrayApp';
import { FeedbackHost, StatusBanner } from '../src/components/Feedback';
import { VirtualGrid } from '../src/components/VirtualGrid';
import { WallpaperCard } from '../src/components/WallpaperCard';
import { useAppStore } from '../src/store/useAppStore';
import { confirmAction, toast, useFeedback } from '../src/store/feedback';
import { getSettingsBusyState, setSettingsBusy } from '../src/components/settingsBusy';
import { setPlaylistsBusy } from '../src/components/playlistsBusy';
import { filterWorkshopItems, isLocalSteamItem } from '../src/components/views/SteamWorkshopView';
import { isDownloadCancelling, isDownloadRetrying } from '../src/components/WallpaperCard';
import { sharedDownloadDismissHandledGen, sharedDownloadFlightGen, sharedDownloadInFlight, sharedDownloadRetryOwnerGen } from '../src/components/downloadFlightRegistry';

/** Wallpaper tiles (focusable, not clickable: the highlight marks the current wallpaper). */
const tileEls = () => Array.from(document.querySelectorAll<HTMLElement>('[data-grid-select]'));

const initial = useAppStore.getState();
/** Original feedback actions at load (round-49 #92): the afterEach reset
 *  below restores them wholesale, so a dismiss-spy stub whose finally
 *  restore was skipped/failed can never strand into later tests. */
const initialFeedback = useFeedback.getState();

beforeAll(async () => {
  vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockImplementation(
    () => new Proxy({}, { get: (_t, prop) => (prop === 'createRadialGradient' ? () => ({ addColorStop() {} }) : () => {}) }) as never
  );
  installBrowserPreviewMocksIfNeeded();
  const login = invoke('steam_login_credentials', { username: 'ian', password: 'secret' });
  await invoke('steam_submit_2fa_code', { code: '12345' });
  await login;
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  localStorage.clear();
  // Round-36 #12: clear confirmQueue too — a queued confirm left by a
  // previous test would otherwise leak (and orphan-promote) into the next.
  useFeedback.setState({
    toasts: [], confirm: null, confirmQueue: [],
    // Round-49 #92: also restore the ACTIONS — a partial reset left a
    // stranded dismiss/push/ask/answer stub (e.g. a dismiss spy whose
    // own finally restore threw) live for every later test.
    push: initialFeedback.push, dismiss: initialFeedback.dismiss,
    ask: initialFeedback.ask, answer: initialFeedback.answer,
  });
  useAppStore.setState(initial, true);
  // Round-41 #24 (slice96): reset the settingsBusy registry's busy flags
  // too — a downloadMissing/export/import batch left gated by a failed
  // leg (gate never released) would otherwise hold `downloadingMissing`
  // /`backupAction` across tests and disable every later Settings leg.
  // The cap leg also releases its gate in its own finally (below); this
  // is the belt-and-braces reset for any other gated batch.
  setSettingsBusy({ backupAction: null, downloadingMissing: false, installing: false, savingCount: 0 });
  // Round-42 #92: reset the playlistsBusy registry too — a save/import/delete
  // leg gated by a failed batch would otherwise hold its flag across tests
  // and disable every later playlist control.
  setPlaylistsBusy({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false });
});

const NEON = 'workshop:2841928371';
const LOFI = 'workshop:1966389027';
const nav = (label: string) => within(screen.getByRole('navigation', { name: 'Studio views' })).getByRole('button', { name: label });
const openApp = async () => {
  await act(async () => { render(<App />); });
  await screen.findByRole('button', { name: 'Details for Neon Rain City' });
};
const goto = async (label: string, heading: RegExp | string) => {
  await act(async () => { fireEvent.click(nav(label)); });
  await screen.findByRole('heading', { level: 2, name: heading });
};

describe('toasts and confirmations', () => {
  it('shows a toast, closes it after 4 seconds and keeps errors longer', async () => {
    vi.useFakeTimers();
    render(<FeedbackHost />);
    act(() => { toast.success('Saved'); toast.error(new Error('Nope'), 'Could not save'); });
    expect(screen.getByText('Saved')).toBeTruthy();
    expect(screen.getByRole('alert').textContent).toContain('Could not save: Nope');
    // Round-29 #4 near-exact timing: not before 4000ms, gone by 4000+ε
    // (1ms short still visible, +2ms across the boundary gone) — a
    // 3000/5000ms constant mutant would pass the old 4100ms-advance pin.
    await act(async () => { await vi.advanceTimersByTimeAsync(3999); });
    expect(screen.getByText('Saved')).toBeTruthy();
    await act(async () => { await vi.advanceTimersByTimeAsync(2); });
    expect(screen.queryByText('Saved')).toBeNull();
    expect(screen.getByRole('alert')).toBeTruthy();
    // Error twin at 8000ms: still visible at 7999ms total, gone at 8001ms.
    await act(async () => { await vi.advanceTimersByTimeAsync(3998); }); // 4001 + 3998 = 7999
    expect(screen.getByRole('alert')).toBeTruthy();
    await act(async () => { await vi.advanceTimersByTimeAsync(2); }); // 8001
    expect(screen.queryByRole('alert')).toBeNull();
  });

  it('round-36 #13: >MAX_VISIBLE slicing — 4th toast waits off-screen, promotion on dismiss of a visible toast', async () => {
    render(<FeedbackHost />);
    // Push SEPARATELY (own act each) so the host's seen-queue syncs every
    // toast: the STORE evicts the oldest plain toast past MAX_TOASTS, but
    // the host queue retains all four and slices the visible three.
    for (const n of [1, 2, 3, 4]) {
      act(() => { toast.success(`Slice toast ${n}`); });
    }
    const visibleTexts = () => Array.from(document.querySelectorAll('.toast .toast-text')).map((el) => el.textContent);
    expect(visibleTexts()).toEqual(['Slice toast 1', 'Slice toast 2', 'Slice toast 3']);
    expect(screen.queryByText('Slice toast 4')).toBeNull(); // 4th held in the host queue, not rendered
    // Round-37 #11: pin the STORE-eviction premise this leg relies on —
    // MAX_TOASTS is 3, so pushing the 4th plain toast EVICTED toast 1 from
    // the store (store holds [2,3,4]) even though the HOST queue retains
    // all four (hence 1 still renders above). Without this assert the
    // visible-slice expectations could pass under a store that never
    // evicts (or evicts differently).
    expect(useFeedback.getState().toasts.map((t) => t.message)).toEqual([
      'Slice toast 2', 'Slice toast 3', 'Slice toast 4',
    ]);
    // Dismiss the first VISIBLE toast via its close button: the held 4th
    // must promote into the freed slot (visible order preserved).
    const firstToast = document.querySelector('.toast')!;
    await act(async () => { fireEvent.click(within(firstToast as HTMLElement).getByRole('button', { name: 'Dismiss message' })); });
    expect(visibleTexts()).toEqual(['Slice toast 2', 'Slice toast 3', 'Slice toast 4']);
    // The dismiss targeted toast 1, which the store had ALREADY evicted:
    // the store contents are unchanged ([2,3,4]) — the promotion above is
    // purely the host queue dropping 1, not a store removal.
    expect(useFeedback.getState().toasts.map((t) => t.message)).toEqual([
      'Slice toast 2', 'Slice toast 3', 'Slice toast 4',
    ]);
  });

  it('round-38 slice93 #2: Undo-toast EVICTION EXEMPTION — >MAX_TOASTS with Undo oldest: Undo retained (with its action), plain toasts evicted instead', async () => {
    render(<FeedbackHost />);
    const undoOldest = vi.fn();
    // Push SEPARATELY (own act each, as the MAX_VISIBLE leg) so each push's
    // eviction scan sees the settled store list.
    act(() => { toast.info('Undo oldest93', undoOldest); });
    act(() => { toast.success('Plain A93'); });
    act(() => { toast.success('Plain B93'); });
    expect(useFeedback.getState().toasts.map((t) => t.message)).toEqual([
      'Undo oldest93', 'Plain A93', 'Plain B93',
    ]);
    // 4th push exceeds MAX_TOASTS (3): the eviction scan must evict the
    // oldest PLAIN toast (A), never the Undo-bearing oldest entry.
    act(() => { toast.success('Plain C93'); });
    expect(useFeedback.getState().toasts.map((t) => t.message)).toEqual([
      'Undo oldest93', 'Plain B93', 'Plain C93',
    ]);
    expect(typeof useFeedback.getState().toasts[0].undo).toBe('function');
    // 5th push evicts the next plain (B); Undo STILL retained at the head.
    act(() => { toast.success('Plain D93'); });
    expect(useFeedback.getState().toasts.map((t) => t.message)).toEqual([
      'Undo oldest93', 'Plain C93', 'Plain D93',
    ]);
    expect(useFeedback.getState().toasts[0].undo).toBe(undoOldest);
    // And the retained Undo is still operable in the host (its button is
    // the first visible toast's Undo).
    const firstToast = document.querySelector('.toast')!;
    expect(within(firstToast as HTMLElement).getByRole('button', { name: 'Undo' })).toBeTruthy();
  });

  it('round-36 #14: hover / focus PAUSE auto-dismiss — expiry while hovered (then focused) re-arms instead of dismissing; leave/blur lets the re-armed timer fire', async () => {
    vi.useFakeTimers();
    render(<FeedbackHost />);
    // Hover leg. Round-37 #8 — GRACE-distinct timing: the old leg left at
    // t=7999, where the grace chain (4000 + 500k) and a FULL 4000 re-arm
    // (deadline 8000) coincide, so both behaviours passed. Redesigned:
    // expiry at t=4000 while hovered re-arms a 500ms GRACE re-check
    // (t=4500 -> t=5000 ...). Leave AT the t=4500 re-check instant (the
    // re-check just re-armed to t=5000): the toast must linger until the
    // t=5000 grace deadline — NOT instantly on leave, and NOT until a
    // full-rearm deadline of t=8000. Dismissal at t=5001 (≪8000) is only
    // possible under the grace re-arm.
    act(() => { toast.success('Hover held36'); });
    const hoverEl = screen.getByText('Hover held36').closest('.toast') as HTMLElement;
    expect(hoverEl).toBeTruthy();
    await act(async () => { await vi.advanceTimersByTimeAsync(3000); });
    fireEvent.mouseEnter(hoverEl);
    // t=4000 expiry lands while hovered → GRACE re-arm (visible past it).
    await act(async () => { await vi.advanceTimersByTimeAsync(1000); });
    expect(screen.getByText('Hover held36')).toBeTruthy();
    await act(async () => { await vi.advanceTimersByTimeAsync(500); }); // t=4500 grace re-check (hovered) → re-arm t=5000
    expect(screen.getByText('Hover held36')).toBeTruthy();
    // Round-38 #10: leave AT the grace-check instant (t=4500, re-check
    // just fired and re-armed to t=5000) — dismissal must land at that
    // grace deadline (t=5001 assert below), well before any full-rearm
    // deadline (t=8000).
    fireEvent.mouseLeave(hoverEl);
    await act(async () => { await vi.advanceTimersByTimeAsync(499); }); // t=4999: still lingering to the grace deadline
    expect(screen.getByText('Hover held36')).toBeTruthy();
    await act(async () => { await vi.advanceTimersByTimeAsync(2); }); // t=5001: grace deadline fires — BEFORE any full-rearm (8000) deadline
    expect(screen.queryByText('Hover held36')).toBeNull();
    // Focus leg (fresh toast; focus inside pauses independently of hover),
    // same grace-distinct timing: blur at the +4500 re-check instant.
    act(() => { toast.success('Focus held36'); });
    const closeBtn = screen.getByRole('button', { name: 'Dismiss message' });
    await act(async () => { await vi.advanceTimersByTimeAsync(3000); });
    await act(async () => { closeBtn.focus(); });
    expect(document.activeElement).toBe(closeBtn);
    await act(async () => { await vi.advanceTimersByTimeAsync(1000); }); // expiry while focused → grace re-arm
    expect(screen.getByText('Focus held36')).toBeTruthy();
    await act(async () => { await vi.advanceTimersByTimeAsync(500); }); // +4500 grace re-check (focused) → re-arm +5000
    expect(screen.getByText('Focus held36')).toBeTruthy();
    // Blur AT the grace-check instant (+4500): dismissal at the +5000
    // grace deadline, well before a full re-arm (+8000).
    await act(async () => { closeBtn.blur(); });
    await act(async () => { await vi.advanceTimersByTimeAsync(499); }); // +4999: lingering to the grace deadline
    expect(screen.getByText('Focus held36')).toBeTruthy();
    await act(async () => { await vi.advanceTimersByTimeAsync(2); }); // +5001: grace fires, ≪ full-rearm +8000
    expect(screen.queryByText('Focus held36')).toBeNull();
    // Round-37 #9 — OVERLAPPED hover+focus independence: BOTH pause the
    // toast; mouseLeave while FOCUSED must leave it paused (the t=+5000
    // grace re-check fires with only focus held → re-arm, still visible);
    // only the subsequent BLUR releases it (dismissed at the next grace
    // re-check). A single shared pause flag (cleared by mouseLeave)
    // would dismiss at +5000 despite the focus.
    act(() => { toast.success('Overlap held37'); });
    const overlapEl = screen.getByText('Overlap held37').closest('.toast') as HTMLElement;
    const overlapClose = screen.getByRole('button', { name: 'Dismiss message' });
    await act(async () => { await vi.advanceTimersByTimeAsync(3000); });
    fireEvent.mouseEnter(overlapEl);
    await act(async () => { overlapClose.focus(); });
    expect(document.activeElement).toBe(overlapClose);
    await act(async () => { await vi.advanceTimersByTimeAsync(1000); }); // +4000 expiry, both held → grace re-arm
    expect(screen.getByText('Overlap held37')).toBeTruthy();
    await act(async () => { await vi.advanceTimersByTimeAsync(500); }); // +4500 re-check (both) → re-arm +5000
    fireEvent.mouseLeave(overlapEl); // hover OFF at the grace-check instant, focus still ON
    await act(async () => { await vi.advanceTimersByTimeAsync(501); }); // +5001: +5000 re-check fired FOCUS-ONLY → still paused
    expect(screen.getByText('Overlap held37')).toBeTruthy();
    await act(async () => { await vi.advanceTimersByTimeAsync(99); }); // +5100
    await act(async () => { overlapClose.blur(); }); // focus OFF too — now both released
    await act(async () => { await vi.advanceTimersByTimeAsync(399); }); // +5499: lingering to the +5500 re-check
    expect(screen.getByText('Overlap held37')).toBeTruthy();
    await act(async () => { await vi.advanceTimersByTimeAsync(2); }); // +5501: re-check fires unheld → dismissed
    expect(screen.queryByText('Overlap held37')).toBeNull();
  });

  it('round-38 slice93 #3: stationary-cursor RESAMPLE — mount-under-cursor hover prevents dismiss (toast + banner, no mouseenter); stale hover does not pin forever (toast pointermove resample, banner replacement resample)', async () => {
    vi.useFakeTimers();
    // Bounds geometry jsdom lacks: toast/banner rects get a real
    // 100x50 box at the origin; elementFromPoint returns <body> (an
    // ANCESTOR of the surfaces — inconclusive), so pointerInsideElement
    // decides from the tracked point vs those bounds, point (50,25)
    // inside / (500,500) outside.
    const realRect = HTMLElement.prototype.getBoundingClientRect;
    const realElementFromPoint = document.elementFromPoint;
    const hadOwnElementFromPoint = Object.hasOwn(document, 'elementFromPoint');
    // Round-39 #12: ENTRY-TRANSFORM start box — a toast/banner fresh from
    // mount sits at its 140ms entrance-transform offset, NOT its settled
    // box, so the stationary point (50,25) is OUTSIDE its bounds at
    // mount-time sampling. The settled box appears only after a 140ms
    // (fake-)timer per element, scheduled on FIRST sight — the same
    // cadence as production's entrance-settle re-sample timer. Deleting
    // either settle timer (production's re-sample or this stub's box
    // settle) makes the mount-resample legs below fail: the mount sample
    // alone can no longer mark the surfaces hovered.
    const settledSurfaces = new WeakSet<HTMLElement>();
    // Round-40 #15: mutable layout-shift rig — while flipped on, every
    // banner reports the SHIFTED-AWAY (start) box settled or not, so a
    // successor banner mounts/layout-shifts out from under a stationary
    // cursor with NO pointermove dispatched (layout shift only).
    const bannerShifted = { current: false };
    // Round-41 #21 (slice93): rect-throw rig — while flipped on, every
    // toast/banner rect read THROWS (hostile geometry accessor).
    const rectThrows = { current: false };
    const surfaceRect = (settled: boolean) => (settled
      ? { x: 0, y: 0, left: 0, top: 0, right: 100, bottom: 50, width: 100, height: 50, toJSON: () => ({}) }
      : { x: 0, y: 500, left: 0, top: 500, right: 100, bottom: 550, width: 100, height: 50, toJSON: () => ({}) });
    HTMLElement.prototype.getBoundingClientRect = function (this: HTMLElement) {
      if (rectThrows.current && (this.classList?.contains('toast') || this.classList?.contains('status-banner'))) {
        throw new Error('getBoundingClientRect exploded (rect-throw rig41)');
      }
      if (this.classList?.contains('toast') || this.classList?.contains('status-banner')) {
        if (bannerShifted.current && this.classList?.contains('status-banner')) {
          return surfaceRect(false) as DOMRect;
        }
        if (!settledSurfaces.has(this)) {
          setTimeout(() => { settledSurfaces.add(this); }, 140);
        }
        return surfaceRect(settledSurfaces.has(this)) as DOMRect;
      }
      return realRect.call(this);
    };
    document.elementFromPoint = (() => document.body) as typeof document.elementFromPoint;
    const moveWindowPointer = (x: number, y: number) => {
      window.dispatchEvent(new MouseEvent('mousemove', { clientX: x, clientY: y, bubbles: true }));
    };
    try {
      // Leg A — TOAST mount resample: the cursor is ALREADY over the
      // toast's spot before it mounts; no mouseenter ever fires. The
      // mount/entrance-settle resample must mark it hovered so the
      // t=4000 expiry re-arms grace instead of dismissing it.
      render(<FeedbackHost />);
      moveWindowPointer(50, 25);
      act(() => { toast.success('Stationary toast93'); });
      const stationaryToast = screen.getByText('Stationary toast93').closest('.toast') as HTMLElement;
      expect(stationaryToast).toBeTruthy();
      await act(async () => { await vi.advanceTimersByTimeAsync(140); }); // entrance settle re-sample
      await act(async () => { await vi.advanceTimersByTimeAsync(3860); }); // t=4000 expiry (hovered) → grace
      expect(screen.getByText('Stationary toast93')).toBeTruthy();
      await act(async () => { await vi.advanceTimersByTimeAsync(500); }); // past expiry + grace re-check: STILL held by the stationary cursor
      expect(screen.getByText('Stationary toast93')).toBeTruthy();
      await act(async () => { fireEvent.click(within(stationaryToast).getByRole('button', { name: 'Dismiss message' })); });
      expect(screen.queryByText('Stationary toast93')).toBeNull();
      expect(useFeedback.getState().toasts).toEqual([]);
      // Leg B — TOAST pointermove resample clears STALE hover: mouseEnter
      // marks hovered, then the cursor moves AWAY with NO mouseLeave.
      // The document pointermove handler re-samples against the live
      // point (outside) and clears the record, so the t=4000 expiry
      // DISMISSES instead of pinning forever on the stale mouseEnter.
      act(() => { toast.success('Stale hover toast93'); });
      const staleToast = screen.getByText('Stale hover toast93').closest('.toast') as HTMLElement;
      fireEvent.mouseEnter(staleToast);
      moveWindowPointer(500, 500);
      await act(async () => {
        document.dispatchEvent(new MouseEvent('pointermove', { clientX: 500, clientY: 500, bubbles: true }));
      });
      await act(async () => { await vi.advanceTimersByTimeAsync(3999); });
      expect(screen.getByText('Stale hover toast93')).toBeTruthy();
      await act(async () => { await vi.advanceTimersByTimeAsync(2); }); // expiry dismisses: stale hover did not pin
      expect(screen.queryByText('Stale hover toast93')).toBeNull();
      expect(useFeedback.getState().toasts).toEqual([]);
      // Leg C — BANNER mount resample: cursor stationary over the slot
      // before the banner mounts, no mouseenter; expiry at STATUS_MS
      // re-arms grace instead of dismissing the hovered banner.
      cleanup();
      render(<StatusBanner />);
      moveWindowPointer(50, 25);
      act(() => { toast.success('Stationary banner93'); });
      const bannerEl = () => document.querySelector('.status-banner');
      expect(bannerEl()?.textContent).toContain('Stationary banner93');
      await act(async () => { await vi.advanceTimersByTimeAsync(140); }); // entrance settle re-sample
      await act(async () => { await vi.advanceTimersByTimeAsync(2359); }); // 2499
      expect(bannerEl()?.textContent).toContain('Stationary banner93');
      await act(async () => { await vi.advanceTimersByTimeAsync(2); }); // 2501: expiry passed while stationary-hovered → grace
      expect(bannerEl()?.textContent).toContain('Stationary banner93');
      await act(async () => { await vi.advanceTimersByTimeAsync(500); }); // 3001: grace re-check still hovered
      expect(bannerEl()?.textContent).toContain('Stationary banner93');
      const stationaryBannerId = useFeedback.getState().toasts[0].id;
      await act(async () => { useFeedback.getState().dismiss(stationaryBannerId); });
      expect(bannerEl()).toBeNull();
      expect(useFeedback.getState().toasts).toEqual([]);
      // Leg D — BANNER replacement resample clears STALE hover: banner1
      // was mouseEntered (inside-record true), the cursor moved outside,
      // then a successor banner REPLACES it (banner1 unmounts — its
      // mouseLeave never fires, leaving the stale record). The successor's
      // mount resample must validate the record against the live point
      // (outside) and clear it, so the successor expires on schedule.
      moveWindowPointer(50, 25);
      act(() => { toast.success('Banner first93'); });
      fireEvent.mouseEnter(bannerEl()!);
      moveWindowPointer(500, 500); // cursor outside now; NO mouseLeave fired
      const firstBannerId = useFeedback.getState().toasts[0].id;
      act(() => { toast.success('Banner second93'); });
      expect(bannerEl()?.textContent).toContain('Banner second93');
      const secondBannerId = useFeedback.getState().toasts.find((t) => t.message === 'Banner second93')!.id;
      await act(async () => { await vi.advanceTimersByTimeAsync(2499); });
      expect(bannerEl()?.textContent).toContain('Banner second93');
      await act(async () => { await vi.advanceTimersByTimeAsync(2); }); // STATUS_MS expiry dismisses the successor (no forever pin)
      expect(bannerEl()).toBeNull();
      expect(useFeedback.getState().toasts.map((t) => t.id)).not.toContain(secondBannerId);
      await act(async () => { useFeedback.getState().dismiss(firstBannerId); });
      expect(useFeedback.getState().toasts).toEqual([]);
      // Leg E — round-40 #9 PRE-SETTLE leg (settle timers load-bearing):
      // the pointer moves to the SETTLED-inside spot at t=50, BEFORE the
      // stub's per-element 140ms settle and production's 140ms
      // entrance re-sample. Sampled against the START box that move is
      // OUTSIDE, so hover can only be recorded by the settle pair at
      // t=140 — deleting EITHER settle timer (production's re-sample or
      // the stub's box settle) dismisses at the t=4000 expiry below.
      cleanup();
      render(<FeedbackHost />);
      moveWindowPointer(500, 500);
      act(() => { toast.success('Pre-settle toast40'); });
      expect(screen.getByText('Pre-settle toast40')).toBeTruthy();
      await act(async () => { await vi.advanceTimersByTimeAsync(50); }); // t=50: still start box
      await act(async () => {
        document.dispatchEvent(new MouseEvent('pointermove', { clientX: 50, clientY: 25, bubbles: true }));
      });
      await act(async () => { await vi.advanceTimersByTimeAsync(90); }); // t=140: settle pair fires
      await act(async () => { await vi.advanceTimersByTimeAsync(3860); }); // t=4000 expiry (hovered) → grace
      expect(screen.getByText('Pre-settle toast40')).toBeTruthy();
      await act(async () => { await vi.advanceTimersByTimeAsync(500); }); // grace re-check: still held
      expect(screen.getByText('Pre-settle toast40')).toBeTruthy();
      // Pointermove OUTSIDE (post-settle) clears at the next grace check.
      await act(async () => {
        document.dispatchEvent(new MouseEvent('pointermove', { clientX: 500, clientY: 500, bubbles: true }));
      });
      await act(async () => { await vi.advanceTimersByTimeAsync(501); });
      expect(screen.queryByText('Pre-settle toast40')).toBeNull();
      expect(useFeedback.getState().toasts).toEqual([]);
      // Leg F — round-40 #14 POINTERMOVE-AFTER-SETTLE leg: the settle
      // samples are CONSUMED while the cursor is outside (advance 200ms
      // past mount+settle first); ONLY a pointermove dispatched after
      // the settle — no settle-sample rescue available — can record
      // hover. Deleting the document pointermove handler dismisses at
      // the t=4000 expiry despite the stationary inside cursor.
      moveWindowPointer(500, 500);
      act(() => { toast.success('After-settle toast40'); });
      expect(screen.getByText('After-settle toast40')).toBeTruthy();
      await act(async () => { await vi.advanceTimersByTimeAsync(200); }); // settle consumed, cursor outside
      await act(async () => {
        document.dispatchEvent(new MouseEvent('pointermove', { clientX: 50, clientY: 25, bubbles: true }));
      });
      await act(async () => { await vi.advanceTimersByTimeAsync(3800); }); // t=4000 expiry (hovered via pointermove) → grace
      expect(screen.getByText('After-settle toast40')).toBeTruthy();
      await act(async () => {
        document.dispatchEvent(new MouseEvent('pointermove', { clientX: 500, clientY: 500, bubbles: true }));
      });
      await act(async () => { await vi.advanceTimersByTimeAsync(501); }); // next grace re-check dismisses
      expect(screen.queryByText('After-settle toast40')).toBeNull();
      expect(useFeedback.getState().toasts).toEqual([]);
      // Leg G — round-40 #15 BANNER pointermove DISPATCH leg (banner
      // twin of Leg F): settle consumed with the cursor outside, then a
      // document pointermove INSIDE only (no mouseenter, no mousemove)
      // records hover — expiry graces; a pointermove back outside
      // clears at the next grace re-check.
      cleanup();
      render(<StatusBanner />);
      moveWindowPointer(500, 500);
      act(() => { toast.success('Banner move40'); });
      expect(bannerEl()?.textContent).toContain('Banner move40');
      await act(async () => { await vi.advanceTimersByTimeAsync(200); }); // settle consumed, cursor outside
      await act(async () => {
        document.dispatchEvent(new MouseEvent('pointermove', { clientX: 50, clientY: 25, bubbles: true }));
      });
      await act(async () => { await vi.advanceTimersByTimeAsync(2300); }); // t=2500 expiry (hovered) → grace
      expect(bannerEl()?.textContent).toContain('Banner move40');
      await act(async () => { await vi.advanceTimersByTimeAsync(500); }); // grace re-check: still held
      expect(bannerEl()?.textContent).toContain('Banner move40');
      await act(async () => {
        document.dispatchEvent(new MouseEvent('pointermove', { clientX: 500, clientY: 500, bubbles: true }));
      });
      await act(async () => { await vi.advanceTimersByTimeAsync(501); }); // next grace re-check dismisses
      expect(bannerEl()).toBeNull();
      expect(useFeedback.getState().toasts).toEqual([]);
      // Leg H — round-40 #15 BANNER replacement NO-POINTERMOVE leg
      // (layout shift only): banner1 was mouseEntered (record true);
      // the stub then shifts every banner's box AWAY (layout shift) and
      // the successor REPLACES it — no pointermove/mousemove is
      // dispatched after the shift, so only the replacement's
      // mount/entrance-settle re-sample (against the shifted box) can
      // clear the stale record. Deleting that re-sample pins the
      // successor hovered forever and fails the expiry assert.
      moveWindowPointer(50, 25);
      act(() => { toast.success('Banner shift first40'); });
      fireEvent.mouseEnter(bannerEl()!);
      const shiftFirstId = useFeedback.getState().toasts[0].id;
      bannerShifted.current = true; // layout shift: successor mounts shifted away
      act(() => { toast.success('Banner shift second40'); });
      expect(bannerEl()?.textContent).toContain('Banner shift second40');
      const shiftSecondId = useFeedback.getState().toasts.find((t) => t.message === 'Banner shift second40')!.id;
      await act(async () => { await vi.advanceTimersByTimeAsync(2499); });
      expect(bannerEl()?.textContent).toContain('Banner shift second40');
      await act(async () => { await vi.advanceTimersByTimeAsync(2); }); // STATUS_MS expiry dismisses (no forever pin)
      expect(bannerEl()).toBeNull();
      expect(useFeedback.getState().toasts.map((t) => t.id)).not.toContain(shiftSecondId);
      await act(async () => { useFeedback.getState().dismiss(shiftFirstId); });
      expect(useFeedback.getState().toasts).toEqual([]);
      bannerShifted.current = false;
      // Leg I — round-41 #21 (slice93) RECT-THROW leg: every toast rect
      // read throws. The mount sample, the entrance-settle re-sample,
      // and a pointermove re-sample must all be SAFE (guarded read →
      // not hovered): no throw escapes the handlers, and the toast
      // expires on schedule instead of pinning or crashing the sweep.
      cleanup();
      render(<FeedbackHost />);
      rectThrows.current = true;
      try {
        moveWindowPointer(50, 25);
        act(() => { toast.success('Rect throw toast41'); });
        expect(screen.getByText('Rect throw toast41')).toBeTruthy();
        await act(async () => { await vi.advanceTimersByTimeAsync(200); }); // settle sample throws → guarded
        await act(async () => {
          document.dispatchEvent(new MouseEvent('pointermove', { clientX: 50, clientY: 25, bubbles: true }));
        }); // pointermove sample throws → guarded, no escape
        // Banner twin under the same rig: mount + settle samples safe.
        act(() => { toast.success('Rect throw banner41'); });
        await act(async () => { await vi.advanceTimersByTimeAsync(200); });
      } finally {
        rectThrows.current = false;
      }
      // Both toasts expire on their normal schedules (toast41 at its
      // t=4000 — the rect throws never recorded hover, so no pin).
      await act(async () => { await vi.advanceTimersByTimeAsync(3800); });
      expect(screen.queryByText('Rect throw toast41')).toBeNull();
      expect(screen.queryByText('Rect throw banner41')).toBeNull();
      expect(useFeedback.getState().toasts).toEqual([]);
    } finally {
      HTMLElement.prototype.getBoundingClientRect = realRect;
      if (hadOwnElementFromPoint) {
        document.elementFromPoint = realElementFromPoint;
      } else {
        delete (document as unknown as Record<string, unknown>).elementFromPoint;
      }
    }
  });

  it('round-36 #15: Dismiss-message close button removes THIS toast from host AND store (by id)', async () => {
    render(<FeedbackHost />);
    act(() => { toast.success('Dismissable36'); });
    const toastId = useFeedback.getState().toasts[0].id;
    const realDismiss = useFeedback.getState().dismiss;
    const dismissSpy = vi.fn((id: number) => realDismiss(id));
    useFeedback.setState({ dismiss: dismissSpy });
    try {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Dismiss message' })); });
      expect(dismissSpy).toHaveBeenCalledTimes(1);
      expect(dismissSpy).toHaveBeenCalledWith(toastId);
      expect(screen.queryByText('Dismissable36')).toBeNull();
      expect(useFeedback.getState().toasts).toEqual([]); // store entry gone, not just host-hidden
    } finally {
      // Round-55 #92: settle-flush FIRST — let the click's dismiss settle
      // land fully (act flush) before restoring the spy, so no late settle
      // can sneak a dismiss call in after the identity verify below.
      try { await act(async () => {}); } catch { /* keep cleaning up */ }
      // Round-47 #92: stub-restore act-wrapped in its OWN try — a naked
      // setState outside act warns, and a throw would mask the failure.
      // Round-49 #92: identity-verify the restore — a swallowed restore
      // failure would strand the spy into later tests behind a green leg.
      try { await act(async () => { useFeedback.setState({ dismiss: realDismiss }); }); } catch { /* keep cleaning up */ }
      expect(useFeedback.getState().dismiss).toBe(realDismiss);
    }
  });

  it('runs Undo once and closes the toast', async () => {
    const undo = vi.fn();
    render(<FeedbackHost />);
    act(() => { toast.info('Deleted', undo); });
    // Round-32: the close must go through the STORE dismiss(id) for THIS
    // toast (the host's local queue splice alone would hide it on screen
    // while the store entry — and its id — lingered): wrap the store
    // action so the call is counted, delegating to the real one.
    const toastId = useFeedback.getState().toasts[0].id;
    const realDismiss = useFeedback.getState().dismiss;
    const dismissSpy = vi.fn((id: number) => realDismiss(id));
    useFeedback.setState({ dismiss: dismissSpy });
    try {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Undo' })); });
      expect(undo).toHaveBeenCalledTimes(1);
      expect(screen.queryByText('Deleted')).toBeNull();
      expect(dismissSpy).toHaveBeenCalledWith(toastId);
      expect(useFeedback.getState().toasts).toEqual([]); // store entry gone, not just hidden
    } finally {
      // Round-55 #92: settle-flush first (twin above), then restore.
      try { await act(async () => {}); } catch { /* keep cleaning up */ }
      // Round-47 #92: stub-restore act-wrapped in its OWN try (twin above).
      // Round-49 #92: identity-verify the restore (twin above).
      try { await act(async () => { useFeedback.setState({ dismiss: realDismiss }); }); } catch { /* keep cleaning up */ }
      expect(useFeedback.getState().dismiss).toBe(realDismiss);
    }
  });

  it('round-32: Undo held across the 4000ms dismiss boundary while pending; rejection keeps the toast + Undo failed toast, retry succeeds', async () => {
    vi.useFakeTimers();
    let rejectUndo!: (err: Error) => void;
    const undoGate = new Promise<void>((_resolve, reject) => { rejectUndo = reject; });
    // First flight rejects (at release); the retry resolves.
    const undo = vi.fn()
      .mockImplementationOnce(() => undoGate)
      .mockResolvedValue(undefined);
    render(<FeedbackHost />);
    act(() => { toast.info('Deleted held', undo); });
    const heldToastId = useFeedback.getState().toasts[0].id;
    // Click Undo and keep its flight pending far past the 4000ms
    // auto-dismiss boundary: the toast must SURVIVE (timer paused while
    // undoing) — a timer that kept running would take it mid-flight.
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Undo' })); });
    expect(undo).toHaveBeenCalledTimes(1);
    await act(async () => { await vi.advanceTimersByTimeAsync(4001); });
    expect(screen.getByText('Deleted held')).toBeTruthy();
    await act(async () => { await vi.advanceTimersByTimeAsync(6000); });
    expect(screen.getByText('Deleted held')).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Undoing…' })).toBeTruthy();
    // Reject the flight: the toast is KEPT (retryable) and an error toast
    // says why — the original message never disappears underneath.
    await act(async () => { rejectUndo(new Error('undo backend exploded')); });
    await act(async () => {});
    expect(screen.getByText('Deleted held')).toBeTruthy();
    expect(useFeedback.getState().toasts.some((t) =>
      t.tone === 'error' && t.message.includes('Undo failed') && t.message.includes('undo backend exploded'))).toBe(true);
    // The Undo button is live again (not stuck Undoing…/disabled).
    const retryButton = screen.getByRole('button', { name: 'Undo' }) as HTMLButtonElement;
    expect(retryButton.disabled).toBe(false);
    // Retry succeeds: second undo run, toast closes.
    await act(async () => { fireEvent.click(retryButton); });
    expect(undo).toHaveBeenCalledTimes(2);
    await act(async () => {});
    expect(screen.queryByText('Deleted held')).toBeNull();
    // Round-38 slice93 #6 (store-dismiss pin): the successful retry
    // DISMISSED the original toast in the STORE (by id), not merely in
    // the host queue — the Undo-failed error toast legitimately remains.
    expect(useFeedback.getState().toasts.map((t) => t.id)).not.toContain(heldToastId);
    expect(useFeedback.getState().toasts.map((t) => t.message).join(' ')).toContain('Undo failed');
  });

  it('round-38 slice93 #5: Undo FOCUSED failure refocus — focus Undo before click; failure (disable drops focus) rAF-refocuses the re-enabled Undo for keyboard retry', async () => {
    // Round-39 #11 NON-VACUOUS focus-drop simulation: a real browser
    // drops focus to <body> when the focused Undo is disabled mid-flight
    // (jsdom does NOT — it keeps activeElement on the disabled button, so
    // the old leg passed with the recapture deleted: activeElement was
    // already the button). The undo fn therefore drops focus explicitly
    // WHILE DISABLED — blur() on the active element, which is exactly
    // the state the rAF guard checks (`activeElement === document.body`)
    // — and RECORDS that the drop landed, asserted after settle below.
    let observedFocusDroppedToBody = false;
    const undo = vi.fn(async () => {
      (document.activeElement as HTMLElement | null)?.blur();
      observedFocusDroppedToBody = document.activeElement === document.body;
      throw new Error('focused undo exploded');
    });
    render(<FeedbackHost />);
    act(() => { toast.info('Deleted focused93', undo); });
    const undoButton = screen.getByRole('button', { name: 'Undo' }) as HTMLButtonElement;
    // Focus Undo BEFORE the click (the keyboard path): the failure path's
    // rAF recapture keys off hadFocus at click time.
    await act(async () => { undoButton.focus(); });
    expect(document.activeElement).toBe(undoButton);
    await act(async () => { fireEvent.click(undoButton); });
    await act(async () => {});
    expect(undo).toHaveBeenCalledTimes(1);
    // The simulated browser focus-drop really happened mid-flight (focus
    // was on <body> while Undo sat disabled): without this, the refocus
    // assert below would pass vacuously in jsdom as described above.
    expect(observedFocusDroppedToBody).toBe(true);
    // Failure kept the toast and re-enabled Undo…
    expect(screen.getByText('Deleted focused93')).toBeTruthy();
    const retryButton = screen.getByRole('button', { name: 'Undo' }) as HTMLButtonElement;
    expect(retryButton.disabled).toBe(false);
    // …and the rAF recapture handed focus BACK to the (same, reconnected)
    // Undo button — not stranded on <body>. (Wait briefly for the frame;
    // a missing recapture leaves activeElement on <body> and fails here.)
    await vi.waitFor(() => expect(document.activeElement).toBe(retryButton));
    // Clear leg 1's kept toast + its Undo-failed error toast so the
    // held leg's Undo lookup below is singular. The host keeps its OWN
    // queue (store clears alone do not drain it — only dismissAt
    // splices), so remount it against an emptied store.
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    cleanup();
    render(<FeedbackHost />);
    expect(screen.queryByText('Deleted focused93')).toBeNull();

    // Round-40 #8 HELD-GATE leg: the focus drop is OBSERVED while Undo
    // sits DISABLED mid-flight (not only inside the synchronous
    // pre-render window above). jsdom realities, probe-verified:
    // `document.body.focus()` is a no-op (body is not focusable — focus
    // stays on the button), and `blur()` on a DISABLED button is also a
    // no-op, so the drop must land in the undo fn's synchronous window
    // (undoingRef already true, React's disabled render not yet
    // flushed) — exactly the browser's disable-drops-focus moment. The
    // gate then HOLDS the flight: after the disabled render lands we
    // assert the stranded-on-<body> + disabled state directly, reject,
    // and require the rAF recapture to restore focus.
    let releaseHeld!: () => void;
    const heldGate = new Promise<void>((resolve) => { releaseHeld = resolve; });
    let bodyFocusWasNoop = false;
    let droppedWhileDisabling = false;
    const heldUndo = vi.fn(async () => {
      (document.body as HTMLElement).focus?.();
      bodyFocusWasNoop = document.activeElement !== document.body;
      (document.activeElement as HTMLElement | null)?.blur();
      droppedWhileDisabling = document.activeElement === document.body;
      await heldGate;
      throw new Error('held focused undo exploded');
    });
    act(() => { toast.info('Deleted heldfocus40', heldUndo); });
    const heldBtn = screen.getByRole('button', { name: 'Undo' }) as HTMLButtonElement;
    await act(async () => { heldBtn.focus(); });
    expect(document.activeElement).toBe(heldBtn);
    await act(async () => { fireEvent.click(heldBtn); });
    await act(async () => {});
    expect(heldUndo).toHaveBeenCalledTimes(1);
    expect(bodyFocusWasNoop).toBe(true); // jsdom body.focus() cannot drop focus — documented, not assumed
    expect(droppedWhileDisabling).toBe(true);
    const pendingHeldBtn = screen.getByRole('button', { name: 'Undoing…' }) as HTMLButtonElement;
    expect(pendingHeldBtn.disabled).toBe(true);
    // The drop is still in effect WHILE disabled mid-flight:
    expect(document.activeElement).toBe(document.body);
    // Round-41 #11: EXPLICIT focus manipulation WHILE DISABLED — blur
    // the disabled Undo itself (jsdom: a no-op call on a disabled
    // button, but the manipulation is performed and its outcome
    // RECORDED here, before the failure below) so the stranded-on-body
    // precondition the rAF recapture keys off is established while the
    // button sits disabled, not merely in the synchronous pre-render
    // window. The drop recorded here is asserted BEFORE releaseHeld()
    // rejects the flight.
    pendingHeldBtn.blur();
    const droppedWhileDisabledExplicit = document.activeElement === document.body;
    expect(droppedWhileDisabledExplicit).toBe(true);
    await act(async () => { releaseHeld(); });
    await act(async () => {});
    expect(screen.getByText('Deleted heldfocus40')).toBeTruthy();
    const heldRetryBtn = screen.getByRole('button', { name: 'Undo' }) as HTMLButtonElement;
    expect(heldRetryBtn.disabled).toBe(false);
    await vi.waitFor(() => expect(document.activeElement).toBe(heldRetryBtn));
  });

  it('round-38 slice93 #6: post-failure timer RE-ARM — a failed Undo re-arms the toast auto-dismiss (fake-time boundary), while the Undo-failed error toast runs its own longer timer', async () => {
    vi.useFakeTimers();
    const undo = vi.fn(async () => { throw new Error('rearm undo exploded'); });
    render(<FeedbackHost />);
    act(() => { toast.info('Deleted rearm93', undo); });
    const toastId = useFeedback.getState().toasts[0].id;
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Undo' })); });
    await act(async () => {});
    expect(undo).toHaveBeenCalledTimes(1);
    expect(screen.getByText('Deleted rearm93')).toBeTruthy(); // kept for retry
    expect(useFeedback.getState().toasts.map((t) => t.id)).toContain(toastId);
    // Failure settled at t≈0: the re-armed TOAST_MS timer runs from the
    // FAILURE (undoing flipped false re-arms the effect), not from the
    // original mount. 3999ms after failure the original still shows…
    await act(async () => { await vi.advanceTimersByTimeAsync(3999); });
    expect(screen.getByText('Deleted rearm93')).toBeTruthy();
    // …and at +4001 it auto-dismisses WITHOUT any retry click — while the
    // Undo-failed error toast (8000ms from failure) still stands.
    await act(async () => { await vi.advanceTimersByTimeAsync(2); });
    expect(screen.queryByText('Deleted rearm93')).toBeNull();
    expect(useFeedback.getState().toasts.map((t) => t.id)).not.toContain(toastId);
    expect(screen.getByText(/Undo failed/)).toBeTruthy();
    // Error twin boundary: still there at +7999, gone at +8001; store empty.
    await act(async () => { await vi.advanceTimersByTimeAsync(3998); }); // +7999
    expect(screen.getByText(/Undo failed/)).toBeTruthy();
    await act(async () => { await vi.advanceTimersByTimeAsync(2); }); // +8001
    expect(screen.queryByText(/Undo failed/)).toBeNull();
    expect(useFeedback.getState().toasts).toEqual([]);
  });

  it('round-39 #13: post-failure timer ORIGIN — undo held pending PAST mount+duration, then rejected: re-arm runs from the FAILURE time, not mount', async () => {
    vi.useFakeTimers();
    let rejectUndo!: (err: Error) => void;
    const undoGate = new Promise<void>((_resolve, reject) => { rejectUndo = reject; });
    const undo = vi.fn(() => undoGate);
    render(<FeedbackHost />);
    act(() => { toast.info('Deleted heldorigin39', undo); });
    const toastId = useFeedback.getState().toasts[0].id;
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Undo' })); });
    expect(undo).toHaveBeenCalledTimes(1);
    // Hold the flight far past mount + TOAST_MS (4000): the toast survives
    // only because the timer is PAUSED while undoing. A timer re-armed
    // from MOUNT on failure would be long expired — it must instead run
    // a FULL TOAST_MS from the rejection below.
    await act(async () => { await vi.advanceTimersByTimeAsync(10000); });
    expect(screen.getByText('Deleted heldorigin39')).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Undoing…' })).toBeTruthy();
    // Failure lands at t=10000 (mount-relative): kept + error toast shown.
    await act(async () => { rejectUndo(new Error('held undo exploded')); });
    await act(async () => {});
    expect(screen.getByText('Deleted heldorigin39')).toBeTruthy();
    expect(useFeedback.getState().toasts.some((t) =>
      t.tone === 'error' && t.message.includes('Undo failed') && t.message.includes('held undo exploded'))).toBe(true);
    // +3999 from FAILURE: still present (a mount-origin timer — or a
    // remaining-time re-arm — would have dismissed it immediately).
    await act(async () => { await vi.advanceTimersByTimeAsync(3999); });
    expect(screen.getByText('Deleted heldorigin39')).toBeTruthy();
    expect(useFeedback.getState().toasts.map((t) => t.id)).toContain(toastId);
    // +4001 from failure: auto-dismissed; the error toast (8000 from the
    // same failure) still stands, then expires on its own boundary.
    await act(async () => { await vi.advanceTimersByTimeAsync(2); });
    expect(screen.queryByText('Deleted heldorigin39')).toBeNull();
    expect(useFeedback.getState().toasts.map((t) => t.id)).not.toContain(toastId);
    expect(screen.getByText(/Undo failed/)).toBeTruthy();
    await act(async () => { await vi.advanceTimersByTimeAsync(3999); }); // failure+8000
    expect(screen.queryByText(/Undo failed/)).toBeNull();
    expect(useFeedback.getState().toasts).toEqual([]);
  });

  it('round-29 #5: Undo async double-click — second click while pending does not re-run; button disabled while undoing', async () => {
    let releaseUndo!: () => void;
    const undoGate = new Promise<void>((resolve) => { releaseUndo = resolve; });
    const undo = vi.fn(() => undoGate);
    render(<FeedbackHost />);
    act(() => { toast.info('Deleted pending', undo); });
    const undoButton = screen.getByRole('button', { name: 'Undo' });
    await act(async () => { fireEvent.click(undoButton); });
    expect(undo).toHaveBeenCalledTimes(1);
    // While the undo flight is pending the button is disabled (label
    // flips to Undoing…) — a second activation must not re-run it.
    const pendingButton = screen.getByRole('button', { name: 'Undoing…' }) as HTMLButtonElement;
    expect(pendingButton.disabled).toBe(true);
    // Round-38 slice93 #7: the CLOSE button is disabled too while the
    // undo flight is pending (dismissing mid-flight would orphan it).
    expect((screen.getByRole('button', { name: 'Dismiss message' }) as HTMLButtonElement).disabled).toBe(true);
    await act(async () => { fireEvent.click(pendingButton); });
    expect(undo).toHaveBeenCalledTimes(1);
    expect(screen.getByText('Deleted pending')).toBeTruthy(); // toast held during flight
    await act(async () => { releaseUndo(); });
    await act(async () => {});
    expect(undo).toHaveBeenCalledTimes(1);
    expect(screen.queryByText('Deleted pending')).toBeNull();
  });

  it('confirmAction resolves true on confirm, false on cancel and on Escape', async () => {
    render(<FeedbackHost />);
    let result!: Promise<boolean>;
    act(() => { result = confirmAction('Remove it?', 'Remove', 'This deletes files.'); });
    const dialog = screen.getByRole('alertdialog', { name: 'Remove it?' });
    expect(within(dialog).getByText('This deletes files.')).toBeTruthy();
    await act(async () => { fireEvent.click(within(dialog).getByRole('button', { name: 'Remove' })); });
    expect(await result).toBe(true);

    act(() => { result = confirmAction('Again?', 'Do it'); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Cancel' })); });
    expect(await result).toBe(false);

    act(() => { result = confirmAction('Third?', 'Do it'); });
    await act(async () => { fireEvent.keyDown(document, { key: 'Escape' }); });
    expect(await result).toBe(false);
    expect(screen.queryByRole('alertdialog')).toBeNull();
  });

  it('round-40 #17: token-keyed successor remount — same numeric id, different resolve token: Cancel refocused and backdrop-press record reset', async () => {
    render(<FeedbackHost />);
    const resolveFirst = vi.fn();
    const resolveSecond = vi.fn();
    // Seed ask #1 DIRECTLY in the store slot (foreign-seeded occupant).
    await act(async () => {
      useFeedback.setState({
        confirm: { id: 40, title: 'Token first40?', confirmLabel: 'Yes token40', message: 'Panel body token40', resolve: resolveFirst } as never,
      });
    });
    const dialog1 = screen.getByRole('alertdialog', { name: 'Token first40?' });
    const cancelBtn1 = within(dialog1).getByRole('button', { name: 'Cancel' });
    // Mount focuses Cancel (useModalFocus firstRef).
    expect(document.activeElement).toBe(cancelBtn1);
    const confirmBtn1 = within(dialog1).getByRole('button', { name: 'Yes token40' });
    // Record a PANEL-origin press on instance #1 (backdropPressRef=false
    // in that instance): a stale-instance successor would still carry
    // it and refuse the bare backdrop click below.
    fireEvent.pointerDown(within(dialog1).getByText('Panel body token40'));
    // Move focus to the confirm button so the remount refocus is
    // observable (a reconciled stale instance would keep it there).
    await act(async () => { (confirmBtn1 as HTMLElement).focus(); });
    expect(document.activeElement).toBe(confirmBtn1);
    // Swap in a successor reusing the SAME numeric id with a DIFFERENT
    // resolve token (and title).
    await act(async () => {
      useFeedback.setState({
        confirm: { id: 40, title: 'Token second40?', confirmLabel: 'Yes token40', message: 'Panel body token40', resolve: resolveSecond } as never,
      });
    });
    const dialog2 = screen.getByRole('alertdialog', { name: 'Token second40?' });
    const cancelBtn2 = within(dialog2).getByRole('button', { name: 'Cancel' });
    // REMOUNTED under the new token key: fresh Cancel node, refocused.
    expect(cancelBtn2).not.toBe(cancelBtn1);
    expect(document.activeElement).toBe(cancelBtn2);
    // Backdrop-press record RESET by the remount: a bare backdrop click
    // (no fresh press) reaches answer() and evicts the successor. On a
    // stale instance the recorded panel-origin press (false) would
    // swallow this click — dialog and slot would both survive.
    // (The successor is foreign-seeded, so store answer() evicts it
    // settling NOTHING — token-strict foreign eviction by design; the
    // observable is the eviction itself, not a resolve call.)
    const backdrop2 = dialog2.closest('.modal-backdrop') as HTMLElement;
    expect(backdrop2).toBeTruthy();
    await act(async () => { fireEvent.click(backdrop2); });
    expect(screen.queryByRole('alertdialog')).toBeNull();
    expect(useFeedback.getState().confirm).toBeNull();
    expect(resolveSecond).not.toHaveBeenCalled();
    // The swapped-out first occupant was orphan-settled false by the
    // store reset subscription, never confirmed true.
    expect(resolveFirst).not.toHaveBeenCalledWith(true);
    // Round-41 #18 REAL-TOKEN leg: the foreign-seeded leg above can only
    // assert "not called with true" (a mock resolve has no token to
    // settle). Drive the SAME swap through a REAL confirmAction promise:
    // ask #1 (real token), then a successor reusing its id with a
    // different resolve — ask #1's promise must settle FALSE (orphan
    // settle-after-swap, verified by token), the successor's Cancel is
    // refocused on its fresh mount, and its backdrop-press record is
    // reset (panel-press on #1 must not swallow #2's bare backdrop
    // click — the successor is evicted, its mock resolve never called).
    const resolveSuccessor = vi.fn();
    let realFirst!: Promise<boolean>;
    act(() => { realFirst = confirmAction('Real token first41?', 'Yes real41', 'Panel body real41'); });
    const realDialog1 = screen.getByRole('alertdialog', { name: 'Real token first41?' });
    const realFirstId = useFeedback.getState().confirm!.id;
    const realCancel1 = within(realDialog1).getByRole('button', { name: 'Cancel' });
    expect(document.activeElement).toBe(realCancel1);
    // Panel-origin press recorded on the REAL instance (#1)...
    fireEvent.pointerDown(within(realDialog1).getByText('Panel body real41'));
    const realConfirm1 = within(realDialog1).getByRole('button', { name: 'Yes real41' });
    await act(async () => { (realConfirm1 as HTMLElement).focus(); });
    expect(document.activeElement).toBe(realConfirm1);
    // ...then the successor swaps in under the SAME id, different resolve.
    await act(async () => {
      useFeedback.setState({
        confirm: { id: realFirstId, title: 'Real token second41?', confirmLabel: 'Yes real41', message: 'Panel body real41', resolve: resolveSuccessor } as never,
      });
    });
    // Orphan settle with the REAL token promise: ask #1 resolves false.
    await expect(realFirst).resolves.toBe(false);
    const realDialog2 = screen.getByRole('alertdialog', { name: 'Real token second41?' });
    const realCancel2 = within(realDialog2).getByRole('button', { name: 'Cancel' });
    // Successor remounted under its new token: fresh Cancel node, refocused.
    expect(realCancel2).not.toBe(realCancel1);
    expect(document.activeElement).toBe(realCancel2);
    // Backdrop record RESET: a bare backdrop click (no fresh press)
    // evicts the successor despite #1's recorded panel-origin press.
    const realBackdrop2 = realDialog2.closest('.modal-backdrop') as HTMLElement;
    expect(realBackdrop2).toBeTruthy();
    await act(async () => { fireEvent.click(realBackdrop2); });
    expect(screen.queryByRole('alertdialog')).toBeNull();
    expect(useFeedback.getState().confirm).toBeNull();
    expect(resolveSuccessor).not.toHaveBeenCalled();
  });

  it('round-36 #16: backdrop-click CANCELS (resolves false) while panel click is stopPropagation-held (does not cancel/close)', async () => {
    render(<FeedbackHost />);
    let result!: Promise<boolean>;
    act(() => { result = confirmAction('Backdrop question36?', 'Yes backdrop36', 'Panel body36'); });
    let settled: boolean | null = null;
    void result.then((v) => { settled = v; });
    const dialog = screen.getByRole('alertdialog', { name: 'Backdrop question36?' });
    // Panel click (bubbling through the panel body): stopPropagation must
    // keep the backdrop's cancel from firing — still open, still unsettled.
    await act(async () => { fireEvent.click(within(dialog).getByText('Panel body36')); });
    await act(async () => {});
    expect(settled).toBeNull();
    expect(screen.getByRole('alertdialog', { name: 'Backdrop question36?' })).toBeTruthy();
    // Backdrop click (the .modal-backdrop wrapper itself): cancels false.
    const backdrop = dialog.closest('.modal-backdrop') as HTMLElement;
    expect(backdrop).toBeTruthy();
    await act(async () => { fireEvent.click(backdrop); });
    expect(await result).toBe(false);
    expect(settled).toBe(false);
    expect(screen.queryByRole('alertdialog')).toBeNull();
  });

  it('round-39 #14: backdrop PRESS-ORIGIN legs for BOTH dialogs (pointerdown + mousedown) — panel-start press released on the backdrop does NOT cancel/dismiss; backdrop-start press DOES', async () => {
    render(<FeedbackHost />);
    const pressDown = (kind: 'pointer' | 'mouse', el: HTMLElement) => {
      if (kind === 'pointer') fireEvent.pointerDown(el);
      else fireEvent.mouseDown(el);
    };
    // ---- CONFIRM dialog (confirmAction), per press-event type ----
    for (const kind of ['pointer', 'mouse'] as const) {
      let result!: Promise<boolean>;
      act(() => { result = confirmAction(`Press origin ${kind}39?`, `Yes ${kind}39`, 'Panel body39'); });
      let settled: boolean | null = null;
      void result.then((v) => { settled = v; });
      const dialog = screen.getByRole('alertdialog', { name: `Press origin ${kind}39?` });
      const backdrop = dialog.closest('.modal-backdrop') as HTMLElement;
      expect(backdrop).toBeTruthy();
      // STRADDLE: press starts IN the panel (target = panel body), the
      // click is released on the backdrop — the recorded press origin
      // must suppress the backdrop cancel (a click-only handler would
      // cancel here): still open, still unsettled.
      await act(async () => { pressDown(kind, within(dialog).getByText('Panel body39')); fireEvent.click(backdrop); });
      await act(async () => {});
      expect(settled).toBeNull();
      expect(screen.getByRole('alertdialog', { name: `Press origin ${kind}39?` })).toBeTruthy();
      // BACKDROP-START press: down on the backdrop itself + click cancels.
      await act(async () => { pressDown(kind, backdrop); fireEvent.click(backdrop); });
      expect(await result).toBe(false);
      expect(settled).toBe(false);
      expect(screen.queryByRole('alertdialog')).toBeNull();
    }
    // ---- TRUST dialog (UntrustedApplicationPrompt), per press-event type ----
    const trustId = 'workshop:trust-press-origin-39';
    const seedTrust = async () => {
      await act(async () => {
        useAppStore.setState({
          wallpapers: [{ wallpaperId: trustId, title: 'Press Origin App39', type: 'application', userProperties: {}, adjustments: {} } as never],
          pendingUntrustedApplication: {
            wallpaperId: trustId, monitorId: 'DISPLAY-1',
            source: { kind: 'workshop', wallpaperId: trustId },
            fingerprint: 'fp-press-origin-39', expectedFingerprint: 'fp-press-origin-39',
          } as never,
        });
      });
      return screen.findByRole('alertdialog', { name: /Run “Press Origin App39”\?/ });
    };
    for (const kind of ['pointer', 'mouse'] as const) {
      const dialog = await seedTrust();
      const backdrop = dialog.closest('.modal-backdrop') as HTMLElement;
      expect(backdrop).toBeTruthy();
      const panelText = dialog.querySelector('#trust-message') as HTMLElement;
      expect(panelText).toBeTruthy();
      // STRADDLE: panel-start press, backdrop release — no dismiss: the
      // prompt (and its store slot) survive.
      await act(async () => { pressDown(kind, panelText); fireEvent.click(backdrop); });
      await act(async () => {});
      expect(screen.getByRole('alertdialog', { name: /Run “Press Origin App39”\?/ })).toBeTruthy();
      expect(useAppStore.getState().pendingUntrustedApplication).not.toBeNull();
      // BACKDROP-START press: dismisses (slot cleared, dialog gone).
      await act(async () => { pressDown(kind, backdrop); fireEvent.click(backdrop); });
      await vi.waitFor(() => expect(screen.queryByRole('alertdialog', { name: /Run “Press Origin App39”\?/ })).toBeNull());
      expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
    }
  });

  it('round-41 #20 (slice93): double-click guard — detail>=2 second landing on the SUCCESSOR is blocked (successor unanswered); burst-tail third landing within the sliding window is blocked (anchor refreshed on blocked attempts)', async () => {
    render(<FeedbackHost />);
    // Controllable clock: the module-level guard keys off Date.now().
    let nowMs = 1_000_000;
    const dateSpy = vi.spyOn(Date, 'now').mockImplementation(() => nowMs);
    try {
      let first!: Promise<boolean>;
      let second!: Promise<boolean>;
      act(() => { first = confirmAction('Guard first41?', 'Yes guard41'); });
      act(() => { second = confirmAction('Guard successor41?', 'Yes successor41', 'Successor body41'); });
      let firstSettled: boolean | null = null;
      let secondSettled: boolean | null = null;
      void first.then((v) => { firstSettled = v; });
      void second.then((v) => { secondSettled = v; });
      const dialog1 = screen.getByRole('alertdialog', { name: 'Guard first41?' });
      // Answer #1 deliberately (detail 1) at T: allowed, #1 settles true,
      // the successor promotes unsettled.
      await act(async () => { fireEvent.click(within(dialog1).getByRole('button', { name: 'Yes guard41' }), { detail: 1 }); });
      expect(await first).toBe(true);
      const dialog2 = screen.getByRole('alertdialog', { name: 'Guard successor41?' });
      expect(dialog2).toBeTruthy();
      await act(async () => {});
      expect(firstSettled).toBe(true);
      expect(secondSettled).toBeNull();
      const successorBtn = within(dialog2).getByRole('button', { name: 'Yes successor41' });
      // Second landing of the same physical double-click (detail>=2)
      // at T+500 — inside the window: BLOCKED. The successor must stay
      // visible and UNANSWERED (a guard-less handler answers it unseen).
      nowMs += 500;
      await act(async () => { fireEvent.click(successorBtn, { detail: 2 }); });
      await act(async () => {});
      expect(secondSettled).toBeNull();
      expect(screen.getByRole('alertdialog', { name: 'Guard successor41?' })).toBeTruthy();
      // Burst-tail THIRD landing at T+1000 (detail 3): still blocked —
      // but ONLY because the blocked attempt at T+500 refreshed the
      // window anchor (T+1000 is OUTSIDE any 600ms window from the
      // allowed answer at T). A non-refreshing guard answers here.
      nowMs += 500;
      await act(async () => { fireEvent.click(successorBtn, { detail: 3 }); });
      await act(async () => {});
      expect(secondSettled).toBeNull();
      expect(screen.getByRole('alertdialog', { name: 'Guard successor41?' })).toBeTruthy();
      // Deliberate answer after the burst (detail 1, past the window
      // measured from the last blocked attempt): LANDS — the guard is
      // evidence-gated, not a freeze.
      nowMs += 700;
      await act(async () => { fireEvent.click(successorBtn, { detail: 1 }); });
      expect(await second).toBe(true);
      expect(secondSettled).toBe(true);
      expect(screen.queryByRole('alertdialog')).toBeNull();
    } finally {
      dateSpy.mockRestore();
    }
  });

  it('round-29 #3: concurrent confirms queue — ask2 waits pending behind ask1, promotes on answer1 (not settled), answer2 resolves it', async () => {
    render(<FeedbackHost />);
    let first!: Promise<boolean>;
    let second!: Promise<boolean>;
    act(() => { first = confirmAction('First question?', 'First yes'); });
    act(() => { second = confirmAction('Second question?', 'Second yes', 'Queued behind the first.'); });
    // Settlement flags: neither promise may settle before its own answer.
    let firstSettled: boolean | null = null;
    let secondSettled: boolean | null = null;
    void first.then((v) => { firstSettled = v; });
    void second.then((v) => { secondSettled = v; });
    // ask1 visible; ask2 queued but NOT visible and NOT settled — no
    // prompt overwrite (ask1's title/label stand) and no orphan settle.
    const dialog1 = screen.getByRole('alertdialog', { name: 'First question?' });
    expect(dialog1).toBeTruthy();
    expect(screen.queryByRole('alertdialog', { name: 'Second question?' })).toBeNull();
    await act(async () => {});
    expect(firstSettled).toBeNull();
    expect(secondSettled).toBeNull();
    // Answer 1: ask1 resolves true; ask2 is PROMOTED to visible (its own
    // title/label/message) and still not settled — promotion must not
    // resolve or drop it.
    await act(async () => { fireEvent.click(within(dialog1).getByRole('button', { name: 'First yes' })); });
    expect(await first).toBe(true);
    const dialog2 = screen.getByRole('alertdialog', { name: 'Second question?' });
    expect(within(dialog2).getByText('Queued behind the first.')).toBeTruthy();
    await act(async () => {});
    expect(secondSettled).toBeNull();
    expect(screen.queryByRole('alertdialog', { name: 'First question?' })).toBeNull();
    // Answer 2 (its own confirm label): resolves true, dialog gone.
    await act(async () => { fireEvent.click(within(dialog2).getByRole('button', { name: 'Second yes' })); });
    expect(await second).toBe(true);
    expect(secondSettled).toBe(true);
    expect(screen.queryByRole('alertdialog')).toBeNull();
  });

  it('round-35: queue promotion via CANCEL and via ESCAPE — the queued ask is shown after answer(false), still unsettled (cancel/Escape twins of the confirm-promotion leg above)', async () => {
    render(<FeedbackHost />);
    const track = (p: Promise<boolean>) => {
      const state: { settled: boolean | null } = { settled: null };
      void p.then((v) => { state.settled = v; });
      return state;
    };
    // Leg 1 — CANCEL promotion: first ask answered false via its Cancel
    // button; the queued ask promotes visible with its own title/message
    // and must NOT settle on promotion (only its own answer resolves it).
    let first!: Promise<boolean>;
    let second!: Promise<boolean>;
    act(() => { first = confirmAction('Cancel first?', 'Yes first'); });
    act(() => { second = confirmAction('Cancel second?', 'Yes second', 'Queued behind the cancel.'); });
    const firstState = track(first);
    const secondState = track(second);
    const dialog1 = screen.getByRole('alertdialog', { name: 'Cancel first?' });
    expect(screen.queryByRole('alertdialog', { name: 'Cancel second?' })).toBeNull();
    await act(async () => { fireEvent.click(within(dialog1).getByRole('button', { name: 'Cancel' })); });
    expect(await first).toBe(false);
    expect(firstState.settled).toBe(false);
    const dialog2 = screen.getByRole('alertdialog', { name: 'Cancel second?' });
    expect(within(dialog2).getByText('Queued behind the cancel.')).toBeTruthy();
    await act(async () => {});
    expect(secondState.settled).toBeNull(); // promoted, not settled
    await act(async () => { fireEvent.click(within(dialog2).getByRole('button', { name: 'Cancel' })); });
    expect(await second).toBe(false);
    expect(screen.queryByRole('alertdialog')).toBeNull();
    // Leg 2 — ESCAPE promotion: Escape on the first ask resolves it false
    // and promotes the queued ask, again unsettled until its own Escape.
    let third!: Promise<boolean>;
    let fourth!: Promise<boolean>;
    act(() => { third = confirmAction('Escape first?', 'Yes third'); });
    act(() => { fourth = confirmAction('Escape second?', 'Yes fourth', 'Queued behind the Escape.'); });
    const thirdState = track(third);
    const fourthState = track(fourth);
    expect(screen.getByRole('alertdialog', { name: 'Escape first?' })).toBeTruthy();
    expect(screen.queryByRole('alertdialog', { name: 'Escape second?' })).toBeNull();
    await act(async () => { fireEvent.keyDown(document, { key: 'Escape' }); });
    expect(await third).toBe(false);
    expect(thirdState.settled).toBe(false);
    const dialog4 = screen.getByRole('alertdialog', { name: 'Escape second?' });
    expect(within(dialog4).getByText('Queued behind the Escape.')).toBeTruthy();
    await act(async () => {});
    expect(fourthState.settled).toBeNull(); // promoted, not settled
    await act(async () => { fireEvent.keyDown(document, { key: 'Escape' }); });
    expect(await fourth).toBe(false);
    expect(fourthState.settled).toBe(false);
    expect(screen.queryByRole('alertdialog')).toBeNull();
  });

  it('round-36 #17: FIFO order with TWO queued asks — A visible, B then C queued; answers promote strictly B → C (settlement order pinned)', async () => {
    render(<FeedbackHost />);
    const order: string[] = [];
    let first!: Promise<boolean>;
    let second!: Promise<boolean>;
    let third!: Promise<boolean>;
    act(() => { first = confirmAction('FIFO A36?', 'Yes A36'); });
    act(() => { second = confirmAction('FIFO B36?', 'Yes B36', 'Queued second36'); });
    act(() => { third = confirmAction('FIFO C36?', 'Yes C36', 'Queued third36'); });
    void first.then((v) => { order.push(`A:${v}`); });
    void second.then((v) => { order.push(`B:${v}`); });
    void third.then((v) => { order.push(`C:${v}`); });
    const dialogA = screen.getByRole('alertdialog', { name: 'FIFO A36?' });
    expect(screen.queryByRole('alertdialog', { name: 'FIFO B36?' })).toBeNull();
    expect(screen.queryByRole('alertdialog', { name: 'FIFO C36?' })).toBeNull();
    await act(async () => {});
    expect(order).toEqual([]);
    // Answer A (confirm): B promotes (FIFO head), C stays queued/unsettled.
    await act(async () => { fireEvent.click(within(dialogA).getByRole('button', { name: 'Yes A36' })); });
    expect(await first).toBe(true);
    const dialogB = screen.getByRole('alertdialog', { name: 'FIFO B36?' });
    expect(within(dialogB).getByText('Queued second36')).toBeTruthy();
    expect(screen.queryByRole('alertdialog', { name: 'FIFO C36?' })).toBeNull();
    await act(async () => {});
    expect(order).toEqual(['A:true']);
    // Answer B (cancel): C promotes next — never skipped ahead of B.
    await act(async () => { fireEvent.click(within(dialogB).getByRole('button', { name: 'Cancel' })); });
    expect(await second).toBe(false);
    const dialogC = screen.getByRole('alertdialog', { name: 'FIFO C36?' });
    expect(within(dialogC).getByText('Queued third36')).toBeTruthy();
    await act(async () => {});
    expect(order).toEqual(['A:true', 'B:false']);
    // Answer C (Escape): resolves false, queue drained in arrival order.
    await act(async () => { fireEvent.keyDown(document, { key: 'Escape' }); });
    expect(await third).toBe(false);
    await act(async () => {});
    expect(order).toEqual(['A:true', 'B:false', 'C:false']);
    expect(screen.queryByRole('alertdialog')).toBeNull();
    expect(useFeedback.getState().confirmQueue).toEqual([]);
  });

  it('round-41 #23 (slice93): HOSTILE confirmQueue seed — throwing iterator queue preserves the prefix unsettled and settles the suffix false only after a fresh verify proves it absent', async () => {
    render(<FeedbackHost />);
    const track = (p: Promise<boolean>) => {
      const state: { settled: boolean | null } = { settled: null };
      void p.then((v) => { state.settled = v; });
      return state;
    };
    let first!: Promise<boolean>;
    let second!: Promise<boolean>;
    let third!: Promise<boolean>;
    act(() => { first = confirmAction('Hostile head A41?', 'Yes hostile41'); });
    act(() => { second = confirmAction('Hostile prefix B41?', 'Yes hostile41', 'Prefix body41'); });
    act(() => { third = confirmAction('Hostile suffix C41?', 'Yes hostile41', 'Suffix body41'); });
    const firstState = track(first);
    const secondState = track(second);
    const thirdState = track(third);
    expect(screen.getByRole('alertdialog', { name: 'Hostile head A41?' })).toBeTruthy();
    // The REAL published queue entries (token-bearing objects).
    const realQueue = useFeedback.getState().confirmQueue;
    expect(realQueue).toHaveLength(2);
    const prefixEntry = realQueue[0];
    // Seed a HOSTILE queue: iteration yields ONLY the prefix entry (B)
    // and then THROWS. The snapshot must preserve that prefix (never
    // discard the whole queue to empty), and the suffix (C — known to
    // the store but absent from the partial snapshot) settles false
    // only via the settle-after-verify path (a fresh version-stable
    // read proves C absent while B is present in the prefix).
    const hostileQueue = {
      [Symbol.iterator]: function* iterator() {
        yield prefixEntry;
        throw new Error('confirmQueue iterator exploded41');
      },
    };
    await act(async () => { useFeedback.setState({ confirmQueue: hostileQueue as never }); });
    await act(async () => {});
    // Head + prefix survive UNSETTLED behind the live prompt...
    expect(firstState.settled).toBeNull();
    expect(secondState.settled).toBeNull();
    expect(screen.getByRole('alertdialog', { name: 'Hostile head A41?' })).toBeTruthy();
    // ...while the suffix (never yielded) settled FALSE after verify —
    // a whole-queue discard would settle B too; a hang-forever rescue
    // would leave C pending. Both failures are pinned away.
    expect(thirdState.settled).toBe(false);
    await expect(third).resolves.toBe(false);
    // Cleanup: answering the head promotes the preserved prefix (read
    // through the hostile snapshot), which then answers normally.
    const dialogA = screen.getByRole('alertdialog', { name: 'Hostile head A41?' });
    await act(async () => { fireEvent.click(within(dialogA).getByRole('button', { name: 'Yes hostile41' })); });
    expect(await first).toBe(true);
    const dialogB = screen.getByRole('alertdialog', { name: 'Hostile prefix B41?' });
    expect(within(dialogB).getByText('Prefix body41')).toBeTruthy();
    await act(async () => { fireEvent.click(within(dialogB).getByRole('button', { name: 'Cancel' })); });
    expect(await second).toBe(false);
    expect(screen.queryByRole('alertdialog')).toBeNull();
  });
});

describe('Library cards', () => {
  it('applies from the full-width button and confirms with a toast', async () => {
    await openApp();
    const before = useAppStore.getState().monitors[0].activeSource;
    try {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Set as wallpaper: Lo-fi Train Window' })); });
      await waitFor(() => expect(useAppStore.getState().monitors[0].activeWallpaperId).toBe(LOFI));
      expect(await screen.findByText('Now showing Lo-fi Train Window')).toBeTruthy();
    } finally {
      // Round-47 #92: restore VERIFIED against the backend, not the store
      // mirror — a restore that resolves without landing must fail here.
      await act(async () => { await useAppStore.getState().applyMonitorSource('DISPLAY-1', before); });
      const listed = await invoke<Array<{ monitorId: string; activeSource: unknown }>>('monitors_list');
      expect(listed.find((m) => m.monitorId === 'DISPLAY-1')?.activeSource).toEqual(before);
    }
  });

  it('no longer has a delete icon on tiles; removal is in the drawer behind a confirm', async () => {
    await openApp();
    expect(screen.queryByRole('button', { name: /^Delete / })).toBeNull();
    // Remove a throwaway import so the shared preview backend keeps its sample data.
    let tempId: string | undefined;
    try {
      await act(async () => { await useAppStore.getState().importLocalWallpaper('/Users/me/Videos/temp.mp4'); });
      tempId = useAppStore.getState().selectedWallpaperId
        ?? useAppStore.getState().wallpapers.find((w) => w.title === 'temp')?.wallpaperId;
      await act(async () => { fireEvent.click(await screen.findByRole('button', { name: 'Details for temp' })); });
      const drawer = within(screen.getByRole('complementary', { name: 'Wallpaper details' }));
      await act(async () => { fireEvent.click(drawer.getByRole('button', { name: /Remove from library/ })); });
      const dialog = screen.getByRole('alertdialog');
      expect(within(dialog).getByText(/Remove “temp” from your library\?/)).toBeTruthy();
      await act(async () => { fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' })); });
      expect(useAppStore.getState().wallpapers.some((w) => w.title === 'temp')).toBe(true);

      await act(async () => { fireEvent.click(drawer.getByRole('button', { name: /Remove from library/ })); });
      await act(async () => { fireEvent.click(within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Remove' })); });
      await waitFor(() => expect(useAppStore.getState().wallpapers.some((w) => w.title === 'temp')).toBe(false));
      expect(await screen.findByText('Removed temp')).toBeTruthy();
    } finally {
      // Round-47 #92: backend-keyed cleanup — the leftover is found in the
      // BACKEND list (not the possibly-stale store mirror), deleted, and
      // the deletion VERIFIED backend-side so a failed assertion above
      // can neither leak the temp import nor mask its own failure.
      const listed = await invoke<Array<{ wallpaperId: string; title?: string }>>('library_list_wallpapers');
      const leftover = tempId
        ? listed.find((w) => w.wallpaperId === tempId)
        : listed.find((w) => w.title === 'temp');
      if (leftover) {
        await act(async () => { await useAppStore.getState().deleteWallpaper(leftover.wallpaperId); });
        const relisted = await invoke<Array<{ wallpaperId: string }>>('library_list_wallpapers');
        expect(relisted.some((w) => w.wallpaperId === leftover.wallpaperId)).toBe(false);
      }
    }
  });

  it('stars a wallpaper from a tile and filters the Library to favorites', async () => {
    await openApp();
    expect(screen.getByText('Favorites')).toBeTruthy();
    try {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Add Neon Rain City to favorites' })); });
      expect(useAppStore.getState().wallpapers.find((w) => w.wallpaperId === NEON)?.isFavorite).toBe(true);
      expect(screen.getByRole('button', { name: 'Remove Neon Rain City from favorites' }).getAttribute('aria-pressed')).toBe('true');

      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Favorites/ })); });
      const names = tileEls().map((b) => b.getAttribute('aria-label'));
      expect(names).toEqual(['Neon Rain City']);

      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Remove Neon Rain City from favorites' })); });
      expect(screen.getByText(/No favorites yet/)).toBeTruthy();
      expect(useAppStore.getState().wallpapers.find((w) => w.wallpaperId === NEON)?.isFavorite).toBe(false);
    } finally {
      // Round-47 #92: backend-keyed unstar + verify — the decision reads
      // the BACKEND list (a stale store mirror must not skip the unstar),
      // and the re-list proves the backend flag actually cleared.
      const listed = await invoke<Array<{ wallpaperId: string; isFavorite?: boolean }>>('library_list_wallpapers');
      if (listed.find((w) => w.wallpaperId === NEON)?.isFavorite) {
        await act(async () => { await useAppStore.getState().setWallpaperFavorite(NEON, false); });
        const relisted = await invoke<Array<{ wallpaperId: string; isFavorite?: boolean }>>('library_list_wallpapers');
        expect(relisted.find((w) => w.wallpaperId === NEON)?.isFavorite).toBe(false);
      }
    }
  });

  it('stars from the details drawer', async () => {
    await openApp();
    try {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Details for Lo-fi Train Window' })); });
      const drawer = within(screen.getByRole('complementary', { name: 'Wallpaper details' }));
      await act(async () => { fireEvent.click(drawer.getByRole('button', { name: /Add to favorites/ })); });
      expect(useAppStore.getState().wallpapers.find((w) => w.wallpaperId === LOFI)?.isFavorite).toBe(true);
      expect(drawer.getByRole('button', { name: /Favorited/ })).toBeTruthy();
      await act(async () => { fireEvent.click(drawer.getByRole('button', { name: /Favorited/ })); });
      expect(useAppStore.getState().wallpapers.find((w) => w.wallpaperId === LOFI)?.isFavorite).toBe(false);
    } finally {
      // Round-47 #92: backend-keyed unstar + verify (Neon twin above).
      const listed = await invoke<Array<{ wallpaperId: string; isFavorite?: boolean }>>('library_list_wallpapers');
      if (listed.find((w) => w.wallpaperId === LOFI)?.isFavorite) {
        await act(async () => { await useAppStore.getState().setWallpaperFavorite(LOFI, false); });
        const relisted = await invoke<Array<{ wallpaperId: string; isFavorite?: boolean }>>('library_list_wallpapers');
        expect(relisted.find((w) => w.wallpaperId === LOFI)?.isFavorite).toBe(false);
      }
    }
  });

  it('shows a helpful message and a way out when a search matches nothing', async () => {
    await openApp();
    fireEvent.change(screen.getByRole('textbox', { name: 'Search library' }), { target: { value: 'zzzz' } });
    expect(await screen.findByText(/No matches for/)).toBeTruthy();
    const empty = (await screen.findByText(/No matches for/)).closest('.empty-state') as HTMLElement;
    fireEvent.click(within(empty).getByRole('button', { name: 'Clear search' }));
    expect(screen.queryByText(/No matches for/)).toBeNull();
  });

  it('does not remember the search text between launches', async () => {
    await openApp();
    fireEvent.change(screen.getByRole('textbox', { name: 'Search library' }), { target: { value: 'neon' } });
    expect(JSON.parse(localStorage.getItem('truongpaper.library')!)).not.toHaveProperty('query');
    // Unmount and remount (a relaunch): the search box starts empty again.
    cleanup();
    await openApp();
    expect((screen.getByRole('textbox', { name: 'Search library' }) as HTMLInputElement).value).toBe('');
  });

  it('guides an empty library to the Workshop', async () => {
    await openApp();
    // The empty state now requires the playlist list to be KNOWN and empty
    // too (playlistsLoaded + no playlists): seeding only wallpapers: []
    // would leave the sample playlists (or the unknown gate) suppressing it.
    await act(async () => { useAppStore.setState({ wallpapers: [], playlists: [], playlistsLoaded: true }); });
    expect(screen.getByText(/Your library is empty/)).toBeTruthy();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Browse Workshop' })); });
    expect(await screen.findByRole('heading', { level: 2, name: 'Workshop' })).toBeTruthy();
  });
});

describe('keyboard navigation in the grid', () => {
  it('moves with the arrow keys, applies with Enter and jumps to search with /', async () => {
    await openApp();
    const tiles = () => tileEls();
    const first = tiles()[0];
    expect(first.getAttribute('aria-label')).toMatch(/^Ian Truong Photography/);
    first.focus();
    fireEvent.keyDown(first, { key: 'ArrowRight' });
    expect(document.activeElement).toBe(tiles()[1]);
    fireEvent.keyDown(document.activeElement!, { key: 'End' });
    expect(document.activeElement).toBe(tiles()[tiles().length - 1]);
    fireEvent.keyDown(document.activeElement!, { key: 'Home' });
    expect(document.activeElement).toBe(tiles()[0]);
    // Only the focused tile is a tab stop.
    expect(tiles().filter((t) => t.tabIndex === 0)).toHaveLength(1);

    const before = useAppStore.getState().monitors[0].activeSource;
    const target = tiles()[1];
    // Identify WHICH playlist this tile is (its aria-label starts with the
    // playlist name) so the applied source can be asserted by exact ID —
    // kind-only would pass if Enter applied some other playlist entirely.
    const targetLabel = target.getAttribute('aria-label') ?? '';
    const expectedPlaylist = useAppStore.getState().playlists.find((p) => targetLabel.startsWith(p.name));
    expect(expectedPlaylist, targetLabel).toBeTruthy();
    target.focus();
    try {
      await act(async () => { fireEvent.keyDown(target, { key: 'Enter' }); });
      // The tile after Photography is a playlist, set straight from the Library.
      await waitFor(() => expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'playlist', playlistId: expectedPlaylist!.playlistId }));
    } finally {
      // Round-47 #92: restore VERIFIED against the backend monitors_list.
      await act(async () => { await useAppStore.getState().applyMonitorSource('DISPLAY-1', before); });
      const listed = await invoke<Array<{ monitorId: string; activeSource: unknown }>>('monitors_list');
      expect(listed.find((m) => m.monitorId === 'DISPLAY-1')?.activeSource).toEqual(before);
    }

    (document.activeElement as HTMLElement).blur();
    fireEvent.keyDown(document.body, { key: '/' });
    expect(document.activeElement).toBe(screen.getByRole('textbox', { name: 'Search library' }));
  });
});

describe('VirtualGrid windowing', () => {
  const sizes = { w: 1000, h: 600 };
  // Per-element size/scroll stubs, keyed to the ACTUAL scroller and grid
  // element identities (captured after render) — NOT prototype-wide
  // constants every element would read. A prototype-wide stub would also
  // pass if the grid measured some OTHER element (a tile, a card) and
  // silently used these numbers; identity-keyed stubs keep every other
  // element at jsdom's real values (asserted in the first test below).
  let scrollTop = 0;
  let realRect: () => DOMRect;
  let scrollerEl: HTMLElement | null = null;
  let gridEl: HTMLElement | null = null;
  const rectFor = (top: number) => ({ top, bottom: top, left: 0, right: 0, width: 0, height: 0, x: 0, y: top, toJSON() {} }) as DOMRect;
  const defineSize = () => {
    scrollTop = 0;
    // Resolve the real harness elements by identity.
    scrollerEl = screen.getByTestId('scroller');
    gridEl = screen.getByRole('group', { name: 'Test grid' });
    // Without layout every rect is 0; make the grid move up as ITS scroller
    // scrolls, like in a browser. Only the grid and scroller elements get
    // simulated rects; every other element keeps the real jsdom rect.
    realRect = HTMLElement.prototype.getBoundingClientRect;
    HTMLElement.prototype.getBoundingClientRect = function (this: HTMLElement) {
      if (this === gridEl) return rectFor(-scrollTop);
      if (this === scrollerEl) return rectFor(0);
      return realRect.call(this);
    };
    // Own-property stubs on the scroller element itself…
    Object.defineProperty(scrollerEl, 'scrollTop', { configurable: true, get: () => scrollTop, set: (v: number) => { scrollTop = v; } });
    Object.defineProperty(scrollerEl, 'clientHeight', { configurable: true, get: () => sizes.h });
    // The scroller's content (200 rows) overflows its 600px viewport in a
    // real browser; jsdom reports scrollHeight 0, which the grid's
    // scroll-parent walk (correctly) reads as "cannot scroll". Stub the
    // SCROLLER tall so it is the scroll parent, as laid out.
    Object.defineProperty(scrollerEl, 'scrollHeight', { configurable: true, get: () => 100000 });
    // …and the measured width on the grid element itself (measure() reads
    // node.clientWidth on the grid node, scroller.clientHeight on the
    // scroller — each stubbed only where the real layout would size it).
    Object.defineProperty(gridEl, 'clientWidth', { configurable: true, get: () => sizes.w });
  };
  const restoreSize = () => {
    HTMLElement.prototype.getBoundingClientRect = realRect;
    if (scrollerEl) {
      delete (scrollerEl as unknown as Record<string, unknown>).scrollTop;
      delete (scrollerEl as unknown as Record<string, unknown>).clientHeight;
      delete (scrollerEl as unknown as Record<string, unknown>).scrollHeight;
    }
    if (gridEl) delete (gridEl as unknown as Record<string, unknown>).clientWidth;
    scrollerEl = null;
    gridEl = null;
  };
  // After attaching the per-element stubs, re-run the grid's measure pass
  // (its window-scroll listener drives the same scheduled measure a real
  // scroll/resize would).
  const remeasure = async () => {
    await act(async () => { fireEvent.scroll(window); });
    await act(async () => { fireEvent.scroll(screen.getByTestId('scroller')); });
    // The scheduled measure runs on rAF: wait until the grid is actually
    // windowed (its bottom padding only exists in the windowed layout),
    // rather than asserting against the pre-measure first render.
    const grid = screen.getByRole('group', { name: 'Test grid' });
    await waitFor(() => expect(parseFloat(grid.style.paddingBottom)).toBeGreaterThan(1000));
  };
  const items = Array.from({ length: 200 }, (_, i) => ({ id: `item-${i}`, title: `Item ${i}` }));
  const Harness = () => (
    <div data-testid="scroller" style={{ overflowY: 'auto', height: 600 }}>
      <VirtualGrid items={items} getKey={(i) => i.id} label="Test grid"
        renderItem={(item, cell) => (
          <WallpaperCard id={item.id} title={item.title} preview={null} kind="Scene" canApply tabIndex={cell.tabIndex}
            onApply={() => {}} />
        )} />
    </div>
  );

  it('renders only the rows near the viewport and follows the scroll position', async () => {
    render(<Harness />);
    defineSize();
    try {
      await remeasure();
      await waitFor(() => expect(tileEls().length).toBeLessThan(40));
      const rendered = () => tileEls();
      expect(rendered().length).toBeGreaterThanOrEqual(8);
      expect(rendered()[0].getAttribute('aria-label')).toBe('Item 0');
      const grid = screen.getByRole('group', { name: 'Test grid' });
      expect(parseFloat(grid.style.paddingBottom)).toBeGreaterThan(1000);
      // Measure-source pin: the STUBBED 1000x600 sizes (grid clientWidth /
      // scroller clientHeight) are what measure() consumed — not the jsdom
      // window fallback (1024x768). At width 1000 the narrow-viewport
      // minimum (190) gives floor(1016/206)=4 columns, colWidth 238,
      // rowHeight 238*0.625+112+20 = 280.75; height 600 windows rows
      // 0..4 (ceil(600/280.75)+2 = 5 rows, 20 tiles) with bottom padding
      // (50-5)*280.75. The window fallback (1024 wide, 768 high) would
      // give 5 columns / a different rowHeight and padding.
      expect(window.innerWidth).not.toBe(1000);
      expect(window.innerHeight).not.toBe(600);
      expect(grid.style.gridTemplateColumns).toBe('repeat(4, minmax(0, 1fr))');
      expect(rendered()).toHaveLength(20);
      expect(parseFloat(grid.style.paddingBottom)).toBeCloseTo(45 * 280.75);
      // Per-element keying, pinned from the other side: a TILE (neither the
      // scroller nor the grid) still reads jsdom's real zero sizes — a
      // prototype-wide stub would report 1000/600/100000 here instead.
      const aTile = rendered()[0];
      expect(aTile.clientWidth).toBe(0);
      expect(aTile.clientHeight).toBe(0);
      expect(aTile.scrollHeight).toBe(0);
      expect(aTile.scrollTop).toBe(0);

      const scroller = screen.getByTestId('scroller');
      scroller.scrollTop = 6000;
      fireEvent.scroll(scroller);
      // Exact first tile for scrollTop 6000 (not merely "not Item 0"):
      // viewport.top steps to floor(6000/64)*64 = 5952; startRow =
      // floor(5952/280.75)-2 = 19, so the first rendered item is index
      // 19*4 = 76, and rows 19..25 render (28 tiles).
      await waitFor(() => expect(rendered()[0].getAttribute('aria-label')).toBe('Item 76'));
      expect(rendered()[0].getAttribute('aria-label')).toBe('Item 76');
      expect(rendered().length).toBe(28);
      // Height-source leg (600 stubbed vs 768 window): at scrollTop 128
      // (viewport.top 128) the 600px height windows rows 0..4 (20 tiles,
      // paddingBottom (50-5)*280.75) while a 768px window height would
      // window one more row (paddingBottom (50-6)*280.75). Returning from
      // the 6000px position makes the padding change observable.
      scroller.scrollTop = 128;
      fireEvent.scroll(scroller);
      await waitFor(() => expect(parseFloat(grid.style.paddingBottom)).toBeCloseTo(45 * 280.75));
      expect(rendered()[0].getAttribute('aria-label')).toBe('Item 0');
      expect(rendered()).toHaveLength(20);
    } finally { restoreSize(); }
  });

  it('narrow viewport (matchMedia ≤1150) uses the 190px minimum: at grid width 1140 that is 5 columns, not the wide 220px minimum’s 4', async () => {
    // The width-1000 test above cannot distinguish the two minimums —
    // floor((w+16)/(190+16)) and floor((w+16)/(220+16)) both give 4 at
    // w=1000. At w=1140 they differ: narrow floor(1156/206)=5 cols, wide
    // floor(1156/236)=4 cols. The narrow branch is driven by the matchMedia
    // stub (innerWidth is pushed WIDE, 1400, so only the media query can
    // select it — the innerWidth fallback would keep the 220px minimum).
    const realMatchMedia = window.matchMedia;
    const realInnerWidth = window.innerWidth;
    window.matchMedia = ((query: string) => ({
      matches: query.includes('1150'),
      media: query,
      onchange: null,
      addEventListener: () => {},
      removeEventListener: () => {},
      addListener: () => {},
      removeListener: () => {},
      dispatchEvent: () => false,
    })) as unknown as typeof window.matchMedia;
    Object.defineProperty(window, 'innerWidth', { value: 1400, configurable: true });
    const prevW = sizes.w;
    sizes.w = 1140;
    try {
      render(<Harness />);
      defineSize();
      await remeasure();
      const grid = screen.getByRole('group', { name: 'Test grid' });
      // colWidth (1140-16*4)/5 = 215.2; rowHeight 215.2*0.625+112+20 = 266.5.
      await waitFor(() => expect(grid.style.gridTemplateColumns).toBe('repeat(5, minmax(0, 1fr))'));
      expect(tileEls()[0].getAttribute('aria-label')).toBe('Item 0');
      // Rows 0..4 at height 600 (ceil(600/266.5)+2 = 5 rows × 5 cols = 25
      // tiles); bottom padding (40 rows − 5) × 266.5.
      expect(tileEls()).toHaveLength(25);
      expect(parseFloat(grid.style.paddingBottom)).toBeCloseTo(35 * 266.5);
    } finally {
      // Round-56 #92: per-op own tries in ORDER (restoreSize first so no
      // later stub read sees the narrow size, then each global restore
      // judged by identity/value LAST — a throwing restoreSize must not
      // skip the matchMedia/innerWidth restores behind it).
      try { restoreSize(); } catch { /* keep restoring */ }
      sizes.w = prevW;
      try { window.matchMedia = realMatchMedia; } catch { /* keep restoring */ }
      try { Object.defineProperty(window, 'innerWidth', { value: realInnerWidth, configurable: true }); } catch { /* keep restoring */ }
      expect(window.matchMedia).toBe(realMatchMedia);
      expect(window.innerWidth).toBe(realInnerWidth);
    }
  });

  it('keyboard End scrolls to and focuses a tile that was not rendered', async () => {
    render(<Harness />);
    defineSize();
    try {
      await remeasure();
      await waitFor(() => expect(tileEls().length).toBeLessThan(40));
      const first = tileEls().find((t) => t.getAttribute('aria-label') === 'Item 0')!;
      first.focus();
      fireEvent.keyDown(first, { key: 'End' });
      fireEvent.scroll(screen.getByTestId('scroller'));
      await waitFor(() => expect(document.activeElement?.getAttribute('aria-label')).toBe('Item 199'));
    } finally { restoreSize(); }
  });

  it('renders small lists completely', () => {
    render(<VirtualGrid items={items.slice(0, 20)} getKey={(i) => i.id} label="Small"
      renderItem={(item) => <WallpaperCard id={item.id} title={item.title} preview={null} kind="Scene" canApply onApply={() => {}} />} />);
    expect(tileEls()).toHaveLength(20);
  });

  it('round-44 #92: VIRTUALIZE_ABOVE threshold pin — exactly 60 items render ALL under a tiny viewport (measured width > 0), 61 items window', async () => {
    // Absolute boundary (60/61), not the imported constant: at exactly
    // VIRTUALIZE_ABOVE the grid is NOT windowed even when measured —
    // a lowered threshold would window the 60-list (tiles missing,
    // padding lent), a raised one would render the 61-list whole. The
    // viewport height is shrunk to 40px so windowing (if it engaged)
    // could only show ~3 rows: the 60-list keeping every tile under
    // that viewport can only mean the count conjunct is false.
    const ThresholdHarness = ({ count }: { count: number }) => (
      <div data-testid="scroller" style={{ overflowY: 'auto', height: 600 }}>
        <VirtualGrid items={items.slice(0, count)} getKey={(i) => i.id} label="Test grid"
          renderItem={(item, cell) => (
            <WallpaperCard id={item.id} title={item.title} preview={null} kind="Scene" canApply tabIndex={cell.tabIndex}
              onApply={() => {}} />
          )} />
      </div>
    );
    const prevH = sizes.h;
    sizes.h = 40;
    try {
      // --- Exactly 60: measured (width > 0, columns resolved) yet ALL
      // render, with no lent padding (the unwindowed layout).
      const view60 = render(<ThresholdHarness count={60} />);
      defineSize();
      await act(async () => { fireEvent.scroll(window); });
      const grid60 = screen.getByRole('group', { name: 'Test grid' });
      await waitFor(() => expect(grid60.style.gridTemplateColumns).toBe('repeat(4, minmax(0, 1fr))'));
      expect(tileEls(), '60 items all rendered at the threshold').toHaveLength(60);
      expect(tileEls()[59].getAttribute('aria-label')).toBe('Item 59');
      expect(grid60.style.paddingBottom).toBe('');
      expect(grid60.style.paddingTop).toBe('');
      view60.unmount();
      restoreSize();

      // --- 61: one over the threshold windows under the same tiny
      // viewport (only the first rows render, padding lent below).
      render(<ThresholdHarness count={61} />);
      defineSize();
      await remeasure();
      const grid61 = screen.getByRole('group', { name: 'Test grid' });
      await waitFor(() => expect(tileEls().length).toBeLessThan(61));
      expect(tileEls().length).toBeGreaterThan(0);
      expect(tileEls()[0].getAttribute('aria-label')).toBe('Item 0');
      expect(parseFloat(grid61.style.paddingBottom)).toBeGreaterThan(0);
    } finally {
      restoreSize();
      sizes.h = prevH;
    }
  });
});

describe('Displays: Shows picker', () => {
  it('lets each display show photos, one wallpaper or a playlist', async () => {
    await openApp();
    await goto('Displays', /^Displays$/);
    const picker = await screen.findByRole('combobox', { name: /Shows on Monitor 1/ });
    expect(picker.textContent).toBe('Photos');
    const before = useAppStore.getState().monitors[0].activeSource;
    try {
      fireEvent.click(picker);
      await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Playlist: Evening Mix' })); });
      await waitFor(() => expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'playlist', playlistId: 'demo-playlist-1' }));
      expect(await screen.findByText(/Monitor 1.* now shows Playlist: Evening Mix/)).toBeTruthy();

      fireEvent.click(screen.getByRole('combobox', { name: /Shows on Monitor 1/ }));
      await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Lo-fi Train Window' })); });
      await waitFor(() => expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'workshop', wallpaperId: LOFI }));

      fireEvent.click(screen.getByRole('combobox', { name: /Shows on Monitor 1/ }));
      await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Photos' })); });
      await waitFor(() => expect(useAppStore.getState().monitors[0].activeSource.kind).toBe('photo_api'));

      fireEvent.click(screen.getByRole('combobox', { name: /Shows on Monitor 1/ }));
      await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'No wallpaper (system wallpaper)' })); });
      await waitFor(() => expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'none' }));
    } finally {
      await act(async () => { await useAppStore.getState().applyMonitorSource('DISPLAY-1', before); });
      // Round-43 #92: backend verify the Shows-picker restore landed.
      const restored = await invoke<Array<{ monitorId: string; activeSource: unknown }>>('monitors_list');
      expect(restored.find((m) => m.monitorId === 'DISPLAY-1')?.activeSource).toEqual(before);
    }
  });
});

describe('Application trust declines (round-27 #18)', () => {
  // These legs run BEFORE the clone test below confirms trust for APP in
  // the shared mock backend: every leg DECLINES, which records no trust,
  // so APP stays untrusted for each surface (and for the clone test's own
  // decline-then-confirm legs afterwards).
  const APP_ID = 'workshop:1100550912';
  const declinePrompt = async () => {
    const prompt = await screen.findByRole('alertdialog', { name: /Run “Desktop Aquarium \(EXE\)”\?/ });
    await act(async () => { fireEvent.click(within(prompt).getByRole('button', { name: 'Cancel' })); });
  };
  const expectDeclined = async (sourcesBefore: unknown) => {
    // Info toast (not an error), no trust park, no apply at all.
    expect(await screen.findByText(/was not run — it needs your trust first/)).toBeTruthy();
    const toasts = useFeedback.getState().toasts;
    expect(toasts.some((t) => t.tone === 'info' && t.message.includes('was not run — it needs your trust first'))).toBe(true);
    expect(toasts.some((t) => t.tone === 'error')).toBe(false);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
    expect(useAppStore.getState().monitors.map((m) => m.activeSource)).toEqual(sourcesBefore);
  };
  const sourcesNow = () => useAppStore.getState().monitors.map((m) => m.activeSource);
  const searchAquarium = async () => {
    await act(async () => { fireEvent.change(screen.getByRole('textbox', { name: 'Search library' }), { target: { value: 'Aquarium' } }); });
    await screen.findByRole('button', { name: 'Details for Desktop Aquarium (EXE)' });
  };
  // Round-32 grant counterpart harness (Shows-picker confirm pattern):
  // intercept application_set_trusted WITHOUT delegating it to the shared
  // mock backend (the decline legs above and the clone test below still
  // need APP untrusted there), and arm a landing stub for the apply that
  // follows the grant — armed BEFORE the trigger click, because these
  // surfaces run ensureApplicationTrusted first (the prompt is that
  // helper's confirmAction) and then call the applyMonitorSource their
  // click handler captured; a stub armed only after the prompt appears
  // would miss that closure and the real apply would hit the mac-shaped
  // mock backend's Windows-only refusal.
  const grantIntercept = () => {
    const internals = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const realInvoke = internals.invoke;
    // Round-33: capture the EXACT reviewed fingerprint from the backend
    // BEFORE the spy and before any trigger click, so expectGranted can
    // pin the write to these bytes — a typeof-string check would pass a
    // write bound to any other (wrong/stale) fingerprint.
    const reviewedFingerprint = realInvoke('application_fingerprint', { wallpaperId: APP_ID }) as Promise<string>;
    const setTrustedCalls: unknown[] = [];
    const orderLog: string[] = [];
    let writeRecorded = false;
    const invokeSpy = vi.spyOn(internals, 'invoke').mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'application_set_trusted') { setTrustedCalls.push(args); orderLog.push('set_trusted'); writeRecorded = true; return null; }
      if (cmd === 'application_is_trusted' && writeRecorded) return true;
      return realInvoke(cmd, args);
    });
    const realApply = useAppStore.getState().applyMonitorSource;
    const landingApply = vi.fn(async (monitorId: string, source: Parameters<typeof realApply>[1]) => {
      if (monitorId === 'DISPLAY-1' && source.kind === 'workshop' && source.wallpaperId === APP_ID) {
        orderLog.push('landing');
        useAppStore.setState((state) => ({
          monitors: state.monitors.map((m) => m.monitorId === monitorId ? { ...m, activeSource: source, activeWallpaperId: APP_ID } : m),
        }));
        return;
      }
      return realApply(monitorId, source);
    });
    return {
      invokeSpy, setTrustedCalls, orderLog, realApply, reviewedFingerprint, realInvoke, internals,
      armLanding: async () => { await act(async () => { useAppStore.setState({ applyMonitorSource: landingApply }); }); },
    };
  };
  type GrantIntercept = ReturnType<typeof grantIntercept>;
  const confirmGrantPrompt = async (_intercept: GrantIntercept) => {
    const prompt = await screen.findByRole('alertdialog', { name: /Run “Desktop Aquarium \(EXE\)”\?/ });
    await act(async () => { fireEvent.click(within(prompt).getByRole('button', { name: 'Trust and run' })); });
  };
  const expectGranted = async (intercept: GrantIntercept) => {
    await vi.waitFor(() => expect(intercept.setTrustedCalls).toHaveLength(1));
    // Round-33: EXACT fingerprint equality — the write must bind to the
    // fingerprint reviewed from the backend before the click, not just
    // carry some string.
    const reviewedFingerprint = await intercept.reviewedFingerprint;
    expect(typeof reviewedFingerprint).toBe('string');
    expect(reviewedFingerprint.length).toBeGreaterThan(0);
    expect(intercept.setTrustedCalls[0]).toEqual({ wallpaperId: APP_ID, expectedFingerprint: reviewedFingerprint });
    // Grant → applies: the parked source lands on DISPLAY-1, the prompt
    // clears, and the success toast names the wallpaper.
    await vi.waitFor(() => expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'workshop', wallpaperId: APP_ID }));
    expect(useAppStore.getState().monitors[0].activeWallpaperId).toBe(APP_ID);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
    expect(screen.queryByRole('alertdialog', { name: /Run “Desktop Aquarium \(EXE\)”\?/ })).toBeNull(); // grant prompt closed
    await vi.waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
      t.tone === 'success' && t.message === 'Now showing Desktop Aquarium (EXE)')).toBe(true));
    // Consent strictly before the landing apply.
    expect(intercept.orderLog).toEqual(['set_trusted', 'landing']);
  };

  it('DetailsDrawer: declining the trust prompt does not apply (info toast, no park)', async () => {
    await openApp();
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    const before = sourcesNow();
    await searchAquarium();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Details for Desktop Aquarium (EXE)' })); });
    const drawer = within(await screen.findByRole('complementary', { name: 'Wallpaper details' }));
    await act(async () => { fireEvent.click(drawer.getByRole('button', { name: 'Set as wallpaper' })); });
    await declinePrompt();
    await expectDeclined(before);
    expect(useAppStore.getState().monitors[0].activeWallpaperId).not.toBe(APP_ID);
  });

  it('AllWallpapersView (Library card): declining does not apply (info toast, no park)', async () => {
    await openApp();
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    const before = sourcesNow();
    await searchAquarium();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Set as wallpaper: Desktop Aquarium (EXE)' })); });
    await declinePrompt();
    await expectDeclined(before);
  });

  it('SteamWorkshopView (Installed tab): declining does not apply (info toast, no park)', async () => {
    await openApp();
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    const before = sourcesNow();
    await goto('Workshop', /^Workshop$/);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Installed' })); });
    await act(async () => { fireEvent.click(await screen.findByRole('button', { name: 'Set as wallpaper: Desktop Aquarium (EXE)' }, { timeout: 5000 })); });
    await declinePrompt();
    await expectDeclined(before);
  });

  it('MonitorsView Shows picker: declining does not apply (info toast, no park)', async () => {
    await openApp();
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    const before = sourcesNow();
    await goto('Displays', /^Displays$/);
    const picker = screen.getByRole('combobox', { name: /Shows on Monitor 1/ });
    await act(async () => { fireEvent.click(picker); });
    const option = await screen.findByRole('option', { name: /Desktop Aquarium \(EXE\) \(Application — not trusted\)/ });
    await act(async () => { fireEvent.click(option); });
    await declinePrompt();
    await expectDeclined(before);
    // Round-30 #10: reopening the picker after the decline still labels
    // the app "not trusted" (the decline recorded no trust — a
    // forget/grant-on-decline mutant would show the plain label here
    // while passing every state pin above).
    const picker2 = screen.getByRole('combobox', { name: /Shows on Monitor 1/ });
    await act(async () => { fireEvent.click(picker2); });
    expect(await screen.findByRole('option', { name: /Desktop Aquarium \(EXE\) \(Application — not trusted\)/ })).toBeTruthy();
    expect(screen.queryByRole('option', { name: 'Desktop Aquarium (EXE)' })).toBeNull();
  });

  it('round-29 #8: Shows picker CONFIRM leg — trust recorded, success toast label has no "(Application — not trusted)" suffix, picker label cleared on reopen', async () => {
    await openApp();
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    const before = sourcesNow();
    const realApply = useAppStore.getState().applyMonitorSource;
    await goto('Displays', /^Displays$/);
    // IPC seam spy: record application_set_trusted WITHOUT delegating it
    // to the shared mock backend (the clone legs below still need APP
    // untrusted in that backend), and answer the post-write
    // is_trusted verdict true once the write is recorded. Every other
    // command delegates to the real mock.
    const internals = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const realInvoke = internals.invoke;
    // Round-33: the exact reviewed fingerprint, read from the backend
    // BEFORE the click/spy — the write assert below binds to THIS value.
    const reviewedFingerprint = await invoke<string>('application_fingerprint', { wallpaperId: APP_ID });
    const setTrustedCalls: unknown[] = [];
    // Round-30 #11: shared invocation-order log — the trust write must
    // land BEFORE the apply/landing (consent first, then run the bytes).
    const orderLog: string[] = [];
    let writeRecorded = false;
    const invokeSpy = vi.spyOn(internals, 'invoke').mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'application_set_trusted') { setTrustedCalls.push(args); orderLog.push('set_trusted'); writeRecorded = true; return null; }
      if (cmd === 'application_is_trusted' && writeRecorded) return true;
      return realInvoke(cmd, args);
    });
    // Landing stub at the store seam (clone-test pattern): the mock
    // backend refuses to apply this Windows-only app on a mac-shaped
    // mock even once trusted, so simulate the landed apply for
    // DISPLAY-1+APP only; everything else delegates to the real action.
    const landingApply = vi.fn(async (monitorId: string, source: Parameters<typeof realApply>[1]) => {
      if (monitorId === 'DISPLAY-1' && source.kind === 'workshop' && source.wallpaperId === APP_ID) {
        orderLog.push('landing');
        useAppStore.setState((state) => ({
          monitors: state.monitors.map((m) => m.monitorId === monitorId ? { ...m, activeSource: source, activeWallpaperId: APP_ID } : m),
        }));
        return;
      }
      return realApply(monitorId, source);
    });
    try {
      await act(async () => { useAppStore.setState({ applyMonitorSource: landingApply }); });
      const picker = screen.getByRole('combobox', { name: /Shows on Monitor 1/ });
      await act(async () => { fireEvent.click(picker); });
      const option = await screen.findByRole('option', { name: /Desktop Aquarium \(EXE\) \(Application — not trusted\)/ });
      await act(async () => { fireEvent.click(option); });
      const prompt = await screen.findByRole('alertdialog', { name: /Run “Desktop Aquarium \(EXE\)”\?/ });
      await act(async () => { fireEvent.click(within(prompt).getByRole('button', { name: 'Trust and run' })); });
      // The trust write really went out, bound to APP_ID and to the
      // EXACT fingerprint reviewed pre-click (round-33: equality, not
      // just typeof-string).
      await vi.waitFor(() => expect(setTrustedCalls).toHaveLength(1));
      expect(typeof reviewedFingerprint).toBe('string');
      expect(reviewedFingerprint.length).toBeGreaterThan(0);
      expect(setTrustedCalls[0]).toEqual({ wallpaperId: APP_ID, expectedFingerprint: reviewedFingerprint });
      // Success toast: label WITHOUT the not-trusted suffix (the strip at
      // MonitorsView's grant path) — the pre-trust option label carries it.
      const success = await screen.findByText(/now shows Desktop Aquarium \(EXE\)$/);
      expect(success.textContent).not.toContain('not trusted');
      expect(useFeedback.getState().toasts.some((t) => t.tone === 'success' && /now shows Desktop Aquarium \(EXE\)$/.test(t.message) && !t.message.includes('not trusted'))).toBe(true);
      expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'workshop', wallpaperId: APP_ID });
      // Round-30 #11: invocation ORDER — application_set_trusted strictly
      // before the landing apply (the landing stub sets state directly,
      // so the order is pinned via this shared log, not final state).
      expect(orderLog).toEqual(['set_trusted', 'landing']);
      // forgetUntrusted observable: reopening the picker shows the plain
      // label (no suffix) for APP.
      const picker2 = screen.getByRole('combobox', { name: /Shows on Monitor 1/ });
      await act(async () => { fireEvent.click(picker2); });
      expect(await screen.findByRole('option', { name: 'Desktop Aquarium (EXE)' })).toBeTruthy();
      expect(screen.queryByRole('option', { name: /\(Application — not trusted\)/ })).toBeNull();
    } finally {
      // Round-48 #92: own-try restores + backend verify — a throwing
      // restore must neither skip the re-apply nor mask the original
      // failure, and the re-apply must LAND on the shared backend.
      try { invokeSpy.mockRestore(); } catch { /* keep cleaning up */ }
      try { await act(async () => { useAppStore.setState({ applyMonitorSource: realApply }); }); } catch { /* keep cleaning up */ }
      try { await act(async () => { await realApply('DISPLAY-1', before[0]); }); } catch { /* keep cleaning up */ }
      const listed = await invoke<Array<{ monitorId: string; activeSource: unknown }>>('monitors_list');
      expect(listed.find((m) => m.monitorId === 'DISPLAY-1')?.activeSource).toEqual(before[0]);
      // Round-56 #92: identity verifies LAST — invoke back by identity,
      // and the landing stub GONE by identity. (Not === realApply:
      // DetailsDrawer's module subscription re-wraps ANY new
      // applyMonitorSource identity, so the post-restore value is a
      // fresh wrapper delegating the restored action — the stub itself
      // is the identity that must not survive.)
      expect(internals.invoke).toBe(realInvoke);
      expect(useAppStore.getState().applyMonitorSource).not.toBe(landingApply);
    }
  });

  it('round-29 #8 catch leg: Shows picker — application_set_trusted rejects → error toast, source unchanged, not-trusted label retained on reopen', async () => {
    await openApp();
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    const before = sourcesNow();
    await goto('Displays', /^Displays$/);
    const internals = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const realInvoke = internals.invoke;
    const invokeSpy = vi.spyOn(internals, 'invoke').mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'application_set_trusted') throw new Error('The Application executable changed since it was reviewed; refusing to trust it');
      return realInvoke(cmd, args);
    });
    try {
      const picker = screen.getByRole('combobox', { name: /Shows on Monitor 1/ });
      await act(async () => { fireEvent.click(picker); });
      const option = await screen.findByRole('option', { name: /Desktop Aquarium \(EXE\) \(Application — not trusted\)/ });
      await act(async () => { fireEvent.click(option); });
      const prompt = await screen.findByRole('alertdialog', { name: /Run “Desktop Aquarium \(EXE\)”\?/ });
      await act(async () => { fireEvent.click(within(prompt).getByRole('button', { name: 'Trust and run' })); });
      // Error toast from the picker's trust catch, naming the refusal.
      await vi.waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error'
        && t.message.includes('Could not check trust for Desktop Aquarium (EXE)')
        && t.message.includes('refusing to trust it'))).toBe(true));
      expect(useAppStore.getState().monitors.map((m) => m.activeSource)).toEqual(before);
      expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
      // Label retained: forgetUntrusted must NOT have run — reopening the
      // picker still shows the not-trusted suffix.
      const picker2 = screen.getByRole('combobox', { name: /Shows on Monitor 1/ });
      await act(async () => { fireEvent.click(picker2); });
      expect(await screen.findByRole('option', { name: /Desktop Aquarium \(EXE\) \(Application — not trusted\)/ })).toBeTruthy();
    } finally {
      // Round-55 #92: own-try restore + invoke identity verify (was a naked
      // mockRestore — a throwing restore would mask the leg failure and a
      // swallowed one would strand the spy intercept).
      try { invokeSpy.mockRestore(); } catch { /* keep cleaning up */ }
      expect(internals.invoke).toBe(realInvoke);
    }
  });

  it('round-32: DetailsDrawer CONFIRM counterpart — granting the trust prompt applies the wallpaper', async () => {
    await openApp();
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    const before = sourcesNow();
    const intercept = grantIntercept();
    try {
      await intercept.armLanding();
      await searchAquarium();
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Details for Desktop Aquarium (EXE)' })); });
      const drawer = within(await screen.findByRole('complementary', { name: 'Wallpaper details' }));
      await act(async () => { fireEvent.click(drawer.getByRole('button', { name: 'Set as wallpaper' })); });
      await confirmGrantPrompt(intercept);
      await expectGranted(intercept);
    } finally {
      // Round-48 #92: own-try restores + backend verify (grant twin above).
      // Round-55 #92: invoke identity verified LAST — after the spy
      // restore, `internals.invoke` must be the pre-spy real invoke again
      // (a swallowed restore would strand the spy's intercept into later tests).
      try { intercept.invokeSpy.mockRestore(); } catch { /* keep cleaning up */ }
      try { await act(async () => { useAppStore.setState({ applyMonitorSource: intercept.realApply }); }); } catch { /* keep cleaning up */ }
      try { await act(async () => { await intercept.realApply('DISPLAY-1', before[0]); }); } catch { /* keep cleaning up */ }
      const listed = await invoke<Array<{ monitorId: string; activeSource: unknown }>>('monitors_list');
      expect(listed.find((m) => m.monitorId === 'DISPLAY-1')?.activeSource).toEqual(before[0]);
      expect(intercept.internals.invoke).toBe(intercept.realInvoke);
    }
  });

  it('round-32: Library card CONFIRM counterpart — granting the trust prompt applies the wallpaper', async () => {
    await openApp();
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    const before = sourcesNow();
    const intercept = grantIntercept();
    try {
      await intercept.armLanding();
      await searchAquarium();
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Set as wallpaper: Desktop Aquarium (EXE)' })); });
      await confirmGrantPrompt(intercept);
      await expectGranted(intercept);
    } finally {
      // Round-48 #92: own-try restores + backend verify (grant twin above).
      // Round-55 #92: invoke identity verified LAST — after the spy
      // restore, `internals.invoke` must be the pre-spy real invoke again
      // (a swallowed restore would strand the spy's intercept into later tests).
      try { intercept.invokeSpy.mockRestore(); } catch { /* keep cleaning up */ }
      try { await act(async () => { useAppStore.setState({ applyMonitorSource: intercept.realApply }); }); } catch { /* keep cleaning up */ }
      try { await act(async () => { await intercept.realApply('DISPLAY-1', before[0]); }); } catch { /* keep cleaning up */ }
      const listed = await invoke<Array<{ monitorId: string; activeSource: unknown }>>('monitors_list');
      expect(listed.find((m) => m.monitorId === 'DISPLAY-1')?.activeSource).toEqual(before[0]);
      expect(intercept.internals.invoke).toBe(intercept.realInvoke);
    }
  });

  it('round-32: SteamWorkshop Installed CONFIRM counterpart — granting the trust prompt applies the wallpaper', async () => {
    await openApp();
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    const before = sourcesNow();
    const intercept = grantIntercept();
    try {
      await intercept.armLanding();
      await goto('Workshop', /^Workshop$/);
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Installed' })); });
      await act(async () => { fireEvent.click(await screen.findByRole('button', { name: 'Set as wallpaper: Desktop Aquarium (EXE)' }, { timeout: 5000 })); });
      await confirmGrantPrompt(intercept);
      await expectGranted(intercept);
    } finally {
      // Round-48 #92: own-try restores + backend verify (grant twin above).
      // Round-55 #92: invoke identity verified LAST — after the spy
      // restore, `internals.invoke` must be the pre-spy real invoke again
      // (a swallowed restore would strand the spy's intercept into later tests).
      try { intercept.invokeSpy.mockRestore(); } catch { /* keep cleaning up */ }
      try { await act(async () => { useAppStore.setState({ applyMonitorSource: intercept.realApply }); }); } catch { /* keep cleaning up */ }
      try { await act(async () => { await intercept.realApply('DISPLAY-1', before[0]); }); } catch { /* keep cleaning up */ }
      const listed = await invoke<Array<{ monitorId: string; activeSource: unknown }>>('monitors_list');
      expect(listed.find((m) => m.monitorId === 'DISPLAY-1')?.activeSource).toEqual(before[0]);
      expect(intercept.internals.invoke).toBe(intercept.realInvoke);
    }
  });
});

describe('Displays: clone to all displays and lock screen', () => {
  const APP = 'workshop:1100550912';

  it('clones the selected display source to every display, reports partial failure, and gates an untrusted Application behind the trust prompt', async () => {
    await openApp();
    await goto('Displays', /^Displays$/);
    const before1 = useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-1')!.activeSource;
    const before2 = useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-2')!.activeSource;
    const realApply = useAppStore.getState().applyMonitorSource;
    let cloneLandingApply: unknown = null;
    try {
      // --- Routing/success: origin DISPLAY-1 on LOFI clones onto DISPLAY-2.
      await act(async () => { await realApply('DISPLAY-1', { kind: 'workshop', wallpaperId: LOFI }); });
      await act(async () => { useAppStore.getState().selectMonitor('DISPLAY-1'); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Show the same on all displays/ })); });
      await waitFor(() => expect(useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-2')!.activeSource)
        .toEqual({ kind: 'workshop', wallpaperId: LOFI }));
      expect(await screen.findByText(/Showing Lo-fi Train Window on all displays/)).toBeTruthy();

      // --- Partial failure: the DISPLAY-2 apply rejects, the clone reports
      // the failure instead of claiming all displays changed. First move
      // DISPLAY-2 OFF the origin source: cloned onto LOFI, it would match
      // the expected source at verification even though its apply threw.
      await act(async () => { await realApply('DISPLAY-2', { kind: 'workshop', wallpaperId: NEON }); });
      const failingApply = vi.fn(async (monitorId: string, source: Parameters<typeof realApply>[1]) => {
        if (monitorId === 'DISPLAY-2') throw new Error('boom-display-2');
        return realApply(monitorId, source);
      });
      await act(async () => { useAppStore.setState({ applyMonitorSource: failingApply }); });
      try {
        await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Show the same on all displays/ })); });
        await waitFor(() => expect(failingApply.mock.calls.some(([id]) => id === 'DISPLAY-2')).toBe(true));
        expect(await screen.findByText((content) => content.includes('Could not show it on every display') && content.includes('boom-display-2'))).toBeTruthy();
        expect(useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-2')!.activeSource).toEqual({ kind: 'workshop', wallpaperId: NEON });
      } finally {
        // Round-48 #92: stub restore in its OWN try — a throwing
        // setState here would mask the leg's failure and strand the
        // stub for the phases below (outer finally verifies landed).
        try { await act(async () => { useAppStore.setState({ applyMonitorSource: realApply }); }); } catch { /* keep cleaning up */ }
      }

      // --- Landed verification, resolve-without-landing: the DISPLAY-2
      // apply RESOLVES but lands nothing (backend no-op). The clone must
      // verify the landed source and report the display as not changed —
      // never the all-displays success toast a bare resolve would claim.
      await act(async () => { useFeedback.setState({ toasts: [] }); });
      const noopApply = vi.fn(async (_monitorId: string, _source: Parameters<typeof realApply>[1]) => {});
      await act(async () => { useAppStore.setState({ applyMonitorSource: noopApply }); });
      try {
        await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Show the same on all displays/ })); });
        await waitFor(() => expect(noopApply).toHaveBeenCalledWith('DISPLAY-2', { kind: 'workshop', wallpaperId: LOFI }));
        await waitFor(() => expect(useFeedback.getState().toasts.map((t) => t.message).join(' | '))
          .toContain('Could not show it on every display'));
        expect(useFeedback.getState().toasts.map((t) => t.message).join(' | ')).toContain('did not change');
        expect(useFeedback.getState().toasts.map((t) => t.message)).not.toContain(`Showing Lo-fi Train Window on all displays`);
        expect(useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-2')!.activeSource).toEqual({ kind: 'workshop', wallpaperId: NEON });
      } finally {
        // Round-48 #92: stub restore in its OWN try — a throwing
        // setState here would mask the leg's failure and strand the
        // stub for the phases below (outer finally verifies landed).
        try { await act(async () => { useAppStore.setState({ applyMonitorSource: realApply }); }); } catch { /* keep cleaning up */ }
      }

      // --- Landed verification, superseded-after-landing: DISPLAY-2's
      // apply LANDS the cloned source (passing the at-apply check), but
      // while the clone loop is applying DISPLAY-3 a newer change
      // supersedes DISPLAY-2 back to NEON. The clone's FINAL re-verify
      // must catch it: no success toast, and the tally reports the
      // superseded display (2 of 3 shown) with its did-not-change error.
      await act(async () => { useFeedback.setState({ toasts: [] }); });
      await act(async () => {
        useAppStore.setState((state) => ({
          monitors: [...state.monitors, {
            monitorId: 'DISPLAY-3', name: 'Monitor 3', isPrimary: false, userPaused: false,
            activeSource: { kind: 'workshop', wallpaperId: NEON }, activeWallpaperId: NEON,
          } as never],
        }));
      });
      const supersedingApply = vi.fn(async (monitorId: string, source: Parameters<typeof realApply>[1]) => {
        if (monitorId === 'DISPLAY-2') {
          useAppStore.setState((state) => ({
            monitors: state.monitors.map((m) => m.monitorId === 'DISPLAY-2' ? { ...m, activeSource: source, activeWallpaperId: LOFI } : m),
          }));
          return;
        }
        if (monitorId === 'DISPLAY-3') {
          // Supersede DISPLAY-2 AFTER it landed and passed its at-apply
          // check, then land DISPLAY-3 itself.
          useAppStore.setState((state) => ({
            monitors: state.monitors.map((m) => m.monitorId === 'DISPLAY-2'
              ? { ...m, activeSource: { kind: 'workshop', wallpaperId: NEON }, activeWallpaperId: NEON }
              : m.monitorId === 'DISPLAY-3' ? { ...m, activeSource: source, activeWallpaperId: LOFI } : m),
          }));
          return;
        }
        return realApply(monitorId, source);
      });
      await act(async () => { useAppStore.setState({ applyMonitorSource: supersedingApply }); });
      try {
        await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Show the same on all displays/ })); });
        await waitFor(() => expect(supersedingApply).toHaveBeenCalledWith('DISPLAY-3', { kind: 'workshop', wallpaperId: LOFI }));
        await waitFor(() => expect(useFeedback.getState().toasts.map((t) => t.message).join(' | '))
          .toContain('Showed it on 2 of 3 displays'));
        const messages = useFeedback.getState().toasts.map((t) => t.message).join(' | ');
        expect(messages).toContain('did not change');
        expect(useFeedback.getState().toasts.map((t) => t.message)).not.toContain('Showing Lo-fi Train Window on all displays');
        expect(useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-2')!.activeSource).toEqual({ kind: 'workshop', wallpaperId: NEON });
        expect(useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-3')!.activeSource).toEqual({ kind: 'workshop', wallpaperId: LOFI });
      } finally {
        // Round-48 #92: each restore in its OWN try (stub restore,
        // then the DISPLAY-3 removal) — neither may mask the failure
        // nor skip the other.
        try { await act(async () => { useAppStore.setState({ applyMonitorSource: realApply }); }); } catch { /* keep cleaning up */ }
        try {
          await act(async () => {
            useAppStore.setState((state) => ({ monitors: state.monitors.filter((m) => m.monitorId !== 'DISPLAY-3') }));
          });
        } catch { /* keep cleaning up */ }
      }

      // --- Trust prompt: origin on an untrusted Application (local source
      // seeded; the backend has not trusted it). Clone must prompt first:
      // Cancel leaves every display untouched and toasts why; confirming
      // records trust bound to the fingerprint and completes the clone.
      await act(async () => {
        useAppStore.setState((state) => ({
          monitors: state.monitors.map((m) => m.monitorId === 'DISPLAY-1'
            ? { ...m, activeSource: { kind: 'workshop', wallpaperId: APP }, activeWallpaperId: APP }
            : m),
        }));
      });
      const display2BeforeTrust = useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-2')!.activeSource;
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Show the same on all displays/ })); });
      const prompt = await screen.findByRole('alertdialog', { name: /Run “Desktop Aquarium \(EXE\)”\?/ });
      await act(async () => { fireEvent.click(within(prompt).getByRole('button', { name: 'Cancel' })); });
      expect(await screen.findByText(/was not run — it needs your trust first/)).toBeTruthy();
      expect(useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-2')!.activeSource).toEqual(display2BeforeTrust);

      // The mock backend seeds Desktop Aquarium as Windows-only, so its
      // monitor_apply_wallpaper refuses it on this (mac-shaped) mock even
      // once trusted. The trust prompt + fingerprint binding above are the
      // real MonitorsView/store path; only the final DISPLAY-2 landing is
      // simulated at the store seam (exactly what a landed apply writes).
      // Round-28 #10: the simulated landing must not bypass the gate
      // silently — capture the reviewed fingerprint and spy the IPC seam
      // so the asserts after the click prove the REAL trust path ran
      // (application_set_trusted bound to that fingerprint, and
      // application_is_trusted true afterwards).
      const reviewedFingerprint = await invoke<string>('application_fingerprint', { wallpaperId: APP });
      const trustInternals = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;
      const realTrustInvoke = trustInternals.invoke;
      const invokeSpy = vi.spyOn(trustInternals, 'invoke');
      // Round-50 #92: the spy install lives INSIDE try/finally — an
      // arrange failure below (landing stub install, prompt never
      // appearing, click/waitFor throwing) must still restore the spy
      // instead of stranding the wrapper into later tests.
      try {
      const landingApply = vi.fn(async (monitorId: string, source: Parameters<typeof realApply>[1]) => {
        if (monitorId === 'DISPLAY-2' && source.kind === 'workshop' && source.wallpaperId === APP) {
          useAppStore.setState((state) => ({
            monitors: state.monitors.map((m) => m.monitorId === monitorId ? { ...m, activeSource: source, activeWallpaperId: APP } : m),
          }));
          return;
        }
        return realApply(monitorId, source);
      });
      cloneLandingApply = landingApply;
      await act(async () => { useAppStore.setState({ applyMonitorSource: landingApply }); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Show the same on all displays/ })); });
      const prompt2 = await screen.findByRole('alertdialog', { name: /Run “Desktop Aquarium \(EXE\)”\?/ });
      await act(async () => { fireEvent.click(within(prompt2).getByRole('button', { name: 'Trust and run' })); });
      await waitFor(() => expect(useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-2')!.activeSource)
        .toEqual({ kind: 'workshop', wallpaperId: APP }));
      expect(await screen.findByText(/Showing Desktop Aquarium \(EXE\) on all displays/)).toBeTruthy();
      // Round-28 #10: the trust gate really ran despite the simulated
      // landing — exactly one set_trusted bound to the reviewed
      // fingerprint, and the backend now reports the wallpaper trusted.
        const setTrustedCalls = invokeSpy.mock.calls.filter(([cmd]) => cmd === 'application_set_trusted');
        expect(setTrustedCalls).toHaveLength(1);
        expect(setTrustedCalls[0][1]).toEqual({ wallpaperId: APP, expectedFingerprint: reviewedFingerprint });
        expect(invokeSpy.mock.calls.filter(([cmd]) => cmd === 'application_is_trusted').length).toBeGreaterThanOrEqual(1);
      } finally {
        // Round-56 #92: spy restore in its OWN try + invoke identity
        // verify (was a naked mockRestore — a throwing/swallowed
        // restore would strand the spy into the phase asserts below).
        try { invokeSpy.mockRestore(); } catch { /* keep cleaning up */ }
        expect(trustInternals.invoke).toBe(realTrustInvoke);
      }
      await expect(invoke<boolean>('application_is_trusted', { wallpaperId: APP })).resolves.toBe(true);
    } finally {
      // Round-47 #92: clone-test finally in the own-try pattern (each op
      // guarded so a throwing restore cannot skip the others), then
      // VERIFIED against the backend monitors_list for BOTH displays.
      try { await act(async () => { useAppStore.setState({ applyMonitorSource: realApply }); }); } catch { /* keep cleaning up */ }
      try { await act(async () => { await realApply('DISPLAY-1', before1); }); } catch { /* keep cleaning up */ }
      try { await act(async () => { await realApply('DISPLAY-2', before2); }); } catch { /* keep cleaning up */ }
      const listed = await invoke<Array<{ monitorId: string; activeSource: unknown }>>('monitors_list');
      expect(listed.find((m) => m.monitorId === 'DISPLAY-1')?.activeSource).toEqual(before1);
      expect(listed.find((m) => m.monitorId === 'DISPLAY-2')?.activeSource).toEqual(before2);
      // Round-56 #92: landing-stub identity verify LAST (phase verify).
      // Not === realApply: DetailsDrawer's subscription re-wraps any new
      // applyMonitorSource identity (see the Shows-picker twin above) —
      // the stub identity is what must be gone.
      expect(useAppStore.getState().applyMonitorSource).not.toBe(cloneLandingApply);
    }
  });

  it('sets the lock screen still for the SELECTED (non-primary) display with the branch-specific message, and disables it with no still available', async () => {
    await openApp();
    await goto('Displays', /^Displays$/);
    const before1 = useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-1')!.activeSource;
    const before2 = useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-2')!.activeSource;
    // Observe the actual invoke: the branch must publish the SELECTED
    // display's still — DISPLAY-2 here (non-primary), not monitors[0] /
    // the primary. The mock IPC delegates through
    // window.__TAURI_INTERNALS__.invoke, so wrap that seam.
    const internals = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const invokeSpy = vi.spyOn(internals, 'invoke');
    try {
      await act(async () => { useAppStore.getState().selectMonitor('DISPLAY-2'); });
      const lockBtn = screen.getByRole('button', { name: /Lock Screen Still/ });
      expect((lockBtn as HTMLButtonElement).disabled).toBe(false);
      await act(async () => { fireEvent.click(lockBtn); });
      // Branch-specific status (role=status slot), NOT an alternation
      // regex: jsdom's navigator.platform carries no "Mac", so the
      // non-mac branch message is the exact expectation — the Mac/Finder
      // wording must NOT appear in this environment.
      expect(navigator.platform).not.toMatch(/Mac/);
      const status = await screen.findByRole('status');
      expect(status.textContent).toBe('Lock screen image set.');
      expect(status.textContent).not.toContain('Finder');
      const lockCalls = invokeSpy.mock.calls
        .filter(([cmd]) => cmd === 'wallpaper_set_lock_screen')
        .map(([cmd, args]) => [cmd, args]);
      expect(lockCalls).toEqual([['wallpaper_set_lock_screen', { monitorId: 'DISPLAY-2' }]]);

      // No picture on the selected display (system wallpaper): no still to
      // publish, so the control must be disabled.
      await act(async () => {
        useAppStore.setState((state) => ({
          monitors: state.monitors.map((m) => m.monitorId === 'DISPLAY-2'
            ? { ...m, activeSource: { kind: 'none' }, activeWallpaperId: null }
            : m),
        }));
      });
      await waitFor(() => expect((screen.getByRole('button', { name: /Lock Screen Still/ }) as HTMLButtonElement).disabled).toBe(true));
    } finally {
      // Round-48 #92: own-try restores + backend verify for BOTH displays.
      try { invokeSpy.mockRestore(); } catch { /* keep cleaning up */ }
      try { await act(async () => { await useAppStore.getState().applyMonitorSource('DISPLAY-1', before1); }); } catch { /* keep cleaning up */ }
      try { await act(async () => { await useAppStore.getState().applyMonitorSource('DISPLAY-2', before2); }); } catch { /* keep cleaning up */ }
      const listed = await invoke<Array<{ monitorId: string; activeSource: unknown }>>('monitors_list');
      expect(listed.find((m) => m.monitorId === 'DISPLAY-1')?.activeSource).toEqual(before1);
      expect(listed.find((m) => m.monitorId === 'DISPLAY-2')?.activeSource).toEqual(before2);
    }
  });
});

describe('No wallpaper', () => {
  it('hands the selected display back to the system wallpaper from the playback bar', async () => {
    await openApp();
    const before = useAppStore.getState().monitors[0].activeSource;
    try {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'No wallpaper' })); });
      await waitFor(() => expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'none' }));
      expect(document.querySelector('.now-playing-title')?.textContent).toBe('No wallpaper');
      expect((screen.getByRole('button', { name: 'No wallpaper' }) as HTMLButtonElement).disabled).toBe(true);
    } finally {
      // Round-47 #92: restore VERIFIED against the backend monitors_list.
      await act(async () => { await useAppStore.getState().applyMonitorSource('DISPLAY-1', before); });
      const listed = await invoke<Array<{ monitorId: string; activeSource: unknown }>>('monitors_list');
      expect(listed.find((m) => m.monitorId === 'DISPLAY-1')?.activeSource).toEqual(before);
    }
  });
});

describe('Playlists', () => {
  it('creates several playlists, shows which displays use them and deletes with undo', async () => {
    await openApp();
    await goto('Playlists', /^Playlists$/);
    // Capture the ORIGINAL rotation before anything in this test can change
    // it, so cleanup restores what was there — not a hardcoded assumption.
    const rotationBefore = useAppStore.getState().settings!.rotationIntervalSeconds;
    // Likewise capture Evening Mix and DISPLAY-2's source up front: the finally
    // below must be able to re-save Evening Mix if the flow (or a failed
    // assertion after its deletion) removed it, and put DISPLAY-2 back on
    // whatever it showed before this test applied the playlist to it.
    const eveningBefore = useAppStore.getState().playlists.find((p) => p.playlistId === 'demo-playlist-1');
    const display2Before = useAppStore.getState().monitors[1].activeSource;
    // Capture every playlist id this test's saves RETURN (the creation save,
    // the rename save, any undo re-save): finally deletes by those returned
    // ids, not by finding playlists named 'Calm'/'Calmer' afterwards — names
    // are not unique, so a name find could delete a pre-existing playlist
    // and leak the actually-created one into the shared backend.
    const savedIds: string[] = [];
    const realSavePlaylist = useAppStore.getState().savePlaylist;
    useAppStore.setState({
      savePlaylist: async (playlist) => {
        const savedPlaylist = await realSavePlaylist(playlist);
        savedIds.push(savedPlaylist.playlistId);
        return savedPlaylist;
      },
    });
    try {
    const evening = useAppStore.getState().playlists.find((p) => p.playlistId === 'demo-playlist-1')!;
    await act(async () => { await useAppStore.getState().applyMonitorSource('DISPLAY-2', { kind: 'playlist', playlistId: 'demo-playlist-1' }); });
    expect(await screen.findByText(/Playing on: Monitor 2/)).toBeTruthy();
    expect(screen.getByText(/Photos \+ wallpapers · 3 items · every 15 min/)).toBeTruthy();

    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'New playlist' })); });
    fireEvent.change(screen.getByRole('textbox', { name: 'Playlist name' }), { target: { value: 'Calm' } });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Save playlist' })); });
    await waitFor(() => expect(useAppStore.getState().playlists.map((p) => p.name)).toContain('Calm'));
    expect(screen.getByText('Not used by any display')).toBeTruthy();

    // Rename an existing one.
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Edit Calm' })); });
    fireEvent.change(screen.getByRole('textbox', { name: 'Playlist name' }), { target: { value: 'Calmer' } });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Save playlist' })); });
    await waitFor(() => expect(useAppStore.getState().playlists.map((p) => p.name)).toContain('Calmer'));

    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Delete Calmer' })); });
    expect(screen.getByRole('alertdialog')).toBeTruthy();
    await act(async () => { fireEvent.click(within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Delete playlist' })); });
    await waitFor(() => expect(useAppStore.getState().playlists.map((p) => p.name)).not.toContain('Calmer'));

    await act(async () => { fireEvent.click(await screen.findByRole('button', { name: 'Undo' })); });
    await waitFor(() => expect(useAppStore.getState().playlists.map((p) => p.name)).toContain('Calmer'));

    // Deleting the playlist a display plays sends that display back to photos.
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Delete Evening Mix' })); });
    await act(async () => { fireEvent.click(within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Delete playlist' })); });
    await waitFor(() => expect(useAppStore.getState().monitors[1].activeSource.kind).toBe('photo_api'));
    // Put the shared sample data back for later tests.
    await act(async () => {
      await useAppStore.getState().savePlaylist(evening);
      await useAppStore.getState().applyMonitorSource('DISPLAY-2', { kind: 'workshop', wallpaperId: NEON });
    });
    } finally {
      // Shared-backend cleanup, whatever failed above. Every op gets its OWN
      // try/catch: a throwing delete (Calmer, or Calm if the rename never
      // landed) must not skip the other delete, the Evening Mix re-save,
      // the DISPLAY-2 restore, or the rotation restore below.
      const cleanupOp = async (op: () => Promise<void>) => {
        try { await act(async () => { await op(); }); } catch { /* keep cleaning up the rest */ }
      };
      // Restore the real save action first, then delete by the RETURNED ids
      // captured above (deduped; the Evening Mix re-save inside the try also
      // flowed through the wrapper and must NOT be deleted).
      // Round-45 #92: own try/act — the restore setState was NAKED here:
      // outside act it warns, and a throw would abort the rest of the
      // finally cleanup (deletes/restores below) silently. Each op in
      // this finally gets its own try/act like the cleanupOp legs.
      try { await act(async () => { useAppStore.setState({ savePlaylist: realSavePlaylist }); }); } catch { /* keep cleaning up the rest */ }
      for (const id of [...new Set(savedIds)].filter((savedId) => savedId !== eveningBefore?.playlistId)) {
        await cleanupOp(async () => { await useAppStore.getState().deletePlaylist(id); });
      }
      if (eveningBefore && !useAppStore.getState().playlists.some((p) => p.playlistId === eveningBefore.playlistId)) {
        await cleanupOp(async () => { await useAppStore.getState().savePlaylist(eveningBefore); });
      }
      await cleanupOp(async () => { await useAppStore.getState().applyMonitorSource('DISPLAY-2', display2Before); });
      await cleanupOp(async () => { await useAppStore.getState().updateSettings({ rotationIntervalSeconds: rotationBefore }); });
      // Round-42 #92: after the own-try cleanups above, VERIFY the
      // restores actually landed backend-side — monitors_list for the
      // DISPLAY-2 source, settings_get for the rotation interval.
      const restoredMonitors = await invoke<Array<{ monitorId: string; activeSource: unknown }>>('monitors_list');
      expect(restoredMonitors.find((m) => m.monitorId === 'DISPLAY-2')?.activeSource).toEqual(display2Before);
      const restoredSettings = await invoke<{ rotationIntervalSeconds: number }>('settings_get');
      expect(restoredSettings.rotationIntervalSeconds).toBe(rotationBefore);
      // Round-45 #92: playlist_list verify — the by-returned-id deletes
      // above must have actually removed this test's playlists
      // backend-side (a swallowed delete failure previously leaked them
      // into later tests behind the catch), and the Evening Mix sample
      // must be present again for later tests.
      const restoredPlaylists = await invoke<Array<{ playlistId: string }>>('playlist_list');
      for (const id of [...new Set(savedIds)].filter((savedId) => savedId !== eveningBefore?.playlistId)) {
        expect(restoredPlaylists.some((p) => p.playlistId === id), `deleted playlist ${id} gone backend-side`).toBe(false);
      }
      if (eveningBefore) {
        expect(restoredPlaylists.some((p) => p.playlistId === eveningBefore.playlistId)).toBe(true);
      }
    }
  }, 15000);

  it('invites you to create the first playlist', async () => {
    await openApp();
    await goto('Playlists', /^Playlists$/);
    await act(async () => { useAppStore.setState({ playlists: [] }); });
    expect(screen.getByText('No playlists yet.')).toBeTruthy();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Create your first playlist' })); });
    expect(screen.getByRole('textbox', { name: 'Playlist name' })).toBeTruthy();
  });

  it('uses plain labels instead of jargon', async () => {
    await openApp();
    await goto('Playlists', /^Playlists$/);
    for (const word of [/Rotation Source/, /GPU Transition/, /Unified Mixed/, /Per Monitor/]) {
      expect(document.body.textContent).not.toMatch(word);
    }
    // The global photo transition moved to Photography; playlists pick their own in the form.
    expect(screen.queryByText('Transition effect')).toBeNull();
    // The photo timer now lives with Photography, not Playlists.
    expect(screen.queryByText('Change photo every')).toBeNull();
  });
});

describe('Settings: backup & restore', () => {
  it('saves a backup through the save dialog', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    // Round-29 #7: spy the IPC seam so the success leg proves the REAL
    // backup_export invoke happened with the path the (mock) save dialog
    // chose — a toast-only pin would pass with the export call deleted
    // (or called with a wrong/blank path the mock then rejects silently
    // into a different toast).
    const internals = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const realInvoke = internals.invoke;
    const invokeSpy = vi.spyOn(internals, 'invoke');
    try {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save backup/ })); });
      expect(await screen.findByText('Backup saved')).toBeTruthy();
      const exportCalls = invokeSpy.mock.calls.filter(([cmd]) => cmd === 'backup_export');
      expect(exportCalls).toHaveLength(1);
      expect(exportCalls[0][1]).toEqual({ path: '/mock/truongpaper-backup.json' });
    } finally {
      // Round-56 #92: own-try restore + invoke identity verify (was naked).
      try { invokeSpy.mockRestore(); } catch { /* keep cleaning up */ }
      expect(internals.invoke).toBe(realInvoke);
    }
  });

  it('restores, summarizes and downloads the missing Workshop wallpapers', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    const downloads: string[] = [];
    const real = useAppStore.getState().downloadWorkshopItem;
    useAppStore.setState({ downloadWorkshopItem: async (id, source) => { downloads.push(id); return real(id, source); } });
    // Round-28 #11: EXACT summary counts (playlists, favorites AND
    // wallpapers), computed from the shared backend immediately before
    // the restore — the \d+ regexes passed any numbers at all, favorites
    // included in the count or not. The mock's backup_import reports
    // playlists.length / isFavorite-count / wallpapers.length verbatim.
    const wallpapersBeforeRestore = await invoke<Array<{ isFavorite: boolean }>>('library_list_wallpapers');
    const playlistsBeforeRestore = await invoke<unknown[]>('playlist_list');
    const favoritesBeforeRestore = wallpapersBeforeRestore.filter((w) => w.isFavorite).length;
    const expectedRestoreSummary = `Restored settings, ${playlistsBeforeRestore.length} ${playlistsBeforeRestore.length === 1 ? 'playlist' : 'playlists'}, ${favoritesBeforeRestore} ${favoritesBeforeRestore === 1 ? 'favorite' : 'favorites'} and ${wallpapersBeforeRestore.length} ${wallpapersBeforeRestore.length === 1 ? 'wallpaper' : 'wallpapers'}.`;
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Restore from backup/ })); });
    await act(async () => { fireEvent.click(within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Restore' })); });
    const summary = await screen.findByText(/Restored settings, \d+ playlists?/);
    expect(summary.textContent).toBe(expectedRestoreSummary);
    // Round-31 #11: the summary lives in the module registry, so it (and
    // the Download-missing offer) must survive a tab switch away and back
    // (Settings unmounts/remounts) unchanged.
    await goto('Photography', /^Ian Truong Photography$/);
    await goto('Settings', /^Settings$/);
    expect(screen.getByText(expectedRestoreSummary)).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Download missing (2)' })).toBeTruthy();
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    try {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Download missing (2)' })); });
      expect(downloads).toEqual(['3800000001', '3800000002']);
      // Round-31 #10 (success branch): both downloads resolve, so the
      // completion success toast fires — asserted HERE, before the
      // finally's cancel-all cleanup can mask the outcome.
      await waitFor(() => expect(useFeedback.getState().toasts).toEqual(
        expect.arrayContaining([expect.objectContaining({ tone: 'success', message: 'Downloaded 2 wallpapers' })]),
      ));
    } finally {
      // The downloads started above run on mock timers: await their cancels
      // in finally so no progress events land after this test has ended,
      // even when an assertion above failed — cancelling whatever starts.
      await act(async () => {
        // Per-op catch: one rejecting cancel must not abort the remaining
        // cancels (Promise.all would reject and skip the deletes below).
        await Promise.all(downloads.map((id) => useAppStore.getState().cancelWorkshopDownload(id).catch(() => false)));
        // A download that COMPLETED before the cancel landed is now a
        // library item in the shared backend: delete those completed ids
        // (found in the BACKEND list, awaited) so the sample library keeps
        // its original contents for later tests. Each delete is guarded so
        // one failure cannot skip the others — and the list invoke itself
        // is guarded too (per-op catch): if it rejects, fall back to the
        // local store list instead of aborting the whole cleanup with the
        // deletes unattempted.
        let listed: Array<{ wallpaperId: string; workshopId?: string }>;
        try {
          listed = await invoke<Array<{ wallpaperId: string; workshopId?: string }>>('library_list_wallpapers');
        } catch {
          listed = useAppStore.getState().wallpapers as Array<{ wallpaperId: string; workshopId?: string }>;
        }
        for (const wallpaper of listed.filter((w) => w.workshopId && downloads.includes(w.workshopId))) {
          try { await useAppStore.getState().deleteWallpaper(wallpaper.wallpaperId); } catch { /* keep deleting the rest */ }
        }
        // Round-43 #92: VERIFY the cleanup deletes landed backend-side —
        // library_list_wallpapers must no longer carry either downloaded
        // id (a swallowed delete failure would leak them into the
        // shared backend for later tests).
        const relisted = await invoke<Array<{ workshopId?: string }>>('library_list_wallpapers');
        expect(relisted.some((w) => w.workshopId && downloads.includes(w.workshopId))).toBe(false);
      });
    }
  });

  it('does not restore when the confirmation is cancelled', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    // The restore summary lives in a module registry and survives tab
    // switches (and, in this file, an earlier test's restore), so pin the
    // cancel behaviour relatively: whatever summary was showing before the
    // cancelled confirmation must be unchanged after it — a cancel that
    // restored anyway would replace it, and on a fresh registry (this test
    // alone) the summary must still be absent.
    const summaryBefore = screen.queryByText(/Restored/)?.textContent ?? null;
    // Distinguish a real (spurious) restore from the preceding test's summary
    // surviving in the registry: count importBackup invocations through the
    // store action the view calls, and snapshot the counts a restore would
    // refresh (playlists/wallpapers) — cancelling must call neither.
    const realImportBackup = useAppStore.getState().importBackup;
    let importCalls = 0;
    useAppStore.setState({
      importBackup: async (path: string) => { importCalls += 1; return realImportBackup(path); },
    });
    const countsBefore = {
      playlists: useAppStore.getState().playlists.length,
      wallpapers: useAppStore.getState().wallpapers.length,
    };
    try {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Restore from backup/ })); });
      await act(async () => { fireEvent.click(within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Cancel' })); });
      expect(importCalls).toBe(0);
      expect(screen.queryByText(/Restored/)?.textContent ?? null).toBe(summaryBefore);
      expect({
        playlists: useAppStore.getState().playlists.length,
        wallpapers: useAppStore.getState().wallpapers.length,
      }).toEqual(countsBefore);
    } finally {
      // Round-47 #92: stub-restore act-wrapped in its OWN try.
      try { await act(async () => { useAppStore.setState({ importBackup: realImportBackup }); }); } catch { /* keep cleaning up */ }
    }
  });

  it('round-27 #17: a PARTIAL restore summary shows the skipped notes + Partial toast with exact counts', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    const realImportBackup = useAppStore.getState().importBackup;
    // Mock summary: settings NOT restored, both registration skips, one
    // display refresh failure, exact small counts (asserted literally
    // below — a /\d+/ pattern would pass a wrong-count summary).
    const partialSummary = {
      settings: false, hotkeysSkipped: true, autostartSkipped: true,
      refreshFailures: ['DISPLAY-2'], playlists: 2, favorites: 1, wallpapers: 3,
      missingWorkshopIds: [],
    };
    await act(async () => { useAppStore.setState({ importBackup: async () => partialSummary as never }); });
    try {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Restore from backup/ })); });
      await act(async () => { fireEvent.click(within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Restore' })); });
      expect(await screen.findByText('Restored 2 playlists, 1 favorite and 3 wallpapers.')).toBeTruthy();
      expect(screen.getByText('Settings were not restored from this backup.')).toBeTruthy();
      expect(screen.getByText('Keyboard shortcuts could not be registered and were skipped.')).toBeTruthy();
      expect(screen.getByText('Launch at login could not be registered and was skipped.')).toBeTruthy();
      expect(screen.getByText('1 display could not be refreshed (DISPLAY-2) and keeps showing the previous wallpaper.')).toBeTruthy();
      // Partial toast: error tone naming every skipped piece.
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'error'
        && t.message.includes('Partial restore')
        && t.message.includes('settings were not restored')
        && t.message.includes('keyboard shortcuts were skipped')
        && t.message.includes('launch at login was skipped')
        && t.message.includes('1 display could not be refreshed (DISPLAY-2)'))).toBe(true));
    } finally {
      // Round-47 #92: stub-restore act-wrapped in its OWN try.
      try { await act(async () => { useAppStore.setState({ importBackup: realImportBackup }); }); } catch { /* keep cleaning up */ }
    }
  });

  it('round-27 #22: dialog CANCEL on export — no toast, no backup_export invoke', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    const internals = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const realInvoke = internals.invoke;
    const invokeSpy = vi.spyOn(internals, 'invoke').mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'plugin:dialog|save') return null; // user cancels the save dialog
      return realInvoke(cmd, args);
    });
    try {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save backup/ })); });
      // Busy cleared after the cancelled dialog settles.
      await waitFor(() => expect((screen.getByRole('button', { name: /Save backup/ }) as HTMLButtonElement).disabled).toBe(false));
      expect(screen.queryByText('Backup saved')).toBeNull();
      expect(useFeedback.getState().toasts).toEqual([]);
      expect(invokeSpy.mock.calls.some(([cmd]) => cmd === 'backup_export')).toBe(false);
    } finally {
      // Round-56 #92: own-try restore + invoke identity verify (was naked).
      try { invokeSpy.mockRestore(); } catch { /* keep cleaning up */ }
      expect(internals.invoke).toBe(realInvoke);
    }
  });

  it('round-27 #22: dialog CANCEL on import — no confirmation shown, no importBackup call', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    const realImportBackup = useAppStore.getState().importBackup;
    let importCalls = 0;
    await act(async () => { useAppStore.setState({ importBackup: async (path: string) => { importCalls += 1; return realImportBackup(path); } }); });
    const internals = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const realInvoke = internals.invoke;
    const invokeSpy = vi.spyOn(internals, 'invoke').mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'plugin:dialog|open') return null; // user cancels the open dialog
      return realInvoke(cmd, args);
    });
    try {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Restore from backup/ })); });
      await waitFor(() => expect((screen.getByRole('button', { name: /Restore from backup/ }) as HTMLButtonElement).disabled).toBe(false));
      // Cancelled BEFORE the confirmation step: no confirm dialog ever shows.
      expect(screen.queryByRole('alertdialog')).toBeNull();
      expect(importCalls).toBe(0);
      expect(useFeedback.getState().toasts).toEqual([]);
    } finally {
      // Round-55 #92: spy restore in its OWN try + BOTH identities verified
      // (invoke back to the real function, importBackup back to the real
      // action) — a naked restore could swallow/throw behind a green leg.
      try { invokeSpy.mockRestore(); } catch { /* keep cleaning up */ }
      // Round-47 #92: stub-restore act-wrapped in its OWN try.
      try { await act(async () => { useAppStore.setState({ importBackup: realImportBackup }); }); } catch { /* keep cleaning up */ }
      expect(internals.invoke).toBe(realInvoke);
      expect(useAppStore.getState().importBackup).toBe(realImportBackup);
    }
  });

  it('round-31 #9: backup_export rejection surfaces an error toast (no Backup saved)', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    const internals = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const realInvoke = internals.invoke;
    const invokeSpy = vi.spyOn(internals, 'invoke').mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'backup_export') throw new Error('export disk full');
      return realInvoke(cmd, args);
    });
    try {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save backup/ })); });
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'error' && t.message.includes('Could not save the backup') && t.message.includes('export disk full'))).toBe(true));
      expect(screen.queryByText('Backup saved')).toBeNull();
      await waitFor(() => expect((screen.getByRole('button', { name: /Save backup/ }) as HTMLButtonElement).disabled).toBe(false));
    } finally {
      // Round-56 #92: own-try restore + invoke identity verify (was naked).
      try { invokeSpy.mockRestore(); } catch { /* keep cleaning up */ }
      expect(internals.invoke).toBe(realInvoke);
    }
  });

  it('round-31 #9: backup_import rejection surfaces an error toast and leaves the prior summary unchanged', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    const summaryBefore = screen.queryByText(/Restored/)?.textContent ?? null;
    const internals = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const realInvoke = internals.invoke;
    const invokeSpy = vi.spyOn(internals, 'invoke').mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'backup_import') throw new Error('backup file corrupt');
      return realInvoke(cmd, args);
    });
    try {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Restore from backup/ })); });
      await act(async () => { fireEvent.click(within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Restore' })); });
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'error' && t.message.includes('Could not restore the backup') && t.message.includes('backup file corrupt'))).toBe(true));
      // No new summary replaced the prior one, and the busy gate cleared.
      expect(screen.queryByText(/Restored/)?.textContent ?? null).toBe(summaryBefore);
      await waitFor(() => expect((screen.getByRole('button', { name: /Restore from backup/ }) as HTMLButtonElement).disabled).toBe(false));
    } finally {
      // Round-56 #92: own-try restore + invoke identity verify (was naked).
      try { invokeSpy.mockRestore(); } catch { /* keep cleaning up */ }
      expect(internals.invoke).toBe(realInvoke);
    }
  });

  it('round-31 #10 failure leg: Download missing with one per-id failure toasts success for the done count AND the per-id error; only the failed id stays missing', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    const realImportBackup = useAppStore.getState().importBackup;
    const realDownload = useAppStore.getState().downloadWorkshopItem;
    const attempts: string[] = [];
    await act(async () => {
      useAppStore.setState({
        importBackup: async () => ({
          settings: true, hotkeysSkipped: false, autostartSkipped: false, refreshFailures: [],
          playlists: 0, favorites: 0, wallpapers: 0, missingWorkshopIds: ['3800000001', '3800000002'],
        } as never),
        downloadWorkshopItem: async (id: string) => {
          attempts.push(id);
          if (id === '3800000002') throw new Error('download two exploded');
        },
      });
    });
    try {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Restore from backup/ })); });
      await act(async () => { fireEvent.click(within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Restore' })); });
      const missingBtn = await screen.findByRole('button', { name: 'Download missing (2)' });
      await act(async () => { useFeedback.setState({ toasts: [] }); });
      await act(async () => { fireEvent.click(missingBtn); });
      expect(attempts).toEqual(['3800000001', '3800000002']);
      // Both completion branches: the done-count success toast AND the
      // per-id failure error toast (asserted without any cancel-all).
      await waitFor(() => {
        const toasts = useFeedback.getState().toasts;
        expect(toasts.some((t) => t.tone === 'success' && t.message === 'Downloaded 1 wallpaper')).toBe(true);
        expect(toasts.some((t) => t.tone === 'error' && t.message.includes('Some wallpapers could not be downloaded') && t.message.includes('download two exploded'))).toBe(true);
      });
      // Only the DOWNLOADED id left the missing list; the failed one stays offered.
      expect(await screen.findByRole('button', { name: 'Download missing (1)' })).toBeTruthy();
    } finally {
      // Round-48 #92: stub restore act-wrapped in its OWN try, then
      // identity-verified — a swallowed restore failure would strand
      // the stubs into every later Settings leg.
      try {
        await act(async () => {
          useAppStore.setState({ importBackup: realImportBackup, downloadWorkshopItem: realDownload });
        });
      } catch { /* keep cleaning up */ }
      expect(useAppStore.getState().importBackup).toBe(realImportBackup);
      expect(useAppStore.getState().downloadWorkshopItem).toBe(realDownload);
    }
  });

  // Round-35 helper for the missing-reconciliation + Download-missing
  // outcome legs below: stub importBackup to report the given missing ids,
  // drive the real Restore button + confirm, and hand back the attempts log
  // the stubbed downloadWorkshopItem records into.
  const restoreWithMissingIds = async (missingWorkshopIds: string[], downloadImpl: (id: string) => Promise<void>) => {
    const realImportBackup = useAppStore.getState().importBackup;
    const realDownload = useAppStore.getState().downloadWorkshopItem;
    const attempts: string[] = [];
    await act(async () => {
      useAppStore.setState({
        importBackup: async () => ({
          settings: true, hotkeysSkipped: false, autostartSkipped: false, refreshFailures: [],
          playlists: 0, favorites: 0, wallpapers: 0, missingWorkshopIds,
        } as never),
        downloadWorkshopItem: async (id: string) => { attempts.push(id); await downloadImpl(id); },
      });
    });
    // Round-56 #92: restoreReal CAPTURES identity (no expect inside) so
    // call-site finallys can run it in its own try and judge identity
    // LAST, after every other cleanup op — an expect inside the helper
    // threw out of the finally and masked the leg failure behind it.
    const restoreIdentity = { importBackup: false, downloadWorkshopItem: false };
    const restoreReal = async () => {
      try {
        await act(async () => {
          useAppStore.setState({ importBackup: realImportBackup, downloadWorkshopItem: realDownload });
        });
      } catch { /* keep cleaning up */ }
      restoreIdentity.importBackup = useAppStore.getState().importBackup === realImportBackup;
      restoreIdentity.downloadWorkshopItem = useAppStore.getState().downloadWorkshopItem === realDownload;
    };
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Restore from backup/ })); });
    await act(async () => { fireEvent.click(within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Restore' })); });
    return { attempts, restoreReal, restoreIdentity };
  };

  it('round-35: backup missing RECONCILIATION — an already-in-library id in missingWorkshopIds is neither offered nor downloaded', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    // The in-library id, derived from the LIVE library (not a literal that
    // could drift from the shared backend contents).
    const inLibrary = useAppStore.getState().wallpapers.find((w) => w.workshopId || w.wallpaperId.startsWith('workshop:'))!;
    const inLibraryId = inLibrary.workshopId ?? inLibrary.wallpaperId.replace(/^workshop:/, '');
    expect(inLibraryId).toBeTruthy();
    const { attempts, restoreReal, restoreIdentity } = await restoreWithMissingIds([inLibraryId, '3800000009'], async () => {});
    try {
      // Offered count EXCLUDES the in-library id: (1), never (2) — the
      // summary's raw list still carries both, so the reconciliation
      // filter against the current library is what this pins.
      expect(await screen.findByRole('button', { name: 'Download missing (1)' })).toBeTruthy();
      expect(screen.queryByRole('button', { name: 'Download missing (2)' })).toBeNull();
      await act(async () => { useFeedback.setState({ toasts: [] }); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Download missing (1)' })); });
      // Only the genuinely-missing id was downloaded.
      expect(attempts).toEqual(['3800000009']);
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'success' && t.message === 'Downloaded 1 wallpaper')).toBe(true));
    } finally {
      // Round-56 #92: restore in its OWN try, identities judged LAST.
      try { await restoreReal(); } catch { /* keep cleaning up */ }
      expect(restoreIdentity.importBackup).toBe(true);
      expect(restoreIdentity.downloadWorkshopItem).toBe(true);
    }
  });

  it('round-35: Download-missing CANCEL leg — every id rejecting with a cancel message shows NO error toast and NO success toast; ids stay missing', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    const { attempts, restoreReal, restoreIdentity } = await restoreWithMissingIds(
      ['3800000001', '3800000002'],
      async () => { throw new Error('Download cancelled by user'); },
    );
    try {
      const missingBtn = await screen.findByRole('button', { name: 'Download missing (2)' });
      await act(async () => { useFeedback.setState({ toasts: [] }); });
      await act(async () => { fireEvent.click(missingBtn); });
      expect(attempts).toEqual(['3800000001', '3800000002']);
      // Settle: the batch re-enables its button (downloadingMissing cleared).
      await waitFor(() => expect((screen.getByRole('button', { name: 'Download missing (2)' }) as HTMLButtonElement).disabled).toBe(false));
      const toasts = useFeedback.getState().toasts;
      // isCancelMessage suppression: a cancelled download is the user
      // stopping it, not a failure — no error toast may claim otherwise,
      // and with done=0 no success toast either. (The informational
      // "Downloading…" toast is the only toast allowed.)
      expect(toasts.some((t) => t.tone === 'error')).toBe(false);
      expect(toasts.some((t) => t.tone === 'success')).toBe(false);
      expect(toasts.some((t) => t.message.includes('could not be downloaded'))).toBe(false);
      // Nothing downloaded: both ids stay offered as missing.
      expect(screen.getByRole('button', { name: 'Download missing (2)' })).toBeTruthy();
    } finally {
      // Round-56 #92: restore in its OWN try, identities judged LAST.
      try { await restoreReal(); } catch { /* keep cleaning up */ }
      expect(restoreIdentity.importBackup).toBe(true);
      expect(restoreIdentity.downloadWorkshopItem).toBe(true);
    }
  });

  it('round-40 #35: Download-missing CONCURRENCY CAP — many gated ids: at most 6 downloads in flight at once (worker pool, not unbounded Promise.all)', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    // 40 ids stand in for the ~10k a restored backup can list: the cap
    // is structural (fixed pool), so 40 gated downloads prove it — an
    // unbounded Promise.all mutant would start all 40 before the gate.
    const ids = Array.from({ length: 40 }, (_, i) => `3800001${String(100 + i)}`);
    let inFlight = 0;
    let maxInFlight = 0;
    let releaseGate!: () => void;
    const gate = new Promise<void>((resolve) => { releaseGate = resolve; });
    const { attempts, restoreReal, restoreIdentity } = await restoreWithMissingIds(ids, async () => {
      inFlight += 1;
      maxInFlight = Math.max(maxInFlight, inFlight);
      await gate;
      inFlight -= 1;
    });
    try {
      const missingBtn = await screen.findByRole('button', { name: 'Download missing (40)' }, { timeout: 10000 });
      await act(async () => { useFeedback.setState({ toasts: [] }); });
      await act(async () => { fireEvent.click(missingBtn); });
      // Exactly the pool width started; the other 34 wait for a finish.
      expect(attempts).toHaveLength(6);
      expect(new Set(attempts).size).toBe(6);
      expect(maxInFlight).toBe(6);
      await act(async () => { releaseGate(); });
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'success' && t.message === 'Downloaded 40 wallpapers')).toBe(true));
      // Every id attempted exactly once, and the cap held throughout.
      expect(attempts).toHaveLength(40);
      expect(new Set(attempts).size).toBe(40);
      expect(maxInFlight).toBeLessThanOrEqual(6);
      expect(screen.queryByRole('button', { name: /Download missing/ })).toBeNull();
    } finally {
      // Round-41 #24 (slice96): release the gate in FINALLY — a failed
      // mid-leg assert above must never strand the 6 in-flight downloads
      // (and with them the downloadingMissing gate) into later tests.
      // Round-55 #92: per-op tries — a throwing release must not skip the
      // restore (and vice versa).
      try { releaseGate(); } catch { /* keep restoring */ }
      try { await restoreReal(); } catch { /* keep restoring */ }
      // Round-56 #92: identities judged LAST, after release + restore.
      expect(restoreIdentity.importBackup).toBe(true);
      expect(restoreIdentity.downloadWorkshopItem).toBe(true);
    }
  });

  it('round-40 #35: Download-missing SAME-TICK double-activation — second click in the same tick starts NO second batch (live busy recheck)', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    let releaseGate!: () => void;
    const gate = new Promise<void>((resolve) => { releaseGate = resolve; });
    // Inline restore drive (not the shared helper): this leg follows
    // the 40-id cap leg, and the helper's synchronous alertdialog
    // lookup can race the async dialog mount in that cold ordering —
    // wait for the dialog explicitly before answering it.
    const realImportBackup = useAppStore.getState().importBackup;
    const realDownload = useAppStore.getState().downloadWorkshopItem;
    const attempts: string[] = [];
    await act(async () => {
      useAppStore.setState({
        importBackup: async () => ({
          settings: true, hotkeysSkipped: false, autostartSkipped: false, refreshFailures: [],
          playlists: 0, favorites: 0, wallpapers: 0,
          missingWorkshopIds: ['3800002001', '3800002002', '3800002003'],
        } as never),
        downloadWorkshopItem: async (id: string) => { attempts.push(id); await gate; },
      });
    });
    // Round-56 #92: capture identity (no expect inside) — judged LAST in
    // the finally after release + restore, like the shared helper above.
    const restoreIdentity = { importBackup: false, downloadWorkshopItem: false };
    const restoreReal = async () => {
      try {
        await act(async () => {
          useAppStore.setState({ importBackup: realImportBackup, downloadWorkshopItem: realDownload });
        });
      } catch { /* keep cleaning up */ }
      restoreIdentity.importBackup = useAppStore.getState().importBackup === realImportBackup;
      restoreIdentity.downloadWorkshopItem = useAppStore.getState().downloadWorkshopItem === realDownload;
    };
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Restore from backup/ })); });
    const confirmDialog = await screen.findByRole('alertdialog', {}, { timeout: 10000 });
    await act(async () => { fireEvent.click(within(confirmDialog).getByRole('button', { name: 'Restore' })); });
    try {
      const missingBtn = await screen.findByRole('button', { name: 'Download missing (3)' }, { timeout: 10000 });
      await act(async () => { useFeedback.setState({ toasts: [] }); });
      // Two activations back-to-back in ONE act/tick: the rendered
      // `downloadingMissing` flag of the first render closure cannot
      // have updated between them, so only the synchronous live-registry
      // recheck (getSettingsBusyState) can stop the duplicate batch.
      await act(async () => {
        fireEvent.click(missingBtn);
        fireEvent.click(missingBtn);
      });
      // One batch only: each id attempted exactly once (a duplicate
      // batch would double every attempt).
      expect(attempts).toEqual(['3800002001', '3800002002', '3800002003']);
      await act(async () => { releaseGate(); });
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'success' && t.message === 'Downloaded 3 wallpapers')).toBe(true));
      expect(attempts).toHaveLength(3);
    } finally {
      // Round-41 #24 (slice96) twin: the same-tick leg's gate releases in
      // finally too, never stranding the batch (and its busy gate).
      // Round-55 #92: per-op tries (twin above).
      // Round-56 #92: identities judged LAST after release + restore.
      try { releaseGate(); } catch { /* keep restoring */ }
      try { await restoreReal(); } catch { /* keep restoring */ }
      expect(restoreIdentity.importBackup).toBe(true);
      expect(restoreIdentity.downloadWorkshopItem).toBe(true);
    }
  });

  it('round-41 #25 (slice96): Save/Restore in the SAME tick as the Download-missing claim are refused by the live recheck (rendered disabled flags still lag)', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    // Backend-invoke spy (pattern of the playlistsBusy gate leg): a
    // refused Save/Restore must never reach backup_export/backup_import.
    const internals = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const realInvoke = internals.invoke;
    const invokeSpy = vi.spyOn(internals, 'invoke');
    const cmdCalls = (cmd: string) => invokeSpy.mock.calls.filter(([c]) => c === cmd).length;
    let releaseGate!: () => void;
    const gate = new Promise<void>((resolve) => { releaseGate = resolve; });
    const realImportBackup = useAppStore.getState().importBackup;
    const realDownload = useAppStore.getState().downloadWorkshopItem;
    const attempts: string[] = [];
    await act(async () => {
      useAppStore.setState({
        importBackup: async () => ({
          settings: true, hotkeysSkipped: false, autostartSkipped: false, refreshFailures: [],
          playlists: 0, favorites: 0, wallpapers: 0,
          missingWorkshopIds: ['3800003001', '3800003002'],
        } as never),
        downloadWorkshopItem: async (id: string) => { attempts.push(id); await gate; },
      });
    });
    // Round-50 #92: restoreReal CAPTURES identity (no expect inside) —
    // the identity verify runs at the very end of the outer finally,
    // after the gate release + spy restore, so a failed identity can
    // never skip the remaining cleanup (spy restore) behind it.
    let restoreIdentity: { importBackup: boolean; downloadWorkshopItem: boolean } | null = null;
    const restoreReal = async () => {
      try {
        await act(async () => {
          useAppStore.setState({ importBackup: realImportBackup, downloadWorkshopItem: realDownload });
        });
      } catch { /* keep cleaning up */ }
      restoreIdentity = {
        importBackup: useAppStore.getState().importBackup === realImportBackup,
        downloadWorkshopItem: useAppStore.getState().downloadWorkshopItem === realDownload,
      };
    };
    // Round-50 #92: the arrange clicks/dialog below live INSIDE the
    // outer try — an arrange failure (dialog never appears, button
    // missing) must still restore the stubs + spy via the finally.
    try {
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Restore from backup/ })); });
    const confirmDialog = await screen.findByRole('alertdialog', {}, { timeout: 10000 });
    await act(async () => { fireEvent.click(within(confirmDialog).getByRole('button', { name: 'Restore' })); });
    const exportBefore = cmdCalls('backup_export');
    const importBefore = cmdCalls('backup_import');
    try {
      const missingBtn = await screen.findByRole('button', { name: 'Download missing (2)' }, { timeout: 10000 });
      const saveBtn = screen.getByRole('button', { name: /Save backup/ });
      const restoreBtn = screen.getByRole('button', { name: /Restore from backup/ });
      await act(async () => { useFeedback.setState({ toasts: [] }); });
      // ONE tick/batch: claim the downloadMissing gate, THEN activate
      // Save + Restore before any re-render can disable them. Their
      // rendered closures still read downloadingMissing=false, so ONLY
      // the synchronous live-registry recheck (getSettingsBusyState)
      // in doExport/doImport can refuse them here.
      await act(async () => {
        fireEvent.click(missingBtn);
        fireEvent.click(saveBtn);
        fireEvent.click(restoreBtn);
      });
      // The single download batch claimed exactly its two ids once...
      expect(attempts).toEqual(['3800003001', '3800003002']);
      // ...and neither Save nor Restore got through: no backend invoke,
      // no restore confirmation dialog.
      expect(cmdCalls('backup_export')).toBe(exportBefore);
      expect(cmdCalls('backup_import')).toBe(importBefore);
      expect(screen.queryByRole('alertdialog')).toBeNull();
      await act(async () => { releaseGate(); });
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'success' && t.message === 'Downloaded 2 wallpapers')).toBe(true));
      expect(attempts).toHaveLength(2);
    } finally {
      // Round-55 #92: per-op tries — release and restore each in their OWN
      // try so neither can skip the other behind a failure.
      try { releaseGate(); } catch { /* keep restoring */ }
      try { await restoreReal(); } catch { /* keep restoring */ }
    }
    } finally {
      try { releaseGate(); } catch { /* keep restoring */ }
      try { await restoreReal(); } catch { /* keep restoring */ }
      try { invokeSpy.mockRestore(); } catch { /* keep restoring */ }
      expect((restoreIdentity as { importBackup: boolean } | null)?.importBackup).toBe(true);
      expect((restoreIdentity as { downloadWorkshopItem: boolean } | null)?.downloadWorkshopItem).toBe(true);
      expect(internals.invoke).toBe(realInvoke);
    }
  });

  it('round-35: Download-missing ALL-FAILED leg — the per-id error toast shows but NO success toast fires (done guard)', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    const { attempts, restoreReal, restoreIdentity } = await restoreWithMissingIds(
      ['3800000001', '3800000002'],
      async () => { throw new Error('download exploded both'); },
    );
    try {
      const missingBtn = await screen.findByRole('button', { name: 'Download missing (2)' });
      await act(async () => { useFeedback.setState({ toasts: [] }); });
      await act(async () => { fireEvent.click(missingBtn); });
      expect(attempts).toEqual(['3800000001', '3800000002']);
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'error' && t.message.includes('Some wallpapers could not be downloaded') && t.message.includes('download exploded both'))).toBe(true));
      // done=0 ⇒ `if (done) toast.success(...)` must not fire — an
      // unguarded success toast ("Downloaded 0 wallpapers") fails here.
      expect(useFeedback.getState().toasts.some((t) => t.tone === 'success')).toBe(false);
      expect(useFeedback.getState().toasts.some((t) => t.message.startsWith('Downloaded'))).toBe(false);
      // All failed: both ids stay offered.
      expect(await screen.findByRole('button', { name: 'Download missing (2)' })).toBeTruthy();
    } finally {
      // Round-56 #92: restore in its OWN try, identities judged LAST.
      try { await restoreReal(); } catch { /* keep cleaning up */ }
      expect(restoreIdentity.importBackup).toBe(true);
      expect(restoreIdentity.downloadWorkshopItem).toBe(true);
    }
  });

  it('round-35: playlistsBusy gate — Save/Restore backup are REFUSED while a playlist save is in flight (disabled, no backup invoke, no restore dialog)', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    const internals = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const invokeSpy = vi.spyOn(internals, 'invoke');
    const cmdCalls = (cmd: string) => invokeSpy.mock.calls.filter(([c]) => c === cmd).length;
    const exportBefore = cmdCalls('backup_export');
    const importBefore = cmdCalls('backup_import');
    const toastsBefore = useFeedback.getState().toasts.length;
    try {
      await act(async () => { setPlaylistsBusy({ savingDraft: true }); });
      const saveBtn = screen.getByRole('button', { name: /Save backup/ }) as HTMLButtonElement;
      const restoreBtn = screen.getByRole('button', { name: /Restore from backup/ }) as HTMLButtonElement;
      expect(saveBtn.disabled).toBe(true);
      expect(restoreBtn.disabled).toBe(true);
      // Attempts (however delivered) must be refused BEFORE any dialog or
      // backend invoke: the doExport/doImport playlistsBusy guards return.
      await act(async () => { fireEvent.click(saveBtn); });
      await act(async () => { fireEvent.click(restoreBtn); });
      await act(async () => {});
      expect(cmdCalls('backup_export')).toBe(exportBefore);
      expect(cmdCalls('backup_import')).toBe(importBefore);
      expect(screen.queryByRole('alertdialog')).toBeNull(); // restore confirm never opened
      expect(useFeedback.getState().toasts.length).toBe(toastsBefore); // refused silently, no toast spam
    } finally {
      invokeSpy.mockRestore();
      await act(async () => { setPlaylistsBusy({ savingDraft: false }); });
    }
    // Gate cleared: both buttons live again (the busy flag was the only block).
    await waitFor(() => expect((screen.getByRole('button', { name: /Save backup/ }) as HTMLButtonElement).disabled).toBe(false));
    expect((screen.getByRole('button', { name: /Restore from backup/ }) as HTMLButtonElement).disabled).toBe(false);
  });

  it('round-37 #12: REVERSE busy gate — a backup hold (importingPlaylists) refuses playlist save/import/delete/edit; deletingPlaylist disjunct blocks the same', async () => {
    await openApp();
    await goto('Playlists', /^Playlists$/);
    const internals = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const invokeSpy = vi.spyOn(internals, 'invoke');
    const cmdCalls = (cmd: string) => invokeSpy.mock.calls.filter(([c]) => c === cmd).length;
    const saveBtn = () => screen.getByRole('button', { name: 'Save playlist' }) as HTMLButtonElement;
    const deleteBtn = () => screen.getByRole('button', { name: 'Delete Evening Mix' }) as HTMLButtonElement;
    const editBtn = () => screen.getByRole('button', { name: 'Edit Evening Mix' }) as HTMLButtonElement;
    // Under the importing hold the button's label flips to 'Loading…'.
    const loadBtn = () => screen.getByRole('button', { name: /Load playlists from a file|Loading…/ }) as HTMLButtonElement;
    // Round-50 #92: spy install INSIDE try/finally — arrange failures
    // below (draft never opens, control missing) must still restore
    // the spy and clear any busy hold via the outer finally.
    try {
    // Open a VALID draft first (name typed), so the Save button's only
    // block below can be the busy hold — not draft invalidity.
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'New playlist' })); });
    fireEvent.change(screen.getByRole('textbox', { name: 'Playlist name' }), { target: { value: 'HeldDraft37' } });
    const playlistsBefore = useAppStore.getState().playlists.map((p) => p.playlistId);
    expect(saveBtn().disabled).toBe(false); // control: valid draft, no hold → enabled
    const assertRefused = async (label: string) => {
      const savesBefore = cmdCalls('playlist_save');
      const deletesBefore = cmdCalls('playlist_delete');
      expect(saveBtn().disabled, `${label}: save disabled`).toBe(true);
      expect(deleteBtn().disabled, `${label}: delete disabled`).toBe(true);
      expect(editBtn().disabled, `${label}: edit disabled`).toBe(true);
      expect(loadBtn().disabled, `${label}: import disabled`).toBe(true);
      await act(async () => { fireEvent.click(saveBtn()); });
      await act(async () => { fireEvent.click(deleteBtn()); });
      await act(async () => { fireEvent.click(editBtn()); });
      await act(async () => { fireEvent.click(loadBtn()); });
      await act(async () => {});
      // Refused BEFORE any backend write or confirm dialog (the handlers'
      // registry recheck returns first), and nothing was saved/deleted.
      expect(cmdCalls('playlist_save'), `${label}: no playlist_save`).toBe(savesBefore);
      expect(cmdCalls('playlist_delete'), `${label}: no playlist_delete`).toBe(deletesBefore);
      expect(screen.queryByRole('alertdialog')).toBeNull();
      expect(useAppStore.getState().playlists.map((p) => p.playlistId)).toEqual(playlistsBefore);
    };
    try {
      // LEG A — the backup export/restore hold: SettingsView sets
      // importingPlaylists for the WHOLE backup flight. Simulate that hold
      // (the in-flight dialog/import itself is already pinned by the
      // backup legs above; here the REVERSE direction is under test).
      await act(async () => { setPlaylistsBusy({ importingPlaylists: true }); });
      await assertRefused('importingPlaylists hold');
      // LEG B — deletingPlaylist disjunct alone (no import hold): the same
      // refusals must hold, proving the gate is the disjunction, not just
      // the importing flag.
      await act(async () => { setPlaylistsBusy({ importingPlaylists: false, deletingPlaylist: true }); });
      await assertRefused('deletingPlaylist disjunct');
    } finally {
      try { invokeSpy.mockRestore(); } catch { /* keep restoring */ }
      try { await act(async () => { setPlaylistsBusy({ importingPlaylists: false, deletingPlaylist: false, savingDraft: false }); }); } catch { /* keep restoring */ }
    }
    } finally {
      try { invokeSpy.mockRestore(); } catch { /* keep restoring */ }
      try { await act(async () => { setPlaylistsBusy({ importingPlaylists: false, deletingPlaylist: false, savingDraft: false }); }); } catch { /* keep restoring */ }
    }
    // Holds cleared: the valid draft's Save (and the row actions) live again.
    expect(saveBtn().disabled).toBe(false);
    expect(deleteBtn().disabled).toBe(false);
    expect(loadBtn().disabled).toBe(false);
  });

  it('confirms before signing out of Steam and says when a setting was saved', async () => {
    await openApp();
    useAppStore.setState({ steamAccount: 'ian' });
    await goto('Settings', /^Settings$/);
    // Round-42 #92: the backend re-login lives in FINALLY (round-31 #12
    // intent): the sign-out really signs the mock backend out, and a
    // re-login at the end of the body would be skipped by any failing
    // assert above it, stranding later download legs on the signed-out
    // gate. The finally re-logins through the real backend flow (the
    // beforeAll pattern) only when actually signed out, and pins the
    // backend account — verified restore, not best-effort.
    try {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Sign out' })); });
      await act(async () => { fireEvent.click(within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Cancel' })); });
      expect(useAppStore.getState().steamAccount).toBe('ian');
      // Confirming actually signs out.
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Sign out' })); });
      await act(async () => { fireEvent.click(within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Sign out' })); });
      await waitFor(() => expect(useAppStore.getState().steamAccount).toBeNull());
      expect(await screen.findByText('Signed out of Steam')).toBeTruthy();
    } finally {
      if (!(await invoke('steam_account'))) {
        const relogin = invoke('steam_login_credentials', { username: 'ian', password: 'secret' });
        await invoke('steam_submit_2fa_code', { code: '12345' });
        await relogin;
      }
      expect(await invoke('steam_account')).toBe('ian');
      await act(async () => { useAppStore.setState({ steamAccount: 'ian' }); });
    }
    const fpsCapBefore = useAppStore.getState().settings!.fpsCap;
    try {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Match display' })); });
      expect(await screen.findByText('Saved')).toBeTruthy();
      expect(useAppStore.getState().settings!.fpsCap).toBe('display_native');
    } finally {
      // Round-47 #92: restore VERIFIED via settings_get (backend truth).
      await act(async () => { await useAppStore.getState().updateSettings({ fpsCap: fpsCapBefore }); });
      const restored = await invoke<{ fpsCap: unknown }>('settings_get');
      expect(restored.fpsCap).toBe(fpsCapBefore);
    }
  });
});

describe('backup-import gate (round-27 #19)', () => {
  const internalsOf = () => (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;
  const settingsUpdateCalls = (spy: { mock: { calls: ReadonlyArray<readonly unknown[]> } }) =>
    spy.mock.calls.filter(([cmd]) => cmd === 'settings_update').length;

  it('SettingsView: a write attempted during a backup import is refused (disabled, no settings_update invoke)', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    const invokeSpy = vi.spyOn(internalsOf(), 'invoke');
    const before = useAppStore.getState().settings!.pauseOnFullscreen;
    const updatesBefore = settingsUpdateCalls(invokeSpy);
    try {
      await act(async () => { setSettingsBusy({ backupAction: 'import' }); });
      const toggle = screen.getByRole('checkbox', { name: 'Pause when a fullscreen app or game is active' }) as HTMLInputElement;
      // The whole Settings surface is gated while the restore replaces
      // settings wholesale…
      expect(toggle.disabled).toBe(true);
      await act(async () => { fireEvent.click(toggle); });
      // …and the attempt wrote nothing: no invoke, local value intact,
      // backend value intact.
      expect(settingsUpdateCalls(invokeSpy)).toBe(updatesBefore);
      expect(useAppStore.getState().settings!.pauseOnFullscreen).toBe(before);
      expect(toggle.checked).toBe(before);
      const saved = await invoke<{ pauseOnFullscreen: boolean }>('settings_get');
      expect(saved.pauseOnFullscreen).toBe(before);
    } finally {
      invokeSpy.mockRestore();
      await act(async () => { setSettingsBusy({ backupAction: null }); });
    }
  });

  it('PhotosApiView: a settings write during a backup import is refused with the backup error (no invoke)', async () => {
    await openApp();
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    await goto('Photography', /^Ian Truong Photography$/);
    const invokeSpy = vi.spyOn(internalsOf(), 'invoke');
    const fitBefore = useAppStore.getState().settings!.defaultFitMode;
    const [nextFit, nextLabel] = fitBefore === 'fit_black' ? ['fill', 'Fill screen (crop)'] as const : ['fit_black', 'Fit, black bars'] as const;
    const updatesBefore = settingsUpdateCalls(invokeSpy);
    try {
      await act(async () => { setSettingsBusy({ backupAction: 'import' }); });
      const fit = screen.getByRole('combobox', { name: 'Photo fit' });
      await act(async () => { fireEvent.click(fit); });
      await act(async () => { fireEvent.click(screen.getByRole('option', { name: nextLabel })); });
      // The handler gate rejects through runPhotoAction's error toast…
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'error' && t.message.includes('A backup is being restored'))).toBe(true));
      // …and no settings write reached the backend or the local store.
      expect(settingsUpdateCalls(invokeSpy)).toBe(updatesBefore);
      expect(useAppStore.getState().settings!.defaultFitMode).toBe(fitBefore);
      const saved = await invoke<{ defaultFitMode: string }>('settings_get');
      expect(saved.defaultFitMode).toBe(fitBefore);
      expect(nextFit).not.toBe(fitBefore);
    } finally {
      invokeSpy.mockRestore();
      await act(async () => { setSettingsBusy({ backupAction: null }); });
    }
  });

  it('MonitorsView: span and lock-sync writes during a backup import are refused (no invoke)', async () => {
    const originalPlatform = navigator.platform;
    Object.defineProperty(navigator, 'platform', { value: 'Win32', configurable: true });
    try {
      await openApp();
      await act(async () => { useFeedback.setState({ toasts: [] }); });
      await goto('Displays', /^Displays$/);
      const invokeSpy = vi.spyOn(internalsOf(), 'invoke');
      const modeBefore = useAppStore.getState().settings!.multiMonitorMode;
      const syncBefore = useAppStore.getState().settings!.syncLockScreen;
      const updatesBefore = settingsUpdateCalls(invokeSpy);
      try {
        await act(async () => { setSettingsBusy({ backupAction: 'import' }); });
        // Span write: saveSettings throws behind report()'s error toast.
        const span = screen.getByRole('checkbox', { name: /Span one wallpaper/ }) as HTMLInputElement;
        await act(async () => { fireEvent.click(span); });
        await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
          t.tone === 'error' && t.message.includes('A backup is being restored'))).toBe(true));
        expect(useAppStore.getState().settings!.multiMonitorMode).toBe(modeBefore);
        // Lock-sync write (Windows): surfaces the refusal as the lock status.
        const lockToggle = screen.getByRole('checkbox', { name: /Follow the primary display/ }) as HTMLInputElement;
        await act(async () => { fireEvent.click(lockToggle); });
        await waitFor(() => expect(screen.getByRole('status').textContent).toContain('A backup is being restored'));
        expect(useAppStore.getState().settings!.syncLockScreen).toBe(syncBefore);
        // Neither write reached the backend.
        expect(settingsUpdateCalls(invokeSpy)).toBe(updatesBefore);
        const saved = await invoke<{ multiMonitorMode: string; syncLockScreen: boolean }>('settings_get');
        expect(saved.multiMonitorMode).toBe(modeBefore);
        expect(saved.syncLockScreen).toBe(syncBefore);
      } finally {
        invokeSpy.mockRestore();
        await act(async () => { setSettingsBusy({ backupAction: null }); });
      }
    } finally {
      Object.defineProperty(navigator, 'platform', { value: originalPlatform, configurable: true });
    }
  });

  it('round-31 #8: details-drawer photo settings (fit/rotation/orientation/transition) are refused during a backup import (zero settings_update invokes)', async () => {
    await openApp();
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Details for Ian Truong Photography' })); });
    const drawer = within(screen.getByRole('complementary', { name: 'Wallpaper details' }));
    const invokeSpy = vi.spyOn(internalsOf(), 'invoke');
    const before = useAppStore.getState().settings!;
    const picked = {
      defaultFitMode: before.defaultFitMode,
      rotationIntervalSeconds: before.rotationIntervalSeconds,
      skipMismatchedOrientation: before.skipMismatchedOrientation,
      transitionType: before.transitionType,
      transitionDurationSeconds: before.transitionDurationSeconds,
    };
    const updatesBefore = settingsUpdateCalls(invokeSpy);
    // Each attempt must surface the gate's error toast (toasts cleared
    // per attempt so a stale earlier toast cannot satisfy a later leg).
    const attempt = async (actFn: () => Promise<void> | void) => {
      await act(async () => { useFeedback.setState({ toasts: [] }); });
      await act(async () => { await actFn(); });
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'error' && t.message.includes('A backup is being restored'))).toBe(true));
    };
    try {
      await act(async () => { setSettingsBusy({ backupAction: 'import' }); });
      // Photo fit (drawer combobox → gatedSettingsSave).
      const fitLabels: Record<string, string> = { fit_blur: 'Fit, blurred edges', fill: 'Fill screen (crop)', fit_black: 'Fit, black bars', stretch: 'Stretch' };
      const otherFit = Object.entries(fitLabels).find(([value]) => value !== picked.defaultFitMode)!;
      await attempt(async () => {
        fireEvent.click(drawer.getByRole('combobox', { name: 'Photo fit' }));
        fireEvent.click(await screen.findByRole('option', { name: otherFit[1] }));
      });
      // Rotation interval (drawer combobox → gatedSettingsSave).
      const [rotLabel] = picked.rotationIntervalSeconds === 3600 ? ['15 min'] : ['1 hour'];
      await attempt(async () => {
        fireEvent.click(drawer.getByRole('combobox', { name: 'Change photo every' }));
        fireEvent.click(await screen.findByRole('option', { name: rotLabel }));
      });
      // Orientation toggle (drawer ToggleRow → gatedSettingsSave).
      await attempt(async () => {
        fireEvent.click(drawer.getByRole('checkbox', { name: 'Match photo orientation to display' }));
      });
      // Transition type + effect length (drawer PhotoTransitionControls).
      const transitionLabels: Record<string, string> = { crossfade: 'Crossfade', blur_dissolve: 'Blur dissolve', liquid_glass: 'Liquid morph' };
      const otherTransition = Object.entries(transitionLabels).find(([value]) => value !== picked.transitionType)!;
      await attempt(async () => {
        fireEvent.click(drawer.getByRole('combobox', { name: 'Photo transition' }));
        fireEvent.click(await screen.findByRole('option', { name: otherTransition[1] }));
      });
      const otherLengthLabel = picked.transitionDurationSeconds === 0.5 ? '1 s' : '0.5 s';
      await attempt(async () => {
        fireEvent.click(drawer.getByRole('combobox', { name: 'Photo effect length' }));
        fireEvent.click(await screen.findByRole('option', { name: otherLengthLabel }));
      });
      // EVERY drawer write was refused: zero settings_update invokes, and
      // neither the local store nor the backend settings changed.
      expect(settingsUpdateCalls(invokeSpy)).toBe(updatesBefore);
      const localAfter = useAppStore.getState().settings!;
      expect({
        defaultFitMode: localAfter.defaultFitMode,
        rotationIntervalSeconds: localAfter.rotationIntervalSeconds,
        skipMismatchedOrientation: localAfter.skipMismatchedOrientation,
        transitionType: localAfter.transitionType,
        transitionDurationSeconds: localAfter.transitionDurationSeconds,
      }).toEqual(picked);
      const saved = await invoke<typeof picked>('settings_get');
      expect({
        defaultFitMode: saved.defaultFitMode,
        rotationIntervalSeconds: saved.rotationIntervalSeconds,
        skipMismatchedOrientation: saved.skipMismatchedOrientation,
        transitionType: saved.transitionType,
        transitionDurationSeconds: saved.transitionDurationSeconds,
      }).toEqual(picked);
    } finally {
      invokeSpy.mockRestore();
      await act(async () => { setSettingsBusy({ backupAction: null }); });
    }
  });

  it('round-35 REAL export producer mid-flight: Save/Restore disabled (no double-submit invoke) and settings edits disabled, until the export settles', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    const saveBtn = screen.getByRole('button', { name: /Save backup/ }) as HTMLButtonElement;
    const restoreBtn = screen.getByRole('button', { name: /Restore from backup/ }) as HTMLButtonElement;
    const toggle = screen.getByRole('checkbox', { name: 'Pause when a fullscreen app or game is active' }) as HTMLInputElement;
    const pauseBefore = useAppStore.getState().settings!.pauseOnFullscreen;
    let releaseExport!: () => void;
    const exportGate = new Promise<void>((resolve) => { releaseExport = resolve; });
    const realInvoke = internalsOf().invoke;
    const invokeSpy = vi.spyOn(internalsOf(), 'invoke').mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'backup_export') { await exportGate; return realInvoke(cmd, args); }
      return realInvoke(cmd, args);
    });
    const exportCalls = () => invokeSpy.mock.calls.filter(([c]) => c === 'backup_export').length;
    const updatesBefore = settingsUpdateCalls(invokeSpy);
    try {
      await act(async () => { fireEvent.click(saveBtn); });
      // The REAL producer is mid-flight inside backup_export (gated).
      await waitFor(() => expect(exportCalls()).toBe(1));
      expect(saveBtn.disabled).toBe(true);
      expect(saveBtn.textContent).toContain('Saving backup…');
      expect(restoreBtn.disabled).toBe(true);
      // backupBusy disjunct (backupAction='export') gates settings edits too.
      expect(toggle.disabled).toBe(true);
      // Double-submit attempts invoke nothing new. (The toggle is asserted
      // via its disabled attribute only: a REAL user cannot click a
      // disabled control, and fireEvent would synthetically bypass the
      // attribute — the import-wrapper handler gate is pinned separately
      // in the synthetic leg above.)
      await act(async () => { fireEvent.click(saveBtn); });
      await act(async () => { fireEvent.click(restoreBtn); });
      await act(async () => {});
      expect(exportCalls()).toBe(1);
      expect(invokeSpy.mock.calls.filter(([c]) => c === 'backup_import')).toHaveLength(0);
      expect(settingsUpdateCalls(invokeSpy)).toBe(updatesBefore);
      expect(useAppStore.getState().settings!.pauseOnFullscreen).toBe(pauseBefore);
      expect(screen.queryByRole('alertdialog')).toBeNull();
      releaseExport();
      expect(await screen.findByText('Backup saved')).toBeTruthy();
      await waitFor(() => expect(saveBtn.disabled).toBe(false));
      expect(restoreBtn.disabled).toBe(false);
      expect(toggle.disabled).toBe(false);
    } finally {
      releaseExport();
      invokeSpy.mockRestore();
    }
  });

  it('round-35 REAL import producer mid-flight (restore confirm held open): Save/Restore disabled (no second import) and settings edits disabled, until the restore settles', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    const saveBtn = screen.getByRole('button', { name: /Save backup/ }) as HTMLButtonElement;
    const restoreBtn = screen.getByRole('button', { name: /Restore from backup/ }) as HTMLButtonElement;
    const toggle = screen.getByRole('checkbox', { name: 'Pause when a fullscreen app or game is active' }) as HTMLInputElement;
    const pauseBefore = useAppStore.getState().settings!.pauseOnFullscreen;
    const invokeSpy = vi.spyOn(internalsOf(), 'invoke');
    const importCalls = () => invokeSpy.mock.calls.filter(([c]) => c === 'backup_import').length;
    const exportCalls = () => invokeSpy.mock.calls.filter(([c]) => c === 'backup_export').length;
    const updatesBefore = settingsUpdateCalls(invokeSpy);
    const importsBefore = importCalls();
    const exportsBefore = exportCalls();
    try {
      await act(async () => { fireEvent.click(restoreBtn); });
      // The REAL producer holds backupAction='import' across the confirm
      // dialog (dialog picked, invoke not yet issued).
      const dialog = await screen.findByRole('alertdialog', { name: 'Restore from this backup?' });
      expect(saveBtn.disabled).toBe(true);
      expect(restoreBtn.disabled).toBe(true);
      expect(restoreBtn.textContent).toContain('Restoring…');
      expect(toggle.disabled).toBe(true);
      await act(async () => { fireEvent.click(saveBtn); });
      await act(async () => { fireEvent.click(restoreBtn); });
      await act(async () => { fireEvent.click(toggle); });
      await act(async () => {});
      expect(importCalls()).toBe(importsBefore); // no second import started
      expect(exportCalls()).toBe(exportsBefore);
      expect(settingsUpdateCalls(invokeSpy)).toBe(updatesBefore);
      expect(useAppStore.getState().settings!.pauseOnFullscreen).toBe(pauseBefore);
      // Confirm THIS restore: exactly one import lands and the gates lift.
      await act(async () => { fireEvent.click(within(dialog).getByRole('button', { name: 'Restore' })); });
      await waitFor(() => expect(importCalls()).toBe(importsBefore + 1));
      await waitFor(() => expect(saveBtn.disabled).toBe(false));
      expect(toggle.disabled).toBe(false);
      expect(await screen.findByText(/Restored/)).toBeTruthy();
    } finally {
      invokeSpy.mockRestore();
    }
  });

  it('round-35 REAL download-missing producer mid-flight: Save/Restore disabled (no double-submit) and settings edits disabled, until the batch settles', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    const realImportBackup = useAppStore.getState().importBackup;
    const realDownload = useAppStore.getState().downloadWorkshopItem;
    const attempts: string[] = [];
    let releaseDownload!: () => void;
    const downloadGate = new Promise<void>((resolve) => { releaseDownload = resolve; });
    await act(async () => {
      useAppStore.setState({
        importBackup: async () => ({
          settings: true, hotkeysSkipped: false, autostartSkipped: false, refreshFailures: [],
          playlists: 0, favorites: 0, wallpapers: 0, missingWorkshopIds: ['3800000001'],
        } as never),
        downloadWorkshopItem: async (id: string) => { attempts.push(id); await downloadGate; },
      });
    });
    const saveBtn = screen.getByRole('button', { name: /Save backup/ }) as HTMLButtonElement;
    const restoreBtn = screen.getByRole('button', { name: /Restore from backup/ }) as HTMLButtonElement;
    const toggle = screen.getByRole('checkbox', { name: 'Pause when a fullscreen app or game is active' }) as HTMLInputElement;
    const pauseBefore = useAppStore.getState().settings!.pauseOnFullscreen;
    const invokeSpy = vi.spyOn(internalsOf(), 'invoke');
    const updatesBefore = settingsUpdateCalls(invokeSpy);
    try {
      await act(async () => { fireEvent.click(restoreBtn); });
      await act(async () => { fireEvent.click(within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Restore' })); });
      const missingBtn = await screen.findByRole('button', { name: 'Download missing (1)' }) as HTMLButtonElement;
      await act(async () => { fireEvent.click(missingBtn); });
      // The REAL producer is mid-batch (download gated, downloadingMissing set).
      await waitFor(() => expect(attempts).toEqual(['3800000001']));
      expect(missingBtn.disabled).toBe(true);
      expect(missingBtn.textContent).toContain('Downloading…');
      expect(saveBtn.disabled).toBe(true);
      expect(restoreBtn.disabled).toBe(true);
      // backupBusy disjunct (downloadingMissing) gates settings edits too.
      // (Toggle asserted via disabled only — see the export leg's comment
      // on fireEvent bypassing the disabled attribute.)
      expect(toggle.disabled).toBe(true);
      await act(async () => { fireEvent.click(saveBtn); });
      await act(async () => { fireEvent.click(restoreBtn); });
      await act(async () => { fireEvent.click(missingBtn); });
      await act(async () => {});
      expect(attempts).toEqual(['3800000001']); // no double-submit re-download
      expect(invokeSpy.mock.calls.filter(([c]) => c === 'backup_export')).toHaveLength(0);
      expect(settingsUpdateCalls(invokeSpy)).toBe(updatesBefore);
      expect(useAppStore.getState().settings!.pauseOnFullscreen).toBe(pauseBefore);
      releaseDownload();
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'success' && t.message === 'Downloaded 1 wallpaper')).toBe(true));
      await waitFor(() => expect(saveBtn.disabled).toBe(false));
      expect(toggle.disabled).toBe(false);
    } finally {
      releaseDownload();
      invokeSpy.mockRestore();
      await act(async () => {
        useAppStore.setState({ importBackup: realImportBackup, downloadWorkshopItem: realDownload });
      });
    }
  });
});

describe('offline mode', () => {
  it('offers Retry now in Photography and the Library', async () => {
    await openApp();
    const retry = vi.fn(async () => {});
    useAppStore.setState({ retryPhotoNow: retry, photoStatus: { ...useAppStore.getState().photoStatus!, offline: true } });
    await act(async () => { fireEvent.click(await screen.findByRole('button', { name: 'Retry now' })); });
    expect(retry).toHaveBeenCalledTimes(1);
    await goto('Photography', /^Ian Truong Photography$/);
    // Re-seed AFTER the view mount settles: a status landing from the
    // shared backend (e.g. a refill scheduled by an earlier test) is
    // legitimately fresher than the seed above and overwrites it, so the
    // offline precondition is installed here, at the point of assertion
    // (the same pattern the remove-album test below uses for its load).
    await act(async () => {
      useAppStore.setState({ photoStatus: { ...useAppStore.getState().photoStatus!, offline: true } });
    });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Retry now' })); });
    expect(retry).toHaveBeenCalledTimes(2);
  });
});

describe('Photography page', () => {
  it('puts the current wallpaper first and offers "Use photos here" when needed', async () => {
    await openApp();
    await goto('Photography', /^Ian Truong Photography$/);
    const titles = [...document.querySelectorAll('.section-title')].map((e) => e.textContent);
    expect(titles[0]).toBe('Current wallpaper');
    expect(screen.queryByRole('button', { name: 'Use photos here' })).toBeNull();
    const before = useAppStore.getState().monitors[0].activeSource;
    try {
      await act(async () => { await useAppStore.getState().applyMonitorSource('DISPLAY-1', { kind: 'workshop', wallpaperId: LOFI }); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Use photos here' })); });
      await waitFor(() => expect(useAppStore.getState().monitors[0].activeSource.kind).toBe('photo_api'));
    } finally {
      // Round-48 #92: single-op apply finally VERIFIED against the
      // backend (a resolve-without-landing restore would strand
      // DISPLAY-1 on the workshop item for later tests).
      try { await act(async () => { await useAppStore.getState().applyMonitorSource('DISPLAY-1', before); }); } catch { /* keep cleaning up */ }
      const listed = await invoke<Array<{ monitorId: string; activeSource: unknown }>>('monitors_list');
      expect(listed.find((m) => m.monitorId === 'DISPLAY-1')?.activeSource).toEqual(before);
    }
  });

  it('confirms before clearing the cache and renames the history reset', async () => {
    await openApp();
    await goto('Photography', /^Ian Truong Photography$/);
    expect(screen.getByRole('button', { name: /Clear watch history/ })).toBeTruthy();
    expect(screen.queryByText(/API requests/)).toBeNull();
    let bytesBefore = useAppStore.getState().photoStatus!.cachedBytes;
    const queueLengthBefore = useAppStore.getState().photoStatus!.unusedQueue.length;
    expect(bytesBefore).toBeGreaterThan(0);
    let clearedBytes = bytesBefore;
    // Clear cache is disabled while a refill is in flight (isRefilling):
    // clicking through that window is a silent no-op, so wait for the
    // ENABLED button before each click (subset/shuffle runs race refills).
    // Round-28 #12: RE-CAPTURE bytesBefore after the wait, immediately
    // before the click — a refill landing during the wait changes
    // cachedBytes, and the Cancel assert below (bytes unchanged by the
    // cancelled dialog) must compare against the post-wait baseline,
    // not the stale pre-wait capture that broke in subset runs.
    const clickClearCacheWhenEnabled = async () => {
      await waitFor(() => expect((screen.getByRole('button', { name: /Clear cache/ }) as HTMLButtonElement).disabled).toBe(false), { timeout: 5000 });
      bytesBefore = useAppStore.getState().photoStatus!.cachedBytes;
      clearedBytes = bytesBefore;
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Clear cache/ })); });
    };
    try {
      await clickClearCacheWhenEnabled();
      await act(async () => { fireEvent.click(within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Cancel' })); });
      expect(useAppStore.getState().photoStatus!.cachedBytes).toBe(bytesBefore);
      await clickClearCacheWhenEnabled();
      await act(async () => { fireEvent.click(within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Clear cache' })); });
      expect(await screen.findByText('Cache cleared')).toBeTruthy();
      // Only favorites and the photos on screen stay cached.
      clearedBytes = useAppStore.getState().photoStatus!.cachedBytes;
      expect(clearedBytes).toBeLessThan(bytesBefore);
    } finally {
      // Restore the shared backend's cache for later tests: trigger a refill
      // and wait until the queue contents have actually been restored
      // (the refill lands on the mock's timer + status event).
      try {
        await act(async () => { await useAppStore.getState().triggerPhotoRefill(); });
        // Wait for the queue CONTENTS to be restored, not merely for bytes
        // to tick above the cleared level: a single downloaded photo would
        // satisfy `> clearedBytes` while the queue is still far from its
        // pre-clear contents. (bytesBefore itself included pooled history
        // photos a queue refill cannot bring back, so queue-contents
        // regain — length back to at least the pre-clear length, with
        // bytes strictly above the cleared level — is the restoration
        // signal later tests actually depend on.)
        await waitFor(() => {
          expect(useAppStore.getState().photoStatus!.unusedQueue.length).toBeGreaterThanOrEqual(queueLengthBefore);
          expect(useAppStore.getState().photoStatus!.cachedBytes).toBeGreaterThan(clearedBytes);
        }, { timeout: 5000 });
      } catch { /* refill is best-effort cleanup; the asserts above already ran */ }
      // Round-44 #92: VERIFIED restore — the local waitFor above can be
      // swallowed by the catch; the BACKEND status must prove the
      // refill actually landed (queue regained, bytes above the
      // cleared level) or this test fails loudly instead of leaking a
      // drained cache into later tests.
      await waitFor(async () => {
        const backendStatus = await invoke<{ unusedQueue: unknown[]; cachedBytes: number }>('photo_get_status');
        expect(backendStatus.unusedQueue.length).toBeGreaterThanOrEqual(queueLengthBefore);
        expect(backendStatus.cachedBytes).toBeGreaterThan(clearedBytes);
      }, { timeout: 5000 });
    }
  });

  it('round-44 #92: Clear watch history CLICK leg — gated reset disables the button mid-flight, success toast lands, button re-enabled on settle', async () => {
    await openApp();
    await goto('Photography', /^Ian Truong Photography$/);
    const originalReset = useAppStore.getState().resetPhotoHistory;
    let releaseReset!: () => void;
    const gate = new Promise<void>((resolve) => { releaseReset = resolve; });
    const resetSpy = vi.fn(async (): Promise<void> => { await gate; });
    await act(async () => { useAppStore.setState({ resetPhotoHistory: resetSpy }); });
    try {
      const btn = () => screen.getByRole('button', { name: /Clear watch history/ }) as HTMLButtonElement;
      await waitFor(() => expect(btn().disabled).toBe(false));
      await act(async () => { fireEvent.click(btn()); });
      await waitFor(() => expect(resetSpy).toHaveBeenCalledTimes(1));
      // Mid-flight the shared photo-action pending mark disables the
      // button (a second click cannot re-fire the reset).
      await waitFor(() => expect(btn().disabled).toBe(true));
      await act(async () => { releaseReset(); });
      expect(await screen.findByText('History cleared — photos you have seen can show again. Hidden photos stay hidden.')).toBeTruthy();
      await waitFor(() => expect(btn().disabled).toBe(false));
      expect(resetSpy).toHaveBeenCalledTimes(1);
    } finally {
      // Round-48 #92: gate release + stub restore in OWN tries, then
      // identity-verify the restored action.
      try { releaseReset(); } catch { /* keep cleaning up */ }
      try { await act(async () => { useAppStore.setState({ resetPhotoHistory: originalReset }); }); } catch { /* keep cleaning up */ }
      expect(useAppStore.getState().resetPhotoHistory).toBe(originalReset);
    }
  });

  it('round-44 #95: album-toggle LIVE-RECHECK leg — a refill landing same-tick before the toggle change snaps the checkbox back and refuses (no toggle call, no optimistic flip); after heal the toggle lands', async () => {
    await openApp();
    await goto('Photography', /^Ian Truong Photography$/);
    // Wait for the saved-album card + its enabled toggle.
    const toggle = await screen.findByRole('checkbox', { name: /Use Bald Mountain/ });
    await waitFor(() => expect((toggle as HTMLInputElement).disabled).toBe(false));
    expect((toggle as HTMLInputElement).checked).toBe(true);
    const originalToggle = useAppStore.getState().toggleAlbum;
    const toggleSpy = vi.fn(async (): Promise<void> => {});
    await act(async () => { useAppStore.setState({ toggleAlbum: toggleSpy }); });
    try {
      // Same-tick: a refill lands in the store (render-time `disabled`
      // has not flushed) and the change fires in the same batch — only
      // the handler's live recheck (store isRefilling) can refuse.
      await act(async () => {
        useAppStore.setState((s) => ({ photoStatus: s.photoStatus ? { ...s.photoStatus, isRefilling: true } : s.photoStatus }));
        fireEvent.click(toggle);
      });
      expect(toggleSpy, 'toggle refused by the live recheck').not.toHaveBeenCalled();
      expect(useAppStore.getState().savedAlbums.find((a) => a.albumSlug === 'bald-mountain-11-1')?.isEnabled).toBe(true);
      expect((toggle as HTMLInputElement).checked, 'checkbox snapped back to the previous value').toBe(true);
      // Heal the refill: the same toggle now lands (optimistic flip +
      // store call with the canonical slug and the new value).
      await act(async () => {
        useAppStore.setState((s) => ({ photoStatus: s.photoStatus ? { ...s.photoStatus, isRefilling: false } : s.photoStatus }));
      });
      await waitFor(() => expect((toggle as HTMLInputElement).disabled).toBe(false));
      await act(async () => { fireEvent.click(toggle); });
      expect(toggleSpy).toHaveBeenCalledTimes(1);
      expect(toggleSpy).toHaveBeenCalledWith('bald-mountain-11-1', false);
      expect(useAppStore.getState().savedAlbums.find((a) => a.albumSlug === 'bald-mountain-11-1')?.isEnabled).toBe(false);
    } finally {
      // Round-48 #92: stub restore in its OWN try, then VERIFY the
      // backend album state — the toggle spy never reached the
      // backend, so bald-mountain must still read enabled there.
      try {
        await act(async () => {
          useAppStore.setState({
            toggleAlbum: originalToggle,
            savedAlbums: useAppStore.getState().savedAlbums.map((a) => (a.albumSlug === 'bald-mountain-11-1' ? { ...a, isEnabled: true } : a)),
          });
        });
      } catch { /* keep cleaning up */ }
      expect(useAppStore.getState().toggleAlbum).toBe(originalToggle);
      const listedAlbums = await invoke<Array<{ albumSlug: string; isEnabled?: boolean }>>('photo_list_albums');
      // Round-49 #92: exact `true`, not merely "not false" — a backend
      // row with isEnabled missing/undefined would pass the looser pin.
      expect(listedAlbums.find((a) => a.albumSlug === 'bald-mountain-11-1')?.isEnabled).toBe(true);
    }
  });

  it('confirms before removing a saved album', async () => {
    await openApp();
    await goto('Photography', /^Ian Truong Photography$/);
    // The view loads saved albums on mount; wait for that load, then install
    // the album under test so the load cannot overwrite it afterwards.
    await screen.findByRole('button', { name: 'Remove Bald Mountain 11/1' });
    // Register the album in the backend first (the mock refuses to remove an
    // album it does not hold), then install it as the store's only album.
    await act(async () => { await invoke('photo_add_album', { urlOrSlug: 'cape-horn-11-7', displayName: 'Cape Horn' }); });
    try {
      await act(async () => { useAppStore.setState({ savedAlbums: [{ albumSlug: 'cape-horn-11-7', displayName: 'Cape Horn', albumUrl: 'https://x', isEnabled: true, addedAt: 0 }] }); });
      await act(async () => { fireEvent.click(await screen.findByRole('button', { name: 'Remove Cape Horn' })); });
      expect(screen.getByRole('alertdialog')).toBeTruthy();
      await act(async () => { fireEvent.click(within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Cancel' })); });
      expect(useAppStore.getState().savedAlbums.length).toBe(1);
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Remove Cape Horn' })); });
      await act(async () => { fireEvent.click(within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Remove album' })); });
      await waitFor(() => expect(useAppStore.getState().savedAlbums).toEqual([]));
      expect(await screen.findByText('Removed Cape Horn')).toBeTruthy();
    } finally {
      // Round-48 #92: BACKEND-keyed cleanup — the leftover is found
      // in the BACKEND album list (a stale store mirror must not
      // skip the removal), removed, and the removal VERIFIED
      // backend-side so a failed flow cannot leak it into later tests.
      // Round-49 #92: the remove and its VERIFY are not swallowed —
      // only the remove attempt itself is guarded; the backend
      // re-list + expect below run OUTSIDE any catch, so a failed
      // removal fails loudly here instead of leaking silently.
      let listedAlbums: Array<{ albumSlug: string }> | null = null;
      try {
        listedAlbums = await invoke<Array<{ albumSlug: string }>>('photo_list_albums');
      } catch { listedAlbums = null; }
      if (listedAlbums?.some((a) => a.albumSlug === 'cape-horn-11-7')) {
        try {
          await act(async () => { await useAppStore.getState().removeAlbum('cape-horn-11-7'); });
        } catch { /* the verify below judges the outcome */ }
      }
      const relisted = await invoke<Array<{ albumSlug: string }>>('photo_list_albums');
      expect(relisted.some((a) => a.albumSlug === 'cape-horn-11-7')).toBe(false);
    }
  });
});

describe('Workshop page', () => {
  it('has one Steam status line and no duplicate account buttons', async () => {
    // Establish the signed-out state HERE: beforeAll signs in, and this
    // leg previously only passed when the earlier sign-out test had run
    // first (it failed standalone/shuffled). Sign out in the arrange and
    // pin the backend precondition before rendering.
    await act(async () => { await useAppStore.getState().steamLogout(); });
    expect(await invoke('steam_account')).toBeNull();
    // Round-42 #92: everything after the arrange sign-out runs under a
    // try whose FINALLY re-logins the backend (see below).
    try {
    await openApp();
    await goto('Workshop', /^Workshop$/);
    expect(screen.getByText('Not signed in to Steam.')).toBeTruthy();
    expect(screen.getAllByRole('button', { name: 'Sign in' })).toHaveLength(1);
    expect(screen.queryByRole('button', { name: 'Steam account' })).toBeNull();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Installed' })); });
    expect(screen.queryByText('Steam Account')).toBeNull();
    expect(screen.getByRole('button', { name: /Refresh library/ })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'From Steam app' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Reacts to sound' })).toBeTruthy();

    // Exercise the handlers, not just existence. Unfiltered Installed grid:
    const detailsFor = (title: string) => screen.queryByRole('button', { name: `Details for ${title}` });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    expect(detailsFor('Lo-fi Train Window')).toBeTruthy();
    expect(detailsFor('Audio Orb Visualizer')).toBeTruthy();

    // "From Steam app" filter branch (local_steam): only the item whose
    // installDir is under steamapps/workshop/content/431960 (Neon seeded so).
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'From Steam app' })); });
    await waitFor(() => expect(detailsFor('Neon Rain City')).toBeTruthy());
    expect(detailsFor('Lo-fi Train Window')).toBeNull();
    expect(detailsFor('Audio Orb Visualizer')).toBeNull();
    expect(detailsFor('Desktop Aquarium (EXE)')).toBeNull();
    // Round-29 #24 negatives: near-miss paths must NOT classify local —
    // `4319600` (app id continues past 431960) and `notsteamapps`
    // (steamapps not at a segment boundary). The seeded positives above
    // cannot distinguish these: a boundary-less substring test would pass
    // them while misclassifying both negatives into local_steam (and out
    // of `downloaded`).
    const steamItem = (wallpaperId: string, title: string, installDir: string) => ({
      wallpaperId, workshopId: wallpaperId.split(':')[1], title, type: 'video', installDir,
      audioReactive: false, projectJson: { tags: [] as string[] },
    } as never);
    const wrongAppId = steamItem('workshop:4319600x', 'Wrong App Id', '/Steam/steamapps/workshop/content/4319600/111');
    const wrongSegment = steamItem('workshop:notsteamx', 'Wrong Segment', '/Steam/notsteamapps/workshop/content/431960/222');
    const rightPath = steamItem('workshop:rightpath', 'Right Path', '/Steam/steamapps/workshop/content/431960/333');
    expect(isLocalSteamItem(wrongAppId)).toBe(false);
    expect(isLocalSteamItem(wrongSegment)).toBe(false);
    expect(isLocalSteamItem(rightPath)).toBe(true);
    expect(filterWorkshopItems([wrongAppId, wrongSegment, rightPath], 'local_steam', '')).toEqual([rightPath]);
    expect(filterWorkshopItems([wrongAppId, wrongSegment, rightPath], 'downloaded', '')).toEqual([wrongAppId, wrongSegment]);

    // "Reacts to sound" filter branch (audio): audioReactive items only —
    // Neon and Audio Orb are seeded audio-reactive; Lo-fi is not.
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Reacts to sound' })); });
    await waitFor(() => expect(detailsFor('Audio Orb Visualizer')).toBeTruthy());
    expect(detailsFor('Neon Rain City')).toBeTruthy();
    expect(detailsFor('Lo-fi Train Window')).toBeNull();
    expect(detailsFor('Desktop Aquarium (EXE)')).toBeNull();

    // Back to All, then Refresh library must actually invoke the sync
    // handler (spied through the store action the button calls) and toast.
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'All' })); });
    await waitFor(() => expect(detailsFor('Lo-fi Train Window')).toBeTruthy());
    const syncSpy = vi.fn(async (): Promise<void> => {});
    const originalSync = useAppStore.getState().syncLocalSteamFolders;
    await act(async () => { useAppStore.setState({ syncLocalSteamFolders: syncSpy }); });
    try {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Refresh library/ })); });
      await waitFor(() => expect(syncSpy).toHaveBeenCalledTimes(1));
      expect(await screen.findByText('Library refreshed from the Steam app')).toBeTruthy();
    } finally {
      // Round-48 #92: stub restore in its OWN try, then identity-verified.
      try { await act(async () => { useAppStore.setState({ syncLocalSteamFolders: originalSync }); }); } catch { /* keep cleaning up */ }
      expect(useAppStore.getState().syncLocalSteamFolders).toBe(originalSync);
    }
    } finally {
      // Round-42 #92 (round-31 #12 intent, finally form): this leg signed
      // the BACKEND out in its arrange step — re-login here, in finally,
      // so later legs exercise the real download path even when an assert
      // above failed (the local store reset in afterEach cannot reach the
      // mock backend's account). Verified: the backend account is pinned.
      if (!(await invoke('steam_account'))) {
        const relogin = invoke('steam_login_credentials', { username: 'ian', password: 'secret' });
        await invoke('steam_submit_2fa_code', { code: '12345' });
        await relogin;
      }
      expect(await invoke('steam_account')).toBe('ian');
    }
  });

  it('round-44 #92: Refresh library sync REJECTS — mid-flight Refreshing…/disabled, error toast on settle, syncing released, retry succeeds', async () => {
    await openApp();
    await goto('Workshop', /^Workshop$/);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Installed' })); });
    const originalSync = useAppStore.getState().syncLocalSteamFolders;
    let rejectSync!: (err: Error) => void;
    const gate = new Promise<never>((_resolve, reject) => { rejectSync = reject; });
    const syncSpy = vi.fn((): Promise<void> => gate);
    await act(async () => { useAppStore.setState({ syncLocalSteamFolders: syncSpy }); });
    try {
      const refreshBtn = () => screen.getByRole('button', { name: /Refresh library|Refreshing/ });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Refresh library/ })); });
      await waitFor(() => expect(syncSpy).toHaveBeenCalledTimes(1));
      // Mid-flight: the shared syncing mark disables the button and
      // relabels it — a duplicate click cannot fire a second sync.
      await waitFor(() => expect(refreshBtn().textContent).toContain('Refreshing…'));
      expect((refreshBtn() as HTMLButtonElement).disabled).toBe(true);
      await act(async () => { fireEvent.click(refreshBtn()); });
      await act(async () => {});
      expect(syncSpy).toHaveBeenCalledTimes(1);
      // The rejection surfaces as the prefixed error toast…
      await act(async () => { rejectSync(new Error('sync exploded44')); });
      expect(await screen.findByText(/Could not refresh: sync exploded44/)).toBeTruthy();
      // …and syncing is RELEASED in the finally: button back to its
      // resting label and enabled (a wedged mark would strand it
      // disabled on 'Refreshing…' forever).
      await waitFor(() => expect((refreshBtn() as HTMLButtonElement).disabled).toBe(false));
      expect(refreshBtn().textContent).toContain('Refresh library');
      expect(refreshBtn().textContent).not.toContain('Refreshing…');
      // Retry after the failure runs a fresh sync to success.
      syncSpy.mockImplementation(async (): Promise<void> => {});
      await act(async () => { fireEvent.click(refreshBtn()); });
      await waitFor(() => expect(syncSpy).toHaveBeenCalledTimes(2));
      expect(await screen.findByText('Library refreshed from the Steam app')).toBeTruthy();
      await waitFor(() => expect((refreshBtn() as HTMLButtonElement).disabled).toBe(false));
    } finally {
      // Round-55 #92: reject the gate FIRST (own try) + settle-flush, so a
      // mid-leg assert failure that skipped the in-body rejectSync can
      // never strand the gated sync flight (and its busy mark) into later
      // tests; rejecting an already-settled gate is a no-op.
      try { rejectSync(new Error('cleanup55: releasing sync gate')); } catch { /* already settled */ }
      try { await act(async () => {}); } catch { /* keep cleaning up */ }
      // Round-48 #92: stub restore in its OWN try, then identity-verified.
      try { await act(async () => { useAppStore.setState({ syncLocalSteamFolders: originalSync }); }); } catch { /* keep cleaning up */ }
      expect(useAppStore.getState().syncLocalSteamFolders).toBe(originalSync);
    }
  });

  it('never pops the Steam sign-in on its own; it offers a Sign in button instead', async () => {
    await openApp();
    await goto('Workshop', /^Workshop$/);
    const input = await screen.findByRole('searchbox', { name: 'Search Steam Workshop' });
    const original = useAppStore.getState().inspectWorkshopUrl;
    // Round-54 #92: whole-leg try/finally — the stub install itself is
    // inside the try (an assert throw above the old inner try leaked it).
    try {
    useAppStore.setState({ inspectWorkshopUrl: async () => { throw new Error('Steam login required'); } });
    fireEvent.change(input, { target: { value: '2841928371' } });
    await act(async () => { fireEvent.submit(input.closest('form')!); });
    expect(await screen.findByText('Steam login required')).toBeTruthy();
    expect(useAppStore.getState().authModalOpen).toBe(false);
    // The ERROR BOX itself must carry a Sign in button: scope to the
    // .workshop-error alert rendering the failure, and click THAT button.
    // (Picking the last 'Sign in' on the page would mask a missing
    // error-box button behind the status-line Sign in button.)
    const errorBox = screen.getByText('Steam login required').closest('.workshop-error')! as HTMLElement;
    expect(errorBox).toBeTruthy();
    const errorSignIn = within(errorBox).getByRole('button', { name: 'Sign in' });
    await act(async () => { fireEvent.click(errorSignIn); });
    expect(useAppStore.getState().authModalOpen).toBe(true);
    } finally {
      // Round-47 #92: stub-restore act-wrapped in its OWN try.
      // Round-54 #92: identity-verified gone (the stub must not survive).
      try { await act(async () => { useAppStore.setState({ inspectWorkshopUrl: original }); }); } catch { /* keep cleaning up */ }
      expect(useAppStore.getState().inspectWorkshopUrl).toBe(original);
      await act(async () => { useAppStore.getState().closeSteamAuthModal(); });
    }
  });

  it('pages with Previous and Next only', async () => {
    await openApp();
    await goto('Workshop', /^Workshop$/);
    await screen.findAllByRole('button', { name: /^Preview / });
    const previewTitles = () => screen.getAllByRole('button', { name: /^Preview / }).map((b) => b.getAttribute('aria-label'));
    const page1Titles = previewTitles();
    expect(page1Titles.length).toBeGreaterThan(0);
    expect(screen.getByText(/wallpapers · Page 1/)).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Next Workshop page' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'First' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Last' })).toBeNull();
    expect(screen.queryByRole('spinbutton')).toBeNull();
    expect(screen.queryByText('Public catalog')).toBeNull();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Next Workshop page' })); });
    expect(await screen.findByText(/wallpapers · Page 2/)).toBeTruthy();
    // Page 2 must actually show different results, not merely relabel page 1:
    // its distinct title sequence differs from page 1's (first title differs).
    await vi.waitFor(() => expect(previewTitles()).not.toEqual(page1Titles));
    const page2Titles = previewTitles();
    expect(page2Titles).not.toEqual(page1Titles);
    expect(page2Titles[0]).not.toBe(page1Titles[0]);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Previous Workshop page' })); });
    expect(await screen.findByText(/wallpapers · Page 1/)).toBeTruthy();
    await vi.waitFor(() => expect(previewTitles()).toEqual(page1Titles));
  });

  it('shows an empty Installed tab with a way to browse', async () => {
    await openApp();
    await goto('Workshop', /^Workshop$/);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Installed' })); });
    fireEvent.change(screen.getByRole('searchbox', { name: 'Search Workshop library' }), { target: { value: 'zzzz' } });
    expect(screen.getByText('No installed wallpapers match.')).toBeTruthy();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Browse Discover' })); });
    expect(await screen.findByRole('searchbox', { name: 'Search Steam Workshop' })).toBeTruthy();
  });

  it('round-49 #96: RETRY-during-cancel SHARED flight (SteamWorkshopView downloads card) — cancel begun while the retry flight is pending shares that flight: its settle clears only the Cancelling mark, the Retrying mark + flight survive until the retry settle ends them; a later Retry runs clean', async () => {
    await openApp();
    await goto('Workshop', /^Workshop$/);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Installed' })); });
    const ID = '65432149';
    let rejectRetry!: (error: Error) => void;
    const retryGate = new Promise<void>((_resolve, reject) => { rejectRetry = reject; });
    let retryMode: 'gated' | 'ok' = 'gated';
    const retryStub = vi.fn(async () => { if (retryMode === 'gated') await retryGate; });
    const cancelStub = vi.fn(async () => true);
    // Round-50 #92: stub install act-wrapped + the whole leg in
    // try/finally (real actions restored in own-try) so a mid-leg
    // failure cannot strand the gated stubs into later tests.
    const realDownloadShared = useAppStore.getState().downloadWorkshopItem;
    const realCancelShared = useAppStore.getState().cancelWorkshopDownload;
    await act(async () => {
      useAppStore.setState({
        downloadWorkshopItem: retryStub as never,
        cancelWorkshopDownload: cancelStub as never,
        downloadsById: { [ID]: { workshopId: ID, title: 'Shared Peaks49', progressPercent: 30, state: 'error', error: 'Disk full' } },
      });
    });
    try {
    useFeedback.setState({ toasts: [] });
    const card = (await screen.findByText('Shared Peaks49')).closest('.download-card')! as HTMLElement;
    const withinCard = within(card);
    await act(async () => { fireEvent.click(withinCard.getByRole('button', { name: 'Retry download: Shared Peaks49' })); });
    expect(retryStub).toHaveBeenCalledTimes(1);
    expect(isDownloadRetrying(ID)).toBe(true);
    // Progress arrives: card swaps to downloading (Cancel offered)
    // while the retry promise is STILL pending.
    await act(async () => {
      useAppStore.setState((s) => ({
        downloadsById: { ...s.downloadsById, [ID]: { ...s.downloadsById[ID], state: 'downloading', error: undefined } },
      }));
    });
    await act(async () => { fireEvent.click(withinCard.getByRole('button', { name: 'Cancel download: Shared Peaks49' })); });
    await act(async () => {});
    expect(cancelStub).toHaveBeenCalledTimes(1);
    expect(cancelStub).toHaveBeenCalledWith(ID);
    // Shared flight: the found-running cancel settle clears its own
    // Cancelling mark but must NOT end the retry-owned flight or
    // clear the Retrying mark (the retry settle ends both).
    expect(isDownloadRetrying(ID)).toBe(true);
    const cancelAgain = withinCard.getByRole('button', { name: 'Cancel download: Shared Peaks49' }) as HTMLButtonElement;
    expect(cancelAgain.textContent).not.toContain('Cancelling…');
    expect(cancelAgain.disabled).toBe(false);
    // The retry now rejects: its settle clears Retrying, ends the
    // shared flight, and surfaces the failure exactly once.
    rejectRetry(new Error('retry exploded49'));
    await act(async () => {});
    await act(async () => {});
    expect(isDownloadRetrying(ID)).toBe(false);
    expect(useFeedback.getState().toasts.filter((t) => t.message.includes('retry exploded49'))).toHaveLength(1);
    retryMode = 'ok';
    await act(async () => {
      useAppStore.setState({ downloadsById: { [ID]: { workshopId: ID, title: 'Shared Peaks49', progressPercent: 30, state: 'error', error: 'Disk full' } } });
    });
    await act(async () => { fireEvent.click(withinCard.getByRole('button', { name: 'Retry download: Shared Peaks49' })); });
    await act(async () => {});
    expect(retryStub).toHaveBeenCalledTimes(2);
    expect(isDownloadRetrying(ID)).toBe(false);
    } finally {
      // Round-53 #92: release the retry gate FIRST (rejecting a settled gate
      // is a no-op) — an assert failure above must never strand the gated
      // retry flight (its reject would otherwise never settle).
      try { rejectRetry(new Error('retry gate released53')); } catch { /* keep restoring */ }
      try { await act(async () => {}); } catch { /* keep restoring */ }
      try { await act(async () => {}); } catch { /* keep restoring */ }
      try { await act(async () => { useAppStore.setState({ downloadWorkshopItem: realDownloadShared, cancelWorkshopDownload: realCancelShared }); }); } catch { /* keep restoring */ }
      expect(useAppStore.getState().downloadWorkshopItem).toBe(realDownloadShared);
      expect(useAppStore.getState().cancelWorkshopDownload).toBe(realCancelShared);
    }
  });

  it('round-49 #96: DISMISS-after-error-flip with cancel PENDING (SteamWorkshopView) — the error flip clears the Cancelling mark while the cancel promise is still pending; Dismiss handles the shared flight (entry gone, flight kept), and the late cancel settle stays silent (no not-running toast, no focus steal) while still ending the flight', async () => {
    await openApp();
    await goto('Workshop', /^Workshop$/);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Installed' })); });
    const ID = '77700149';
    let releaseCancel!: () => void;
    const cancelGate = new Promise<void>((resolve) => { releaseCancel = resolve; });
    const cancelStub = vi.fn(async () => { await cancelGate; return false; });
    // Round-50 #92: act-wrapped install + try/finally restore (twin of
    // the retry shared-flight leg above).
    const realCancelDismiss = useAppStore.getState().cancelWorkshopDownload;
    await act(async () => {
      useAppStore.setState({
        cancelWorkshopDownload: cancelStub as never,
        downloadsById: { [ID]: { workshopId: ID, title: 'Flip Peaks49', progressPercent: 40, state: 'downloading' } },
      });
    });
    try {
    useFeedback.setState({ toasts: [] });
    const card = (await screen.findByText('Flip Peaks49')).closest('.download-card')! as HTMLElement;
    const withinCard = within(card);
    await act(async () => { fireEvent.click(withinCard.getByRole('button', { name: 'Cancel download: Flip Peaks49' })); });
    expect(cancelStub).toHaveBeenCalledTimes(1);
    await vi.waitFor(() => expect(withinCard.getByRole('button', { name: 'Cancel download: Flip Peaks49' }).textContent).toContain('Cancelling…'));
    // The download FAILS while the cancel is pending (error flip): the
    // card swaps to Retry/Dismiss and the Cancelling mark clears via
    // the downloadsById effect — the cancel promise is STILL pending.
    await act(async () => {
      useAppStore.setState((s) => ({
        downloadsById: { ...s.downloadsById, [ID]: { ...s.downloadsById[ID], state: 'error', error: 'Disk full49' } },
      }));
    });
    expect(withinCard.getByRole('button', { name: 'Dismiss download: Flip Peaks49' })).toBeTruthy();
    // Dismiss while the cancel is pending: shared flight — the entry
    // is removed now, the flight is NOT ended by dismiss (the late
    // cancel settle owns that), and focus is parked on the search box.
    const installedSearch = screen.getByRole('searchbox', { name: 'Search Workshop library' }) as HTMLInputElement;
    installedSearch.focus();
    expect(document.activeElement).toBe(installedSearch);
    await act(async () => { fireEvent.click(withinCard.getByRole('button', { name: 'Dismiss download: Flip Peaks49' })); });
    expect(useAppStore.getState().downloadsById[ID]).toBeUndefined();
    expect(screen.queryByText('Flip Peaks49')).toBeNull();
    // Late cancel settle (not-running): dismiss already handled this
    // settle — NO 'not running yet' toast, NO error toast, and NO
    // focus steal away from where the user put it.
    await act(async () => { releaseCancel(); });
    await act(async () => {});
    await act(async () => {});
    expect(useFeedback.getState().toasts.some((t) => t.message.includes('not running yet'))).toBe(false);
    expect(useFeedback.getState().toasts.some((t) => t.message.includes('Could not cancel'))).toBe(false);
    expect(document.activeElement).toBe(installedSearch);
    // The late settle DID end the shared flight: a fresh downloading
    // card for the same id can cancel again (not blocked by a stale
    // in-flight/cancelling record).
    await act(async () => {
      useAppStore.setState({ downloadsById: { [ID]: { workshopId: ID, title: 'Flip Peaks49', progressPercent: 10, state: 'downloading' } } });
    });
    const card2 = (await screen.findByText('Flip Peaks49')).closest('.download-card')! as HTMLElement;
    await act(async () => { fireEvent.click(within(card2).getByRole('button', { name: 'Cancel download: Flip Peaks49' })); });
    expect(cancelStub).toHaveBeenCalledTimes(2);
    } finally {
      try { releaseCancel(); } catch { /* keep restoring */ }
      try { await act(async () => { useAppStore.setState({ cancelWorkshopDownload: realCancelDismiss }); }); } catch { /* keep restoring */ }
      expect(useAppStore.getState().cancelWorkshopDownload).toBe(realCancelDismiss);
    }
  });

  it('retries or dismisses a failed download', async () => {
    // The mock backend may have been signed out by an earlier test in this
    // file; steam-source downloads now correctly refuse signed-out.
    if (!(await invoke('steam_account'))) {
      const login = invoke('steam_login_credentials', { username: 'ian', password: 'secret' });
      await invoke('steam_submit_2fa_code', { code: '12345' });
      await login;
    }
    await openApp();
    await goto('Workshop', /^Workshop$/);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Installed' })); });
    const attempts: string[] = [];
    const realDownload = useAppStore.getState().downloadWorkshopItem;
    useAppStore.setState({
      downloadWorkshopItem: async (id) => { attempts.push(id); return realDownload(id); },
    });
    // A VALID 6-12 digit id: the retry must actually start a download in the
    // mock backend (progress events on timers, then completion) — the old
    // '77' was rejected by the workshop-id parser before any download began,
    // so its progress/completion path was never exercised here.
    const RETRY_ID = '3770000001';
    await act(async () => { useAppStore.setState({ downloadsById: { [RETRY_ID]: { workshopId: RETRY_ID, title: 'Broken', progressPercent: 10, state: 'error', error: 'Disk full' } } }); });
    expect(screen.getByText('Disk full')).toBeTruthy();
    try {
      // Round-29 #25 grounded (WKWebView-style) activation: the click
      // never focuses the button — pointerdown inside the card is the
      // only focus record. Dispatch pointerdown + click with focus
      // stranded on <body> and assert the settle reclaim below still
      // lands on the search box (a focus-derived-only record would miss).
      const retryButton = screen.getByRole('button', { name: /^Retry download:/ });
      await act(async () => { (document.activeElement as HTMLElement | null)?.blur(); });
      expect(document.activeElement).toBe(document.body);
      await act(async () => { fireEvent.pointerDown(retryButton); });
      expect(document.activeElement).toBe(document.body); // pointerdown alone focused nothing
      await act(async () => { fireEvent.click(retryButton); });
      expect(attempts).toEqual([RETRY_ID]);
      // Retry keeps the failed card until the new attempt reports progress (the mock's
      // progress steps arrive later, on timers), so a retry that fails before its first
      // progress event does not lose the error.
      expect(useAppStore.getState().downloadsById[RETRY_ID]).toMatchObject({ state: 'error', error: 'Disk full' });
      // …and the rendered card (not just the store entry) is still there with Retry.
      const retryCard = screen.getByText('Broken').closest('.download-card')! as HTMLElement;
      expect(within(retryCard).getByRole('button', { name: /^Retry download:/ })).toBeTruthy();
      expect(within(retryCard).getByText('Disk full')).toBeTruthy();
      // The retry really runs: progress events move it out of the error state
      // (downloading — asserted as started-or-completed so a fast final step
      // cannot race past the observation), with percents advancing over time.
      const seenPercents = new Set<number>();
      await waitFor(() => {
        const entry = useAppStore.getState().downloadsById[RETRY_ID];
        if (entry) seenPercents.add(entry.progressPercent);
        expect(['downloading', 'completed']).toContain(entry?.state);
      }, { timeout: 5000 });
      // …and the mock's steps (350ms apart) run to completion.
      await waitFor(() => {
        const entry = useAppStore.getState().downloadsById[RETRY_ID];
        if (entry) seenPercents.add(entry.progressPercent);
        expect(entry).toMatchObject({ state: 'completed', progressPercent: 100 });
      }, { timeout: 10000 });
      expect(seenPercents.size).toBeGreaterThan(1);
      expect(useAppStore.getState().wallpapers.some((w) => w.workshopId === RETRY_ID)).toBe(true);
      // Focus outcome (#25 retry leg): the grounded activation's settle
      // reclaim lands on the Installed-tab search box, not stranded body.
      const installedSearch = screen.getByRole('searchbox', { name: 'Search Workshop library' });
      await waitFor(() => expect(document.activeElement).toBe(installedSearch), { timeout: 5000 });
    } finally {
      // Round-49 #92: the stub RESTORE gets its OWN try and runs BEFORE
      // the cleanup steps — a throwing cancel/settle step below must not
      // skip the restore and strand the wrapper into later tests.
      try { await act(async () => { useAppStore.setState({ downloadWorkshopItem: realDownload }); }); } catch { /* keep cleaning up */ }
      // Round-50 #92: identity captured WITHOUT asserting here — the
      // cancel/settle/delete/verify cleanup below must run first; a
      // throwing expect here would strand the retry download's timers
      // into later tests. The identity verify lives at the very end.
      const downloadRestoredIdentityOk = useAppStore.getState().downloadWorkshopItem === realDownload;
      // The retry above started a real (mock) download whose progress steps
      // may still be pending on timers: cancel and AWAIT it settled so no
      // progress events land after this test (or into a later test's store).
      await act(async () => { await useAppStore.getState().cancelWorkshopDownload(RETRY_ID).catch(() => false); });
      // Round-45 #92: completion-settle verify — the cancel above must
      // have SETTLED the retry download (no longer 'downloading'): a
      // still-downloading entry would keep reporting progress on timers
      // into later tests. Wait for the terminal/absent state explicitly
      // instead of assuming the cancel landed it.
      // Round-46 #92: the settle-wait lives in its OWN try — a waitFor
      // timeout here must not skip the delete + backend verify below
      // (that would leak the retry download into later tests behind a
      // finally failure). Capture the settle failure, always run the
      // delete/verify, then re-surface it only if the verify passed.
      let settleFailure: unknown;
      try {
        await vi.waitFor(() => expect(useAppStore.getState().downloadsById[RETRY_ID]?.state).not.toBe('downloading'));
      } catch (err) { settleFailure = err; }
      // If it completed, remove the downloaded sample from the shared backend.
      // Find it in the BACKEND list first (the local store may lag the
      // completion landing or have been reset), falling back to the local
      // store; the delete itself is guarded so cleanup cannot throw.
      let addedId: string | undefined;
      try {
        const listed = await invoke<Array<{ wallpaperId: string; workshopId?: string }>>('library_list_wallpapers');
        addedId = listed.find((w) => w.workshopId === RETRY_ID)?.wallpaperId;
      } catch { /* fall through to the local store lookup */ }
      addedId ??= useAppStore.getState().wallpapers.find((w) => w.workshopId === RETRY_ID)?.wallpaperId;
      if (addedId) {
        const idToDelete = addedId;
        try { await act(async () => { await useAppStore.getState().deleteWallpaper(idToDelete); }); } catch { /* guarded cleanup */ }
      }
      // Round-44 #92: VERIFIED restore — the guarded delete above must
      // have actually removed the retry download from the BACKEND
      // library, or fail loudly here instead of leaking it into
      // later tests (a swallowed delete failure previously passed
      // silently behind the catch).
      await waitFor(async () => {
        const listed = await invoke<Array<{ workshopId?: string }>>('library_list_wallpapers');
        expect(listed.some((w) => w.workshopId === RETRY_ID)).toBe(false);
      });
      // Round-50 #92: stub identity verified LAST (after every other
      // cleanup step above has run), then the captured settle failure.
      expect(downloadRestoredIdentityOk).toBe(true);
      // Round-46 #92: re-surface the captured settle-wait failure only
      // now that the delete + backend verify above have run.
      if (settleFailure) throw settleFailure;
    }
    await act(async () => { useAppStore.setState({ downloadsById: { '78': { workshopId: '78', title: 'Broken Again', progressPercent: 10, state: 'error', error: 'Disk full' } } }); });
    const failed = (await screen.findByText('Broken Again')).closest('.download-card')! as HTMLElement;
    // Round-29 #25 dismiss leg, grounded the same way: pointerdown inside
    // the card + unfocused click (WKWebView never focuses on click), with
    // focus stranded on <body> throughout.
    const dismissButton = within(failed).getByRole('button', { name: /^Dismiss download:/ });
    await act(async () => { (document.activeElement as HTMLElement | null)?.blur(); });
    expect(document.activeElement).toBe(document.body);
    await act(async () => { fireEvent.pointerDown(dismissButton); });
    expect(document.activeElement).toBe(document.body);
    await act(async () => { fireEvent.click(dismissButton); });
    // Mock downloads started by earlier tests can still report progress, so check only this one.
    expect(useAppStore.getState().downloadsById['78']).toBeUndefined();
    // Focus outcome (#25 dismiss leg): search reclaim on settle.
    const installedSearch2 = screen.getByRole('searchbox', { name: 'Search Workshop library' });
    await waitFor(() => expect(document.activeElement).toBe(installedSearch2), { timeout: 5000 });
  }, 15000);
});

describe('shell', () => {
  it('has no breadcrumb and a labelled display picker; the drawer overlays instead of resizing the grid', async () => {
    await openApp();
    expect(document.querySelector('.breadcrumb')).toBeNull();
    expect(screen.getByText('Display:')).toBeTruthy();
    expect(screen.queryByText('Workspace')).toBeNull();
    // jsdom has no layout engine, so the rect must be SIMULATED — but
    // layout-derived, not a constant: a constant stub for any grid would
    // also pass if opening the drawer re-laid-out (resized) the grid
    // underneath it. The stub below derives the grid's rect from the real
    // DOM structure around it: the .inspector-scrim is an OVERLAY only
    // when it is a direct child of .workspace-body (sibling of <main>,
    // position:absolute per theme.css — out of flow, so the grid keeps
    // its rect). were the scrim instead rendered IN-FLOW (inside <main>/
    // the view content), the simulated layout would squeeze the grid by
    // the drawer width and the unchanged-rect assertion below would fail.
    // The base width comes from jsdom's own viewport
    // (window.innerWidth/innerHeight), measured BEFORE the drawer opens.
    // The simulated squeeze is keyed on the REAL layout mechanisms, parsed
    // from theme.css below: the drawer squeezes the grid ONLY if it is in
    // flow — i.e. .inspector-slot is NOT position:absolute (out of flow),
    // or .workspace-body.with-inspector redefines grid-template-columns
    // to carve out a drawer column. As shipped the slot is absolute and
    // with-inspector changes no columns, so the width stands.
    const themeCssForStub = readThemeCss();
    // FULL-cascade derivation (not first-regex-match): parse every rule in
    // theme.css with its @media (max-width) context, keep the rules that
    // apply at the CURRENT jsdom viewport width, and let the LAST
    // applicable declaration win — exactly how the stylesheet would lay
    // out. The base rules alone are wrong at 1024px: the ≤1150px media
    // band overrides the viewport padding (28px → 24px) and the drawer
    // width (296px → 270px), and the open-state slot rule
    // (.with-inspector .inspector-slot) must be consulted for a position
    // override before concluding the slot stays absolute.
    type CssRule = { selector: string; body: string; maxWidth: number | null };
    const cssRules: CssRule[] = [];
    const collectRules = (text: string, maxWidth: number | null): void => {
      let i = 0;
      while (i < text.length) {
        const open = text.indexOf('{', i);
        if (open < 0) break;
        const head = text.slice(i, open).trim();
        let depth = 0;
        let j = open;
        for (; j < text.length; j += 1) {
          if (text[j] === '{') depth += 1;
          else if (text[j] === '}') { depth -= 1; if (depth === 0) break; }
        }
        const body = text.slice(open + 1, j);
        if (head.startsWith('@media')) {
          const m = /max-width:\s*([\d.]+)px/.exec(head);
          collectRules(body, m ? Number(m[1]) : Number.POSITIVE_INFINITY);
        } else if (head && !head.startsWith('@')) {
          for (const sel of head.split(',').map((s) => s.trim()).filter(Boolean)) {
            cssRules.push({ selector: sel, body, maxWidth });
          }
        }
        i = j + 1;
      }
    };
    collectRules(themeCssForStub.replace(/\/\*[\s\S]*?\*\//g, ''), null);
    const viewportW = window.innerWidth;
    const subjectOf = (sel: string) => sel.split(/\s+/).at(-1) ?? sel;
    const appliesAtViewport = (r: CssRule) => r.maxWidth === null || viewportW <= r.maxWidth;
    const lastDecl = (pred: (r: CssRule) => boolean, prop: string): string | undefined => {
      let value: string | undefined;
      for (const r of cssRules) {
        if (!appliesAtViewport(r) || !pred(r)) continue;
        const m = new RegExp(`(?:^|;)\\s*${prop.replace(/-/g, '\\-')}\\s*:\\s*([^;]+)`).exec(r.body);
        if (m) value = m[1].trim();
      }
      return value;
    };
    // Effective slot position WITH the inspector open: the base
    // .inspector-slot rule plus the .with-inspector .inspector-slot
    // override (ancestors require the open state) — the override sets no
    // position today, so the base absolute stands; a future override
    // would win here because it is later in the cascade.
    const slotPositionOpen = lastDecl(
      (r) => subjectOf(r.selector).includes('.inspector-slot'),
      'position',
    );
    const slotIsAbsolute = slotPositionOpen === 'absolute';
    // A columns carve requires a rule whose SUBJECT is the workspace body
    // carrying .with-inspector (`.workspace-body.with-inspector` or a bare
    // `.with-inspector` on the body element) — the descendant slot rule's
    // subject is the slot, so it cannot carve a body column.
    const withInspectorChangesColumns = cssRules.some((r) => appliesAtViewport(r)
      && subjectOf(r.selector).includes('.with-inspector')
      && /(?:^|;)\s*grid-template-columns\s*:/.test(r.body));
    // Behavior-level replacement for the old exact one-line pin: derived
    // through the same cascade parse the stub uses (whitespace/reordering
    // in the file cannot break it), the workspace body is a single-column
    // grid and the drawer has a positive width at THIS viewport.
    const workspaceBodyCols = lastDecl(
      (r) => subjectOf(r.selector).includes('.workspace-body') && !subjectOf(r.selector).includes('.with-inspector'),
      'grid-template-columns',
    ) ?? '';
    expect(workspaceBodyCols.replace(/\s+/g, ' ')).toBe('minmax(0, 1fr)');
    // Workspace padding in the derivation: the grid lives inside
    // main.content-viewport; its EFFECTIVE horizontal padding at this
    // viewport width (media bands applied, shorthand expanded — a
    // two-value padding puts the horizontal value second) reduces the
    // available width. At jsdom's 1024px the ≤1150px band gives 24px.
    const paddingDecl = lastDecl((r) => subjectOf(r.selector).includes('.content-viewport'), 'padding') ?? '';
    const paddingTokens = paddingDecl.split(/\s+/).filter(Boolean);
    const viewportPadding = Number((paddingTokens[1] ?? paddingTokens[0] ?? '').replace(/px$/, ''));
    expect(viewportPadding, 'content-viewport padding parses from theme.css').toBeGreaterThan(0);
    // Effective drawer width at this viewport (≤1150px band: 270px).
    const drawerWidthDecl = lastDecl((r) => subjectOf(r.selector).includes('.workspace-body') && !subjectOf(r.selector).includes('.with-inspector'), '--drawer-width') ?? '';
    const parsedDrawerWidth = Number(/([\d.]+)px/.exec(drawerWidthDecl)?.[1]);
    expect(parsedDrawerWidth, '--drawer-width parses from theme.css').toBeGreaterThan(0);
    const realRect = HTMLElement.prototype.getBoundingClientRect;
    const baseWidth = window.innerWidth - 2 * viewportPadding;
    const baseHeight = window.innerHeight;
    const DRAWER_WIDTH = parsedDrawerWidth; // effective .workspace-body --drawer-width at this viewport
    HTMLElement.prototype.getBoundingClientRect = function (this: HTMLElement) {
      if (!this.classList?.contains('wallpaper-grid')) return realRect.call(this);
      const slot = document.querySelector('.inspector-slot');
      const body = slot?.parentElement;
      // Keyed on the .inspector-slot ELEMENT's own position: it must be the
      // direct workspace-body child sitting AFTER main.content-viewport in
      // the same grid container (compareDocumentPosition following main)
      // for drawer presence to be able to squeeze the grid at all.
      const main = body?.querySelector('main.content-viewport') ?? null;
      const slotAfterMain = !!slot && !!main
        && !!(main.compareDocumentPosition(slot) & Node.DOCUMENT_POSITION_FOLLOWING);
      const slotInFlow = !!slot && body?.classList.contains('workspace-body') && slotAfterMain
        && (!slotIsAbsolute || (withInspectorChangesColumns && body.classList.contains('with-inspector')));
      const width = slotInFlow ? Math.max(0, baseWidth - DRAWER_WIDTH) : baseWidth;
      return {
        x: 0, y: 0, left: 0, top: 0, right: width, bottom: baseHeight, width, height: baseHeight,
        toJSON() { return {}; },
      } as DOMRect;
    };
    try {
      const gridBefore = document.querySelector<HTMLElement>('.wallpaper-grid')!;
      expect(gridBefore).toBeTruthy();
      // Initial measured value (real jsdom viewport dims, no scrim yet).
      const rectBefore = gridBefore.getBoundingClientRect();
      expect({ width: rectBefore.width, height: rectBefore.height }).toEqual({ width: baseWidth, height: baseHeight });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Details for Neon Rain City' })); });
      const scrim = document.querySelector('.inspector-scrim')!;
      expect(scrim).toBeTruthy();
      // Structural half of the pin: the scrim really is the overlay
      // sibling (direct child of .workspace-body, outside <main>), and
      // its stylesheet rule really is position:absolute (out of flow).
      expect(scrim.parentElement?.classList.contains('workspace-body')).toBe(true);
      expect(scrim.closest('main')).toBeNull();
      const themeCss = readThemeCss();
      // Cascade-derived (not one-line text): the effective scrim position
      // at this viewport is absolute, i.e. out of flow.
      const scrimPosition = lastDecl((r) => subjectOf(r.selector).includes('.inspector-scrim'), 'position');
      expect(scrimPosition).toBe('absolute');
      // The slot legs the rect stub keys on, pinned structurally + from
      // the stylesheet: .inspector-slot is the absolute overlay sibling
      // (direct child of .workspace-body, outside <main>), the body
      // carries .with-inspector while open, and NO .with-inspector rule
      // redefines grid-template-columns (the single minmax(0,1fr) column
      // stands) — together: out of flow, no carved column, no squeeze.
      const slot = document.querySelector('.inspector-slot')!;
      expect(slot).toBeTruthy();
      expect(slot.parentElement).toBe(scrim.parentElement);
      expect(slot.parentElement?.classList.contains('workspace-body')).toBe(true);
      expect(slot.closest('main')).toBeNull();
      expect(slot.parentElement?.classList.contains('with-inspector')).toBe(true);
      // (The slot's effective position is asserted from the cascade just
      // below — slotPositionOpen — not from source text.)
      // Full-cascade computed legs (the derivation the rect stub actually
      // keyed on): with the inspector OPEN the effective slot position is
      // still absolute — the .with-inspector .inspector-slot override sets
      // no position, so the base rule stands — and no rule subjects the
      // .with-inspector body to a columns carve. At this viewport the
      // ≤1150px band also sets padding 24px / drawer 270px.
      expect(slotPositionOpen).toBe('absolute');
      expect(slotIsAbsolute).toBe(true);
      expect(withInspectorChangesColumns).toBe(false);
      // Viewport-relative relationships instead of the old fixed 24px/270px
      // pins (which only held at jsdom's default 1024px width): padding and
      // drawer width parse positive from the cascade at whatever viewport
      // is current, and the stub's base width is the viewport minus the
      // parsed padding on both sides.
      expect(viewportPadding).toBeGreaterThan(0);
      expect(parsedDrawerWidth).toBeGreaterThan(0);
      expect(baseWidth).toBe(window.innerWidth - 2 * viewportPadding);
      void themeCss;
      const gridAfter = document.querySelector<HTMLElement>('.wallpaper-grid')!;
      // Same element, rect UNCHANGED from the initial measured value: the
      // drawer overlays the grid rather than reflowing it.
      expect(gridAfter).toBe(gridBefore);
      const rectAfter = gridAfter.getBoundingClientRect();
      expect({ x: rectAfter.x, y: rectAfter.y, width: rectAfter.width, height: rectAfter.height })
        .toEqual({ x: rectBefore.x, y: rectBefore.y, width: rectBefore.width, height: rectBefore.height });
    } finally {
      HTMLElement.prototype.getBoundingClientRect = realRect;
    }
  });

  it('explains why Next photo is unavailable', async () => {
    await openApp();
    const before = useAppStore.getState().monitors[0].activeSource;
    try {
      await act(async () => { await useAppStore.getState().applyMonitorSource('DISPLAY-1', { kind: 'workshop', wallpaperId: LOFI }); });
      useAppStore.setState((s) => ({ photoStatus: { ...s.photoStatus!, currentPhotoByMonitor: { ...s.photoStatus!.currentPhotoByMonitor, 'DISPLAY-1': null } } }));
      const next = await screen.findByRole('button', { name: 'Next photo' });
      expect((next as HTMLButtonElement).disabled).toBe(true);
      expect(screen.getByText('Next is for photos and playlists.')).toBeTruthy();
    } finally {
      await act(async () => { await useAppStore.getState().applyMonitorSource('DISPLAY-1', before); });
      // Round-43 #92: VERIFY the rotate/source restore landed
      // backend-side — a failed restore here would strand DISPLAY-1
      // on LOFI for every later test in this file.
      const restored = await invoke<Array<{ monitorId: string; activeSource: unknown }>>('monitors_list');
      expect(restored.find((m) => m.monitorId === 'DISPLAY-1')?.activeSource).toEqual(before);
    }
  });

  it('reports a failed debounced write as a toast', async () => {
    await openApp();
    await act(async () => { useAppStore.setState({ writeError: 'Could not save the change: boom' }); });
    expect(await screen.findByText('Could not save the change: boom')).toBeTruthy();
    expect(useAppStore.getState().writeError).toBeNull();
  });
});

describe('round-43 #92 drives', () => {
  it('App Active-display combobox drives selectMonitor via the UI (selection, label and persisted key follow the pick)', async () => {
    await openApp();
    const combo = screen.getByRole('combobox', { name: 'Active display' });
    expect(combo.textContent).toContain('Monitor 1');
    fireEvent.click(combo);
    await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Monitor 2/ })); });
    await waitFor(() => expect(useAppStore.getState().selectedMonitorId).toBe('DISPLAY-2'));
    expect(combo.textContent).toContain('Monitor 2');
    expect(localStorage.getItem('truongpaper.selectedMonitor')).toBe(JSON.stringify('DISPLAY-2'));
    // Back to Monitor 1 through the same UI path (leave the shell as found).
    fireEvent.click(combo);
    await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Monitor 1/ })); });
    await waitFor(() => expect(useAppStore.getState().selectedMonitorId).toBe('DISPLAY-1'));
  });

  it('Shows-on Monitor 2 picker applies to the SECOND display only', async () => {
    await openApp();
    await goto('Displays', /^Displays$/);
    const before1 = useAppStore.getState().monitors[0].activeSource;
    const before2 = useAppStore.getState().monitors[1].activeSource;
    try {
      const picker2 = await screen.findByRole('combobox', { name: /Shows on Monitor 2/ });
      fireEvent.click(picker2);
      await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Lo-fi Train Window' })); });
      await waitFor(() => expect(useAppStore.getState().monitors[1].activeSource).toEqual({ kind: 'workshop', wallpaperId: LOFI }));
      expect(useAppStore.getState().monitors[0].activeSource).toEqual(before1); // first display untouched
      expect(await screen.findByText(/Monitor 2.* now shows Lo-fi Train Window/)).toBeTruthy();
    } finally {
      await act(async () => { await useAppStore.getState().applyMonitorSource('DISPLAY-2', before2); });
      // Backend verify (round-43 #92 restore pattern): the restore
      // really landed on the shared backend, in both slots.
      const restored = await invoke<Array<{ monitorId: string; activeSource: unknown }>>('monitors_list');
      expect(restored.find((m) => m.monitorId === 'DISPLAY-2')?.activeSource).toEqual(before2);
      expect(restored.find((m) => m.monitorId === 'DISPLAY-1')?.activeSource).toEqual(before1);
    }
  });

  it('Playlists mode chip click: Photos/Wallpapers/Both segmented chips switch the draft mode (pressed state + mode-only surfaces follow)', async () => {
    await openApp();
    await goto('Playlists', /^Playlists$/);
    let createdId: string | undefined;
    const realSavePlaylist = useAppStore.getState().savePlaylist;
    useAppStore.setState({
      savePlaylist: async (playlist) => {
        const savedPlaylist = await realSavePlaylist(playlist);
        createdId = savedPlaylist.playlistId;
        return savedPlaylist;
      },
    });
    try {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'New playlist' })); });
      const chip = (name: string) => screen.getByRole('button', { name });
      // Default new draft is mixed ("Both" pressed, wallpaper picks and
      // the photos-per-round field both present).
      expect(chip('Both').getAttribute('aria-pressed')).toBe('true');
      expect(screen.getByRole('group', { name: 'Wallpapers in this playlist' })).toBeTruthy();
      expect(screen.getByRole('spinbutton', { name: 'Photos per round' })).toBeTruthy();
      // Photos chip: pressed flips, wallpaper picks disappear, and the
      // mixed-only photos-per-round field goes with them.
      await act(async () => { fireEvent.click(chip('Photos')); });
      expect(chip('Photos').getAttribute('aria-pressed')).toBe('true');
      expect(chip('Both').getAttribute('aria-pressed')).toBe('false');
      expect(screen.queryByRole('group', { name: 'Wallpapers in this playlist' })).toBeNull();
      expect(screen.queryByRole('spinbutton', { name: 'Photos per round' })).toBeNull();
      // Save in photos mode: the persisted row carries mode photos_only.
      fireEvent.change(screen.getByRole('textbox', { name: 'Playlist name' }), { target: { value: 'ChipPhotos43' } });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Save playlist' })); });
      expect(createdId).toBeTruthy();
      await waitFor(() => expect(useAppStore.getState().playlists.some((p) => p.playlistId === createdId)).toBe(true));
      const saved = useAppStore.getState().playlists.find((p) => p.playlistId === createdId)!;
      // Round-50 #92: persisted asserts are EXACT — the stored row's id
      // is the very id the save returned (not just truthy), its name is
      // the typed name, and its mode is the chip-selected photos_only.
      expect(saved.playlistId).toBe(createdId);
      expect(saved.name).toBe('ChipPhotos43');
      expect(saved.mode).toBe('photos_only');
      expect(saved.items).toEqual([{ kind: 'photo_api_draw' }]);
      // Backend verify: playlist_list carries the same exact id + mode.
      const listed = await invoke<Array<{ playlistId: string; name: string; mode: string; items: unknown }>>('playlist_list');
      expect(listed.find((p) => p.playlistId === createdId)?.playlistId).toBe(createdId);
      expect(listed.find((p) => p.playlistId === createdId)?.name).toBe('ChipPhotos43');
      expect(listed.find((p) => p.playlistId === createdId)?.mode).toBe('photos_only');
      // Round-51 #92: the BACKEND row's items are exact too (not just the
      // persisted store copy asserted above).
      expect(listed.find((p) => p.playlistId === createdId)?.items).toEqual([{ kind: 'photo_api_draw' }]);
      // Wallpapers chip on a fresh draft: pressed flips and the picks return.
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'New playlist' })); });
      await act(async () => { fireEvent.click(chip('Wallpapers')); });
      expect(chip('Wallpapers').getAttribute('aria-pressed')).toBe('true');
      expect(chip('Photos').getAttribute('aria-pressed')).toBe('false');
      expect(screen.getByRole('group', { name: 'Wallpapers in this playlist' })).toBeTruthy();
    } finally {
      try { await act(async () => { useAppStore.setState({ savePlaylist: realSavePlaylist }); }); } catch { /* keep cleaning up */ }
      if (createdId) {
        try { await act(async () => { await useAppStore.getState().deletePlaylist(createdId!); }); } catch { /* keep cleaning up */ }
        const listed = await invoke<Array<{ playlistId: string }>>('playlist_list');
        expect(listed.some((p) => p.playlistId === createdId)).toBe(false);
        // Round-54 #92: LOCAL absence too — the cleanup delete must also
        // land in the local store (backend absence alone leaves a ghost row).
        expect(useAppStore.getState().playlists.map((p) => p.playlistId)).not.toContain(createdId);
      }
    }
  }, 15000);
});

describe('Tray popover', () => {
  it('uses a display dropdown, a bigger preview slot, wrapped errors and a retry for offline mode', async () => {
    await act(async () => { render(<TrayApp />); });
    await screen.findByRole('button', { name: 'Next photo' });
    expect(screen.getByRole('combobox', { name: 'Display' })).toBeTruthy();
    expect(screen.queryByRole('combobox', { name: /Transition/ })).toBeNull();
    // The bigger preview slot, actually: the slot element exists with the
    // 160px-high thumbnail inside it, and the stylesheet gives the slot the
    // card's flexible height (jsdom never loads theme.css, so the CSS rules
    // that create the height/wrapping are pinned from the file itself).
    const previewSlot = document.querySelector('.tray-wallpaper-preview')!;
    expect(previewSlot).toBeTruthy();
    expect(previewSlot.querySelector('img')).toBeTruthy();
    expect((previewSlot.querySelector('.thumbnail') as HTMLElement).style.height).toBe('160px');
    const themeCss = readThemeCss();
    // Declaration-level (whitespace-tolerant) pins, not exact one-line text:
    // reformatting or reordering declarations in a rule cannot break them.
    // CASCADE-aware: `.tray-wallpaper-preview` is declared TWICE in
    // theme.css (the second rule wins per-property, CSS cascade), so a
    // first-match read would miss a later override entirely. Pin the
    // WINNING (last) declaration of each property across all rules for
    // the selector — a later `.tray-wallpaper-preview { flex: none }` or
    // `{ min-height: 120px }` duplicate must fail here.
    const ruleBodies = (selector: string) => {
      const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
      return [...themeCss.matchAll(new RegExp(`${escaped}\\s*\\{([^}]*)\\}`, 'g'))].map((m) => m[1]);
    };
    const winningDecl = (selector: string, prop: string) => {
      let value = '';
      for (const body of ruleBodies(selector)) {
        for (const m of body.matchAll(new RegExp(`${prop.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}:\\s*([^;]+)`, 'g'))) {
          value = m[1].trim();
        }
      }
      return value;
    };
    expect(ruleBodies('.tray-wallpaper-preview').length).toBeGreaterThanOrEqual(1);
    expect(winningDecl('.tray-wallpaper-preview', 'flex')).toBe('1');
    expect(winningDecl('.tray-wallpaper-preview', 'min-height')).toBe('0');
    expect(ruleBodies('.tray-wallpaper-preview .thumbnail').at(-1) ?? '').toMatch(/height:\s*100%\s*!important/);
    expect(winningDecl('.tray-wallpaper-error', '-webkit-line-clamp')).toBe('3');
    expect(winningDecl('.tray-wallpaper-error', 'overflow-wrap')).toBe('anywhere');
    // Round-54 #92: offline-retry whole-leg try/finally — retryPhotoNow
    // and refreshLive stubs restore (identity-verified) on any throw.
    const originalRetryPhotoNow = useAppStore.getState().retryPhotoNow;
    const originalRefreshLiveTop = useAppStore.getState().refreshLive;
    try {
    const retry = vi.fn(async () => {});
    await act(async () => { useAppStore.setState({ retryPhotoNow: retry, photoStatus: { ...useAppStore.getState().photoStatus!, offline: true } }); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Retry now' })); });
    // Round-49 #92: exactly once — a duplicate dispatch would pass the
    // looser toHaveBeenCalled pin.
    expect(retry).toHaveBeenCalledTimes(1);
    // A failing tray action renders its error in the wrapped alert slot
    // (line-clamped by the CSS rule pinned above) instead of escaping.
    // The mock world must stay consistent with the landed-check semantics:
    // when the follow-up refreshLive re-read still reports offline, the
    // retry genuinely did not land, so the error must surface.
    const failingRetry = vi.fn(async () => { throw new Error('offline boom'); });
    const originalRefreshLive = useAppStore.getState().refreshLive;
    // Spy-shaped stub: merely observing the surfaced error cannot prove
    // the landed check re-read live state (offline was already true, so
    // the error surfaces either way) — the call itself is asserted below.
    const refreshLiveStub = vi.fn(async () => {
      useAppStore.setState((s) => ({ photoStatus: s.photoStatus ? { ...s.photoStatus, offline: true } : s.photoStatus }));
    });
    await act(async () => {
      useAppStore.setState({
        retryPhotoNow: failingRetry,
        refreshLive: refreshLiveStub,
      });
    });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Retry now' })); });
    const trayError = document.querySelector('.tray-wallpaper-error')!;
    expect(trayError.getAttribute('role')).toBe('alert');
    expect(trayError.textContent).toContain('offline boom');
    // The landed check RE-READ live state exactly once for this retry:
    // deleting the refreshLive() call from the tray's catch would leave
    // the error surfacing (offline was already true) but this call count
    // at zero — the assertion that actually pins the re-read.
    expect(failingRetry).toHaveBeenCalledTimes(1);
    expect(refreshLiveStub).toHaveBeenCalledTimes(1);
    // Landed leg: the SAME throwing retry, but this time the follow-up
    // refreshLive lands a DISTINCT state (offline flips false — the retry
    // actually recovered the connection before its invoke rejected). The
    // tray's landed check must then SUPPRESS the error entirely: no alert
    // slot at all. A stub that merely mirrors offline:true (above) cannot
    // prove this leg; the flip is what the landed check reads.
    const landedRefreshLive = vi.fn(async () => {
      // Flip ASYNC (after a tick), not synchronously: a tray catch that
      // fires refreshLive() WITHOUT awaiting it would read offline:true
      // immediately after the call and surface the error — only an awaited
      // re-read sees the flip and suppresses it. (A synchronous stub would
      // pass even with the await deleted.)
      await Promise.resolve();
      useAppStore.setState((s) => ({ photoStatus: s.photoStatus ? { ...s.photoStatus, offline: false } : s.photoStatus }));
    });
    const landedRetry = vi.fn(async () => { throw new Error('transient boom'); });
    await act(async () => {
      useAppStore.setState({
        retryPhotoNow: landedRetry,
        refreshLive: landedRefreshLive,
        photoStatus: { ...useAppStore.getState().photoStatus!, offline: true },
      });
    });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Retry now' })); });
    await vi.waitFor(() => expect(landedRefreshLive).toHaveBeenCalledTimes(1));
    expect(landedRetry).toHaveBeenCalledTimes(1);
    expect(useAppStore.getState().photoStatus!.offline).toBe(false);
    expect(document.querySelector('.tray-wallpaper-error')).toBeNull();
    await act(async () => { useAppStore.setState({ refreshLive: originalRefreshLive }); });
    } finally {
      try { await act(async () => { useAppStore.setState({ retryPhotoNow: originalRetryPhotoNow, refreshLive: originalRefreshLiveTop }); }); } catch { /* keep cleaning up */ }
      expect(useAppStore.getState().retryPhotoNow).toBe(originalRetryPhotoNow);
      expect(useAppStore.getState().refreshLive).toBe(originalRefreshLiveTop);
    }
  });
});

describe('round-43 #92 tray drive', () => {
  it('Tray Display combobox drives the active display through the UI', async () => {
    await act(async () => { render(<TrayApp />); });
    await screen.findByRole('button', { name: 'Next photo' });
    const combo = screen.getByRole('combobox', { name: 'Display' });
    expect(combo.textContent).toContain('Monitor 1');
    fireEvent.click(combo);
    await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Monitor 2/ })); });
    await waitFor(() => expect(useAppStore.getState().selectedMonitorId).toBe('DISPLAY-2'));
    expect(combo.textContent).toContain('Monitor 2');
    expect(localStorage.getItem('truongpaper.selectedMonitor')).toBe(JSON.stringify('DISPLAY-2'));
    // Round-49 #92: switch BACK — the label and the persisted key must
    // both follow the reverse switch (a one-way label/persist mutant
    // would pass the forward-only asserts above).
    fireEvent.click(combo);
    await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Monitor 1/ })); });
    await waitFor(() => expect(useAppStore.getState().selectedMonitorId).toBe('DISPLAY-1'));
    expect(combo.textContent).toContain('Monitor 1');
    expect(combo.textContent).not.toContain('Monitor 2');
    expect(localStorage.getItem('truongpaper.selectedMonitor')).toBe(JSON.stringify('DISPLAY-1'));
  });
});

describe('status banner and photo timer', () => {
  it('shows only the newest message in the sidebar, not as floating toasts', async () => {
    await openApp();
    const { toast } = await import('../src/store/feedback');
    await act(async () => { toast.success('First'); toast.success('Saved'); });
    const banner = document.querySelector('.app-sidebar .status-banner');
    expect(banner?.textContent).toContain('Saved');
    expect(banner?.textContent).not.toContain('First');
    expect(document.querySelector('.toast-stack')).toBeNull();
    // Round-32: dismissing the successor (Saved) must NOT resurrect its
    // batch predecessor (First) as the banner — both were pushed in ONE
    // batch, so First was marked shown/superseded without ever being the
    // banner. The store still holds First's entry after Saved's dismiss;
    // a banner that fell back to the newest remaining toast would
    // resurrect it here.
    const savedId = useFeedback.getState().toasts.find((t) => t.message === 'Saved')!.id;
    const firstId = useFeedback.getState().toasts.find((t) => t.message === 'First')!.id;
    const closeBtn = banner!.querySelector('.status-banner-close') as HTMLButtonElement;
    expect(closeBtn).toBeTruthy();
    await act(async () => { fireEvent.click(closeBtn); });
    expect(useFeedback.getState().toasts.map((t) => t.message)).toEqual(['First']); // Saved dismissed in the store
    // Round-38 slice93 #8: store-based dismiss pin (replacing the old
    // tautological savedId>0 assert): Saved's ID is gone, First's ID is
    // the sole remaining entry.
    expect(useFeedback.getState().toasts.map((t) => t.id)).toEqual([firstId]);
    expect(useFeedback.getState().toasts.map((t) => t.id)).not.toContain(savedId);
    expect(document.querySelector('.app-sidebar .status-banner')).toBeNull(); // …but First does NOT resurrect
    // Non-vacuous post-dismiss structure: the sidebar + banner SLOT are
    // still mounted (the old `slot?.textContent ?? ''` passed vacuously
    // on a missing slot), the slot is inside the sidebar with its
    // aria-live mount, and it holds NO banner element.
    const sidebar = document.querySelector('.app-sidebar');
    expect(sidebar).toBeTruthy();
    const slot = sidebar!.querySelector('.status-banner-slot');
    expect(slot).toBeTruthy();
    expect(slot!.getAttribute('aria-live')).toBe('polite');
    expect(slot!.querySelector('.status-banner')).toBeNull();
    expect(slot!.textContent ?? '').not.toContain('First');
    expect(sidebar!.querySelector('[aria-label="Studio views"]')).toBeTruthy();
  });

  it('round-40 #18: NON-ARRAY toasts (unreadable list) preserves shownId + the focus-held record — recovery reselects the same banner and recaptures focus', async () => {
    render(<StatusBanner />);
    const bannerEl = () => document.querySelector('.status-banner') as HTMLElement | null;
    const closeBtn = () => document.querySelector('.status-banner-close') as HTMLButtonElement | null;
    act(() => { toast.success('Unreadable keep40'); });
    const keptToasts = useFeedback.getState().toasts;
    const keptId = keptToasts[0].id;
    expect(bannerEl()?.textContent).toContain('Unreadable keep40');
    await act(async () => { closeBtn()!.focus(); });
    expect(document.activeElement).toBe(closeBtn());
    // Seed a NON-ARRAY toasts slot (foreign partial reset): the derived
    // list reads empty (nothing renders), but the slot is UNREADABLE,
    // not genuinely empty — selection/focus records must survive.
    await act(async () => { useFeedback.setState({ toasts: 'not-an-array40' as never }); });
    expect(bannerEl()).toBeNull();
    // Restore the original array: the SAME toast is reselected (shownId
    // preserved — a cleared selection would fall to the null/undo-only
    // fallback and leave the slot empty) …
    await act(async () => { useFeedback.setState({ toasts: keptToasts }); });
    await vi.waitFor(() => expect(bannerEl()?.textContent).toContain('Unreadable keep40'));
    expect(useFeedback.getState().toasts.map((t) => t.id)).toEqual([keptId]);
    // …and focus is recaptured on its Close (the focus-held record also
    // survived: had the unreadable stretch cleared it as an empty slot,
    // the remount refocus would not fire and focus would strand on
    // <body>).
    await vi.waitFor(() => expect(document.activeElement).toBe(closeBtn()));
    await act(async () => { fireEvent.click(closeBtn()!); });
    expect(bannerEl()).toBeNull();
    expect(useFeedback.getState().toasts).toEqual([]);
  });

  it('round-36 #18: StatusBanner durations — plain 2500ms / error 8000ms / undo 4000ms (fake-timer boundary pins)', async () => {
    vi.useFakeTimers();
    render(<StatusBanner />);
    const bannerText = () => document.querySelector('.status-banner')?.textContent ?? null;
    // Plain (no undo, non-error): STATUS_MS 2500.
    act(() => { toast.success('Banner plain36'); });
    expect(bannerText()).toContain('Banner plain36');
    await act(async () => { await vi.advanceTimersByTimeAsync(2499); });
    expect(bannerText()).toContain('Banner plain36');
    await act(async () => { await vi.advanceTimersByTimeAsync(2); });
    expect(bannerText()).toBeNull();
    expect(useFeedback.getState().toasts).toEqual([]);
    // Round-41 #22 (slice93) PRIMITIVE-DEPS churn leg (round-53: the
    // banner is keyed by toast birth identity, so a same-object churn
    // must NOT re-arm: expiry still lands at the ORIGINAL t=2500).
    // A fresh-object clone is a new birth (successor) and re-arms by
    // design; churn with the identical entry object instead.
    act(() => { toast.success('Banner churn41'); });
    expect(bannerText()).toContain('Banner churn41');
    await act(async () => { await vi.advanceTimersByTimeAsync(2000); }); // t=2000 of 2500
    const churnSnapshot = useFeedback.getState().toasts[0];
    await act(async () => { useFeedback.setState({ toasts: [churnSnapshot] }); });
    expect(bannerText()).toContain('Banner churn41');
    await act(async () => { await vi.advanceTimersByTimeAsync(499); }); // t=2499: still up
    expect(bannerText()).toContain('Banner churn41');
    await act(async () => { await vi.advanceTimersByTimeAsync(2); }); // t=2501: ORIGINAL deadline
    expect(bannerText()).toBeNull();
    expect(useFeedback.getState().toasts).toEqual([]);
    // Error: TOAST_ERROR_MS 8000.
    act(() => { toast.error(new Error('boom36'), 'Banner error36'); });
    expect(bannerText()).toContain('Banner error36');
    expect(bannerText()).toContain('boom36');
    await act(async () => { await vi.advanceTimersByTimeAsync(7999); });
    expect(bannerText()).toContain('Banner error36');
    await act(async () => { await vi.advanceTimersByTimeAsync(2); });
    expect(bannerText()).toBeNull();
    expect(useFeedback.getState().toasts).toEqual([]);
    // Undo-bearing (info): TOAST_MS 4000 — expiry dismisses without running undo.
    const undo = vi.fn();
    act(() => { toast.info('Banner undo36', undo); });
    expect(bannerText()).toContain('Banner undo36');
    await act(async () => { await vi.advanceTimersByTimeAsync(3999); });
    expect(bannerText()).toContain('Banner undo36');
    await act(async () => { await vi.advanceTimersByTimeAsync(2); });
    expect(bannerText()).toBeNull();
    expect(useFeedback.getState().toasts).toEqual([]);
    expect(undo).not.toHaveBeenCalled();
  });

  it('round-37 #10: StatusBanner hover/focus PAUSE + grace — banner-only surface (expiry while hovered/focused re-checks after the 500ms grace, not a full STATUS_MS re-arm)', async () => {
    vi.useFakeTimers();
    render(<StatusBanner />);
    const bannerEl = () => document.querySelector('.status-banner') as HTMLElement | null;
    // Hover leg (plain banner, STATUS_MS 2500, grace 500 — grace-distinct
    // timing as in the toast leg: leave AT a grace re-check instant,
    // dismissal lands at the next grace deadline ≪ the full-rearm
    // deadline of 5000).
    act(() => { toast.success('Banner hover37'); });
    expect(bannerEl()?.textContent).toContain('Banner hover37');
    await act(async () => { await vi.advanceTimersByTimeAsync(1000); });
    fireEvent.mouseEnter(bannerEl()!);
    await act(async () => { await vi.advanceTimersByTimeAsync(1500); }); // 2500 expiry while hovered → grace re-arm (3000)
    expect(bannerEl()?.textContent).toContain('Banner hover37');
    await act(async () => { await vi.advanceTimersByTimeAsync(500); }); // 3000 grace re-check (hovered) → re-arm 3500
    fireEvent.mouseLeave(bannerEl()!); // leave AT the grace-check instant (3000)
    await act(async () => { await vi.advanceTimersByTimeAsync(499); }); // 3499: lingering to the grace deadline
    expect(bannerEl()?.textContent).toContain('Banner hover37');
    await act(async () => { await vi.advanceTimersByTimeAsync(2); }); // 3501: grace fires — BEFORE a full 2500 re-arm (5000)
    expect(bannerEl()).toBeNull();
    expect(useFeedback.getState().toasts).toEqual([]);
    // Focus leg (fresh banner; focus inside pauses independently).
    act(() => { toast.success('Banner focus37'); });
    const closeBtn = document.querySelector('.status-banner-close') as HTMLButtonElement;
    expect(closeBtn).toBeTruthy();
    await act(async () => { await vi.advanceTimersByTimeAsync(1000); });
    await act(async () => { closeBtn.focus(); });
    expect(document.activeElement).toBe(closeBtn);
    await act(async () => { await vi.advanceTimersByTimeAsync(1500); }); // expiry while focused → grace re-arm
    expect(bannerEl()?.textContent).toContain('Banner focus37');
    await act(async () => { await vi.advanceTimersByTimeAsync(500); }); // grace re-check (focused) → re-arm
    await act(async () => { closeBtn.blur(); }); // blur AT the grace-check instant
    await act(async () => { await vi.advanceTimersByTimeAsync(499); }); // lingering to the grace deadline
    expect(bannerEl()?.textContent).toContain('Banner focus37');
    await act(async () => { await vi.advanceTimersByTimeAsync(2); }); // grace fires ≪ full re-arm
    expect(bannerEl()).toBeNull();
    expect(useFeedback.getState().toasts).toEqual([]);
  });

  it('round-38 slice93 #1: StatusBanner Undo DIRECT clicks — success dismisses banner+store; failure keeps the undo toast (error banner supersedes, dismissing it resurfaces Undo) + retry succeeds; pending double-click single-runs', async () => {
    render(<StatusBanner />);
    const bannerEl = () => document.querySelector('.status-banner') as HTMLElement | null;
    const undoBtn = () => document.querySelector('.status-banner-undo') as HTMLButtonElement | null;
    const closeBtn = () => document.querySelector('.status-banner-close') as HTMLButtonElement | null;
    // Success leg: direct Undo click runs once and dismisses BOTH the
    // banner and its store entry (by id).
    const successUndo = vi.fn(async () => {});
    act(() => { toast.info('Banner undo success93', successUndo); });
    const successId = useFeedback.getState().toasts[0].id;
    expect(bannerEl()?.textContent).toContain('Banner undo success93');
    await act(async () => { fireEvent.click(undoBtn()!); });
    await act(async () => {});
    expect(successUndo).toHaveBeenCalledTimes(1);
    expect(bannerEl()).toBeNull();
    expect(useFeedback.getState().toasts.map((t) => t.id)).not.toContain(successId);
    expect(useFeedback.getState().toasts).toEqual([]);
    // Failure leg: Undo is FOCUSED before the click; the flight rejects —
    // the undo toast is KEPT in the store (retryable) behind the
    // Undo-failed error banner, focus lands on the successor banner's
    // Close, dismissing that error resurfaces the Undo banner, and the
    // retry succeeds (dismissing banner+store).
    let rejectUndo!: (err: Error) => void;
    const undoGate = new Promise<void>((_resolve, reject) => { rejectUndo = reject; });
    const flakyUndo = vi.fn()
      .mockImplementationOnce(() => undoGate)
      .mockResolvedValue(undefined);
    act(() => { toast.info('Banner undo failure93', flakyUndo); });
    const failureId = useFeedback.getState().toasts[0].id;
    expect(bannerEl()?.textContent).toContain('Banner undo failure93');
    await act(async () => { undoBtn()!.focus(); });
    expect(document.activeElement).toBe(undoBtn());
    await act(async () => { fireEvent.click(undoBtn()!); });
    expect(flakyUndo).toHaveBeenCalledTimes(1);
    await act(async () => { rejectUndo(new Error('banner undo exploded')); });
    await act(async () => {});
    // Kept (not dismissed on failure) + error banner supersedes.
    expect(useFeedback.getState().toasts.map((t) => t.id)).toContain(failureId);
    expect(bannerEl()?.textContent).toContain('Undo failed');
    expect(bannerEl()?.textContent).toContain('banner undo exploded');
    // Focused-failure recapture: focus lands on the successor banner's
    // Close (the focused Undo unmounted under supersession).
    await vi.waitFor(() => expect(document.activeElement).toBe(closeBtn()));
    // Dismiss the error banner → the kept Undo toast resurfaces.
    await act(async () => { fireEvent.click(closeBtn()!); });
    expect(bannerEl()?.textContent).toContain('Banner undo failure93');
    expect(useFeedback.getState().toasts.map((t) => t.id)).toEqual([failureId]);
    const retryBtn = undoBtn()!;
    expect(retryBtn.disabled).toBe(false);
    await act(async () => { fireEvent.click(retryBtn); });
    await act(async () => {});
    expect(flakyUndo).toHaveBeenCalledTimes(2);
    expect(bannerEl()).toBeNull();
    expect(useFeedback.getState().toasts).toEqual([]);
    // Pending leg: double-click while the flight is pending single-runs;
    // Undo AND Close are disabled mid-flight (slice93 #7 banner half).
    let releaseUndo!: () => void;
    const pendingGate = new Promise<void>((resolve) => { releaseUndo = resolve; });
    const pendingUndo = vi.fn(() => pendingGate);
    act(() => { toast.info('Banner undo pending93', pendingUndo); });
    const pendingId = useFeedback.getState().toasts[0].id;
    expect(bannerEl()?.textContent).toContain('Banner undo pending93');
    await act(async () => { fireEvent.click(undoBtn()!); });
    expect(pendingUndo).toHaveBeenCalledTimes(1);
    const pendingBtn = undoBtn()!;
    expect(pendingBtn.textContent).toContain('Undoing…');
    expect(pendingBtn.disabled).toBe(true);
    expect(closeBtn()!.disabled).toBe(true);
    await act(async () => { fireEvent.click(pendingBtn); });
    await act(async () => {});
    expect(pendingUndo).toHaveBeenCalledTimes(1); // second click did not re-run
    expect(bannerEl()?.textContent).toContain('Banner undo pending93'); // held during flight
    await act(async () => { releaseUndo(); });
    await act(async () => {});
    expect(pendingUndo).toHaveBeenCalledTimes(1);
    expect(bannerEl()).toBeNull();
    expect(useFeedback.getState().toasts.map((t) => t.id)).not.toContain(pendingId);
    expect(useFeedback.getState().toasts).toEqual([]);
  });

  it('round-40 #16: banner-undo failure refocus EACH-PATH isolation — (a) catch-rAF path alone (shown-effect path defeated), (b) shown-effect supersession path alone (rAF captured, not run)', async () => {
    render(<StatusBanner />);
    const bannerEl = () => document.querySelector('.status-banner') as HTMLElement | null;
    const undoBtn = () => document.querySelector('.status-banner-undo') as HTMLButtonElement | null;
    const closeBtn = () => document.querySelector('.status-banner-close') as HTMLButtonElement | null;
    const realRaf = globalThis.requestAnimationFrame;
    // ---- Leg (b) FIRST (cleaner ordering: rAF captured-not-run) ----
    // Path (b) = the shown-effect supersession refocus (runs in the
    // commit effect when the error banner replaces the undo banner,
    // from the stranded-<body> state). Path (a) = the catch's rAF
    // recapture. With rAF STUBBED to capture-not-run, (a) cannot focus
    // anything — if (b) is deleted, focus stays on <body> at the
    // synchronous post-flush assert and this leg fails. The captured
    // callback assert proves (a) WAS armed (marker), so the leg also
    // fails if (a) is deleted in its own right... no: (a)'s deletion is
    // pinned by Leg (a) below; here the capture proves (a) had its
    // chance and was withheld.
    {
      let rejectUndo!: (err: Error) => void;
      const gateB = new Promise<void>((_resolve, reject) => { rejectUndo = reject; });
      const flakyB = vi.fn(() => gateB);
      act(() => { toast.info('Banner path-b undo40', flakyB); });
      expect(bannerEl()?.textContent).toContain('Banner path-b undo40');
      await act(async () => { undoBtn()!.focus(); });
      expect(document.activeElement).toBe(undoBtn());
      let capturedRaf: FrameRequestCallback | null = null;
      globalThis.requestAnimationFrame = ((cb: FrameRequestCallback) => {
        capturedRaf = cb;
        return 1;
      }) as typeof globalThis.requestAnimationFrame;
      try {
        await act(async () => { fireEvent.click(undoBtn()!); });
        expect(flakyB).toHaveBeenCalledTimes(1);
        await act(async () => { rejectUndo(new Error('path-b exploded')); });
        await act(async () => {});
        expect(bannerEl()?.textContent).toContain('Undo failed');
        expect(capturedRaf).not.toBeNull(); // (a) armed but withheld by the stub
        // (b) alone focused the successor Close synchronously in the
        // supersession effect — (a) has not run (captured, not invoked).
        expect(document.activeElement).toBe(closeBtn());
      } finally {
        globalThis.requestAnimationFrame = realRaf;
      }
      // Cleanup: dismiss the error banner, then the resurfaced undo.
      await act(async () => { fireEvent.click(closeBtn()!); });
      expect(bannerEl()?.textContent).toContain('Banner path-b undo40');
      await act(async () => { fireEvent.click(closeBtn()!); });
      expect(bannerEl()).toBeNull();
      expect(useFeedback.getState().toasts).toEqual([]);
    }
    // ---- Leg (a): catch-rAF path alone ----
    // Path (b) is DEFEATED by parking focus on a surviving sentinel
    // OUTSIDE the slot at supersession-commit time ((b) only fires
    // from the stranded-<body> state), while the shared held-record is
    // restored by a synthetic focusin inside the slot ((a)'s gate).
    // After the flush we assert (b) did NOT focus (sentinel still
    // active — marker), blur the sentinel to <body>, then invoke the
    // captured rAF: only (a) can land focus on the successor Close.
    {
      let rejectUndo!: (err: Error) => void;
      const gateA = new Promise<void>((_resolve, reject) => { rejectUndo = reject; });
      const flakyA = vi.fn(() => gateA);
      act(() => { toast.info('Banner path-a undo40', flakyA); });
      expect(bannerEl()?.textContent).toContain('Banner path-a undo40');
      await act(async () => { undoBtn()!.focus(); });
      expect(document.activeElement).toBe(undoBtn());
      let capturedRaf: FrameRequestCallback | null = null;
      globalThis.requestAnimationFrame = ((cb: FrameRequestCallback) => {
        capturedRaf = cb;
        return 1;
      }) as typeof globalThis.requestAnimationFrame;
      const sentinel = document.createElement('button');
      sentinel.textContent = 'sentinel40';
      document.body.appendChild(sentinel);
      try {
        await act(async () => { fireEvent.click(undoBtn()!); });
        expect(flakyA).toHaveBeenCalledTimes(1);
        // DURING the flight: focus a surviving outside sentinel (the
        // real focusin clears the held-record), then restore the
        // held-record with a synthetic focusin targeted INSIDE the
        // slot — (a)'s gate re-arms while activeElement stays sentinel.
        await act(async () => { sentinel.focus(); });
        expect(document.activeElement).toBe(sentinel);
        undoBtn()!.dispatchEvent(new FocusEvent('focusin', { bubbles: true }));
        expect(document.activeElement).toBe(sentinel);
        await act(async () => { rejectUndo(new Error('path-a exploded')); });
        await act(async () => {});
        expect(bannerEl()?.textContent).toContain('Undo failed');
        // Marker: (b) did NOT focus (commit-time activeElement was the
        // sentinel, not <body>) and (a) is captured-not-run.
        expect(document.activeElement).toBe(sentinel);
        expect(capturedRaf).not.toBeNull();
        // Now strand focus on <body> and run (a) alone.
        await act(async () => { sentinel.blur(); });
        expect(document.activeElement).toBe(document.body);
        capturedRaf!(performance.now());
        expect(document.activeElement).toBe(closeBtn());
      } finally {
        globalThis.requestAnimationFrame = realRaf;
        sentinel.remove();
      }
      await act(async () => { fireEvent.click(closeBtn()!); });
      expect(bannerEl()?.textContent).toContain('Banner path-a undo40');
      await act(async () => { fireEvent.click(closeBtn()!); });
      expect(bannerEl()).toBeNull();
      expect(useFeedback.getState().toasts).toEqual([]);
    }
  });

  it('round-38 slice93 #4: StatusBanner OVERLAP twin — blur while HOVERED stays paused, mouseLeave while FOCUSED stays paused (independent pause refs, grace-chain timing)', async () => {
    vi.useFakeTimers();
    render(<StatusBanner />);
    const bannerEl = () => document.querySelector('.status-banner') as HTMLElement | null;
    // Leg A — blur while hovered: focus releases first, hover alone must
    // keep the banner paused through the next grace re-check; only the
    // later mouseLeave releases it (dismissed at the following re-check).
    act(() => { toast.success('Banner overlap A93'); });
    const closeA = document.querySelector('.status-banner-close') as HTMLButtonElement;
    await act(async () => { await vi.advanceTimersByTimeAsync(1000); });
    fireEvent.mouseEnter(bannerEl()!);
    await act(async () => { closeA.focus(); });
    expect(document.activeElement).toBe(closeA);
    await act(async () => { await vi.advanceTimersByTimeAsync(1500); }); // 2500 expiry, both held → grace (3000)
    expect(bannerEl()?.textContent).toContain('Banner overlap A93');
    await act(async () => { await vi.advanceTimersByTimeAsync(500); }); // 3000 re-check (both) → re-arm 3500
    await act(async () => { closeA.blur(); }); // focus OFF, hover still ON
    await act(async () => { await vi.advanceTimersByTimeAsync(501); }); // 3501: re-check fired HOVER-ONLY → still paused
    expect(bannerEl()?.textContent).toContain('Banner overlap A93');
    await act(async () => { await vi.advanceTimersByTimeAsync(99); }); // 3600
    fireEvent.mouseLeave(bannerEl()!); // hover OFF too
    await act(async () => { await vi.advanceTimersByTimeAsync(399); }); // 3999: lingering to the 4000 re-check
    expect(bannerEl()?.textContent).toContain('Banner overlap A93');
    await act(async () => { await vi.advanceTimersByTimeAsync(2); }); // 4001: dismissed
    expect(bannerEl()).toBeNull();
    expect(useFeedback.getState().toasts).toEqual([]);
    // Leg B — mouseLeave while focused (banner twin of the toast
    // overlap leg): hover releases first, focus alone keeps it paused.
    act(() => { toast.success('Banner overlap B93'); });
    const closeB = document.querySelector('.status-banner-close') as HTMLButtonElement;
    await act(async () => { await vi.advanceTimersByTimeAsync(1000); });
    fireEvent.mouseEnter(bannerEl()!);
    await act(async () => { closeB.focus(); });
    expect(document.activeElement).toBe(closeB);
    await act(async () => { await vi.advanceTimersByTimeAsync(1500); }); // expiry, both held → grace
    expect(bannerEl()?.textContent).toContain('Banner overlap B93');
    await act(async () => { await vi.advanceTimersByTimeAsync(500); }); // re-check (both) → re-arm
    fireEvent.mouseLeave(bannerEl()!); // hover OFF, focus still ON
    await act(async () => { await vi.advanceTimersByTimeAsync(501); }); // re-check fired FOCUS-ONLY → still paused
    expect(bannerEl()?.textContent).toContain('Banner overlap B93');
    await act(async () => { await vi.advanceTimersByTimeAsync(99); });
    await act(async () => { closeB.blur(); }); // focus OFF too
    await act(async () => { await vi.advanceTimersByTimeAsync(399); }); // lingering to the next re-check
    expect(bannerEl()?.textContent).toContain('Banner overlap B93');
    await act(async () => { await vi.advanceTimersByTimeAsync(2); }); // dismissed
    expect(bannerEl()).toBeNull();
    expect(useFeedback.getState().toasts).toEqual([]);
  });

  it('sets how often photos change from Photography', async () => {
    await openApp();
    await goto('Photography', /^Ian Truong Photography$/);
    const rotationBefore = useAppStore.getState().settings!.rotationIntervalSeconds;
    try {
      await waitFor(() => expect((screen.getByRole('combobox', { name: 'Change photo every' }) as HTMLButtonElement).disabled).toBe(false), { timeout: 5000 });
      const picker = screen.getByRole('combobox', { name: 'Change photo every' });
      fireEvent.click(picker);
      await act(async () => { fireEvent.click(screen.getByRole('option', { name: '5 min' })); });
      expect(useAppStore.getState().settings!.rotationIntervalSeconds).toBe(300);
      // Backend leg: local-only would pass if the save never reached the
      // backend — read the persisted settings back.
      await waitFor(async () => {
        const saved = await invoke<{ rotationIntervalSeconds: number }>('settings_get');
        expect(saved.rotationIntervalSeconds).toBe(300);
      });
    } finally {
      await act(async () => { await useAppStore.getState().updateSettings({ rotationIntervalSeconds: rotationBefore }); });
      // Round-42 #92: VERIFY the rotation restore landed backend-side
      // (settings_get) — no swallowing catch on the restore/verify.
      await vi.waitFor(async () => {
        const saved = await invoke<{ rotationIntervalSeconds: number }>('settings_get');
        expect(saved.rotationIntervalSeconds).toBe(rotationBefore);
      });
    }
  });

  it('offers photo intervals of 5 minutes or more while playlists keep shorter ones', async () => {
    await openApp();
    await goto('Photography', /^Ian Truong Photography$/);
    fireEvent.click(screen.getByRole('combobox', { name: 'Change photo every' }));
    const options = screen.getAllByRole('option').map((o) => o.textContent);
    expect(options).toContain('5 min');
    expect(options).toContain('Never (manual only)');
    expect(options).not.toContain('1 min');
    fireEvent.keyDown(document.activeElement ?? document.body, { key: 'Escape' });
    const { PHOTO_ROTATION_INTERVALS, ROTATION_INTERVALS } = await import('../src/lib/format');
    expect(ROTATION_INTERVALS.some((r) => r.seconds === 60)).toBe(true);
    expect(PHOTO_ROTATION_INTERVALS.every((r) => r.seconds === 0 || r.seconds >= 300)).toBe(true);
  });

  it('offers the short rotation intervals in the playlist editor', async () => {
    await openApp();
    await goto('Playlists', /^Playlists$/);
    let createdId: string | undefined;
    // Capture the created id from the SAVE action's RETURNED playlist (the
    // same returned-id discipline as the playlist-form test below), not by
    // finding a playlist named 'New playlist' afterwards: names are not
    // unique, so a name find could latch onto a pre-existing playlist (and
    // leak/delete the wrong one) in the shared backend.
    const realSavePlaylist = useAppStore.getState().savePlaylist;
    useAppStore.setState({
      savePlaylist: async (playlist) => {
        const savedPlaylist = await realSavePlaylist(playlist);
        createdId = savedPlaylist.playlistId;
        return savedPlaylist;
      },
    });
    try {
      await act(async () => { fireEvent.click(await screen.findByRole('button', { name: /New playlist|Create your first playlist/ }, { timeout: 10000 })); });
      const interval = await screen.findByRole('combobox', { name: 'Change every' }, { timeout: 10000 });
      fireEvent.click(interval);
      const options = screen.getAllByRole('option').map((o) => o.textContent);
      // Literal labels the editor must offer (including 1 min), unlike the
      // Photography picker tested above — not the imported constant itself.
      expect(options).toEqual(['1 min', '5 min', '15 min', '30 min', '1 hour', '4 hours', '12 hours', '24 hours', 'Never (manual only)']);
      await act(async () => { fireEvent.click(screen.getByRole('option', { name: '1 min' })); });
      expect(interval.textContent).toBe('1 min');
      // Saving the playlist persists the chosen interval as seconds.
      // createdId was captured from the returned save above (before any
      // assertion below can throw) — otherwise finally has no id to delete.
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Save playlist' })); });
      expect(createdId).toBeTruthy();
      await waitFor(() => expect(useAppStore.getState().playlists.some((p) => p.playlistId === createdId)).toBe(true));
      const created = useAppStore.getState().playlists.find((p) => p.playlistId === createdId)!;
      expect(created.intervalSeconds).toBe(60);
    } finally {
      // Round-42 #92: playlist finally cleanup in the own-try pattern —
      // the mounted-app setState is wrapped in act, and each cleanup op
      // gets its own try so a throwing restore/delete cannot mask the
      // original failure or skip the remaining cleanup.
      try { await act(async () => { useAppStore.setState({ savePlaylist: realSavePlaylist }); }); } catch { /* keep cleaning up */ }
      // The created playlist is removed from the shared backend even when an
      // assertion above failed.
      if (createdId) {
        try { await act(async () => { await useAppStore.getState().deletePlaylist(createdId!); }); } catch { /* keep cleaning up */ }
        // Round-43 #92: VERIFY the cleanup delete landed backend-side —
        // playlist_list must no longer carry the created row.
        const listed = await invoke<Array<{ playlistId: string }>>('playlist_list');
        expect(listed.some((p) => p.playlistId === createdId)).toBe(false);
        // Round-54 #92: LOCAL absence too — the cleanup delete must also
        // land in the local store (backend absence alone leaves a ghost row).
        expect(useAppStore.getState().playlists.map((p) => p.playlistId)).not.toContain(createdId);
      }
    }
  }, 15000);

  it('downloads 48 new photos a day by default and keeps Unlimited as a choice', async () => {
    await openApp();
    await goto('Photography', /^Ian Truong Photography$/);
    // Capture whatever the shared backend holds now (not a hardcoded 48):
    // the finally below restores exactly that, even if an assertion fails
    // while Unlimited (0) is the stored value.
    const downloadsPerDayBefore = useAppStore.getState().settings!.photoDownloadsPerDay;
    try {
      // The New photos picker is disabled while a refill is in flight
      // (isRefilling): wait for ENABLED before clicking, or the click is
      // a silent no-op in subset/shuffle runs that race a refill.
      await waitFor(() => expect((screen.getByRole('combobox', { name: 'New photos' }) as HTMLButtonElement).disabled).toBe(false), { timeout: 5000 });
      const picker = screen.getByRole('combobox', { name: 'New photos' });
      expect(picker.textContent).toContain('48 a day');
      expect(screen.getByText(/Full-resolution originals are on iantruongphotography\.com/)).toBeTruthy();
      fireEvent.click(picker);
      await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Unlimited' })); });
      expect(useAppStore.getState().settings!.photoDownloadsPerDay).toBe(0);
      await waitFor(async () => {
        const saved = await invoke<{ photoDownloadsPerDay: number }>('settings_get');
        expect(saved.photoDownloadsPerDay).toBe(0);
      });
      expect(screen.getByText(/Unlimited uses more of the photographer’s bandwidth/)).toBeTruthy();
      await waitFor(() => expect((screen.getByRole('combobox', { name: 'New photos' }) as HTMLButtonElement).disabled).toBe(false), { timeout: 5000 });
      fireEvent.click(screen.getByRole('combobox', { name: 'New photos' }));
      await act(async () => { fireEvent.click(screen.getByRole('option', { name: '48 a day' })); });
      expect(useAppStore.getState().settings!.photoDownloadsPerDay).toBe(48);
      await waitFor(async () => {
        const saved = await invoke<{ photoDownloadsPerDay: number }>('settings_get');
        expect(saved.photoDownloadsPerDay).toBe(48);
      });
    } finally {
      // Round-47 #92: restore VERIFIED via settings_get.
      await act(async () => { await useAppStore.getState().updateSettings({ photoDownloadsPerDay: downloadsPerDayBefore }); });
      const restored = await invoke<{ photoDownloadsPerDay: unknown }>('settings_get');
      expect(restored.photoDownloadsPerDay).toBe(downloadsPerDayBefore);
    }
  });
});

describe('playlist form', () => {
  it('picks wallpapers from picture tiles and saves an own transition', async () => {
    await openApp();
    await goto('Playlists', /^Playlists$/);
    let createdId: string | undefined;
    // Capture the created id from the SAVE INVOKE's returned playlist (the
    // store action the form calls), not by finding a playlist named
    // 'New playlist' in the list afterwards: names are not unique, so a
    // name find could latch onto a pre-existing playlist and delete the
    // wrong one (leaking the actually-created one into the shared backend).
    const realSavePlaylist = useAppStore.getState().savePlaylist;
    useAppStore.setState({
      savePlaylist: async (playlist) => {
        const savedPlaylist = await realSavePlaylist(playlist);
        createdId = savedPlaylist.playlistId;
        return savedPlaylist;
      },
    });
    try {
      await act(async () => { fireEvent.click(await screen.findByRole('button', { name: /New playlist|Create your first playlist/ }, { timeout: 10000 })); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Wallpapers' })); });
      const picks = within(screen.getByRole('group', { name: 'Wallpapers in this playlist' }));
      const first = picks.getAllByRole('button')[0];
      await act(async () => { fireEvent.click(first); });
      expect(first.getAttribute('aria-pressed')).toBe('true');
      fireEvent.click(screen.getByRole('combobox', { name: 'Playlist transition' }));
      await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Crossfade' })); });
      expect(screen.getByRole('combobox', { name: 'Playlist effect length' })).toBeTruthy();
      const before = useAppStore.getState().playlists.length;
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Save playlist' })); });
      // createdId was captured from the returned save invoke above (before
      // any assertion below can throw) — otherwise finally has no id to
      // delete and the created playlist leaks into the shared backend.
      expect(createdId).toBeTruthy();
      const saved = useAppStore.getState().playlists;
      expect(saved.length).toBe(before + 1);
      const created = saved.find((p) => p.playlistId === createdId)!;
      expect(created).toBeTruthy();
      // Round-50 #92: EXACT persisted row — id is the save-returned id,
      // mode is the Wallpapers-chip workshop_only, transition crossfade.
      expect(created.playlistId).toBe(createdId);
      expect(created.mode).toBe('workshop_only');
      expect(created.transition?.type).toBe('crossfade');
      expect(created.items.some((i) => i.kind === 'workshop')).toBe(true);
      const listedCreated = (await invoke<Array<{ playlistId: string; mode: string; transition?: { type: string } }>>('playlist_list'))
        .find((p) => p.playlistId === createdId);
      expect(listedCreated?.playlistId).toBe(createdId);
      expect(listedCreated?.mode).toBe('workshop_only');
      expect(listedCreated?.transition?.type).toBe('crossfade');
    } finally {
      // Round-42 #92: own-try cleanup pattern (twin of the rotation
      // playlist leg) — mounted setState wrapped in act, each op guarded.
      try { await act(async () => { useAppStore.setState({ savePlaylist: realSavePlaylist }); }); } catch { /* keep cleaning up */ }
      if (createdId) {
        try { await act(async () => { await useAppStore.getState().deletePlaylist(createdId!); }); } catch { /* keep cleaning up */ }
        // Round-43 #92: VERIFY the cleanup delete landed backend-side —
        // playlist_list must no longer carry the created row.
        const listed = await invoke<Array<{ playlistId: string }>>('playlist_list');
        expect(listed.some((p) => p.playlistId === createdId)).toBe(false);
        // Round-54 #92: LOCAL absence too — the cleanup delete must also
        // land in the local store (backend absence alone leaves a ghost row).
        expect(useAppStore.getState().playlists.map((p) => p.playlistId)).not.toContain(createdId);
      }
    }
  }, 15000);

  it('sets the photo transition from Photography', async () => {
    await openApp();
    await goto('Photography', /^Ian Truong Photography$/);
    const transitionBefore = useAppStore.getState().settings!.transitionType;
    try {
      fireEvent.click(screen.getByRole('combobox', { name: 'Photo transition' }));
      await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Blur dissolve' })); });
      expect(useAppStore.getState().settings!.transitionType).toBe('blur_dissolve');
      await waitFor(async () => {
        const saved = await invoke<{ transitionType: string }>('settings_get');
        expect(saved.transitionType).toBe('blur_dissolve');
      });
    } finally {
      // Round-47 #92: restore VERIFIED via settings_get.
      await act(async () => { await useAppStore.getState().updateSettings({ transitionType: transitionBefore }); });
      const restored = await invoke<{ transitionType: unknown }>('settings_get');
      expect(restored.transitionType).toBe(transitionBefore);
    }
  });
});

describe('round-42 dialog-cancel + double-click legs (slice 92)', () => {
  const internalsOf = () => (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;

  it('dialog CANCEL on export: plugin:dialog|save invoked, Save backup DISABLED while the dialog is gated, enabled after cancel, no backup_export', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    const realInvoke = internalsOf().invoke;
    let releaseDialog!: (v: string | null) => void;
    const dialogGate = new Promise<string | null>((resolve) => { releaseDialog = resolve; });
    const invokeSpy = vi.spyOn(internalsOf(), 'invoke').mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'plugin:dialog|save') return dialogGate; // gated: dialog stays open
      return realInvoke(cmd, args);
    });
    try {
      const saveBtn = screen.getByRole('button', { name: /Save backup/ }) as HTMLButtonElement;
      expect(saveBtn.disabled).toBe(false); // baseline: enabled before the click
      await act(async () => { fireEvent.click(saveBtn); });
      // Non-vacuous: the save dialog really was invoked...
      await waitFor(() => expect(invokeSpy.mock.calls.some(([cmd]) => cmd === 'plugin:dialog|save')).toBe(true));
      // ...and while it is gated open, the button is DISABLED (busy held;
      // its label flips to the busy form 'Saving backup…').
      expect((screen.getByRole('button', { name: /Saving backup/ }) as HTMLButtonElement).disabled).toBe(true);
      expect((screen.getByRole('button', { name: /Restore from backup/ }) as HTMLButtonElement).disabled).toBe(true);
      // Cancel the dialog (null): busy releases, nothing is exported.
      await act(async () => { releaseDialog(null); });
      await waitFor(() => expect((screen.getByRole('button', { name: /Save backup/ }) as HTMLButtonElement).disabled).toBe(false));
      expect(invokeSpy.mock.calls.filter(([cmd]) => cmd === 'plugin:dialog|save')).toHaveLength(1);
      expect(invokeSpy.mock.calls.some(([cmd]) => cmd === 'backup_export')).toBe(false);
      expect(screen.queryByText('Backup saved')).toBeNull();
      expect(useFeedback.getState().toasts).toEqual([]);
    } finally {
      // Round-47 #92: RELEASE the dialog gate first — a failed assert
      // above must not strand the gated dialog (busy held) into later
      // tests; resolving an already-released gate is a no-op.
      // Round-48 #92: await the busy RELEASE settle in the finally too
      // (the gated flow must finish clearing before teardown), and
      // restore the spy in its own try.
      try { await act(async () => { releaseDialog(null); }); } catch { /* keep cleaning up */ }
      try {
        await vi.waitFor(() => expect((screen.queryByRole('button', { name: /Save backup/ }) as HTMLButtonElement | null)?.disabled).toBe(false));
      } catch { /* settle best-effort: the release above already fired */ }
      try { invokeSpy.mockRestore(); } catch { /* keep cleaning up */ }
      // Round-56 #92: invoke identity verified LAST.
      expect(internalsOf().invoke).toBe(realInvoke);
    }
  });

  it('dialog CANCEL on import: plugin:dialog|open invoked, Restore DISABLED while gated, enabled after cancel, no confirm, no backup_import', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    const realInvoke = internalsOf().invoke;
    let releaseDialog!: (v: string | null) => void;
    const dialogGate = new Promise<string | null>((resolve) => { releaseDialog = resolve; });
    const invokeSpy = vi.spyOn(internalsOf(), 'invoke').mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'plugin:dialog|open') return dialogGate;
      return realInvoke(cmd, args);
    });
    try {
      const restoreBtn = screen.getByRole('button', { name: /Restore from backup/ }) as HTMLButtonElement;
      expect(restoreBtn.disabled).toBe(false);
      await act(async () => { fireEvent.click(restoreBtn); });
      await waitFor(() => expect(invokeSpy.mock.calls.some(([cmd]) => cmd === 'plugin:dialog|open')).toBe(true));
      // Both backup buttons are held disabled while the dialog is open
      // (the import button's label flips to the busy form 'Restoring…').
      expect((screen.getByRole('button', { name: /Restoring/ }) as HTMLButtonElement).disabled).toBe(true);
      expect((screen.getByRole('button', { name: /Save backup/ }) as HTMLButtonElement).disabled).toBe(true);
      await act(async () => { releaseDialog(null); });
      await waitFor(() => expect((screen.getByRole('button', { name: /Restore from backup/ }) as HTMLButtonElement).disabled).toBe(false));
      expect(invokeSpy.mock.calls.filter(([cmd]) => cmd === 'plugin:dialog|open')).toHaveLength(1);
      expect(screen.queryByRole('alertdialog')).toBeNull();
      expect(invokeSpy.mock.calls.some(([cmd]) => cmd === 'backup_import')).toBe(false);
      expect(useFeedback.getState().toasts).toEqual([]);
    } finally {
      // Round-47 #92: RELEASE the dialog gate first (export twin above).
      // Round-48 #92: await the busy-release settle + own-try spy restore.
      try { await act(async () => { releaseDialog(null); }); } catch { /* keep cleaning up */ }
      try {
        await vi.waitFor(() => expect((screen.queryByRole('button', { name: /Restore from backup/ }) as HTMLButtonElement | null)?.disabled).toBe(false));
      } catch { /* settle best-effort: the release above already fired */ }
      try { invokeSpy.mockRestore(); } catch { /* keep cleaning up */ }
      // Round-56 #92: invoke identity verified LAST.
      expect(internalsOf().invoke).toBe(realInvoke);
    }
  });

  it('double-click same-task detail<2: second landing in the SAME task (detail 1) on the successor confirm is BLOCKED; a deliberate detail-1 answer after a task boundary lands', async () => {
    render(<FeedbackHost />);
    let nowMs = 2_000_000;
    const dateSpy = vi.spyOn(Date, 'now').mockImplementation(() => nowMs);
    try {
      let first!: Promise<boolean>;
      let second!: Promise<boolean>;
      act(() => { first = confirmAction('SameTask first42?', 'Yes same42'); });
      act(() => { second = confirmAction('SameTask successor42?', 'Yes successor42', 'Successor body42'); });
      let secondSettled: boolean | null = null;
      void second.then((v) => { secondSettled = v; });
      const dialog1 = screen.getByRole('alertdialog', { name: 'SameTask first42?' });
      // BOTH clicks in ONE synchronous task (no await/microtask between —
      // deliberately NOT wrapped in an outer async act, which would defer
      // the successor render past the second click): click 1 (detail 1)
      // answers #1 and promotes the successor; click 2 (also detail 1 —
      // no double-click evidence in `detail`) lands on the successor in
      // the same task, so the guard must block it.
      fireEvent.click(within(dialog1).getByRole('button', { name: 'Yes same42' }), { detail: 1 });
      const dialog2 = screen.getByRole('alertdialog', { name: 'SameTask successor42?' });
      fireEvent.click(within(dialog2).getByRole('button', { name: 'Yes successor42' }), { detail: 1 });
      expect(await first).toBe(true);
      await act(async () => {});
      expect(secondSettled).toBeNull();
      expect(screen.getByRole('alertdialog', { name: 'SameTask successor42?' })).toBeTruthy();
      // A deliberate detail-1 answer after the task boundary (and past the
      // window) LANDS — the guard is evidence-gated, not a freeze.
      nowMs += 700;
      await act(async () => { fireEvent.click(within(screen.getByRole('alertdialog', { name: 'SameTask successor42?' })).getByRole('button', { name: 'Yes successor42' }), { detail: 1 }); });
      expect(await second).toBe(true);
      expect(screen.queryByRole('alertdialog')).toBeNull();
    } finally {
      dateSpy.mockRestore();
    }
  });

  it('trust twin detail>=2 successor: second landing (detail 2) on the successor trust prompt within the window is BLOCKED (prompt unanswered); a deliberate detail-1 answer after the window lands', async () => {
    render(<FeedbackHost />);
    let nowMs = 3_000_000;
    const dateSpy = vi.spyOn(Date, 'now').mockImplementation(() => nowMs);
    const seedTrust = async (suffix: string) => {
      const trustId = `workshop:trust-guard42-${suffix}`;
      await act(async () => {
        useAppStore.setState({
          wallpapers: [{ wallpaperId: trustId, title: `Guard Trust42 ${suffix}`, type: 'application', userProperties: {}, adjustments: {} } as never],
          pendingUntrustedApplication: {
            wallpaperId: trustId, monitorId: 'DISPLAY-1',
            source: { kind: 'workshop', wallpaperId: trustId },
            fingerprint: `fp-guard42-${suffix}`, expectedFingerprint: `fp-guard42-${suffix}`,
          } as never,
        });
      });
      return trustId;
    };
    try {
      const idA = await seedTrust('A');
      const dialogA = await screen.findByRole('alertdialog', { name: /Run “Guard Trust42 A”\?/ });
      // Answer #1 (detail 1): dismiss A — its slot clears.
      await act(async () => { fireEvent.click(within(dialogA).getByRole('button', { name: 'Cancel' }), { detail: 1 }); });
      await waitFor(() => expect(useAppStore.getState().pendingUntrustedApplication).toBeNull());
      expect(idA).toBeTruthy();
      // Successor prompt B promotes into the slot.
      const idB = await seedTrust('B');
      const dialogB = await screen.findByRole('alertdialog', { name: /Run “Guard Trust42 B”\?/ });
      expect(useAppStore.getState().pendingUntrustedApplication?.wallpaperId).toBe(idB);
      // Second landing of the same physical double-click (detail>=2) at
      // T+300 — inside the guard window: BLOCKED. B stays visible and
      // unanswered (slot intact, no trust recorded for B).
      nowMs += 300;
      await act(async () => { fireEvent.click(within(dialogB).getByRole('button', { name: 'Trust and run' }), { detail: 2 }); });
      await act(async () => {});
      expect(screen.getByRole('alertdialog', { name: /Run “Guard Trust42 B”\?/ })).toBeTruthy();
      expect(useAppStore.getState().pendingUntrustedApplication?.wallpaperId).toBe(idB);
      // Deliberate detail-1 answer past the window (anchor refreshed by
      // the blocked attempt): LANDS — Cancel dismisses B.
      nowMs += 700;
      await act(async () => { fireEvent.click(within(dialogB).getByRole('button', { name: 'Cancel' }), { detail: 1 }); });
      await waitFor(() => expect(useAppStore.getState().pendingUntrustedApplication).toBeNull());
      expect(screen.queryByRole('alertdialog')).toBeNull();
    } finally {
      dateSpy.mockRestore();
    }
  });
});

describe('round-43 #96 FPS/battery controls disabled mid-save', () => {
  const internalsOf = () => (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;

  it('a gated settings save disables the FPS and battery segmented controls mid-flight; release re-enables and the fps value lands backend-side', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    const fpsBefore = useAppStore.getState().settings!.fpsCap;
    const [otherFps, otherFpsLabel] = fpsBefore === 120 ? [60, 'Smooth (60)'] as const : [120, 'Very smooth (120)'] as const;
    const realInvoke = internalsOf().invoke;
    let releaseUpdate!: () => void;
    const updateGate = new Promise<void>((resolve) => { releaseUpdate = resolve; });
    let gated = false;
    const invokeSpy = vi.spyOn(internalsOf(), 'invoke').mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'settings_update' && gated) await updateGate;
      return realInvoke(cmd, args);
    });
    const updates = () => invokeSpy.mock.calls.filter(([cmd]) => cmd === 'settings_update').length;
    try {
      gated = true;
      const updatesBefore = updates();
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: otherFpsLabel })); });
      // Mid-save: the save counter is held, so BOTH segmented controls
      // (FPS + battery) are disabled — a click on either must not queue
      // a competing write.
      await waitFor(() => expect(getSettingsBusyState().savingCount).toBeGreaterThan(0));
      expect((screen.getByRole('button', { name: otherFpsLabel }) as HTMLButtonElement).disabled).toBe(true);
      expect((screen.getByRole('button', { name: 'Keep playing' }) as HTMLButtonElement).disabled).toBe(true);
      expect((screen.getByRole('button', { name: 'Freeze the picture' }) as HTMLButtonElement).disabled).toBe(true);
      const duringUpdates = updates();
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Keep playing' })); });
      await act(async () => {});
      expect(updates()).toBe(duringUpdates);
      gated = false;
      await act(async () => { releaseUpdate(); });
      // Settled: counter released, controls live, value landed.
      await vi.waitFor(() => expect(getSettingsBusyState().savingCount).toBe(0));
      expect((screen.getByRole('button', { name: otherFpsLabel }) as HTMLButtonElement).disabled).toBe(false);
      expect((screen.getByRole('button', { name: 'Keep playing' }) as HTMLButtonElement).disabled).toBe(false);
      const saved = await invoke<{ fpsCap: unknown }>('settings_get');
      expect(saved.fpsCap).toBe(otherFps);
      expect(updates()).toBe(updatesBefore + 1);
    } finally {
      // Round-49 #92: each restore in its OWN try, in restore order —
      // release the gate FIRST (so the held save can settle), then the
      // invoke spy, then the settings value; a throwing step must not
      // skip the later restores. The backend VERIFY below stays outside
      // every catch so a failed restore fails loudly.
      gated = false;
      try { await act(async () => { releaseUpdate(); }); } catch { /* keep restoring */ }
      try { invokeSpy.mockRestore(); } catch { /* keep restoring */ }
      // Round-50 #92: invoke identity captured, NOT asserted here — the
      // settings restore + backend verify below are remaining cleanup
      // that a throwing expect would skip. Verified at the very end.
      const invokeRestoredIdentityOk = internalsOf().invoke === realInvoke;
      try { await act(async () => { await useAppStore.getState().updateSettings({ fpsCap: fpsBefore }); }); } catch { /* the verify below judges */ }
      const restored = await invoke<{ fpsCap: unknown }>('settings_get');
      expect(restored.fpsCap).toBe(fpsBefore);
      expect(invokeRestoredIdentityOk).toBe(true);
    }
  });
});

describe('round-50 #92 flight-record legs', () => {
  it('RETRY-during-cancel flight RECORDS: retry begin registers inFlight + ownerGen==flightGen; a cancel begun during the retry SHARES the record (no new generation, owner unchanged) and its found-settle clears only the Cancelling mark; the retry settle ends the flight (inFlight removed, ownerGen deleted, generation retained)', async () => {
    await openApp();
    await goto('Workshop', /^Workshop$/);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Installed' })); });
    const ID = '65432150';
    let rejectRetry!: (error: Error) => void;
    const retryGate = new Promise<void>((_resolve, reject) => { rejectRetry = reject; });
    const retryStub = vi.fn(async () => { await retryGate; });
    const cancelStub = vi.fn(async () => true);
    const realDownload = useAppStore.getState().downloadWorkshopItem;
    const realCancel = useAppStore.getState().cancelWorkshopDownload;
    await act(async () => {
      useAppStore.setState({
        downloadWorkshopItem: retryStub as never,
        cancelWorkshopDownload: cancelStub as never,
        downloadsById: { [ID]: { workshopId: ID, title: 'Record Peaks50', progressPercent: 30, state: 'error', error: 'Disk full' } },
      });
    });
    try {
      const card = (await screen.findByText('Record Peaks50')).closest('.download-card')! as HTMLElement;
      const withinCard = within(card);
      await act(async () => { fireEvent.click(withinCard.getByRole('button', { name: 'Retry download: Record Peaks50' })); });
      expect(retryStub).toHaveBeenCalledTimes(1);
      const retryGen = sharedDownloadFlightGen.get(ID);
      expect(sharedDownloadInFlight.has(ID)).toBe(true);
      expect(retryGen).toBeGreaterThan(0);
      expect(sharedDownloadRetryOwnerGen.get(ID)).toBe(retryGen);
      expect(sharedDownloadDismissHandledGen.get(ID)).toBeUndefined();
      expect(isDownloadRetrying(ID)).toBe(true);
      // Progress swaps the card to downloading; cancel DURING the retry.
      await act(async () => {
        useAppStore.setState((s) => ({
          downloadsById: { ...s.downloadsById, [ID]: { ...s.downloadsById[ID], state: 'downloading', error: undefined } },
        }));
      });
      await act(async () => { fireEvent.click(withinCard.getByRole('button', { name: 'Cancel download: Record Peaks50' })); });
      await act(async () => {});
      await act(async () => {});
      expect(cancelStub).toHaveBeenCalledTimes(1);
      // Shared record untouched by the cancel begin: same generation
      // (no fresh begin), same owner, still in flight; the found-settle
      // cleared only its own Cancelling mark.
      expect(sharedDownloadFlightGen.get(ID)).toBe(retryGen);
      expect(sharedDownloadRetryOwnerGen.get(ID)).toBe(retryGen);
      expect(sharedDownloadInFlight.has(ID)).toBe(true);
      expect(isDownloadCancelling(ID)).toBe(false);
      expect(isDownloadRetrying(ID)).toBe(true);
      // Retry settle ends the shared flight + owner record.
      rejectRetry(new Error('retry record exploded50'));
      await act(async () => {});
      await act(async () => {});
      expect(isDownloadRetrying(ID)).toBe(false);
      expect(sharedDownloadInFlight.has(ID)).toBe(false);
      expect(sharedDownloadRetryOwnerGen.get(ID)).toBeUndefined();
      expect(sharedDownloadFlightGen.get(ID)).toBe(retryGen);
    } finally {
      // Round-52 #92: release the retry gate in the finally — an assert
      // failure above must never strand the gated retry flight (its
      // settle would leak into later legs). Rejecting an already-
      // settled gate is a no-op.
      try { rejectRetry(new Error('retry gate released52')); } catch { /* keep restoring */ }
      try { await act(async () => {}); } catch { /* keep restoring */ }
      // Round-53 #92: DOUBLE-act flush — the reject -> stub-throw -> view
      // settle chain needs two act turns to land before the restore below.
      try { await act(async () => {}); } catch { /* keep restoring */ }
      try { await act(async () => { useAppStore.setState({ downloadWorkshopItem: realDownload, cancelWorkshopDownload: realCancel }); }); } catch { /* keep restoring */ }
      expect(useAppStore.getState().downloadWorkshopItem).toBe(realDownload);
      expect(useAppStore.getState().cancelWorkshopDownload).toBe(realCancel);
    }
  });

  it('DISMISS late-settle flight-end RECORDS: error flip keeps the in-flight record; dismiss bumps flightGen + dismissHandledGen to the same value WITHOUT ending the flight; the late cancel settle ends it (inFlight removed, generations retained); a fresh cancel after the new download begins a NEW generation (dismissHandled cleared, inFlight re-registered)', async () => {
    await openApp();
    await goto('Workshop', /^Workshop$/);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Installed' })); });
    const ID = '77700150';
    let releaseCancel!: () => void;
    const cancelGate = new Promise<void>((resolve) => { releaseCancel = resolve; });
    let releaseSecondCancel!: () => void;
    const secondCancelGate = new Promise<void>((resolve) => { releaseSecondCancel = resolve; });
    const cancelStub = vi.fn(async () => {
      // First cancel gated on gate 1 (released for the late settle);
      // the FRESH cancel gets its own never-yet-released gate so its
      // flight record is still live when asserted below.
      if (cancelStub.mock.calls.length <= 1) await cancelGate; else await secondCancelGate;
      return false;
    });
    const realCancel = useAppStore.getState().cancelWorkshopDownload;
    await act(async () => {
      useAppStore.setState({
        cancelWorkshopDownload: cancelStub as never,
        downloadsById: { [ID]: { workshopId: ID, title: 'Record Flip50', progressPercent: 40, state: 'downloading' } },
      });
    });
    try {
      const card = (await screen.findByText('Record Flip50')).closest('.download-card')! as HTMLElement;
      const withinCard = within(card);
      await act(async () => { fireEvent.click(withinCard.getByRole('button', { name: 'Cancel download: Record Flip50' })); });
      expect(cancelStub).toHaveBeenCalledTimes(1);
      await vi.waitFor(() => expect(withinCard.getByRole('button', { name: 'Cancel download: Record Flip50' }).textContent).toContain('Cancelling…'));
      const genAtCancel = sharedDownloadFlightGen.get(ID);
      expect(sharedDownloadInFlight.has(ID)).toBe(true);
      expect(sharedDownloadDismissHandledGen.get(ID)).toBeUndefined();
      // Error flip: Cancelling mark clears, flight RECORD survives.
      await act(async () => {
        useAppStore.setState((s) => ({
          downloadsById: { ...s.downloadsById, [ID]: { ...s.downloadsById[ID], state: 'error', error: 'Disk full50' } },
        }));
      });
      expect(withinCard.getByRole('button', { name: 'Dismiss download: Record Flip50' })).toBeTruthy();
      expect(sharedDownloadInFlight.has(ID)).toBe(true);
      expect(sharedDownloadFlightGen.get(ID)).toBe(genAtCancel);
      // Dismiss: bumps both generations together, entry gone, flight KEPT.
      const installedSearch = screen.getByRole('searchbox', { name: 'Search Workshop library' }) as HTMLInputElement;
      installedSearch.focus();
      await act(async () => { fireEvent.click(withinCard.getByRole('button', { name: 'Dismiss download: Record Flip50' })); });
      expect(useAppStore.getState().downloadsById[ID]).toBeUndefined();
      expect(sharedDownloadFlightGen.get(ID)).toBe((genAtCancel ?? 0) + 1);
      expect(sharedDownloadDismissHandledGen.get(ID)).toBe(sharedDownloadFlightGen.get(ID));
      expect(sharedDownloadInFlight.has(ID)).toBe(true);
      // Late settle: silent (handled) AND ends the flight record.
      await act(async () => { releaseCancel(); });
      await act(async () => {});
      await act(async () => {});
      expect(useFeedback.getState().toasts.some((t) => t.message.includes('not running yet'))).toBe(false);
      expect(sharedDownloadInFlight.has(ID)).toBe(false);
      expect(sharedDownloadFlightGen.get(ID)).toBe((genAtCancel ?? 0) + 1);
      // Fresh download, fresh cancel: NEW generation, handled-gen cleared.
      await act(async () => {
        useAppStore.setState({ downloadsById: { [ID]: { workshopId: ID, title: 'Record Flip50', progressPercent: 10, state: 'downloading' } } });
      });
      const card2 = (await screen.findByText('Record Flip50')).closest('.download-card')! as HTMLElement;
      await act(async () => { fireEvent.click(within(card2).getByRole('button', { name: 'Cancel download: Record Flip50' })); });
      expect(cancelStub).toHaveBeenCalledTimes(2);
      expect(sharedDownloadFlightGen.get(ID)).toBe((genAtCancel ?? 0) + 2);
      expect(sharedDownloadDismissHandledGen.get(ID)).toBeUndefined();
      expect(sharedDownloadInFlight.has(ID)).toBe(true);
    } finally {
      try { releaseCancel(); } catch { /* keep restoring */ }
      try { releaseSecondCancel(); } catch { /* keep restoring */ }
      try { await act(async () => { useAppStore.setState({ cancelWorkshopDownload: realCancel }); }); } catch { /* keep restoring */ }
      expect(useAppStore.getState().cancelWorkshopDownload).toBe(realCancel);
    }
  });

  it('round-51 #92: flight records CAPTURE-then-verify-LAST — snapshot all four shared records at every phase (cancel begin / error flip / dismiss / late settle / fresh cancel), drive the whole flight, and verify the captured chain only at the end (dismiss bumps gen+handled together by exactly 1, settle ends inFlight without touching gens, fresh begin mints gen+1 with handled cleared)', async () => {
    await openApp();
    await goto('Workshop', /^Workshop$/);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Installed' })); });
    const ID = '88800151';
    let releaseCancel!: () => void;
    const cancelGate = new Promise<void>((resolve) => { releaseCancel = resolve; });
    let releaseSecond!: () => void;
    const secondGate = new Promise<void>((resolve) => { releaseSecond = resolve; });
    let cancelCalls = 0;
    const cancelStub = vi.fn(async () => {
      cancelCalls += 1;
      if (cancelCalls === 1) await cancelGate; else await secondGate;
      return false;
    });
    const realCancel = useAppStore.getState().cancelWorkshopDownload;
    const snap = () => ({
      flightGen: sharedDownloadFlightGen.get(ID),
      handledGen: sharedDownloadDismissHandledGen.get(ID),
      ownerGen: sharedDownloadRetryOwnerGen.get(ID),
      inFlight: sharedDownloadInFlight.has(ID),
    });
    const snaps: Record<string, ReturnType<typeof snap>> = {};
    await act(async () => {
      useAppStore.setState({
        cancelWorkshopDownload: cancelStub as never,
        downloadsById: { [ID]: { workshopId: ID, title: 'Record Last51', progressPercent: 40, state: 'downloading' } },
      });
    });
    try {
      const card = (await screen.findByText('Record Last51')).closest('.download-card')! as HTMLElement;
      const withinCard = within(card);
      await act(async () => { fireEvent.click(withinCard.getByRole('button', { name: 'Cancel download: Record Last51' })); });
      await vi.waitFor(() => expect(withinCard.getByRole('button', { name: 'Cancel download: Record Last51' }).textContent).toContain('Cancelling…'));
      snaps.begin = snap();
      // Error flip swaps the card while the cancel flight is pending.
      await act(async () => {
        useAppStore.setState((s) => ({
          downloadsById: { ...s.downloadsById, [ID]: { ...s.downloadsById[ID], state: 'error', error: 'Disk full51' } },
        }));
      });
      snaps.flipped = snap();
      await act(async () => { fireEvent.click(withinCard.getByRole('button', { name: 'Dismiss download: Record Last51' })); });
      snaps.dismissed = snap();
      expect(useAppStore.getState().downloadsById[ID]).toBeUndefined();
      // Late settle of the dismissed flight.
      await act(async () => { releaseCancel(); });
      await act(async () => {});
      await act(async () => {});
      snaps.settled = snap();
      // Fresh download + cancel begins a new flight.
      await act(async () => {
        useAppStore.setState({ downloadsById: { [ID]: { workshopId: ID, title: 'Record Last51', progressPercent: 10, state: 'downloading' } } });
      });
      const card2 = (await screen.findByText('Record Last51')).closest('.download-card')! as HTMLElement;
      await act(async () => { fireEvent.click(within(card2).getByRole('button', { name: 'Cancel download: Record Last51' })); });
      snaps.fresh = snap();
      expect(cancelStub).toHaveBeenCalledTimes(2);
      // === VERIFY-LAST: every assertion below reads ONLY the captured
      // snapshots (plus the final live flight-end check after release).
      const beginGen = snaps.begin.flightGen ?? 0;
      expect(beginGen).toBeGreaterThan(0);
      // Begin + flip: same generation, still in flight, nothing handled.
      // Round-52 #92: ownerGen is asserted at ALL phases — a cancel
      // flight never mints a retry owner, so it stays undefined through
      // begin/flip/dismiss/settle/fresh (any stray owner write leaks).
      expect(snaps.begin.inFlight).toBe(true);
      expect(snaps.begin.handledGen).toBeUndefined();
      expect(snaps.begin.ownerGen).toBeUndefined();
      expect(snaps.flipped.flightGen).toBe(beginGen);
      expect(snaps.flipped.inFlight).toBe(true);
      expect(snaps.flipped.handledGen).toBeUndefined();
      expect(snaps.flipped.ownerGen).toBeUndefined();
      // Dismiss: gen and handled-gen bump TOGETHER by exactly 1; flight KEPT.
      expect(snaps.dismissed.flightGen).toBe(beginGen + 1);
      expect(snaps.dismissed.handledGen).toBe(beginGen + 1);
      expect(snaps.dismissed.inFlight).toBe(true);
      expect(snaps.dismissed.ownerGen).toBeUndefined();
      // Late settle: flight ended, generations untouched, still silent.
      expect(snaps.settled.inFlight).toBe(false);
      expect(snaps.settled.flightGen).toBe(beginGen + 1);
      expect(snaps.settled.handledGen).toBe(beginGen + 1);
      expect(snaps.settled.ownerGen).toBeUndefined();
      expect(useFeedback.getState().toasts.some((t) => t.message.includes('not running yet'))).toBe(false);
      expect(useFeedback.getState().toasts.some((t) => t.message.includes('Could not cancel'))).toBe(false);
      // Fresh begin: NEW generation (+1 again), handled cleared, in flight.
      expect(snaps.fresh.flightGen).toBe(beginGen + 2);
      expect(snaps.fresh.handledGen).toBeUndefined();
      expect(snaps.fresh.inFlight).toBe(true);
      expect(snaps.fresh.ownerGen).toBeUndefined();
      // Live tail: releasing the fresh cancel ends its flight, gens retained.
      await act(async () => { releaseSecond(); });
      await act(async () => {});
      await act(async () => {});
      expect(sharedDownloadInFlight.has(ID)).toBe(false);
      expect(sharedDownloadFlightGen.get(ID)).toBe(snaps.fresh.flightGen);
    } finally {
      try { releaseCancel(); } catch { /* keep restoring */ }
      try { releaseSecond(); } catch { /* keep restoring */ }
      try { await act(async () => { useAppStore.setState({ cancelWorkshopDownload: realCancel }); }); } catch { /* keep restoring */ }
      expect(useAppStore.getState().cancelWorkshopDownload).toBe(realCancel);
    }
  });

  it('round-56 #96 RETRY-during-cancel-flight leg (reverse order): a cancel flight is GATED pending when the card flips to error and Retry begins — the retry mints a NEW generation (ownerGen==newGen, handled cleared); the late cancel settle (found) must NOT end the retry flight or clear its Retrying mark; the retry settle then ends the flight cleanly', async () => {
    await openApp();
    await goto('Workshop', /^Workshop$/);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Installed' })); });
    const ID = '99900156';
    let releaseCancel!: () => void;
    const cancelGate = new Promise<void>((resolve) => { releaseCancel = resolve; });
    let releaseRetry!: () => void;
    const retryGate = new Promise<void>((resolve) => { releaseRetry = resolve; });
    const cancelStub = vi.fn(async () => { await cancelGate; return true; });
    const retryStub = vi.fn(async () => { await retryGate; });
    const realDownload = useAppStore.getState().downloadWorkshopItem;
    const realCancel = useAppStore.getState().cancelWorkshopDownload;
    await act(async () => {
      useAppStore.setState({
        downloadWorkshopItem: retryStub as never,
        cancelWorkshopDownload: cancelStub as never,
        downloadsById: { [ID]: { workshopId: ID, title: 'Retry During Cancel56', progressPercent: 40, state: 'downloading' } },
      });
    });
    try {
      const card = (await screen.findByText('Retry During Cancel56')).closest('.download-card')! as HTMLElement;
      const withinCard = within(card);
      // Cancel begins (gated): flight registered at gen N, Cancelling mark.
      await act(async () => { fireEvent.click(withinCard.getByRole('button', { name: 'Cancel download: Retry During Cancel56' })); });
      expect(cancelStub).toHaveBeenCalledTimes(1);
      await vi.waitFor(() => expect(withinCard.getByRole('button', { name: 'Cancel download: Retry During Cancel56' }).textContent).toContain('Cancelling…'));
      const cancelGen = sharedDownloadFlightGen.get(ID);
      expect(sharedDownloadInFlight.has(ID)).toBe(true);
      expect(isDownloadCancelling(ID)).toBe(true);
      // The download fails underneath the pending cancel: error flip keeps
      // the flight RECORD (mark clears), Retry appears.
      await act(async () => {
        useAppStore.setState((s) => ({
          downloadsById: { ...s.downloadsById, [ID]: { ...s.downloadsById[ID], state: 'error', error: 'Disk full56' } },
        }));
      });
      expect(sharedDownloadInFlight.has(ID)).toBe(true);
      expect(sharedDownloadFlightGen.get(ID)).toBe(cancelGen);
      // Retry DURING the still-pending cancel flight: new generation,
      // retry owns it, handled-gen cleared, Retrying mark set.
      await act(async () => { fireEvent.click(withinCard.getByRole('button', { name: 'Retry download: Retry During Cancel56' })); });
      expect(retryStub).toHaveBeenCalledTimes(1);
      const retryGen = sharedDownloadFlightGen.get(ID);
      expect(retryGen).toBe((cancelGen ?? 0) + 1);
      expect(sharedDownloadRetryOwnerGen.get(ID)).toBe(retryGen);
      expect(sharedDownloadDismissHandledGen.get(ID)).toBeUndefined();
      expect(sharedDownloadInFlight.has(ID)).toBe(true);
      expect(isDownloadRetrying(ID)).toBe(true);
      // Late cancel settle (found=true): must NOT end the retry flight,
      // clear its mark, or bump its generation — and no spurious toast.
      await act(async () => { useFeedback.setState({ toasts: [] }); });
      await act(async () => { releaseCancel(); });
      await act(async () => {});
      await act(async () => {});
      expect(sharedDownloadInFlight.has(ID)).toBe(true);
      expect(sharedDownloadFlightGen.get(ID)).toBe(retryGen);
      expect(isDownloadRetrying(ID)).toBe(true);
      expect(useFeedback.getState().toasts.some((t) => t.message.includes('not running yet'))).toBe(false);
      // Retry settle ends the shared flight (owner cleared, gen retained).
      await act(async () => { releaseRetry(); });
      await act(async () => {});
      await act(async () => {});
      expect(isDownloadRetrying(ID)).toBe(false);
      expect(sharedDownloadInFlight.has(ID)).toBe(false);
      expect(sharedDownloadRetryOwnerGen.get(ID)).toBeUndefined();
      expect(sharedDownloadFlightGen.get(ID)).toBe(retryGen);
    } finally {
      try { releaseCancel(); } catch { /* keep restoring */ }
      try { releaseRetry(); } catch { /* keep restoring */ }
      try { await act(async () => {}); } catch { /* keep restoring */ }
      try { await act(async () => {}); } catch { /* keep restoring */ }
      try { await act(async () => { useAppStore.setState({ downloadWorkshopItem: realDownload, cancelWorkshopDownload: realCancel }); }); } catch { /* keep restoring */ }
      expect(useAppStore.getState().downloadWorkshopItem).toBe(realDownload);
      expect(useAppStore.getState().cancelWorkshopDownload).toBe(realCancel);
    }
  });
});

describe('round-51 #94 seq-form stored playlist draft open/save', () => {
  it('findStoredPlaylist seq legs: a SEQ-form stored playlist row opens for editing by name, and its save reconciles against the seq store entry (same id saved to the backend — NOT treated as deleted-elsewhere, no duplicate minted)', async () => {
    await openApp();
    await goto('Playlists', /^Playlists$/);
    // Seed a seq-form store entry: [playlistId, name, mode, interval, items, transition]
    // with a seq-form workshop item and seq transition.
    const seqEntry = [
      'pl-seq94',
      'SeqForm94',
      'mixed',
      120,
      [['photo_api_draw'], ['workshop', 'workshop:2841928371']],
      ['crossfade', 1.5],
    ];
    await act(async () => {
      useAppStore.setState((s) => ({ playlists: [seqEntry, ...s.playlists] as never }));
    });
    // Round-53 #92: the try wraps EVERY assert below (not just the delete) —
    // a mid-leg failure must still delete the seeded playlist from the shared
    // backend instead of stranding 'pl-seq94' for later legs.
    try {
    // Draft-open: the seq row renders under its name and Edit opens it.
    const editBtn = await screen.findByRole('button', { name: 'Edit SeqForm94' });
    await act(async () => { fireEvent.click(editBtn); });
    const nameInput = await screen.findByRole('textbox', { name: 'Playlist name' }) as HTMLInputElement;
    await vi.waitFor(() => expect(nameInput.value).toBe('SeqForm94'));
    // Rename + save: findStoredPlaylist must resolve the seq entry so the
    // save reconciliation does not read it as deleted-elsewhere.
    fireEvent.change(nameInput, { target: { value: 'SeqForm94 Renamed' } });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Save playlist' })); });
    await vi.waitFor(() => expect(useAppStore.getState().playlists.some((p) => p.playlistId === 'pl-seq94' && p.name === 'SeqForm94 Renamed')).toBe(true));
    expect(useFeedback.getState().toasts.some((t) => t.message.includes('deleted elsewhere'))).toBe(false);
    expect(useFeedback.getState().toasts.some((t) => t.message.includes('changed elsewhere'))).toBe(false);
    // Backend: exactly the same id carries the renamed playlist (no new id).
    const listed = await invoke<Array<{ playlistId: string; name: string }>>('playlist_list');
    expect(listed.filter((p) => p.playlistId === 'pl-seq94')).toEqual([
      expect.objectContaining({ playlistId: 'pl-seq94', name: 'SeqForm94 Renamed' }),
    ]);
    const stored = useAppStore.getState().playlists.find((p) => p.playlistId === 'pl-seq94')!;
    expect(stored.items).toEqual([
      { kind: 'photo_api_draw' },
      { kind: 'workshop', wallpaperId: 'workshop:2841928371' },
    ]);
    // Round-52 #92: the seq-form fields PERSIST exactly — mode,
    // intervalSeconds and transition survive the open/save round-trip
    // in BOTH the store row and the backend row (not just id/name).
    expect(stored.mode).toBe('mixed');
    expect(stored.intervalSeconds).toBe(120);
    expect(stored.transition).toEqual({ type: 'crossfade', durationSeconds: 1.5 });
    const backendRow = (await invoke<Array<Record<string, unknown>>>('playlist_list'))
      .find((p) => p.playlistId === 'pl-seq94')!;
    expect(backendRow).toBeTruthy();
    expect(backendRow.name).toBe('SeqForm94 Renamed');
    expect(backendRow.mode).toBe('mixed');
    expect(backendRow.intervalSeconds).toBe(120);
    expect(backendRow.transition).toEqual({ type: 'crossfade', durationSeconds: 1.5 });
    expect(backendRow.items).toEqual([
      { kind: 'photo_api_draw' },
      { kind: 'workshop', wallpaperId: 'workshop:2841928371' },
    ]);
    } finally {
      // Round-52 #92: cleanup runs in try/finally and the BACKEND absence
      // is verified inside the finally — a failed delete must fail here,
      // never strand the seeded playlist in the shared backend.
      // Round-53 #92: this finally now backs the WHOLE leg (asserts included).
      try { await act(async () => { await useAppStore.getState().deletePlaylist('pl-seq94'); }); } catch { /* the verifies below judge */ }
      const listedAfter = await invoke<Array<{ playlistId: string }>>('playlist_list');
      expect(listedAfter.map((p) => p.playlistId)).not.toContain('pl-seq94');
      expect(useAppStore.getState().playlists.map((p) => p.playlistId)).not.toContain('pl-seq94');
    }
  }, 15000);
});
