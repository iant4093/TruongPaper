// @vitest-environment jsdom
// tests/workshopBrowserFocus.test.tsx — WorkshopBrowser focus-restoration legs.
//
// These live in their own file (not workshopBrowser.test.tsx) because that
// file's earlier fake-timer tests leave the global requestAnimationFrame
// permanently dead (a sinon fake bound to an uninstalled clock that never
// fires again, even after vi.useRealTimers() — probed empirically): the
// inspect-settle restore schedules via rAF and framer-motion's modal exit
// loop captured the dead rAF at import, so neither can complete there.
// Round-35: framer-motion CAPTURES the global rAF at import time (its
// frameloop binds the function it finds then), so a stub installed
// mid-test on window.requestAnimationFrame never freezes the exit
// animations — the NOT-STEAL twin below raced intermediate asserts
// against a live exit clock. Install a delegating stub BEFORE any src
// import (vi.hoisted runs above the imports): unfrozen it forwards to
// the real rAF untouched; frozen it queues callbacks until thaw()
// replays them through the real clock. Framer captured THIS stub, so
// freeze()/thaw() deterministically hold/release its frame loop.
const rafControl = vi.hoisted(() => {
  const realRaf = typeof globalThis.requestAnimationFrame === 'function'
    ? globalThis.requestAnimationFrame.bind(globalThis) : null;
  const realCancel = typeof globalThis.cancelAnimationFrame === 'function'
    ? globalThis.cancelAnimationFrame.bind(globalThis) : null;
  const queue = new Map<number, FrameRequestCallback>();
  // Round-40 #43: frozen-queue ids start in a high range so they can
  // never collide with a real rAF id (small integers handed out by the
  // native clock): the delegating cancel path below deletes from the
  // frozen queue FIRST, so a low frozen id equal to a live native id
  // would swallow a real cancellation (or vice versa).
  let seq = 1_000_000;
  let frozen = false;
  globalThis.requestAnimationFrame = ((cb: FrameRequestCallback) => {
    if (!frozen && realRaf) return realRaf(cb);
    const id = ++seq;
    queue.set(id, cb);
    return id;
  }) as typeof globalThis.requestAnimationFrame;
  globalThis.cancelAnimationFrame = ((id: number) => {
    if (queue.delete(id)) return;
    realCancel?.(id);
  }) as typeof globalThis.cancelAnimationFrame;
  return {
    freeze() { frozen = true; },
    /** Queued frozen callbacks (retry/framer continuations) — >0 after a
     *  close under freeze proves the retry was actually SCHEDULED (not
     *  merely hoped for) before any stepping assert runs. */
    pendingCount() { return queue.size; },
    /** Run ONE queued frozen callback at a fixed timestamp (framer
     *  progress stays zero at a frozen ts while timestamp-agnostic retry
     *  continuations genuinely check their guards). FIFO rotation means
     *  stepping several frames runs every queued continuation. */
    stepOne(timestamp: number = performance.now()) {
      const first = queue.entries().next().value as [number, FrameRequestCallback] | undefined;
      if (!first) return false;
      queue.delete(first[0]);
      first[1](timestamp);
      return true;
    },
    thaw() {
      frozen = false;
      const stranded = [...queue.values()];
      queue.clear();
      for (const cb of stranded) {
        if (realRaf) realRaf(cb);
        else cb(performance.now());
      }
    },
  };
});
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
const invokeMock = vi.fn();
vi.mock('@tauri-apps/api/core', () => ({ invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args), convertFileSrc: (p: string) => p }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}) }));
import { WorkshopBrowser } from '../src/components/WorkshopBrowser';
import { WorkshopPreviewModal } from '../src/components/WorkshopPreviewModal';
import { clearDownloadCancelling, isDownloadCancelling } from '../src/components/WallpaperCard';
import { useFeedback } from '../src/store/feedback';
import { useAppStore } from '../src/store/useAppStore';
import type { WorkshopBrowsePage } from '../src/types/ipc';
const item = { workshopId: '1234567890', title: 'Test mountain', author: 'Artist', subscribers: 2000, rating: 4, tags: ['Scene'], previewUrl: '', description: '', fileSizeBytes: 1, timeUpdated: 0 };
const page: WorkshopBrowsePage = { items: [item], page: 1, totalPages: 3, totalItems: 90, tagGroups: [{ name: 'Type', tags: [{ tag: 'Scene', label: 'Scene' }] }] };
const initial = useAppStore.getState();
const expectLastBrowse = (args: unknown) => {
  const browses = invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_browse_workshop');
  expect(browses[browses.length - 1]).toEqual(['steam_browse_workshop', args]);
};
beforeEach(() => {
  useAppStore.setState(initial, true);
  invokeMock.mockReset();
  invokeMock.mockImplementation(async (cmd: string, args?: { query?: { page: number }; urlOrId?: string }) => cmd === 'steam_browse_workshop' ? { ...page, page: args?.query?.page ?? 1 } : cmd === 'steam_inspect_url' ? { ...item, workshopId: args?.urlOrId ?? item.workshopId } : { residentBytes: 32 * 1024 * 1024 });
});
afterEach(() => { rafControl.thaw(); cleanup(); document.body.removeAttribute('tabindex'); });

it('restores focus to the preview tile after an inspect FAILURE settles (tile disable dropped focus mid-flight)', async () => {
  let rejectInspect!: (err: Error) => void;
  invokeMock.mockImplementation(async (cmd: string, args?: { query?: { page: number }; urlOrId?: string }) => {
    if (cmd === 'steam_browse_workshop') return { ...page, page: args?.query?.page ?? 1 };
    if (cmd === 'steam_inspect_url') return new Promise((_resolve, reject) => { rejectInspect = reject; });
    return { residentBytes: 32 * 1024 * 1024 };
  });
  render(<><WorkshopBrowser /><WorkshopPreviewModal /></>);
  const tile = await screen.findByRole('button', { name: 'Preview Test mountain' });
  const searchInput = screen.getByLabelText('Search Steam Workshop');
  await act(async () => { tile.focus(); });
  expect(document.activeElement).toBe(tile);
  await act(async () => { fireEvent.click(tile); });
  // Mid-flight the tiles are disabled (previewing) — a browser drops the
  // focused tile's focus to <body> then; jsdom keeps it, so replay the
  // drop by focusing <body> while the inspect is still pending.
  document.body.tabIndex = -1;
  try {
    await act(async () => { document.body.focus(); });
    expect(document.activeElement).toBe(document.body);
    await act(async () => { rejectInspect(new Error('inspect boom')); });
    expect(await screen.findByText(/inspect boom/, {}, { timeout: 5000 })).toBeTruthy();
    expect(useAppStore.getState().inspectedWorkshop).toBeNull();
    // The settle rAF restore must land focus back on the (re-enabled)
    // tile — deleting it strands focus on <body>.
    const tileAfter = screen.getByRole('button', { name: 'Preview Test mountain' });
    await vi.waitFor(() => expect(document.activeElement).toBe(tileAfter), { timeout: 5000 });
    expect(document.activeElement).not.toBe(searchInput);
  } finally {
    document.body.removeAttribute('tabindex');
  }
});

