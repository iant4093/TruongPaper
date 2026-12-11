// @vitest-environment jsdom
// tests/workshopBrowserFocus.test.tsx — WorkshopBrowser focus-restoration legs.
//
// These live in their own file (not workshopBrowser.test.tsx) because that
// file's earlier fake-timer tests leave the global requestAnimationFrame
// permanently dead (a sinon fake bound to an uninstalled clock that never
// fires again, even after vi.useRealTimers() — probed empirically): the
// inspect-settle restore schedules via rAF and framer-motion's modal exit
// loop captured the dead rAF at import, so neither can complete there.
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
const invokeMock = vi.fn();
vi.mock('@tauri-apps/api/core', () => ({ invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args), convertFileSrc: (p: string) => p }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}) }));
import { WorkshopBrowser } from '../src/components/WorkshopBrowser';
import { WorkshopPreviewModal } from '../src/components/WorkshopPreviewModal';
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
afterEach(() => { cleanup(); document.body.removeAttribute('tabindex'); });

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
  render(<><WorkshopBrowser /><WorkshopPreviewModal /></>);
  const tile = await screen.findByRole('button', { name: 'Preview Test mountain' });
  await act(async () => { tile.focus(); });
  expect(document.activeElement).toBe(tile);
  await act(async () => { fireEvent.click(tile); });
  expect(await screen.findByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
  // Replay the disabled-tile drop BEFORE the close (a browser drops the
  // disabled tile's focus to <body> at preview start; jsdom keeps it, and
  // the modal's own focus handling otherwise masks the path): with focus
  // stranded on <body> at close time, the inspected-id → null effect in
  // WorkshopBrowser must restore the activated tile itself (prev=body gate).
  document.body.tabIndex = -1;
  try {
    await act(async () => { document.body.focus(); });
    expect(document.activeElement).toBe(document.body);
  } finally {
    document.body.removeAttribute('tabindex');
  }
  await act(async () => { useAppStore.getState().closeWorkshopPreview(); });
  // The dialog exits via AnimatePresence: wait for the exit to finish and
  // the dialog to unmount before asserting where focus landed.
  await vi.waitFor(() => expect(screen.queryByRole('dialog', { name: 'Workshop Preview' })).toBeNull(), { timeout: 5000 });
  const tileAfter = screen.getByRole('button', { name: 'Preview Test mountain' });
  await vi.waitFor(() => expect(document.activeElement).toBe(tileAfter), { timeout: 5000 });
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
  // The unmount-cleanup preservation branch (WorkshopPreviewModal: a
  // settled failed probe restores only the retained stale into the module
  // snapshot, so unmount must publish it into the store before clearing
  // the snapshot — otherwise a remount recaptures NOTHING and, when its
  // recheck fails again, the GG button wrongly re-enables). This is the
  // settled-failed twin of the in-flight unmount/remount pin in
  // workshopBrowser.test.tsx (probe still pending at unmount there).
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
  // Probe 1 SETTLES BY FAILING: stale unavailable stands, store entry was
  // dropped at probe start (the stale lives only in the module snapshot).
  await act(async () => { probeRejecters[0](new Error('probe down')); });
  await act(async () => {});
  expect((screen.getByRole('button', { name: 'Not on GGNetwork' }) as HTMLButtonElement).disabled).toBe(true);
  expect(useAppStore.getState().guestAvailability['1234567890']).toBeUndefined();
  // REAL unmount: the cleanup must publish the settled stale into the
  // store (and clear the snapshot copy) before the remount recaptures it.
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