it('restores focus to the preview tile after the preview MODAL closes', async () => {
  // Gate the inspect so the disabled-tile drop can be replayed BEFORE the
  // modal opens (same pattern as the inspect-failure leg above): click the
  // focused tile (tiles disable while previewing — a browser drops focus
  // to <body> then; jsdom keeps it, so replay by focusing <body> while the
  // inspect is pending), THEN let the inspect land. The modal therefore
  // opens with useModalFocus's `previous` = <body>, so its cleanup cannot
  // restore the tile by itself — only WorkshopBrowser's own inspected-id
  // → null tile-restore effect (prev=body gate) can. Moving focus to
  // <body> AFTER open instead would leave previous=tile and let the modal
  // cleanup mask a deleted tile-restore effect.
  let releaseInspect!: (v: typeof item) => void;
  const inspectGate = new Promise<typeof item>((resolve) => { releaseInspect = resolve; });
  invokeMock.mockImplementation(async (cmd: string, args?: { query?: { page: number }; urlOrId?: string }) => {
    if (cmd === 'steam_browse_workshop') return { ...page, page: args?.query?.page ?? 1 };
    if (cmd === 'steam_inspect_url') return inspectGate;
    return { residentBytes: 32 * 1024 * 1024 };
  });
  render(<><WorkshopBrowser /><WorkshopPreviewModal /></>);
  const tile = await screen.findByRole('button', { name: 'Preview Test mountain' });
  await act(async () => { tile.focus(); });
  expect(document.activeElement).toBe(tile);
  await act(async () => { fireEvent.click(tile); });
  document.body.tabIndex = -1;
  try {
    await act(async () => { document.body.focus(); });
    expect(document.activeElement).toBe(document.body);
  } finally {
    document.body.removeAttribute('tabindex');
  }
  await act(async () => { releaseInspect(item); });
  expect(await screen.findByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
  await act(async () => { useAppStore.getState().closeWorkshopPreview(); });
  // The dialog exits via AnimatePresence: wait for the exit to finish and
  // the dialog to unmount before asserting where focus landed.
  await vi.waitFor(() => expect(screen.queryByRole('dialog', { name: 'Workshop Preview' })).toBeNull(), { timeout: 5000 });
  const tileAfter = screen.getByRole('button', { name: 'Preview Test mountain' });
  await vi.waitFor(() => expect(document.activeElement).toBe(tileAfter), { timeout: 5000 });
});

it('modal-close NOT-STEAL twin: focusing a real control during the dialog exit means the tile restore must not steal it back', async () => {
  // Twin of the positive modal-close leg above (round-23 #93): same
  // previous=<body> setup (so the modal cleanup cannot restore the tile
  // by itself), but DURING the AnimatePresence exit — while the dialog
  // still exists in the DOM — the user deliberately focuses the search
  // box. The deferred tile-restore retry (ae===body && !dialog guard)
  // must then leave that real control focused: deleting the guard makes
  // the retry fire once the dialog unmounts and steal focus to the tile.
  let releaseInspect!: (v: typeof item) => void;
  const inspectGate = new Promise<typeof item>((resolve) => { releaseInspect = resolve; });
  invokeMock.mockImplementation(async (cmd: string, args?: { query?: { page: number }; urlOrId?: string }) => {
    if (cmd === 'steam_browse_workshop') return { ...page, page: args?.query?.page ?? 1 };
    if (cmd === 'steam_inspect_url') return inspectGate;
    return { residentBytes: 32 * 1024 * 1024 };
  });
  render(<><WorkshopBrowser /><WorkshopPreviewModal /></>);
  const tile = await screen.findByRole('button', { name: 'Preview Test mountain' });
  const searchInput = screen.getByLabelText('Search Steam Workshop');
  await act(async () => { tile.focus(); });
  expect(document.activeElement).toBe(tile);
  await act(async () => { fireEvent.click(tile); });
  document.body.tabIndex = -1;
  try {
    await act(async () => { document.body.focus(); });
    expect(document.activeElement).toBe(document.body);
  } finally {
    document.body.removeAttribute('tabindex');
  }
  await act(async () => { releaseInspect(item); });
  expect(await screen.findByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
  // Round-35: FREEZE the frame clock BEFORE the async act close — the
  // async act flushes frames, so without the freeze the framer exit could
  // complete (dialog unmounting) before the search-box focus below,
  // racing the intermediate asserts and re-opening the not-steal window
  // this twin exists to pin. The freeze now works because rafControl's
  // stub (vi.hoisted, above) was installed before framer-motion captured
  // rAF at import. Drain one real frame first (the inspect settle rAF
  // queued on the real clock fires harmlessly while the preview is open),
  // then freeze, close, and focus inside the freeze.
  await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
  expect(await screen.findByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
  rafControl.freeze();
  try {
    await act(async () => { useAppStore.getState().closeWorkshopPreview(); });
    // Intermediate (frozen clock, deterministic): the dialog is still
    // exiting (present in the DOM) when the user moves focus to a real
    // control. The tile must NOT be focused at this point — an
    // unguarded/immediate restore would put it there while the dialog
    // still exists.
    expect(screen.queryByRole('dialog', { name: 'Workshop Preview' })).not.toBeNull();
    const tileDuringExit = screen.getByRole('button', { name: 'Preview Test mountain' });
    await act(async () => { searchInput.focus(); });
    expect(document.activeElement).toBe(searchInput);
    expect(document.activeElement).not.toBe(tileDuringExit);
    // Round-36 (97 false-pass): EXERCISE the retry while frozen — stepping
    // queued frames at a frozen timestamp runs the tryRestore
    // continuations against the still-present dialog (framer progress
    // stays zero), instead of thawing straight to a dialog-gone assert
    // that a never-exercised retry would also pass. The retry must see
    // the real control and stop; the tile stays unfocused throughout.
    expect(rafControl.pendingCount()).toBeGreaterThan(0);
    const frozenTs = performance.now();
    let steppedWhilePresent = 0;
    for (let step = 0; step < 6 && screen.queryByRole('dialog', { name: 'Workshop Preview' }) !== null; step += 1) {
      if (!rafControl.stepOne(frozenTs)) break;
      steppedWhilePresent += 1;
      await act(async () => {});
      if (screen.queryByRole('dialog', { name: 'Workshop Preview' }) !== null) {
        expect(document.activeElement).toBe(searchInput);
        expect(document.activeElement).not.toBe(tileDuringExit);
      }
    }
    expect(steppedWhilePresent).toBeGreaterThan(0);
    expect(screen.queryByRole('dialog', { name: 'Workshop Preview' })).not.toBeNull();
  } finally {
    // Thaw: queued frame callbacks replay through the real clock —
    // otherwise the exit/retry continuations never run and the
    // post-dialog asserts below would pass vacuously.
    rafControl.thaw();
  }
  // After the exit completes (dialog gone), the tile restore retry must
  // still NOT fire: focus sits on a real control, not <body>.
  await vi.waitFor(() => expect(screen.queryByRole('dialog', { name: 'Workshop Preview' })).toBeNull(), { timeout: 5000 });
  const tileAfter = screen.getByRole('button', { name: 'Preview Test mountain' });
  // Give the deferred retry its chance to (not) fire.
  await act(async () => { await new Promise((r) => setTimeout(r, 50)); });
  expect(document.activeElement).toBe(searchInput);
  expect(document.activeElement).not.toBe(tileAfter);
});

it('installed Apply Now closes the preview and the dialog DOM unmounts (real-timer dialog-null pin)', async () => {
  // Consolidated here (round-22 #94): the positive Apply-Now leg in
  // workshopBrowser.test.tsx pins only inspectedWorkshop → null, because
  // that file's fake-timer tests can leave rAF permanently dead and a
  // dialog-DOM-null waitFor there times out shuffle-dependently. This
  // file runs with live timers/rAF, so the DOM-null exit signal is
  // pinned here instead: after Apply Now, the dialog must actually LEAVE
  // the DOM (AnimatePresence exit completes), not just null the store id.
  const installedId = 'workshop:1234567890';
  useAppStore.setState({
    inspectedWorkshop: item,
    wallpapers: [{ wallpaperId: installedId, workshopId: item.workshopId, title: item.title, type: 'scene', userProperties: {}, adjustments: {} } as never],
    monitors: [{ monitorId: 'M1' }, { monitorId: 'M2' }] as never,
    selectedMonitorId: 'M2',
    guestAvailability: { '1234567890': 'available' },
    downloadsById: {},
  });
  const selectWallpaper = vi.fn();
  const applyMonitorSource = vi.fn(async () => {});
  useAppStore.setState({ selectWallpaper, applyMonitorSource });
  invokeMock.mockImplementation(async (cmd: string) => cmd === 'steam_guest_availability' ? { '1234567890': 'available' } : {});
  render(<WorkshopPreviewModal />);
  expect(screen.getByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Apply Now' })); });
  expect(selectWallpaper).toHaveBeenCalledWith(installedId);
  expect(applyMonitorSource).toHaveBeenCalledWith('M2', { kind: 'workshop', wallpaperId: installedId });
  await vi.waitFor(() => expect(useAppStore.getState().inspectedWorkshop).toBeNull(), { timeout: 5000 });
  await vi.waitFor(() => expect(screen.queryByRole('dialog', { name: 'Workshop Preview' })).toBeNull(), { timeout: 5000 });
  expect(invokeMock.mock.calls.some(([cmd]) => String(cmd).startsWith('application_'))).toBe(false);
});

it('round-27 #25: Downloading→finished→installed — focus follows Cancel → successor → Apply Now across the actions swap', async () => {
  // The full handoff chain: progress settles completed BEFORE the library
  // landing (installed) swaps the download actions for Apply Now. Each
  // swap unmounts the focused button (focus → <body>); the modal must
  // hand focus Cancel → download successor → Apply Now in turn.
  useAppStore.setState({
    inspectedWorkshop: item,
    wallpapers: [],
    monitors: [{ monitorId: 'M1' }] as never,
    selectedMonitorId: 'M1',
    guestAvailability: { '1234567890': 'available' },
    downloadsById: { '1234567890': { workshopId: '1234567890', title: item.title, progressPercent: 40, state: 'downloading' } as never },
  });
  invokeMock.mockImplementation(async (cmd: string) => cmd === 'steam_guest_availability' ? { '1234567890': 'available' } : {});
  render(<WorkshopPreviewModal />);
  expect(screen.getByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
  const cancelBtn = await screen.findByRole('button', { name: 'Cancel download' });
  await act(async () => { cancelBtn.focus(); });
  expect(document.activeElement).toBe(cancelBtn);
  // Download finishes (progress completed) but the item is NOT installed
  // yet: the Cancel unmounts and the handoff lands on the download
  // successor (the primary Download button).
  await act(async () => {
    useAppStore.setState({ downloadsById: { '1234567890': { workshopId: '1234567890', title: item.title, progressPercent: 100, state: 'completed' } as never } });
  });
  // Successor = first ENABLED download action at settle time: the GG
  // primary remounts disabled while its availability reprobes, so the
  // generic successor chain lands on Download with Steam.
  const downloadBtn = await screen.findByRole('button', { name: 'Download with Steam' }, { timeout: 5000 });
  await vi.waitFor(() => expect(document.activeElement).toBe(downloadBtn), { timeout: 5000 });
  expect(document.activeElement).not.toBe(cancelBtn);
  // The library landing installs the item: the download actions unmount
  // (the focused successor with them) and Apply Now swaps in — focus
  // must land on Apply Now, not strand on <body>.
  await act(async () => {
    useAppStore.setState({
      wallpapers: [{ wallpaperId: 'workshop:1234567890', workshopId: item.workshopId, title: item.title, type: 'scene', userProperties: {}, adjustments: {} } as never],
    });
  });
  const applyBtn = await screen.findByRole('button', { name: 'Apply Now' }, { timeout: 5000 });
  await vi.waitFor(() => expect(document.activeElement).toBe(applyBtn), { timeout: 5000 });
  expect(document.activeElement).not.toBe(downloadBtn);
  expect(downloadBtn.isConnected).toBe(false);
  expect(screen.getByText('Added to your library')).toBeTruthy();
});

it('settle-restore NOT-STEAL (inspect flight): focusing another control mid-inspect means the settle rAF must not steal it back to the tile', async () => {
  let rejectInspect!: (err: Error) => void;
  invokeMock.mockImplementation(async (cmd: string, args?: { query?: { page: number }; urlOrId?: string }) => {
    if (cmd === 'steam_browse_workshop') return { ...page, page: args?.query?.page ?? 1 };
    if (cmd === 'steam_inspect_url') return new Promise((_resolve, reject) => { rejectInspect = reject; });
    return { residentBytes: 32 * 1024 * 1024 };
  });
  render(<><WorkshopBrowser /><WorkshopPreviewModal /></>);
  const tile = await screen.findByRole('button', { name: 'Preview Test mountain' });
  const searchInput = screen.getByLabelText('Search Steam Workshop');
  await act(async () => { tile.focus(); });
  expect(document.activeElement).toBe(tile);
  await act(async () => { fireEvent.click(tile); });
  // Mid-flight the user deliberately puts focus on the search box (a real
  // control): the settle rAF restore (activeElement===body gate) must
  // leave it there — the positive twin above restores the tile only from
  // <body>.
  await act(async () => { searchInput.focus(); });
  expect(document.activeElement).toBe(searchInput);
  await act(async () => { rejectInspect(new Error('inspect boom')); });
  expect(await screen.findByText(/inspect boom/, {}, { timeout: 5000 })).toBeTruthy();
  // Give the settle rAF its chance to (not) fire.
  await act(async () => { await new Promise((r) => setTimeout(r, 50)); });
  expect(document.activeElement).toBe(searchInput);
  expect(document.activeElement).not.toBe(screen.getByRole('button', { name: 'Preview Test mountain' }));
});

it('settle-restore NOT-STEAL (load flight): focusing another control mid-load means the load-settle restore must not steal it to the search box', async () => {
  let releaseSecond!: (v: WorkshopBrowsePage) => void;
  const secondGate = new Promise<WorkshopBrowsePage>((resolve) => { releaseSecond = resolve; });
  let browseCalls = 0;
  invokeMock.mockImplementation(async (cmd: string, args?: { query?: { page: number } }) => {
    if (cmd !== 'steam_browse_workshop') return { residentBytes: 32 * 1024 * 1024 };
    browseCalls += 1;
    if (browseCalls === 2) return secondGate;
    return { ...page, page: args?.query?.page ?? 1 };
  });
  render(<WorkshopBrowser />);
  const tile = await screen.findByRole('button', { name: 'Preview Test mountain' });
  const searchInput = screen.getByLabelText('Search Steam Workshop');
  const filtersBtn = screen.getByRole('button', { name: /^Filters/ });
  await act(async () => { tile.focus(); });
  expect(document.activeElement).toBe(tile);
  await act(async () => { fireEvent.click(screen.getByLabelText('Next Workshop page')); });
  expect(tile.isConnected).toBe(false);
  expect(document.activeElement).toBe(document.body);
  // Mid-flight, deliberately focus a DIFFERENT real control (Filters —
  // not the search box the settle restore would reclaim to): settling
  // must not steal it.
  await act(async () => { filtersBtn.focus(); });
  expect(document.activeElement).toBe(filtersBtn);
  await act(async () => { releaseSecond({ ...page, page: 2 }); });
  await vi.waitFor(() => expect(screen.getByRole('textbox', { name: 'Workshop page number' })).toBeTruthy(), { timeout: 5000 });
  await act(async () => { await new Promise((r) => setTimeout(r, 50)); });
  expect(document.activeElement).toBe(filtersBtn);
  expect(document.activeElement).not.toBe(searchInput);
});

it('restores focus to the SEARCH box when a grid-triggered load settles after focus was lost to the tile unmount', async () => {
  // Gate the second browse so the loading state actually COMMITS (tiles
  // unmount, focus drops) before settling — an ungated immediate resolve
  // can batch through without the intermediate loading render.
  let releaseSecond!: (v: WorkshopBrowsePage) => void;
  const secondGate = new Promise<WorkshopBrowsePage>((resolve) => { releaseSecond = resolve; });
  let browseCalls = 0;
  invokeMock.mockImplementation(async (cmd: string, args?: { query?: { page: number } }) => {
    if (cmd !== 'steam_browse_workshop') return { residentBytes: 32 * 1024 * 1024 };
    browseCalls += 1;
    if (browseCalls === 2) return secondGate;
    return { ...page, page: args?.query?.page ?? 1 };
  });
  render(<WorkshopBrowser />);
  const tile = await screen.findByRole('button', { name: 'Preview Test mountain' });
  const searchInput = screen.getByLabelText('Search Steam Workshop');
  // Focus inside the grid (recorded by the focus capture), then page via
  // Next: loading unmounts the tiles, dropping focus to <body>. When the
  // load settles, focus must return to the search box — deleting the
  // settle effect strands it on <body>.
  await act(async () => { tile.focus(); });
  expect(document.activeElement).toBe(tile);
  await act(async () => { fireEvent.click(screen.getByLabelText('Next Workshop page')); });
  // Mid-flight: tile unmounted (skeletons shown), focus lost to <body>.
  expect(tile.isConnected).toBe(false);
  expect(document.activeElement).toBe(document.body);
  await act(async () => { releaseSecond({ ...page, page: 2 }); });
  await vi.waitFor(() => expect(screen.getByRole('textbox', { name: 'Workshop page number' })).toBeTruthy(), { timeout: 5000 });
  await vi.waitFor(() => expect(document.activeElement).toBe(searchInput), { timeout: 5000 });
  expectLastBrowse({ query: expect.objectContaining({ page: 2 }) });
});

it('guest probe SETTLED-FAILED then real unmount/remount: the known unavailable is preserved into the store (GG button never re-enables)', async () => {
  // Lifecycle pin (round-23 #93): the settle-fail publish is PRIMARY —
  // a failed probe restores the retained stale into the store at settle
  // (keyed by the workshop id captured at probe start), so the
  // unmount-cleanup publish below is only a BACKUP for a probe still in
  // flight at unmount (pinned by the next leg). This settled leg cannot
  // catch a previewIdRef/unmount-publish revert on its own (the settle
  // already published), and does not claim to: it pins the end-to-end
  // settled lifecycle (settle publish → unmount → remount recapture →
  // recheck-fail still disabled). This is the settled-failed twin of the
  // in-flight unmount/remount pin in workshopBrowser.test.tsx (probe
  // still pending at unmount there, resolved late after remount).
  useAppStore.setState({ inspectedWorkshop: item, guestAvailability: { '1234567890': 'unavailable' } });
  const probeRejecters: Array<(e: Error) => void> = [];
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_guest_availability') return new Promise<Record<string, string>>((_resolve, reject) => { probeRejecters.push(reject); });
    return {};
  });
  const first = render(<WorkshopPreviewModal />);
  const firstButton = await screen.findByRole('button', { name: 'Not on GGNetwork' });
  expect((firstButton as HTMLButtonElement).disabled).toBe(true);
  await vi.waitFor(() => expect(probeRejecters).toHaveLength(1));
  // Probe 1 SETTLES BY FAILING: stale unavailable stands and is published
  // back into the store at settle (round-21 — no longer waits for unmount).
  await act(async () => { probeRejecters[0](new Error('probe down')); });
  await act(async () => {});
  expect((screen.getByRole('button', { name: 'Not on GGNetwork' }) as HTMLButtonElement).disabled).toBe(true);
  expect(useAppStore.getState().guestAvailability['1234567890']).toBe('unavailable');
  // REAL unmount: the settled result is already in the store (settle
  // publish above), so the unmount backup publish is a no-op here — the
  // store entry holding the result wins and the snapshot copy clears.
  first.unmount();
  expect(useAppStore.getState().guestAvailability['1234567890']).toBe('unavailable');
  await act(async () => { useAppStore.getState().closeWorkshopPreview(); });
  await act(async () => { useAppStore.setState({ inspectedWorkshop: item }); });
  render(<WorkshopPreviewModal />);
  // Remount probe 2 starts (store entry dropped again for the recheck);
  // the recaptured stale keeps GG disabled as Not on GGNetwork…
  await vi.waitFor(() => expect(probeRejecters).toHaveLength(2));
  expect(useAppStore.getState().guestAvailability['1234567890']).toBeUndefined();
  expect((screen.getByRole('button', { name: 'Not on GGNetwork' }) as HTMLButtonElement).disabled).toBe(true);
  // …and when probe 2 ALSO fails, the preserved unavailable still stands:
  // GG must NOT re-enable (the exact bug the unmount publish prevents).
  await act(async () => { probeRejecters[1](new Error('probe down again')); });
  await act(async () => {});
  expect((screen.getByRole('button', { name: 'Not on GGNetwork' }) as HTMLButtonElement).disabled).toBe(true);
  expect(screen.queryByRole('button', { name: 'Download via GGNetwork' })).toBeNull();
  expect(screen.queryByRole('button', { name: 'Checking GGNetwork…' })).toBeNull();
});

it('guest probe IN FLIGHT at close+unmount, then fails AFTER unmount: settle-after-unmount publishes the retained unavailable (captured-id publish)', async () => {
  // Round-23 #93 backup-path leg: the settled leg above cannot catch a
  // previewIdRef/unmount-publish revert because its settle already
  // published. Here the probe is STILL IN FLIGHT when the preview closes
  // (preview becomes undefined — the previewIdRef-cleared path, where
  // the ref must retain the last open id until exit-complete unmount)
  // and the component really unmounts. No settle publish has happened
  // yet, so the ONLY way the known unavailable reaches the store is the
  // settle-after-unmount publish keyed by the workshop id captured at
  // probe start when the probe now fails. Deleting that publish (or
  // keying it off a cleared ref) strands the store at undefined and the
  // remount below recaptures nothing → GG wrongly re-enables.
  useAppStore.setState({ inspectedWorkshop: item, guestAvailability: { '1234567890': 'unavailable' } });
  const probeRejecters: Array<(e: Error) => void> = [];
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_guest_availability') return new Promise<Record<string, string>>((_resolve, reject) => { probeRejecters.push(reject); });
    return {};
  });
  const first = render(<WorkshopPreviewModal />);
  const firstButton = await screen.findByRole('button', { name: 'Not on GGNetwork' });
  expect((firstButton as HTMLButtonElement).disabled).toBe(true);
  await vi.waitFor(() => expect(probeRejecters).toHaveLength(1));
  // Probe start dropped the store entry for the recheck; the stale lives
  // only in the retained snapshot while in flight.
  expect(useAppStore.getState().guestAvailability['1234567890']).toBeUndefined();
  // Close (preview → undefined, previewIdRef path) then REAL unmount,
  // all while the probe is still pending.
  await act(async () => { useAppStore.getState().closeWorkshopPreview(); });
  first.unmount();
  // Unmount with the probe in flight neither publishes nor clears the
  // retained stale: the store is still empty at this point.
  expect(useAppStore.getState().guestAvailability['1234567890']).toBeUndefined();
  // NOW the probe fails, after unmount: the settle-after-unmount publish
  // (latest probe for the item, keyed by the captured id) must restore
  // the retained unavailable into the store.
  await act(async () => { probeRejecters[0](new Error('probe down after unmount')); });
  await act(async () => {});
  expect(useAppStore.getState().guestAvailability['1234567890']).toBe('unavailable');
  // Remount recaptures it: probe 2 starts (store entry dropped for the
  // recheck) but GG stays disabled, and probe 2 failing keeps it out.
  await act(async () => { useAppStore.setState({ inspectedWorkshop: item }); });
  render(<WorkshopPreviewModal />);
  await vi.waitFor(() => expect(probeRejecters).toHaveLength(2));
  expect(useAppStore.getState().guestAvailability['1234567890']).toBeUndefined();
  expect((screen.getByRole('button', { name: 'Not on GGNetwork' }) as HTMLButtonElement).disabled).toBe(true);
  await act(async () => { probeRejecters[1](new Error('probe down again')); });
  await act(async () => {});
  expect((screen.getByRole('button', { name: 'Not on GGNetwork' }) as HTMLButtonElement).disabled).toBe(true);
  expect(screen.queryByRole('button', { name: 'Download via GGNetwork' })).toBeNull();
  expect(useAppStore.getState().guestAvailability['1234567890']).toBe('unavailable');
});

it('modal-close NOT-STEAL narrow window: a real control focused AFTER several exit frames (past the retry continuations) still wins once the dialog is gone', async () => {
  // Round-24 #93 twin of the during-exit leg above, staged later: the
  // tile-restore retry (WorkshopBrowser.tsx tryRestore) re-checks every
  // rAF while the dialog exits (`ae === body` / in-dialog continue). Let
  // those continuations actually RUN for a few frames — each re-check
  // sees <body> with the dialog still present and schedules the next
  // frame — and only THEN put focus on the search box, in the narrow
  // window after the last continuation check but before the dialog-gone
  // frame. The next check must observe the real control and stop: an
  // unconditional deferred restore (capture body-ness once, focus when
  // the dialog unmounts) would steal the tile here.
  let releaseInspect!: (v: typeof item) => void;
  const inspectGate = new Promise<typeof item>((resolve) => { releaseInspect = resolve; });
  invokeMock.mockImplementation(async (cmd: string, args?: { query?: { page: number }; urlOrId?: string }) => {
    if (cmd === 'steam_browse_workshop') return { ...page, page: args?.query?.page ?? 1 };
    if (cmd === 'steam_inspect_url') return inspectGate;
    return { residentBytes: 32 * 1024 * 1024 };
  });
  render(<><WorkshopBrowser /><WorkshopPreviewModal /></>);
  const tile = await screen.findByRole('button', { name: 'Preview Test mountain' });
  const searchInput = screen.getByLabelText('Search Steam Workshop');
  await act(async () => { tile.focus(); });
  await act(async () => { fireEvent.click(tile); });
  document.body.tabIndex = -1;
  try {
    await act(async () => { document.body.focus(); });
    expect(document.activeElement).toBe(document.body);
  } finally {
    document.body.removeAttribute('tabindex');
  }
  await act(async () => { releaseInspect(item); });
  expect(await screen.findByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
  // Round-36 #19: migrated from the hand-rolled per-window rAF stub to
  // the hoisted rafControl.freeze() (installed before framer-motion
  // captured rAF at import, so BOTH the exit loop and tryRestore queue
  // under the freeze). Drain one real frame first so the preview settle
  // rAF queued on the real clock fires harmlessly while the modal is open.
  await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
  expect(await screen.findByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
  rafControl.freeze();
  try {
    await act(async () => { useAppStore.getState().closeWorkshopPreview(); });
    // Intermediate pin (frozen clock, deterministic): dialog still
    // exiting (present), tile NOT focused, and retry+exit callbacks are
    // genuinely QUEUED under the freeze (pending > 0 proves scheduling).
    expect(screen.queryByRole('dialog', { name: 'Workshop Preview' })).not.toBeNull();
    expect(rafControl.pendingCount()).toBeGreaterThan(0);
    const tileDuringExit = screen.getByRole('button', { name: 'Preview Test mountain' });
    expect(document.activeElement).not.toBe(tileDuringExit);
    // Step queued frames ONE AT A TIME at a FROZEN timestamp (framer
    // progress stays zero; the timestamp-agnostic retry continuations
    // genuinely re-check against the present dialog). FIFO rotation over
    // several steps runs the tryRestore continuations during the exit —
    // exercising the retry while frozen, not just asserting its absence.
    const frozenTs = performance.now();
    let steppedWhilePresent = 0;
    for (let step = 0; step < 8 && rafControl.pendingCount() > 0; step += 1) {
      if (screen.queryByRole('dialog', { name: 'Workshop Preview' }) === null) break;
      const stepped = rafControl.stepOne(frozenTs);
      if (!stepped) break;
      await act(async () => {});
      if (screen.queryByRole('dialog', { name: 'Workshop Preview' }) !== null) {
        steppedWhilePresent += 1;
        expect(document.activeElement).not.toBe(tileDuringExit);
      }
    }
    expect(steppedWhilePresent).toBeGreaterThan(0);
    expect(screen.queryByRole('dialog', { name: 'Workshop Preview' })).not.toBeNull();
    expect(rafControl.pendingCount()).toBeGreaterThan(0); // continuations requeued under freeze
    // Narrow window: focus a real control now — after the retry
    // continuations ran during the exit, before the next (dialog-gone)
    // check fires on thaw.
    await act(async () => { searchInput.focus(); });
    expect(document.activeElement).toBe(searchInput);
    expect(document.activeElement).not.toBe(tileDuringExit);
  } finally {
    // Thaw: queued callbacks replay through the real clock — otherwise
    // the retry continuation is stranded and the post-dialog asserts
    // below would pass vacuously.
    rafControl.thaw();
  }
  // Frames advance past dialog-gone: the scheduled continuation must see
  // the real control and NOT steal focus to the tile.
  await vi.waitFor(() => expect(screen.queryByRole('dialog', { name: 'Workshop Preview' })).toBeNull(), { timeout: 5000 });
  const tileAfter = screen.getByRole('button', { name: 'Preview Test mountain' });
  await act(async () => { await new Promise((r) => setTimeout(r, 80)); });
  expect(document.activeElement).toBe(searchInput);
  expect(document.activeElement).not.toBe(tileAfter);
});

it('guest pin restructure #92k: probe fails after CLOSE but before unmount (closed-mounted settle) publishes the retained unavailable keyed by the captured id', async () => {
  // Distinct from the settle-after-unmount leg above: here the component
  // is STILL MOUNTED (exiting) when the probe fails — preview is already
  // undefined (the previewIdRef-cleared-in-old-code state), so a publish
  // gated on the preview still being open, or keyed off a cleared ref,
  // would skip it. The retained stale must reach the store NOW at settle,
  // and survive the subsequent unmount cleanup + remount recapture.
  useAppStore.setState({ inspectedWorkshop: item, guestAvailability: { '1234567890': 'unavailable' } });
  const probeRejecters: Array<(e: Error) => void> = [];
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_guest_availability') return new Promise<Record<string, string>>((_resolve, reject) => { probeRejecters.push(reject); });
    return {};
  });
  const first = render(<WorkshopPreviewModal />);
  expect((await screen.findByRole('button', { name: 'Not on GGNetwork' }) as HTMLButtonElement).disabled).toBe(true);
  await vi.waitFor(() => expect(probeRejecters).toHaveLength(1));
  expect(useAppStore.getState().guestAvailability['1234567890']).toBeUndefined();
  // Close while the probe is in flight: preview -> undefined, component
  // still mounted. Nothing may publish yet (probe has not settled).
  await act(async () => { useAppStore.getState().closeWorkshopPreview(); });
  expect(useAppStore.getState().guestAvailability['1234567890']).toBeUndefined();
  // Fail the probe in this closed-but-mounted window.
  await act(async () => { probeRejecters[0](new Error('probe down after close')); });
  await act(async () => {});
  expect(useAppStore.getState().guestAvailability['1234567890']).toBe('unavailable');
  // Unmount cleanup must not drop it, and a remount recaptures it.
  first.unmount();
  expect(useAppStore.getState().guestAvailability['1234567890']).toBe('unavailable');
  await act(async () => { useAppStore.setState({ inspectedWorkshop: item }); });
  render(<WorkshopPreviewModal />);
  await vi.waitFor(() => expect(probeRejecters).toHaveLength(2));
  expect((screen.getByRole('button', { name: 'Not on GGNetwork' }) as HTMLButtonElement).disabled).toBe(true);
  await act(async () => { probeRejecters[1](new Error('probe down again')); });
  await act(async () => {});
  expect(useAppStore.getState().guestAvailability['1234567890']).toBe('unavailable');
});

it('modal-close !dialog guard: focus stranded on <body> DURING the exit does not take the tile while the dialog exists, then takes it once gone', async () => {
  // Round-24 #94: the retry's `ae === body && !dialog` conjunction, staged
  // from the body side (the narrow-window twin stages a real control).
  // While the dialog still exists the tile must NOT be focused even with
  // focus on <body> — deleting the !dialog half would restore it during
  // the exit, visibly behind/under the closing modal.
  let releaseInspect!: (v: typeof item) => void;
  const inspectGate = new Promise<typeof item>((resolve) => { releaseInspect = resolve; });
  invokeMock.mockImplementation(async (cmd: string, args?: { query?: { page: number }; urlOrId?: string }) => {
    if (cmd === 'steam_browse_workshop') return { ...page, page: args?.query?.page ?? 1 };
    if (cmd === 'steam_inspect_url') return inspectGate;
    return { residentBytes: 32 * 1024 * 1024 };
  });
  render(<><WorkshopBrowser /><WorkshopPreviewModal /></>);
  const tile = await screen.findByRole('button', { name: 'Preview Test mountain' });
  await act(async () => { tile.focus(); });
  await act(async () => { fireEvent.click(tile); });
  document.body.tabIndex = -1;
  try {
    await act(async () => { document.body.focus(); });
    expect(document.activeElement).toBe(document.body);
  } finally {
    document.body.removeAttribute('tabindex');
  }
  await act(async () => { releaseInspect(item); });
  expect(await screen.findByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
  // Drain ONE real frame before stubbing: preview()'s settle rAF (queued on
  // the real clock when the inspect landed, while the modal was open) fires
  // in FIFO order ahead of ours and is consumed harmlessly (its tile-restore
  // condition requires no open preview). Left undrained it leaked past the
  // stub install and focused the tile after close — flaking the body asserts
  // below under load.
  await act(async () => { await new Promise<void>((resolve) => { requestAnimationFrame(() => resolve()); }); });
  expect(await screen.findByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
  // Round-36 #19: freeze via the hoisted rafControl (framer captured it
  // at import, so the exit loop queues under the freeze too). The exit
  // cannot complete mid-assertion under load, deterministically.
  rafControl.freeze();
  document.body.tabIndex = -1;
  try {
    await act(async () => { useAppStore.getState().closeWorkshopPreview(); });
    // During the frozen exit: dialog present, retry+exit callbacks queued
    // (pending > 0), focus stranded on <body>, tile NOT focused yet (the
    // !dialog half of the guard).
    expect(screen.queryByRole('dialog', { name: 'Workshop Preview' })).not.toBeNull();
    expect(rafControl.pendingCount()).toBeGreaterThan(0);
    await act(async () => { document.body.focus(); });
    expect(document.activeElement).toBe(document.body);
    const tileDuringExit = screen.getByRole('button', { name: 'Preview Test mountain' });
    expect(document.activeElement).not.toBe(tileDuringExit);
    // Step frames ONE AT A TIME while the dialog is still present: the
    // retry's continuations re-check `ae === body && !dialog` each frame.
    // A frozen-clock assert alone would pass even with the !dialog half
    // deleted (the retry never ran) — stepping lets those checks RUN
    // against a present dialog: tile unfocused, focus on <body> after
    // every stepped frame. One-at-a-time (never a batch). Frozen frame
    // TIMESTAMP keeps framer progress at zero (dialog stays) while the
    // timestamp-agnostic retry checks run. FIFO rotation over 12 steps
    // runs every queued continuation (retry included) repeatedly.
    const frozenFrameTime = performance.now();
    let steppedWhileDialogPresent = 0;
    for (let step = 0; step < 12 && rafControl.pendingCount() > 0; step += 1) {
      if (screen.queryByRole('dialog', { name: 'Workshop Preview' }) === null) break;
      if (!rafControl.stepOne(frozenFrameTime)) break;
      await act(async () => {});
      if (screen.queryByRole('dialog', { name: 'Workshop Preview' }) !== null) {
        steppedWhileDialogPresent += 1;
        expect(document.activeElement).toBe(document.body);
        expect(document.activeElement).not.toBe(tileDuringExit);
      }
    }
    // Several retry/exit frames genuinely ran against the PRESENT dialog
    // (otherwise the loop above proved nothing), the frozen timestamp
    // kept the exit incomplete, and continuations remain queued (the
    // retry requeued itself while ae===body with a dialog present).
    expect(steppedWhileDialogPresent).toBeGreaterThanOrEqual(4);
    expect(screen.queryByRole('dialog', { name: 'Workshop Preview' })).not.toBeNull();
    expect(rafControl.pendingCount()).toBeGreaterThan(0);
  } finally {
    // Thaw: queued callbacks replay through the real clock, or the retry
    // continuation is stranded and the tile never restores.
    rafControl.thaw();
    document.body.removeAttribute('tabindex');
  }
  // Once the dialog is gone, the retry takes the tile from <body>.
  await vi.waitFor(() => expect(screen.queryByRole('dialog', { name: 'Workshop Preview' })).toBeNull(), { timeout: 5000 });
  const tileAfter = screen.getByRole('button', { name: 'Preview Test mountain' });
  await vi.waitFor(() => expect(document.activeElement).toBe(tileAfter), { timeout: 5000 });
});

it('round-27 #26 failed-start origin clearing: failed GG start → external download progress → settle refocus is not locked to the dead GG attempt origin', async () => {
  useAppStore.setState({ inspectedWorkshop: item, wallpapers: [], guestAvailability: { '1234567890': 'available' }, downloadsById: {} });
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_guest_availability') return { '1234567890': 'available' };
    if (cmd === 'steam_download_workshop_item') throw new Error('GGNetwork requires its own account for this wallpaper.');
    return {};
  });
  render(<WorkshopPreviewModal />);
  const ggButton = await screen.findByRole('button', { name: 'Download via GGNetwork' });
  await act(async () => { ggButton.focus(); });
  expect(document.activeElement).toBe(ggButton);
  await act(async () => { fireEvent.click(ggButton); });
  expect(invokeMock).toHaveBeenCalledWith('steam_download_workshop_item', { urlOrId: item.workshopId, source: 'ggnetwork' });
  // The GG start FAILS before enqueueing any progress: its recorded focus
  // origin (button + attempt token) must be cleared at settle, and the
  // settle refocus lands back on the (still-mounted) GG button.
  expect(await screen.findByText(/GGNetwork requires its own account/)).toBeTruthy();
  await vi.waitFor(() => expect(document.activeElement).toBe(ggButton));
  // An EXTERNAL attempt (Library card / another surface) now downloads the
  // same item: progress arrives with NO modal start behind it.
  await act(async () => {
    useAppStore.setState({ downloadsById: { '1234567890': { workshopId: '1234567890', title: item.title, progressPercent: 40, state: 'downloading' } as never } });
  });
  const cancelDownload = await screen.findByRole('button', { name: 'Cancel download' });
  // The starting→downloading handoff lands on the downloading Cancel (the
  // download buttons unmounted) — NOT re-locked to the dead GG origin.
  await vi.waitFor(() => expect(document.activeElement).toBe(cancelDownload));
  // External progress FINISHES: the downloading→finished settle must
  // refocus to a LIVE successor (the current primary download button),
  // never the dead GG attempt's captured (now-detached) button node and
  // never strand focus on <body>.
  await act(async () => {
    useAppStore.setState({ downloadsById: { '1234567890': { workshopId: '1234567890', title: item.title, progressPercent: 100, state: 'completed' } as never } });
  });
  await vi.waitFor(() => {
    const active = document.activeElement;
    expect(active).not.toBe(document.body);
    expect(active).not.toBe(cancelDownload);
    expect(active).not.toBe(ggButton); // the dead origin's captured node (detached by the swap)
    expect((active as HTMLElement)?.textContent).toMatch(/Download via GGNetwork|Download with Steam/);
  });
  expect(ggButton.isConnected).toBe(false); // dead origin node really is detached now
  // The live successor is the CURRENTLY ENABLED download action: the
  // remounted GG primary is disabled while its availability reprobes, so
  // the generic successor chain lands on Download with Steam — crucially
  // the live node, not the dead origin's captured GG button.
  expect(document.activeElement).toBe(screen.getByRole('button', { name: 'Download with Steam' }));
  expect((document.activeElement as HTMLElement).isConnected).toBe(true);
});

it('round-55 #95: tile-id PER-READ-VARYING twin (two tiles) — two browse items whose workshopId getters return a NEW value on every read each capture ONE agreement id (data-attr = aria-describedby target = click inspect id), and the two tiles never share or swap ids', async () => {
  const makeVarying = (title: string, base: number) => {
    let reads = 0;
    const entry: Record<string, unknown> = { ...item, title };
    Object.defineProperty(entry, 'workshopId', {
      configurable: true, enumerable: true,
      get() { reads += 1; return String(base + reads); },
    });
    return { entry, reads: () => reads };
  };
  const a = makeVarying('Vary A Mountain', 3100000000);
  const b = makeVarying('Vary B Mountain', 3200000000);
  invokeMock.mockImplementation(async (cmd: string, args?: { urlOrId?: string }) => (
    cmd === 'steam_browse_workshop' ? { ...page, items: [a.entry, b.entry], totalItems: 2 }
    : cmd === 'steam_inspect_url' ? { ...item, workshopId: args?.urlOrId ?? item.workshopId }
    : { residentBytes: 32 * 1024 * 1024 }
  ));
  render(<WorkshopBrowser />);
  await screen.findByRole('button', { name: 'Preview Vary A Mountain' });
  await screen.findByRole('button', { name: 'Preview Vary B Mountain' });
  expect(a.reads()).toBeGreaterThanOrEqual(2);
  expect(b.reads()).toBeGreaterThanOrEqual(2);
  // Agreement poll: within any single render pass, each tile's data-attr,
  // aria-describedby target and description element agree, and the two
  // tiles never share an id. (Ids re-snapshot per render as the getters
  // vary, so click-time ids are read from the DOM at each click below.)
  await vi.waitFor(() => {
    const ids: string[] = [];
    for (const title of ['Vary A Mountain', 'Vary B Mountain']) {
      const tile = screen.getByRole('button', { name: `Preview ${title}` });
      const id = tile.getAttribute('data-workshop-tile')!;
      expect(id).toBeTruthy();
      expect(tile.getAttribute('aria-describedby')).toBe(`workshop-tile-desc-${id}`);
      expect(document.getElementById(`workshop-tile-desc-${id}`)).toBeTruthy();
      ids.push(id);
    }
    expect(ids[0]).not.toBe(ids[1]); // never a shared/swapped id
  });
  const inspectIds: string[] = [];
  for (const title of ['Vary A Mountain', 'Vary B Mountain']) {
    const tile = screen.getByRole('button', { name: `Preview ${title}` });
    const clickId = tile.getAttribute('data-workshop-tile');
    expect(clickId).toBeTruthy();
    expect(tile.getAttribute('aria-describedby')).toBe(`workshop-tile-desc-${clickId}`);
    await act(async () => { fireEvent.click(tile); });
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd, args]) => cmd === 'steam_inspect_url' && (args as { urlOrId?: string })?.urlOrId === clickId)).toBe(true));
    inspectIds.push(clickId!);
    // Close the preview before clicking the next tile (tiles disable while previewing).
    await act(async () => { useAppStore.setState({ inspectedWorkshop: null }); });
    await act(async () => {});
  }
  expect(new Set(inspectIds).size).toBe(2); // each click inspected its OWN tile's captured id
});

it('round-55 #95: preview-modal cancel-ACKED + start-RESOLVES twin — the acked-during-starting record clears the Cancelling marks when the start settles successfully (no strand, no error toast), and a SECOND Cancel click while Cancelling… does not re-invoke the cancel', async () => {
  useFeedback.setState({ toasts: [] });
  let releaseDownload!: () => void;
  const downloadGate = new Promise<void>((resolve) => { releaseDownload = resolve; });
  const downloadStub = vi.fn(async () => { await downloadGate; });
  const cancelStub = vi.fn(async () => true);
  const realDownload = useAppStore.getState().downloadWorkshopItem;
  const realCancel = useAppStore.getState().cancelWorkshopDownload;
  await act(async () => {
    useAppStore.setState({
      inspectedWorkshop: item,
      guestAvailability: { '1234567890': 'available' },
      downloadsById: {},
      downloadWorkshopItem: downloadStub as never,
      cancelWorkshopDownload: cancelStub as never,
    });
  });
  invokeMock.mockImplementation(async (cmd: string) => cmd === 'steam_guest_availability' ? { '1234567890': 'available' } : {});
  render(<WorkshopPreviewModal />);
  try {
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Download with Steam' })); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Cancel' })); });
    await act(async () => {});
    expect(screen.getByRole('button', { name: 'Cancelling…' })).toBeTruthy();
    expect(isDownloadCancelling('1234567890')).toBe(true);
    expect(cancelStub).toHaveBeenCalledTimes(1);
    // Second Cancel activation while Cancelling…: the mark/button state
    // must not re-enter the cancel flight.
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Cancelling…' })); });
    await act(async () => {});
    expect(cancelStub).toHaveBeenCalledTimes(1);
    // The start RESOLVES: the acked record clears both marks in its finally.
    await act(async () => { releaseDownload(); });
    await act(async () => {});
    await vi.waitFor(() => expect(screen.queryByRole('button', { name: 'Cancelling…' })).toBeNull());
    expect(isDownloadCancelling('1234567890')).toBe(false);
    expect(screen.queryByRole('button', { name: 'Starting download…' })).toBeNull();
    expect((screen.getByRole('button', { name: 'Download with Steam' }) as HTMLButtonElement).disabled).toBe(false);
    expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(false);
  } finally {
    try { releaseDownload(); } catch { /* already released */ }
    await act(async () => {});
    try { await act(async () => { useAppStore.setState({ downloadWorkshopItem: realDownload, cancelWorkshopDownload: realCancel }); }); } catch { /* keep restoring */ }
    clearDownloadCancelling('1234567890');
    expect(useAppStore.getState().downloadWorkshopItem).toBe(realDownload);
    expect(useAppStore.getState().cancelWorkshopDownload).toBe(realCancel);
  }
});
