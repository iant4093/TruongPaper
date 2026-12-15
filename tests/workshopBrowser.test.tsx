// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
const invokeMock = vi.fn();
vi.mock('@tauri-apps/api/core', () => ({ invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args), convertFileSrc: (p: string) => p }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}) }));
import { WorkshopBrowser } from '../src/components/WorkshopBrowser';
import { WorkshopPreviewModal } from '../src/components/WorkshopPreviewModal';
import { ResourceUsage } from '../src/components/ResourceUsage';
import { DownloadCard, clearDownloadCancelling, isDownloadCancelling, markDownloadCancelling, useCancellingDownloads } from '../src/components/WallpaperCard';
import { useAppStore } from '../src/store/useAppStore';
import { useFeedback } from '../src/store/feedback';
import type { WorkshopBrowsePage } from '../src/types/ipc';
const item = { workshopId: '1234567890', title: 'Test mountain', author: 'Artist', subscribers: 2000, rating: 4, tags: ['Scene'], previewUrl: '', description: '', fileSizeBytes: 1, timeUpdated: 0 };
const page: WorkshopBrowsePage = { items: [item], page: 1, totalPages: 3, totalItems: 90, tagGroups: [{name:'Type',tags:[{tag:'Scene',label:'Scene'}]}] };
const initial = useAppStore.getState();
const initialFeedbackAsk = useFeedback.getState().ask;
const expectLastBrowse = (args: unknown) => {
  const browses = invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_browse_workshop');
  expect(browses[browses.length - 1]).toEqual(['steam_browse_workshop', args]);
};
beforeEach(() => {
  useAppStore.setState(initial, true);
  invokeMock.mockReset();
  invokeMock.mockImplementation(async (cmd: string, args?: {query?: {page:number}; urlOrId?: string}) => cmd === 'steam_browse_workshop' ? { ...page, page: args?.query?.page ?? 1 } : cmd === 'steam_inspect_url' ? { ...item, workshopId: args?.urlOrId ?? item.workshopId } : {residentBytes: 32 * 1024 * 1024});
});
afterEach(() => { cleanup(); vi.useRealTimers(); useFeedback.setState({ ask: initialFeedbackAsk }); });
it('browses, filters, and pages without a login or download', async () => {
  render(<WorkshopBrowser />);
  await screen.findByRole('button', {name:'Preview Test mountain'});
  expect(invokeMock.mock.calls.every(([cmd]) => cmd === 'steam_browse_workshop' || cmd === 'steam_guest_availability')).toBe(true);
  // Seed a search term first: every later query must preserve it (full-object
  // equality below, not just the field each interaction changes).
  const searchInput = screen.getByLabelText('Search Steam Workshop');
  fireEvent.change(searchInput, { target: { value: 'mountain' } });
  await act(async () => { fireEvent.submit(searchInput.closest('form')!); });
  expectLastBrowse({query:{search:'mountain',sort:'trending',page:1,days:7,tags:[]}});
  fireEvent.click(screen.getByRole('button', { name: /^Filters/ }));
  fireEvent.click(screen.getByRole('combobox', { name: 'Workshop type' }));
  await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Scene' })); });
  expectLastBrowse({query:{search:'mountain',sort:'trending',page:1,days:7,tags:['Scene']}});
  await act(async () => { fireEvent.click(screen.getByLabelText('Next Workshop page')); });
  // Full equality: Next changes ONLY the page — search, sort, days and tags survive.
  expectLastBrowse({query:{search:'mountain',sort:'trending',page:2,days:7,tags:['Scene']}});
  fireEvent.click(screen.getByRole('combobox', { name: 'Workshop sort' }));
  await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Newest' })); });
  // Sort resets the page to 1 but preserves search/tags/days exactly.
  expectLastBrowse({query:{search:'mountain',sort:'newest',page:1,days:7,tags:['Scene']}});
  // Still no login or download after the filter/page/sort interactions.
  expect(invokeMock.mock.calls.every(([cmd]) => cmd === 'steam_browse_workshop' || cmd === 'steam_guest_availability')).toBe(true);
  expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'steam_login_credentials' || cmd === 'steam_login_qr' || cmd === 'steam_download_workshop_item')).toBe(false);
});
it('round-44 #95: SYNCHRONOUSLY throwing browse invoke — error banner lands, loading released (aria-busy false), Retry heals and browses', async () => {
  // Non-async invoke implementation: the throw escapes invoke() itself
  // (not a rejected promise). The browse effect promise-normalizes it
  // into the error handler — a missing normalization would strand
  // `loading` true with no banner.
  invokeMock.mockImplementation((cmd: string, _args?: {query?: {page:number}}) => {
    if (cmd === 'steam_browse_workshop') throw new Error('sync browse exploded44');
    return Promise.resolve({residentBytes: 32 * 1024 * 1024}) as never;
  });
  render(<WorkshopBrowser />);
  const alert = await screen.findByRole('alert');
  expect(alert.textContent).toContain('sync browse exploded44');
  const grid = document.querySelector('.workshop-browse-grid')!;
  expect(grid.getAttribute('aria-busy')).toBe('false');
  expect(screen.queryByRole('button', {name:'Preview Test mountain'})).toBeNull();
  // Heal the invoke and Retry from the banner: the same query refetches.
  invokeMock.mockImplementation(async (cmd: string, args?: {query?: {page:number}; urlOrId?: string}) => cmd === 'steam_browse_workshop' ? { ...page, page: args?.query?.page ?? 1 } : cmd === 'steam_inspect_url' ? { ...item, workshopId: args?.urlOrId ?? item.workshopId } : {residentBytes: 32 * 1024 * 1024});
  await act(async () => { fireEvent.click(screen.getByRole('button', {name:'Retry'})); });
  expect(await screen.findByRole('button', {name:'Preview Test mountain'})).toBeTruthy();
  expect(screen.queryByRole('alert')).toBeNull();
});
it('previews a result and downloads only after the explicit button', async () => {
  render(<><WorkshopBrowser /><WorkshopPreviewModal /></>);
  const result = await screen.findByRole('button', {name:'Preview Test mountain'});
  await act(async () => { fireEvent.click(result); });
  // The click inspects exactly the clicked result's id (keyed mock).
  expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_inspect_url')).toEqual([['steam_inspect_url', { urlOrId: item.workshopId }]]);
  expect(screen.getByRole('dialog', {name:'Workshop Preview'})).toBeTruthy();
  expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'steam_download_workshop_item')).toBe(false);
  // The REAL backend signed-out string (commands/steam.rs: "Sign in to
  // Steam first (QR code or username/password)"), not an invented fixture
  // spelling — the preview's login-error regex must match what Rust sends.
  invokeMock.mockImplementation(async (cmd) => { if (cmd === 'steam_download_workshop_item') throw new Error('Sign in to Steam first (QR code or username/password)'); return item; });
  await act(async () => { fireEvent.click(screen.getByRole('button', {name:'Download with Steam'})); });
  expect(invokeMock).toHaveBeenCalledWith('steam_download_workshop_item', { urlOrId: item.workshopId, source: 'steam' });
  expect(useAppStore.getState().authModalOpen).toBe(true);
  // The login failure must KEEP the preview: the inspected item is still
  // the store's preview, and once the auth sheet closes the preview
  // dialog is back (not discarded by the failed download's auth detour).
  expect(useAppStore.getState().inspectedWorkshop).toMatchObject({ workshopId: item.workshopId });
  // Close via the REAL closeSteamAuthModal action (the store path the
  // auth sheet's own close button drives), not a raw authModalOpen poke:
  // the preview must come back through the genuine close transition.
  await act(async () => { useAppStore.getState().closeSteamAuthModal(); });
  expect(useAppStore.getState().authModalOpen).toBe(false);
  expect(screen.getByRole('dialog', {name:'Workshop Preview'})).toBeTruthy();
  // A NON-login Steam download failure keeps the preview open in place
  // (no auth sheet) and surfaces its own error inside the preview.
  invokeMock.mockImplementation(async (cmd) => { if (cmd === 'steam_download_workshop_item') throw new Error('Disk full while writing the download'); return item; });
  await act(async () => { fireEvent.click(screen.getByRole('button', {name:'Download with Steam'})); });
  expect(useAppStore.getState().authModalOpen).toBe(false);
  expect(screen.getByRole('dialog', {name:'Workshop Preview'})).toBeTruthy();
  expect(useAppStore.getState().inspectedWorkshop).toMatchObject({ workshopId: item.workshopId });
  expect(screen.getByRole('alert').textContent).toContain('Disk full while writing the download');
});
it('offers Sign in (without opening it) when previewing needs a Steam login [DEFENSIVE-ONLY pin]', async () => {
  // HONESTY NOTE: the inspect path CANNOT emit this string today.
  // fetch_workshop_preview (truongpaper-steam metadata.rs) queries the
  // UNAUTHENTICATED Steam Web API; every error it can produce is a
  // workshop/Steam-response error (oversized/unreadable response, result
  // code, banned, wrong AppID, mismatched item, parse errors) — never a
  // login error. "Sign in to Steam first (QR code or username/password)"
  // is a real Rust string but from saved_username on the DOWNLOAD path
  // (commands/steam.rs), not the inspect path. The browser's
  // /^(sign in to steam|steam login required)/i arm is therefore pinned
  // here as DEFENSIVE-ONLY behavior: if a future backend/wrapper ever
  // surfaces a login-worded inspect failure, the Sign in offer appears.
  // This test pins that defensive UI behavior, not a reachable claim
  // about today's inspect errors. FIRST regex alternative.
  const loginError = 'Sign in to Steam first (QR code or username/password)';
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_browse_workshop') return page;
    if (cmd === 'steam_guest_availability') return {};
    if (cmd === 'steam_inspect_url') throw new Error(loginError);
    return {};
  });
  render(<><WorkshopBrowser /><WorkshopPreviewModal /></>);
  const result = await screen.findByRole('button', { name: 'Preview Test mountain' });
  await act(async () => { fireEvent.click(result); });
  expect(await screen.findByText(loginError)).toBeTruthy();
  expect(useAppStore.getState().authModalOpen).toBe(false);
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Sign in' })); });
  expect(useAppStore.getState().authModalOpen).toBe(true);
  // Successful preview clears the failed-inspect error AND its Sign-in
  // offer: close the auth sheet, let the inspect succeed, preview again —
  // the preview dialog opens and neither the old error text nor a Sign in
  // button remains.
  await act(async () => { useAppStore.setState({ authModalOpen: false }); });
  invokeMock.mockImplementation(async (cmd: string, args?: { urlOrId?: string }) => {
    if (cmd === 'steam_browse_workshop') return page;
    if (cmd === 'steam_guest_availability') return {};
    if (cmd === 'steam_inspect_url') return { ...item, workshopId: args?.urlOrId ?? item.workshopId };
    return {};
  });
  await act(async () => { fireEvent.click(await screen.findByRole('button', { name: 'Preview Test mountain' })); });
  expect(await screen.findByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
  expect(screen.queryByText(loginError)).toBeNull();
  expect(screen.queryByRole('button', { name: 'Sign in' })).toBeNull();
});
it('offers Sign in for the SECOND login-error alternative ("Steam login required") [DEFENSIVE-ONLY pin]', async () => {
  // The other arm of the same WorkshopBrowser regex — a login-worded
  // inspect failure must offer Sign in exactly like the first alternative
  // above (dropping either alternative loses one leg). DEFENSIVE-ONLY
  // for the same reason as that pin: "Steam login required" appears
  // NOWHERE in the Rust sources and the unauthenticated inspect path
  // cannot emit it today; this pins the retained regex arm's behavior.
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_browse_workshop') return page;
    if (cmd === 'steam_guest_availability') return {};
    if (cmd === 'steam_inspect_url') throw new Error('Steam login required');
    return {};
  });
  render(<WorkshopBrowser />);
  const result = await screen.findByRole('button', { name: 'Preview Test mountain' });
  await act(async () => { fireEvent.click(result); });
  expect(await screen.findByText('Steam login required')).toBeTruthy();
  expect(screen.getByRole('button', { name: 'Sign in' })).toBeTruthy();
  expect(useAppStore.getState().authModalOpen).toBe(false);
});
it('WorkshopPreviewModal opens auth for the SECOND login-error alternative on a Steam download ("Steam login required")', async () => {
  // The modal's download-failure regex /^(sign in to steam|steam login
  // required)/i (source === 'steam' only): BOTH arms must open the auth
  // sheet here too. Arm 1 ("Sign in to Steam first…", the real
  // saved_username download string) is pinned by the download test above;
  // this is arm 2 in the MODAL (the browser-side arm-2 pin above covers
  // WorkshopBrowser's inspect-error regex — a component-local regex edit
  // dropping one arm in either component must fail its own pin).
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_browse_workshop') return page;
    if (cmd === 'steam_guest_availability') return {};
    if (cmd === 'steam_download_workshop_item') throw new Error('Steam login required');
    return item;
  });
  render(<><WorkshopBrowser /><WorkshopPreviewModal /></>);
  const result = await screen.findByRole('button', { name: 'Preview Test mountain' });
  await act(async () => { fireEvent.click(result); });
  expect(await screen.findByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Download with Steam' })); });
  expect(invokeMock).toHaveBeenCalledWith('steam_download_workshop_item', { urlOrId: item.workshopId, source: 'steam' });
  expect(useAppStore.getState().authModalOpen).toBe(true);
  // The preview is kept behind the auth sheet, like arm 1.
  expect(useAppStore.getState().inspectedWorkshop).toMatchObject({ workshopId: item.workshopId });
});
it('hides Sign in when the failed inspect error is NOT a login error', async () => {
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_browse_workshop') return page;
    if (cmd === 'steam_guest_availability') return {};
    // The REAL not-found string the inspect path emits
    // (parse_published_file_details: result != 1 bail), for this item's id.
    if (cmd === 'steam_inspect_url') throw new Error(`Workshop item #${item.workshopId} was not found (Steam result code 9)`);
    return {};
  });
  render(<WorkshopBrowser />);
  const result = await screen.findByRole('button', { name: 'Preview Test mountain' });
  await act(async () => { fireEvent.click(result); });
  expect(await screen.findByText(`Workshop item #${item.workshopId} was not found (Steam result code 9)`)).toBeTruthy();
  // The error shows, but no Sign in offer (signing in cannot fix a missing
  // item) and no auth sheet.
  expect(screen.queryByRole('button', { name: 'Sign in' })).toBeNull();
  expect(useAppStore.getState().authModalOpen).toBe(false);
});
it('keeps the newest preview when an older inspect resolves late', async () => {
  const resolvers: Array<(value: typeof item) => void> = [];
  invokeMock.mockImplementation(() => new Promise((done) => { resolvers.push(done); }));
  const first = useAppStore.getState().inspectWorkshopUrl('111');
  const second = useAppStore.getState().inspectWorkshopUrl('222');
  resolvers[1]({ ...item, workshopId: '222', title: 'Newer' });
  await second;
  expect(useAppStore.getState().inspectedWorkshop).toMatchObject({ workshopId: '222', title: 'Newer' });
  resolvers[0]({ ...item, workshopId: '111', title: 'Stale' });
  await first;
  expect(useAppStore.getState().inspectedWorkshop).toMatchObject({ workshopId: '222', title: 'Newer' });
});
it('keeps a GGNetwork availability error in the preview', async () => {
  useAppStore.setState({ inspectedWorkshop: item });
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_download_workshop_item') throw new Error('GGNetwork requires its own account for this wallpaper.');
    return {};
  });
  render(<WorkshopPreviewModal />);
  // The GG button reads "Checking GGNetwork…" (disabled) while the mount
  // probe is in flight; wait for it to settle to the download offer.
  const ggButton = await screen.findByRole('button', { name: 'Download via GGNetwork' });
  await act(async () => {
    fireEvent.click(ggButton);
  });
  expect(invokeMock).toHaveBeenCalledWith('steam_download_workshop_item', {
    urlOrId: item.workshopId, source: 'ggnetwork',
  });
  expect(useAppStore.getState().authModalOpen).toBe(false);
  expect(screen.getByRole('alert').textContent).toContain('GGNetwork requires its own account');
  // The failed start must release its in-flight marks: both download buttons
  // are usable again (a stuck `starting` would strand the preview inert).
  expect((screen.getByRole('button', { name: 'Download via GGNetwork' }) as HTMLButtonElement).disabled).toBe(false);
  expect((screen.getByRole('button', { name: 'Download with Steam' }) as HTMLButtonElement).disabled).toBe(false);
});
it('a LOGIN-SHAPED GGNetwork failure must NOT open Steam auth (source gate: only steam-sourced login errors open it)', async () => {
  // WorkshopPreviewModal's download catch opens auth only when
  // source === 'steam' AND the message matches the login regex
  // (WorkshopPreviewModal.tsx:580). A GGNetwork start is never
  // Steam-authenticated, so even a byte-identical login-shaped message
  // from the GG path must stay in the preview as its own error.
  useAppStore.setState({ inspectedWorkshop: item });
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_download_workshop_item') throw new Error('Steam login required');
    return {};
  });
  render(<WorkshopPreviewModal />);
  const ggButton = await screen.findByRole('button', { name: 'Download via GGNetwork' });
  await act(async () => { fireEvent.click(ggButton); });
  expect(invokeMock).toHaveBeenCalledWith('steam_download_workshop_item', {
    urlOrId: item.workshopId, source: 'ggnetwork',
  });
  expect(useAppStore.getState().authModalOpen).toBe(false);
  expect(screen.getByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
  expect(screen.getByRole('alert').textContent).toContain('Steam login required');
  // Contrast arm: the SAME message via the Steam button DOES open auth
  // (pinned by the arm-2 Steam test above) — the gate is the source.
  expect((screen.getByRole('button', { name: 'Download via GGNetwork' }) as HTMLButtonElement).disabled).toBe(false);
});

it('Application-type items suppress the GGNetwork action entirely (no GG button, no mirror note; Steam stays)', async () => {
  // workshopTypeFromTags(preview.tags) === 'Application' hides BOTH the GG
  // download button and the GG mirror explainer (an Application is a
  // program from the workshop item itself; the mirror path is not offered
  // for it), while the Steam download remains.
  useAppStore.setState({
    inspectedWorkshop: { ...item, tags: ['Application'] },
    wallpapers: [],
    guestAvailability: { '1234567890': 'available' },
  });
  invokeMock.mockImplementation(async (cmd: string) => cmd === 'steam_guest_availability' ? { '1234567890': 'available' } : {});
  render(<WorkshopPreviewModal />);
  expect(screen.getByText('Application')).toBeTruthy();
  expect(screen.queryByRole('button', { name: 'Download via GGNetwork' })).toBeNull();
  expect(screen.queryByRole('button', { name: 'Not on GGNetwork' })).toBeNull();
  expect(screen.queryByRole('button', { name: 'Checking GGNetwork…' })).toBeNull();
  expect(screen.queryByText(/third-party mirror/)).toBeNull();
  const steamButton = screen.getByRole('button', { name: 'Download with Steam' }) as HTMLButtonElement;
  expect(steamButton.disabled).toBe(false);
});

it('stale-completed leg: a completed-but-NOT-installed progress entry leaves BOTH download buttons enabled (not installed, not downloading)', async () => {
  // downloadsById holds a stale 'completed' entry (e.g. from a previous
  // install that was later deleted) while the item is absent from the
  // library: the modal must offer fresh downloads — the completed state
  // alone must neither hide the actions (installed branch) nor disable
  // them (starting branch).
  useAppStore.setState({
    inspectedWorkshop: item,
    wallpapers: [],
    guestAvailability: { '1234567890': 'available' },
    downloadsById: { '1234567890': { workshopId: '1234567890', title: item.title, progressPercent: 100, state: 'completed' } },
  });
  invokeMock.mockImplementation(async (cmd: string) => cmd === 'steam_guest_availability' ? { '1234567890': 'available' } : {});
  render(<WorkshopPreviewModal />);
  const ggButton = await screen.findByRole('button', { name: 'Download via GGNetwork' });
  expect((ggButton as HTMLButtonElement).disabled).toBe(false);
  const steamButton = screen.getByRole('button', { name: 'Download with Steam' }) as HTMLButtonElement;
  expect(steamButton.disabled).toBe(false);
  // Not masquerading as installed either: no Apply/install branch, no Cancel.
  expect(screen.queryByText('Added to your library')).toBeNull();
  expect(screen.queryByRole('button', { name: 'Apply Now' })).toBeNull();
  expect(screen.queryByRole('button', { name: 'Cancel' })).toBeNull();
  expect(screen.queryByRole('button', { name: /Starting download/ })).toBeNull();
});

const INSTALLED_ID = 'workshop:1234567890';
const installedItem = (type: string) => ({
  wallpaperId: INSTALLED_ID, workshopId: item.workshopId, title: item.title, type,
  userProperties: {}, adjustments: {},
}) as never;
const seedInstalledPreview = (type: string, monitors: Array<{ monitorId: string }>, selectedMonitorId: string | null) => {
  useAppStore.setState({
    inspectedWorkshop: item,
    wallpapers: [installedItem(type)],
    monitors: monitors as never,
    selectedMonitorId,
    guestAvailability: { '1234567890': 'available' },
    downloadsById: {},
  });
};

it('installed Apply Now (positive): selects, applies to the selected display, then closes — in that order, with no trust IPC for a scene', async () => {
  useFeedback.setState({ toasts: [] });
  seedInstalledPreview('scene', [{ monitorId: 'M1' }, { monitorId: 'M2' }], 'M2');
  const selectWallpaper = vi.fn();
  const applyMonitorSource = vi.fn(async () => {});
  useAppStore.setState({ selectWallpaper, applyMonitorSource });
  invokeMock.mockImplementation(async (cmd: string) => cmd === 'steam_guest_availability' ? { '1234567890': 'available' } : {});
  render(<WorkshopPreviewModal />);
  expect(screen.getByText('Added to your library')).toBeTruthy();
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Apply Now' })); });
  expect(selectWallpaper).toHaveBeenCalledWith(INSTALLED_ID);
  expect(applyMonitorSource).toHaveBeenCalledWith('M2', { kind: 'workshop', wallpaperId: INSTALLED_ID });
  expect(selectWallpaper.mock.invocationCallOrder[0]).toBeLessThan(applyMonitorSource.mock.invocationCallOrder[0]);
  await vi.waitFor(() => expect(useAppStore.getState().inspectedWorkshop).toBeNull());
  // No dialog-DOM-null waitFor here: AnimatePresence exit completion
  // depends on requestAnimationFrame, which this file's fake-timer tests
  // can leave permanently dead (see workshopBrowserFocus.test.tsx header)
  // depending on execution order — a DOM-null wait would then time out
  // shuffle-dependently. The exit-complete SIGNAL pinned synchronously
  // is inspectedWorkshop → null above (the modal renders iff a preview
  // is inspected); DOM unmount timing is framer-motion internals,
  // pinned with a live rAF in workshopBrowserFocus.test.tsx.
  // A non-Application never enters the trust gate.
  expect(invokeMock.mock.calls.some(([cmd]) => String(cmd).startsWith('application_'))).toBe(false);
  expect(useFeedback.getState().toasts).toEqual([]);
});

it('installed Apply Now busy/error: Applying… disables + aria-busy, a re-click is a no-op, and a rejecting apply toasts and stays open', async () => {
  useFeedback.setState({ toasts: [] });
  seedInstalledPreview('scene', [{ monitorId: 'M1' }], 'M1');
  const selectWallpaper = vi.fn();
  let rejectApply!: (err: Error) => void;
  const applyMonitorSource = vi.fn(() => new Promise<void>((_resolve, reject) => { rejectApply = reject; }));
  useAppStore.setState({ selectWallpaper, applyMonitorSource });
  invokeMock.mockImplementation(async (cmd: string) => cmd === 'steam_guest_availability' ? { '1234567890': 'available' } : {});
  render(<WorkshopPreviewModal />);
  const applyBtn = screen.getByRole('button', { name: 'Apply Now' });
  await act(async () => { fireEvent.click(applyBtn); });
  const busyBtn = await screen.findByRole('button', { name: 'Applying…' }) as HTMLButtonElement;
  expect(busyBtn.disabled).toBe(true);
  expect(busyBtn.getAttribute('aria-busy')).toBe('true');
  await act(async () => { fireEvent.click(busyBtn); });
  expect(applyMonitorSource).toHaveBeenCalledTimes(1);
  await act(async () => { rejectApply(new Error('apply backend down')); });
  await vi.waitFor(() => expect(useFeedback.getState().toasts.at(-1)).toMatchObject({
    tone: 'error',
    message: 'Could not set the wallpaper: apply backend down',
  }));
  // Busy cleared, preview kept open for a retry, selection already happened.
  const retryBtn = await screen.findByRole('button', { name: 'Apply Now' }) as HTMLButtonElement;
  expect(retryBtn.disabled).toBe(false);
  expect(retryBtn.getAttribute('aria-busy')).toBe('false');
  expect(screen.getByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
  expect(selectWallpaper).toHaveBeenCalledTimes(1);
});

it('installed Apply Now trust DECLINE: busy during the prompt, then the not-run toast — no select, no apply, no set_trusted, preview stays', async () => {
  useFeedback.setState({ toasts: [] });
  seedInstalledPreview('application', [{ monitorId: 'M1' }], 'M1');
  const selectWallpaper = vi.fn();
  const applyMonitorSource = vi.fn(async () => {});
  useAppStore.setState({ selectWallpaper, applyMonitorSource });
  let releaseAsk!: (ok: boolean) => void;
  const askGate = new Promise<boolean>((resolve) => { releaseAsk = resolve; });
  const askStub = vi.fn(async () => askGate);
  useFeedback.setState({ ask: askStub as never, toasts: [] });
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'application_is_trusted') return false;
    if (cmd === 'application_fingerprint') return 'fp-apply-now-decline';
    if (cmd === 'steam_guest_availability') return { '1234567890': 'available' };
    return {};
  });
  render(<WorkshopPreviewModal />);
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Apply Now' })); });
  await vi.waitFor(() => expect(askStub).toHaveBeenCalledTimes(1));
  const busyBtn = screen.getByRole('button', { name: 'Applying…' }) as HTMLButtonElement;
  expect(busyBtn.disabled).toBe(true);
  expect(busyBtn.getAttribute('aria-busy')).toBe('true');
  await act(async () => { releaseAsk(false); });
  await vi.waitFor(() => expect(useFeedback.getState().toasts.at(-1)).toMatchObject({
    tone: 'info',
    message: expect.stringContaining('was not run — it needs your trust first'),
  }));
  expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'application_set_trusted')).toBe(false);
  expect(selectWallpaper).not.toHaveBeenCalled();
  expect(applyMonitorSource).not.toHaveBeenCalled();
  expect(screen.getByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
  const again = await screen.findByRole('button', { name: 'Apply Now' }) as HTMLButtonElement;
  expect(again.disabled).toBe(false);
});

it('round-40 #38: installed Apply Now with a PADDED/CASED Application type (" Application ") takes the canonical trust-prompt path — decline → not-run toast, no select/apply/set_trusted', async () => {
    useFeedback.setState({ toasts: [] });
    // The stored type spelling the backend accepts as an Application:
    // the preview's canonical classifier (isApplicationWallpaperType)
    // must route it into the SAME trust prompt as the exact spelling
    // (the DECLINE leg above) — an exact-match gate would skip the
    // prompt and select+apply blind.
    seedInstalledPreview(' Application ', [{ monitorId: 'M1' }], 'M1');
    const selectWallpaper = vi.fn();
    const applyMonitorSource = vi.fn(async () => {});
    useAppStore.setState({ selectWallpaper, applyMonitorSource });
    let releaseAsk!: (ok: boolean) => void;
    const askGate = new Promise<boolean>((resolve) => { releaseAsk = resolve; });
    const askStub = vi.fn(async () => askGate);
    useFeedback.setState({ ask: askStub as never, toasts: [] });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'application_is_trusted') return false;
      if (cmd === 'application_fingerprint') return 'fp-apply-now-canonical38';
      if (cmd === 'steam_guest_availability') return { '1234567890': 'available' };
      return {};
    });
    render(<WorkshopPreviewModal />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Apply Now' })); });
    await vi.waitFor(() => expect(askStub).toHaveBeenCalledTimes(1));
    const busyBtn = screen.getByRole('button', { name: 'Applying…' }) as HTMLButtonElement;
    expect(busyBtn.disabled).toBe(true);
    expect(busyBtn.getAttribute('aria-busy')).toBe('true');
    await act(async () => { releaseAsk(false); });
    await vi.waitFor(() => expect(useFeedback.getState().toasts.at(-1)).toMatchObject({
      tone: 'info',
      message: expect.stringContaining('was not run — it needs your trust first'),
    }));
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'application_set_trusted')).toBe(false);
    expect(selectWallpaper).not.toHaveBeenCalled();
    expect(applyMonitorSource).not.toHaveBeenCalled();
    expect(screen.getByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
  });

it('installed Apply Now trust CONFIRM revalidates the monitor: captured display gone during the prompt → falls back to the current SELECTION', async () => {
  useFeedback.setState({ toasts: [] });
  seedInstalledPreview('application', [{ monitorId: 'M1' }, { monitorId: 'M2' }], 'M1');
  const selectWallpaper = vi.fn();
  const applyMonitorSource = vi.fn(async () => {});
  useAppStore.setState({ selectWallpaper, applyMonitorSource });
  let trusted = false;
  // Mutable fingerprint: the ask stub SWAPS it during the prompt (round-25).
  // Consent must bind the PRE-prompt fingerprint — a capture-after-consent
  // mutant would pass the constant mock above but call set_trusted with the
  // swapped value here. The mock's set_trusted restores the pre-prompt value
  // (the swap is staged as prompt-window-only) so the post-consent re-read
  // matches and the monitor-revalidation leg below can still proceed.
  let currentFingerprint = 'fp-apply-now-confirm';
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'application_is_trusted') return trusted;
    if (cmd === 'application_fingerprint') return currentFingerprint;
    if (cmd === 'application_set_trusted') { trusted = true; currentFingerprint = 'fp-apply-now-confirm'; return null; }
    if (cmd === 'steam_guest_availability') return { '1234567890': 'available' };
    return {};
  });
  // While the trust prompt is up, M1 (captured at render) is removed and the
  // selection moves to M2: the revalidation after the trust await must not
  // apply to the gone M1. The executable is ALSO swapped during the prompt.
  const askStub = vi.fn(async () => {
    currentFingerprint = 'fp-swapped-during-prompt';
    useAppStore.setState({ monitors: [{ monitorId: 'M2' }, { monitorId: 'M3' }] as never, selectedMonitorId: 'M2' });
    return true;
  });
  useFeedback.setState({ ask: askStub as never, toasts: [] });
  render(<WorkshopPreviewModal />);
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Apply Now' })); });
  await vi.waitFor(() => expect(applyMonitorSource).toHaveBeenCalled());
  // Consent binds the PRE-prompt fingerprint, not the during-prompt swap.
  expect(invokeMock).toHaveBeenCalledWith('application_set_trusted', { wallpaperId: INSTALLED_ID, expectedFingerprint: 'fp-apply-now-confirm' });
  expect(invokeMock).not.toHaveBeenCalledWith('application_set_trusted', { wallpaperId: INSTALLED_ID, expectedFingerprint: 'fp-swapped-during-prompt' });
  expect(selectWallpaper).toHaveBeenCalledWith(INSTALLED_ID);
  expect(applyMonitorSource).toHaveBeenCalledWith('M2', { kind: 'workshop', wallpaperId: INSTALLED_ID });
  expect(applyMonitorSource).not.toHaveBeenCalledWith('M1', expect.anything());
  await vi.waitFor(() => expect(useAppStore.getState().inspectedWorkshop).toBeNull());
});

it('installed Apply Now with an UNREADABLE fingerprint aborts BEFORE the trust prompt (no ask, no set_trusted, no apply)', async () => {
  useFeedback.setState({ toasts: [] });
  seedInstalledPreview('application', [{ monitorId: 'M1' }], 'M1');
  const selectWallpaper = vi.fn();
  const applyMonitorSource = vi.fn(async () => {});
  useAppStore.setState({ selectWallpaper, applyMonitorSource });
  let trusted = false;
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'application_is_trusted') return trusted;
    // Unreadable: the fingerprint read fails (empty) before any prompt.
    if (cmd === 'application_fingerprint') return '';
    if (cmd === 'application_set_trusted') { trusted = true; return null; }
    if (cmd === 'steam_guest_availability') return { '1234567890': 'available' };
    return {};
  });
  const askStub = vi.fn(async () => true);
  useFeedback.setState({ ask: askStub as never, toasts: [] });
  render(<WorkshopPreviewModal />);
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Apply Now' })); });
  await vi.waitFor(() => expect(useFeedback.getState().toasts.at(-1)).toMatchObject({
    tone: 'error',
    message: expect.stringContaining('Could not read the current executable fingerprint'),
  }));
  // Abort-before-prompt: consent that cannot bind must never be ASKED for.
  expect(askStub).not.toHaveBeenCalled();
  expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'application_set_trusted')).toBe(false);
  expect(selectWallpaper).not.toHaveBeenCalled();
  expect(applyMonitorSource).not.toHaveBeenCalled();
  expect(useAppStore.getState().inspectedWorkshop).toMatchObject({ workshopId: item.workshopId });
  expect(screen.getByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
  const again = await screen.findByRole('button', { name: 'Apply Now' }) as HTMLButtonElement;
  expect(again.disabled).toBe(false);
});

it('round-49 #95: installed Apply Now SPARSE-entry legs — missing/non-string/throwing wallpaperId refuses with the no-longer-available toast (no select/apply, preview stays, busy clears); a sparse-but-valid id (no title/type) applies normally', async () => {
  const seedSparse = (entry: Record<string, unknown>) => {
    useFeedback.setState({ toasts: [] });
    useAppStore.setState({
      inspectedWorkshop: item,
      wallpapers: [entry as never],
      monitors: [{ monitorId: 'M1' }] as never,
      selectedMonitorId: 'M1',
      guestAvailability: { '1234567890': 'available' },
      downloadsById: {},
    });
  };
  const throwingIdEntry = (): Record<string, unknown> => {
    const entry: Record<string, unknown> = { workshopId: item.workshopId, title: item.title, type: 'scene', userProperties: {}, adjustments: {} };
    Object.defineProperty(entry, 'wallpaperId', {
      configurable: true, enumerable: true,
      get() { throw new Error('installed wallpaperId getter exploded49'); },
    });
    return entry;
  };
  const refusalLegs: Array<{ label: string; entry: () => Record<string, unknown> }> = [
    { label: 'missing wallpaperId', entry: () => ({ workshopId: item.workshopId, title: item.title, type: 'scene' }) },
    { label: 'numeric wallpaperId', entry: () => ({ workshopId: item.workshopId, wallpaperId: 42, title: item.title, type: 'scene' }) },
    { label: 'empty wallpaperId', entry: () => ({ workshopId: item.workshopId, wallpaperId: '', title: item.title, type: 'scene' }) },
    { label: 'throwing wallpaperId getter', entry: throwingIdEntry },
  ];
  for (const { label, entry } of refusalLegs) {
    seedSparse(entry());
    const selectWallpaper = vi.fn();
    const applyMonitorSource = vi.fn(async () => {});
    useAppStore.setState({ selectWallpaper, applyMonitorSource });
    invokeMock.mockImplementation(async (cmd: string) => cmd === 'steam_guest_availability' ? { '1234567890': 'available' } : {});
    render(<WorkshopPreviewModal />);
    expect(screen.getByText('Added to your library'), label).toBeTruthy();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Apply Now' })); });
    await vi.waitFor(() => expect(useFeedback.getState().toasts.at(-1), label).toMatchObject({
      tone: 'error',
      message: 'Could not set the wallpaper: That wallpaper is no longer available.',
    }));
    // No bogus id ever reaches select/apply; the preview stays open
    // and the busy mark clears so Apply Now can be retried.
    expect(selectWallpaper, label).not.toHaveBeenCalled();
    expect(applyMonitorSource, label).not.toHaveBeenCalled();
    expect(useAppStore.getState().inspectedWorkshop, label).toMatchObject({ workshopId: item.workshopId });
    expect(screen.getByRole('dialog', { name: 'Workshop Preview' }), label).toBeTruthy();
    const again = await screen.findByRole('button', { name: 'Apply Now' }) as HTMLButtonElement;
    expect(again.disabled, label).toBe(false);
    cleanup();
  }
  // Sparse-but-valid: only workshopId + wallpaperId present (no title,
  // no type) — applies normally with the captured id, no trust IPC.
  {
    seedSparse({ workshopId: item.workshopId, wallpaperId: INSTALLED_ID });
    const selectWallpaper = vi.fn();
    const applyMonitorSource = vi.fn(async () => {});
    useAppStore.setState({ selectWallpaper, applyMonitorSource });
    invokeMock.mockImplementation(async (cmd: string) => cmd === 'steam_guest_availability' ? { '1234567890': 'available' } : {});
    render(<WorkshopPreviewModal />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Apply Now' })); });
    expect(selectWallpaper).toHaveBeenCalledWith(INSTALLED_ID);
    expect(applyMonitorSource).toHaveBeenCalledWith('M1', { kind: 'workshop', wallpaperId: INSTALLED_ID });
    await vi.waitFor(() => expect(useAppStore.getState().inspectedWorkshop).toBeNull());
    expect(invokeMock.mock.calls.some(([cmd]) => String(cmd).startsWith('application_'))).toBe(false);
    expect(useFeedback.getState().toasts).toEqual([]);
    cleanup();
  }
});

it('installed Apply Now monitor fallback chain ends at the FIRST display when the selection is also gone', async () => {
  useFeedback.setState({ toasts: [] });
  seedInstalledPreview('application', [{ monitorId: 'M1' }], 'M1');
  const applyMonitorSource = vi.fn(async () => {});
  useAppStore.setState({ applyMonitorSource });
  let trusted = false;
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'application_is_trusted') return trusted;
    if (cmd === 'application_fingerprint') return 'fp-apply-now-first';
    if (cmd === 'application_set_trusted') { trusted = true; return null; }
    if (cmd === 'steam_guest_availability') return { '1234567890': 'available' };
    return {};
  });
  const askStub = vi.fn(async () => {
    useAppStore.setState({ monitors: [{ monitorId: 'M9' }, { monitorId: 'M2' }] as never, selectedMonitorId: 'M-gone-too' });
    return true;
  });
  useFeedback.setState({ ask: askStub as never, toasts: [] });
  render(<WorkshopPreviewModal />);
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Apply Now' })); });
  await vi.waitFor(() => expect(applyMonitorSource).toHaveBeenCalledWith('M9', { kind: 'workshop', wallpaperId: INSTALLED_ID }));
});

it('installed Apply Now with NO display left after trust: error toast, no select/apply, preview stays open', async () => {
  useFeedback.setState({ toasts: [] });
  seedInstalledPreview('application', [{ monitorId: 'M1' }], 'M1');
  const selectWallpaper = vi.fn();
  const applyMonitorSource = vi.fn(async () => {});
  useAppStore.setState({ selectWallpaper, applyMonitorSource });
  let trusted = false;
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'application_is_trusted') return trusted;
    if (cmd === 'application_fingerprint') return 'fp-apply-now-nodisplay';
    if (cmd === 'application_set_trusted') { trusted = true; return null; }
    if (cmd === 'steam_guest_availability') return { '1234567890': 'available' };
    return {};
  });
  const askStub = vi.fn(async () => {
    useAppStore.setState({ monitors: [], selectedMonitorId: null });
    return true;
  });
  useFeedback.setState({ ask: askStub as never, toasts: [] });
  render(<WorkshopPreviewModal />);
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Apply Now' })); });
  await vi.waitFor(() => expect(useFeedback.getState().toasts.at(-1)).toMatchObject({
    tone: 'error',
    message: 'Could not set the wallpaper: No display is available.',
  }));
  expect(selectWallpaper).not.toHaveBeenCalled();
  expect(applyMonitorSource).not.toHaveBeenCalled();
  expect(useAppStore.getState().inspectedWorkshop).toMatchObject({ workshopId: item.workshopId });
  expect(screen.getByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
});

it('external-retry source labelling: after a modal GG start, a pre-progress EXTERNAL retry (retrying registry) labels by the GG source, not Steam', async () => {
  // The modal's GGNetwork start records lastStartSource='ggnetwork' and
  // marks the shared retrying registry. Once that starter settles, a
  // pre-progress external retry (Library card: registry mark only, no
  // progress entry/source) must be LABELED by that last GG source:
  // the GG button reads Checking… (starting via ggnetwork) and the Steam
  // button stays "Download with Steam" (disabled) — never "Starting
  // download…" as a steam-sourced retry would.
  const { markDownloadRetrying, clearDownloadRetrying } = await import('../src/components/WallpaperCard');
  useAppStore.setState({ inspectedWorkshop: item, wallpapers: [], guestAvailability: { '1234567890': 'available' }, downloadsById: {} });
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_guest_availability') return { '1234567890': 'available' };
    if (cmd === 'steam_download_workshop_item') throw new Error('GGNetwork requires its own account for this wallpaper.');
    return {};
  });
  render(<WorkshopPreviewModal />);
  const ggButton = await screen.findByRole('button', { name: 'Download via GGNetwork' });
  await act(async () => { fireEvent.click(ggButton); });
  expect(invokeMock).toHaveBeenCalledWith('steam_download_workshop_item', { urlOrId: item.workshopId, source: 'ggnetwork' });
  // Starter settled (failed): buttons usable again, error recorded.
  await vi.waitFor(() => expect((screen.getByRole('button', { name: 'Download via GGNetwork' }) as HTMLButtonElement).disabled).toBe(false));
  expect(screen.getByRole('alert').textContent).toContain('GGNetwork requires its own account');
  try {
    // External pre-progress retry: registry mark only (Library-card path).
    await act(async () => { markDownloadRetrying(item.workshopId); });
    const ggChecking = screen.getByRole('button', { name: 'Checking GGNetwork…' }) as HTMLButtonElement;
    expect(ggChecking.disabled).toBe(true);
    const steamButton = screen.getByRole('button', { name: 'Download with Steam' }) as HTMLButtonElement;
    expect(steamButton.disabled).toBe(true);
    expect(screen.queryByRole('button', { name: 'Starting download…' })).toBeNull();
    // While the external attempt is in flight the stale error is suppressed.
    expect(screen.queryByRole('alert')).toBeNull();
  } finally {
    await act(async () => { clearDownloadRetrying(item.workshopId); });
  }
  // Registry cleared: the modal's own controls come back.
  await vi.waitFor(() => expect((screen.getByRole('button', { name: 'Download via GGNetwork' }) as HTMLButtonElement).disabled).toBe(false));
});

it('modal cancel: a found-running ack (true) keeps Cancelling… until the download finishes; false/reject clear it', async () => {
  // The modal's requestCancel mirrors the Library card semantics: the ack
  // resolving `found=true` must NOT clear the mark (the download is still
  // running until the downloading→finished transition lands); only the
  // not-found (false) and rejection paths clear it locally.
  useFeedback.setState({ toasts: [] });
  let mode: 'true' | 'false' | 'reject' = 'true';
  let releaseCancel!: () => void;
  const cancelGate = new Promise<void>((resolve) => { releaseCancel = resolve; });
  const cancelCalls: string[] = [];
  const downloading = { workshopId: '1234567890', title: item.title, progressPercent: 40, state: 'downloading' } as const;
  useAppStore.setState({
    inspectedWorkshop: item,
    guestAvailability: { '1234567890': 'available' },
    downloadsById: { '1234567890': { ...downloading } },
    cancelWorkshopDownload: async (id: string) => {
      cancelCalls.push(id);
      await cancelGate;
      if (mode === 'reject') throw new Error('backend down');
      return mode === 'true';
    },
  });
  invokeMock.mockImplementation(async (cmd: string) => cmd === 'steam_guest_availability' ? { '1234567890': 'available' } : {});
  render(<WorkshopPreviewModal />);
  await act(async () => { fireEvent.click(await screen.findByRole('button', { name: 'Cancel download' })); });
  expect(cancelCalls).toEqual(['1234567890']);
  // Found-running ack: the mark STANDS (still Cancelling…, still disabled,
  // no "not running yet" toast) even though the RPC has settled.
  await act(async () => { releaseCancel(); });
  await act(async () => {});
  const still = screen.getByRole('button', { name: 'Cancelling…' }) as HTMLButtonElement;
  expect(still.disabled).toBe(true);
  expect(useFeedback.getState().toasts.some((t) => t.message.includes('not running yet'))).toBe(false);
  // The downloading→finished transition is what clears it.
  await act(async () => {
    useAppStore.setState({ downloadsById: { '1234567890': { workshopId: '1234567890', title: item.title, progressPercent: 40, state: 'error', error: 'cancelled' } } });
  });
  expect(screen.queryByRole('button', { name: 'Cancelling…' })).toBeNull();
  // Not-found (false): clears locally and tells the user.
  mode = 'false';
  await act(async () => { useAppStore.setState({ downloadsById: { '1234567890': { ...downloading } } }); });
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Cancel download' })); });
  await vi.waitFor(() => expect((screen.getByRole('button', { name: 'Cancel download' }) as HTMLButtonElement).disabled).toBe(false));
  expect(useFeedback.getState().toasts.some((t) => t.message.includes('not running yet'))).toBe(true);
  // Rejection: clears locally and surfaces the error toast.
  mode = 'reject';
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Cancel download' })); });
  await vi.waitFor(() => expect((screen.getByRole('button', { name: 'Cancel download' }) as HTMLButtonElement).disabled).toBe(false));
  expect(useFeedback.getState().toasts.some((t) => t.tone === 'error' && t.message.includes('Could not cancel the download') && t.message.includes('backend down'))).toBe(true);
});
it('supports a direct Workshop link inside Discover and keyword search', async () => {
  render(<WorkshopBrowser />);
  const input = screen.getByLabelText('Search Steam Workshop');
  await screen.findByRole('button', {name:'Preview Test mountain'});
  fireEvent.change(input,{target:{value:'mountain'}});
  await act(async () => {fireEvent.submit(input.closest('form')!);});
  expectLastBrowse({query:expect.objectContaining({search:'mountain',page:1})});
  fireEvent.change(input,{target:{value:'https://steamcommunity.com/sharedfiles/filedetails/?id=1234567890'}});
  await act(async () => {fireEvent.submit(input.closest('form')!);});
  expect(invokeMock).toHaveBeenLastCalledWith('steam_inspect_url',{urlOrId:'1234567890'});
});
it('does not browse a pasted direct link after the debounce, only previews it on submit', async () => {
  // Fake timers BEFORE render (round-20 #94): mounting under the real clock
  // leaves orphan real debounce timers that can fire mid-test; installed
  // first, every timer the mount effects schedule lives on the fake clock.
  vi.useFakeTimers();
  render(<WorkshopBrowser />);
  const input = screen.getByLabelText('Search Steam Workshop');
  await act(async () => { await vi.advanceTimersByTimeAsync(0); });
  expect(screen.getByRole('button', {name:'Preview Test mountain'})).toBeTruthy();
  invokeMock.mockClear();
  try {
    fireEvent.change(input,{target:{value:'https://steamcommunity.com/sharedfiles/filedetails/?id=1234567890'}});
    await act(async () => { await vi.advanceTimersByTimeAsync(500); });
    // The debounced search effect guards steam_workshop links: typing one
    // must not fire a browse carrying it as a search term (or anything else).
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'steam_browse_workshop')).toBe(false);
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'steam_inspect_url')).toBe(false);
  } finally {
    vi.useRealTimers();
  }
  await act(async () => {fireEvent.submit(input.closest('form')!);});
  expect(invokeMock).toHaveBeenLastCalledWith('steam_inspect_url',{urlOrId:'1234567890'});
});
it('browses a typed keyword after the 450ms debounce (positive control)', async () => {
  vi.useFakeTimers();
  render(<WorkshopBrowser />);
  const input = screen.getByLabelText('Search Steam Workshop');
  await act(async () => { await vi.advanceTimersByTimeAsync(0); });
  expect(screen.getByRole('button', {name:'Preview Test mountain'})).toBeTruthy();
  invokeMock.mockClear();
  try {
    fireEvent.change(input,{target:{value:'mountain'}});
    await act(async () => { await vi.advanceTimersByTimeAsync(449); });
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'steam_browse_workshop')).toBe(false);
    await act(async () => { await vi.advanceTimersByTimeAsync(1); });
    // The debounced effect fires exactly one browse for the typed keyword.
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_browse_workshop')).toHaveLength(1);
    expectLastBrowse({query:expect.objectContaining({search:'mountain',page:1})});
  } finally {
    vi.useRealTimers();
  }
});

it('holds a keyword typed inside the debounce window while a preview opened in that window is showing, then fires it after the preview closes', async () => {
  vi.useFakeTimers();
  render(<><WorkshopBrowser /><WorkshopPreviewModal /></>);
  const input = screen.getByLabelText('Search Steam Workshop');
  await act(async () => { await vi.advanceTimersByTimeAsync(0); });
  expect(screen.getByRole('button', {name:'Preview Test mountain'})).toBeTruthy();
  invokeMock.mockClear();
  try {
    // Type the keyword (debounce armed for 450ms)…
    fireEvent.change(input,{target:{value:'mountain'}});
    await act(async () => { await vi.advanceTimersByTimeAsync(200); });
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'steam_browse_workshop')).toBe(false);
    // …and open a preview INSIDE that window (before the debounce fires).
    await act(async () => { fireEvent.click(screen.getByRole('button', {name:'Preview Test mountain'})); });
    expect(screen.getByRole('dialog', {name:'Workshop Preview'})).toBeTruthy();
    expect(useAppStore.getState().inspectedWorkshop?.workshopId).toBe(item.workshopId);
    // The debounce now expires WHILE the preview is open: the typed search
    // must be HELD (pending, not discarded and not fired) — firing it would
    // setQuery, whose change cancels/closes the very preview being shown.
    await act(async () => { await vi.advanceTimersByTimeAsync(500); });
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'steam_browse_workshop')).toBe(false);
    expect(screen.getByRole('dialog', {name:'Workshop Preview'})).toBeTruthy();
    expect(useAppStore.getState().inspectedWorkshop?.workshopId).toBe(item.workshopId);
    // Closing the preview re-arms the held search: after the debounce the
    // typed keyword browses normally (the held search is not lost).
    await act(async () => { useAppStore.getState().closeWorkshopPreview(); });
    expect(useAppStore.getState().inspectedWorkshop).toBeNull();
    await act(async () => { await vi.advanceTimersByTimeAsync(500); });
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_browse_workshop')).toHaveLength(1);
    expectLastBrowse({query:expect.objectContaining({search:'mountain',page:1})});
  } finally {
    vi.useRealTimers();
  }
});

it('holds a keyword typed inside the debounce window while a SLOW preview inspect (>450ms) is still in flight, then after it opens', async () => {
  // Slow-inspect variant of the fast test above: the preview click starts an
  // inspect that stays pending past the 450ms debounce. The debounce firing
  // in that window must be HELD via the previewing branch (no modal yet, but
  // a preview IS in flight) — firing it would setQuery, whose change cancels
  // the in-flight preview token and the late inspect could never open.
  let resolveInspect!: (value: typeof item) => void;
  vi.useFakeTimers();
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_browse_workshop') return page;
    if (cmd === 'steam_guest_availability') return {};
    if (cmd === 'steam_inspect_url') return new Promise<typeof item>((resolve) => { resolveInspect = resolve; });
    return {};
  });
  render(<><WorkshopBrowser /><WorkshopPreviewModal /></>);
  const input = screen.getByLabelText('Search Steam Workshop');
  await act(async () => { await vi.advanceTimersByTimeAsync(0); });
  expect(screen.getByRole('button', {name:'Preview Test mountain'})).toBeTruthy();
  invokeMock.mockClear();
  try {
    fireEvent.change(input, { target: { value: 'mountain' } });
    await act(async () => { await vi.advanceTimersByTimeAsync(200); });
    // Open the preview INSIDE the debounce window; its inspect stays pending.
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Preview Test mountain' })); });
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_inspect_url')).toEqual([['steam_inspect_url', { urlOrId: item.workshopId }]]);
    expect(screen.queryByRole('dialog', { name: 'Workshop Preview' })).toBeNull();
    // The debounce expires while the inspect is STILL in flight (slow,
    // >450ms from the click): the typed search must be held — not fired
    // (which would cancel this preview) and not discarded.
    await act(async () => { await vi.advanceTimersByTimeAsync(500); });
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'steam_browse_workshop')).toBe(false);
    expect(useAppStore.getState().inspectedWorkshop).toBeNull();
    // The slow inspect now resolves and the preview opens AFTER the debounce
    // already fired once: the held search must stay held behind the modal.
    await act(async () => { resolveInspect(item); });
    expect(screen.getByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
    expect(useAppStore.getState().inspectedWorkshop?.workshopId).toBe(item.workshopId);
    await act(async () => { await vi.advanceTimersByTimeAsync(1000); });
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'steam_browse_workshop')).toBe(false);
    expect(screen.getByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
    // Closing the preview releases the held search exactly once.
    await act(async () => { useAppStore.getState().closeWorkshopPreview(); });
    expect(useAppStore.getState().inspectedWorkshop).toBeNull();
    await act(async () => { await vi.advanceTimersByTimeAsync(500); });
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_browse_workshop')).toHaveLength(1);
    expectLastBrowse({ query: expect.objectContaining({ search: 'mountain', page: 1 }) });
  } finally {
    vi.useRealTimers();
  }
});

it('debounces a typed keyword from page 3 with NON-default days+sort with the full query preserved (page reset to 1)', async () => {
  vi.useFakeTimers();
  render(<WorkshopBrowser />);
  const input = screen.getByLabelText('Search Steam Workshop');
  await act(async () => { await vi.advanceTimersByTimeAsync(0); });
  expect(screen.getByRole('button', {name:'Preview Test mountain'})).toBeTruthy();
  // Move EVERYTHING off default first: days (while still trending — the
  // Period control only exists there), a Scene tag, then sort. Setting the
  // sort resets page to 1 but must preserve days/tags.
  fireEvent.click(screen.getByRole('combobox', { name: 'Trending period' }));
  await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'This month' })); });
  expectLastBrowse({query:{search:'',sort:'trending',page:1,days:30,tags:[]}});
  fireEvent.click(screen.getByRole('button', { name: /^Filters/ }));
  fireEvent.click(screen.getByRole('combobox', { name: 'Workshop type' }));
  await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Scene' })); });
  fireEvent.click(screen.getByRole('combobox', { name: 'Workshop sort' }));
  await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Newest' })); });
  expectLastBrowse({query:{search:'',sort:'newest',page:1,days:30,tags:['Scene']}});
  // Paginate to page 3 under those non-default filters…
  await act(async () => { fireEvent.click(screen.getByLabelText('Next Workshop page')); });
  await act(async () => { fireEvent.click(screen.getByLabelText('Next Workshop page')); });
  expectLastBrowse({query:{search:'',sort:'newest',page:3,days:30,tags:['Scene']}});
  invokeMock.mockClear();
  try {
    fireEvent.change(input,{target:{value:'mountain'}});
    await act(async () => { await vi.advanceTimersByTimeAsync(449); });
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'steam_browse_workshop')).toBe(false);
    await act(async () => { await vi.advanceTimersByTimeAsync(1); });
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_browse_workshop')).toHaveLength(1);
    // Full-object equality from page 3: the debounce resets ONLY the page
    // (3 -> 1) and sets the search; non-default sort/days/tags — including
    // days=30, which no longer has a visible control under 'newest' — survive.
    expectLastBrowse({query:{search:'mountain',sort:'newest',page:1,days:30,tags:['Scene']}});
  } finally {
    vi.useRealTimers();
  }
});

it('keeps newer catalog results when an older request resolves late', async () => {
  let resolveOld!: (value: WorkshopBrowsePage) => void;
  invokeMock.mockImplementationOnce(() => new Promise((resolve) => { resolveOld = resolve; }));
  render(<WorkshopBrowser />);
  const sort = screen.getByRole('combobox', { name: 'Workshop sort' });
  fireEvent.keyDown(sort, { key: 'n' });
  await act(async () => { fireEvent.keyDown(sort, { key: 'Enter' }); });
  await screen.findByRole('button',{name:'Preview Test mountain'});
  await act(async () => { resolveOld({...page,items:[{...item,title:'Stale item'}]}); });
  expect(screen.queryByRole('button',{name:'Preview Stale item'})).toBeNull();
});
it('keeps newer catalog results when an older request REJECTS late (stale browse guard on the error path)', async () => {
  let rejectOld!: (error: Error) => void;
  invokeMock.mockImplementationOnce(() => new Promise((_resolve, reject) => { rejectOld = reject; }));
  render(<WorkshopBrowser />);
  const sort = screen.getByRole('combobox', { name: 'Workshop sort' });
  fireEvent.keyDown(sort, { key: 'n' });
  await act(async () => { fireEvent.keyDown(sort, { key: 'Enter' }); });
  // The NEWER browse lands first and shows its results.
  await screen.findByRole('button',{name:'Preview Test mountain'});
  // The STALE browse now rejects late: its error must not surface (no alert)
  // and must not wipe the newer results — the effect-cancellation guard
  // covers the rejection handler exactly like the resolve handler above.
  await act(async () => { rejectOld(new Error('stale browse failed')); });
  expect(screen.queryByRole('alert')).toBeNull();
  expect(screen.getByRole('button',{name:'Preview Test mountain'})).toBeTruthy();
});
it('does not reopen a preview closed while metadata is still loading', async () => {
  let resolve!: (value: typeof item) => void;
  invokeMock.mockImplementation(() => new Promise((done) => { resolve = done; }));
  const pending = useAppStore.getState().inspectWorkshopUrl('1234567890');
  useAppStore.getState().closeWorkshopPreview();
  resolve(item); await pending;
  expect(useAppStore.getState().inspectedWorkshop).toBeNull();
});
it('does not reopen a preview whose inspect resolves after WorkshopBrowser unmounts (through the component)', async () => {
  let resolveInspect!: (value: typeof item) => void;
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_browse_workshop') return page;
    if (cmd === 'steam_guest_availability') return {};
    if (cmd === 'steam_inspect_url') return new Promise<typeof item>((resolve) => { resolveInspect = resolve; });
    return {};
  });
  const view = render(<WorkshopBrowser />);
  const result = await screen.findByRole('button', { name: 'Preview Test mountain' });
  await act(async () => { fireEvent.click(result); });
  expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_inspect_url')).toEqual([['steam_inspect_url', { urlOrId: item.workshopId }]]);
  // Unmount through the component (its cleanup closes the preview in the
  // store), THEN let the inspect resolve late.
  view.unmount();
  await act(async () => { resolveInspect(item); });
  expect(useAppStore.getState().inspectedWorkshop).toBeNull();
});

it('does not reopen a preview whose inspect resolves after WorkshopBrowser becomes inactive (active=false)', async () => {
  let resolveInspect!: (value: typeof item) => void;
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_browse_workshop') return page;
    if (cmd === 'steam_guest_availability') return {};
    if (cmd === 'steam_inspect_url') return new Promise<typeof item>((resolve) => { resolveInspect = resolve; });
    return {};
  });
  const view = render(<WorkshopBrowser active />);
  const result = await screen.findByRole('button', { name: 'Preview Test mountain' });
  await act(async () => { fireEvent.click(result); });
  expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_inspect_url')).toHaveLength(1);
  // The view stays mounted but hidden (tab switch): active=false cancels the
  // in-flight preview, like unmounting.
  await act(async () => { view.rerender(<WorkshopBrowser active={false} />); });
  await act(async () => { resolveInspect(item); });
  expect(useAppStore.getState().inspectedWorkshop).toBeNull();
});

it('a keyword held behind the preview re-arms when the view becomes inactive (active=false) and fires exactly once, with no duplicate on reactivation', async () => {
  vi.useFakeTimers();
  const view = render(<><WorkshopBrowser active /><WorkshopPreviewModal /></>);
  const input = screen.getByLabelText('Search Steam Workshop');
  await act(async () => { await vi.advanceTimersByTimeAsync(0); });
  expect(screen.getByRole('button', { name: 'Preview Test mountain' })).toBeTruthy();
  invokeMock.mockClear();
  try {
    fireEvent.change(input, { target: { value: 'mountain' } });
    await act(async () => { await vi.advanceTimersByTimeAsync(200); });
    // Open the preview inside the debounce window, then let the debounce
    // expire behind the modal: the typed search is HELD (pending slot, no
    // timer) — firing it would close the preview being shown.
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Preview Test mountain' })); });
    expect(screen.getByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
    await act(async () => { await vi.advanceTimersByTimeAsync(500); });
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'steam_browse_workshop')).toBe(false);
    // Tab switch: the view hides (active=false), which bumps the preview
    // token and closes the preview. That bump supersedes any debounce armed
    // under the old token — the held search must RE-ARM under the new token
    // instead of being lost while this tab is hidden.
    await act(async () => { view.rerender(<><WorkshopBrowser active={false} /><WorkshopPreviewModal /></>); });
    expect(useAppStore.getState().inspectedWorkshop).toBeNull();
    await act(async () => { await vi.advanceTimersByTimeAsync(500); });
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_browse_workshop')).toHaveLength(1);
    expectLastBrowse({ query: expect.objectContaining({ search: 'mountain', page: 1 }) });
    // Move focus OFF the search box while the view is still INACTIVE (the
    // preview-closed path above could otherwise be what "restores" it):
    // reactivation itself must be what pulls focus back to the search box.
    const otherControl = screen.getByRole('button', { name: 'Preview Test mountain' });
    otherControl.focus();
    expect(document.activeElement).toBe(otherControl);
    expect(document.activeElement).not.toBe(input);
    // Reactivation: focus returns to the search box, and the already-applied
    // held search does not fire a second time for the same keyword.
    invokeMock.mockClear();
    await act(async () => { view.rerender(<><WorkshopBrowser active /><WorkshopPreviewModal /></>); });
    expect(document.activeElement).toBe(input);
    await act(async () => { await vi.advanceTimersByTimeAsync(1000); });
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'steam_browse_workshop')).toBe(false);
  } finally {
    vi.useRealTimers();
  }
});

it('reports offline errors and retries without showing fake catalog entries', async () => {
  invokeMock.mockRejectedValueOnce(new Error('Cannot reach Steam Workshop'));
  render(<WorkshopBrowser />);
  // The alert text is the backend's error, asserted verbatim (not just that
  // some alert exists): a swallowed/placeholder message would fail here.
  expect((await screen.findByRole('alert')).textContent).toContain('Cannot reach Steam Workshop');
  expect(screen.queryByRole('button',{name:'Preview Test mountain'})).toBeNull();
  await act(async () => { fireEvent.click(screen.getByRole('button',{name:'Retry'})); });
  expect(await screen.findByRole('button',{name:'Preview Test mountain'})).toBeTruthy();
});
it('browse error after multi-page success: lastGoodPager keeps the pager (Previous enabled) and Previous steps back to working results', async () => {
  render(<WorkshopBrowser />);
  expect(await screen.findByRole('button',{name:'Preview Test mountain'})).toBeTruthy();
  // Multi-page success: advance to page 2 so lastGoodPager holds
  // {page: 2, totalPages: 3} (the mock's page has totalPages 3).
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Next Workshop page' })); });
  expect(await screen.findByText(/wallpapers · Page 2/)).toBeTruthy();
  expect(screen.getByRole('button', { name: 'Preview Test mountain' })).toBeTruthy();
  // The page-3 browse now fails: results clear and the alert shows, but
  // the pager must SURVIVE via lastGoodPager — deleting that retention
  // (or clearing it on error) drops Previous and strands the user on
  // Retry-of-a-doomed-page.
  invokeMock.mockRejectedValueOnce(new Error('Cannot reach Steam Workshop'));
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Next Workshop page' })); });
  expect((await screen.findByRole('alert')).textContent).toContain('Cannot reach Steam Workshop');
  expect(screen.queryByRole('button',{name:'Preview Test mountain'})).toBeNull();
  const previous = screen.getByRole('button', { name: 'Previous Workshop page' });
  expect((previous as HTMLButtonElement).disabled).toBe(false);
  // Forward stays disabled while errored; the failed page is the pager's
  // current page (3), so Previous steps back from THERE, not page 1.
  expect((screen.getByRole('button', { name: 'Next Workshop page' }) as HTMLButtonElement).disabled).toBe(true);
  // Step back: the page-2 browse succeeds again and results return.
  await act(async () => { fireEvent.click(previous); });
  expect(await screen.findByRole('button',{name:'Preview Test mountain'})).toBeTruthy();
  expect(await screen.findByText(/wallpapers · Page 2/)).toBeTruthy();
  expect(screen.queryByRole('alert')).toBeNull();
  expectLastBrowse({ query: { search: '', sort: 'trending', page: 2, days: 7, tags: [] } });
});
it('round-27 #24 signature-keying: a filter change to a NEW query that errors shows NO pager (stale query-A total not inherited)', async () => {
  render(<WorkshopBrowser />);
  expect(await screen.findByRole('button',{name:'Preview Test mountain'})).toBeTruthy();
  // Query A succeeds multi-page: its pager (total 3) is showing.
  expect(screen.getByRole('button', { name: 'Previous Workshop page' })).toBeTruthy();
  expect(screen.getByRole('button', { name: 'Next Workshop page' })).toBeTruthy();
  expect(await screen.findByText(/wallpapers · Page 1/)).toBeTruthy();
  // Filter change to query B (Scene type), whose browse FAILS. The retained
  // pager is keyed by query signature (search/sort/days/tags): B never
  // earned a total, so no pager may render for B — inheriting A's total
  // would show a stale "Page 1 of 3" over a query it does not belong to.
  invokeMock.mockRejectedValueOnce(new Error('Cannot reach Steam Workshop'));
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Filters/ })); });
  await act(async () => { fireEvent.click(screen.getByRole('combobox', { name: 'Workshop type' })); });
  await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Scene' })); });
  expect((await screen.findByRole('alert')).textContent).toContain('Cannot reach Steam Workshop');
  expect(screen.queryByRole('button', { name: 'Previous Workshop page' })).toBeNull();
  expect(screen.queryByRole('button', { name: 'Next Workshop page' })).toBeNull();
  expect(screen.queryByRole('textbox', { name: 'Workshop page number' })).toBeNull();
  expect(document.body.textContent).not.toContain('of 3');
  // Retry under B succeeds (default mock): B earns its own pager now.
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Retry' })); });
  expect(await screen.findByRole('button',{name:'Preview Test mountain'})).toBeTruthy();
  expect(screen.getByRole('button', { name: 'Next Workshop page' })).toBeTruthy();
});
it('round-27 #24 beyond-last: a success past the last page (totalPages=1, page>1) keeps Previous enabled and steps back from the beyond-last page', async () => {
  // Pages 1-2 report totalPages 3; page 3+ is beyond the (shrunk) last
  // page: the backend reports totalPages 1 with no items. The retained
  // pager total (3, same signature) must keep Previous enabled — clamping
  // to the reported 1 would disable it and strand the user beyond-last.
  invokeMock.mockImplementation(async (cmd: string, args?: {query?: {page:number}}) => {
    if (cmd === 'steam_browse_workshop') {
      const p = args?.query?.page ?? 1;
      return p > 2
        ? { ...page, items: [], page: p, totalPages: 1 }
        : { ...page, page: p };
    }
    if (cmd === 'steam_guest_availability') return {};
    return { residentBytes: 32 * 1024 * 1024 };
  });
  render(<WorkshopBrowser />);
  expect(await screen.findByRole('button',{name:'Preview Test mountain'})).toBeTruthy();
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Next Workshop page' })); });
  expect(await screen.findByText(/wallpapers · Page 2/)).toBeTruthy();
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Next Workshop page' })); });
  // Beyond-last success: empty results, but the pager survives on the
  // retained total for this signature.
  expect(await screen.findByText(/No wallpapers match these filters/)).toBeTruthy();
  const previous = screen.getByRole('button', { name: 'Previous Workshop page' }) as HTMLButtonElement;
  expect(previous.disabled).toBe(false); // enabled despite reported totalPages=1 (page 3 > 1)
  expect((screen.getByRole('button', { name: 'Next Workshop page' }) as HTMLButtonElement).disabled).toBe(true);
  // Previous steps back FROM page 3 (the beyond-last page) to page 2.
  await act(async () => { fireEvent.click(previous); });
  expect(await screen.findByRole('button',{name:'Preview Test mountain'})).toBeTruthy();
  expect(await screen.findByText(/wallpapers · Page 2/)).toBeTruthy();
  expectLastBrowse({ query: { search: '', sort: 'trending', page: 2, days: 7, tags: [] } });
});
it('shows actual process RAM separately from disk cache and stops sampling after unmount', async () => {
  vi.useFakeTimers();
  const view = render(<ResourceUsage cachedBytes={1024 * 1024} />);
  await act(async () => {});
  // Asserted WITHIN their labelled rows: a swapped label/value pairing (RAM
  // showing the cache size or vice versa) must fail, which bare getByText
  // anywhere in the document cannot catch.
  const ramRow = screen.getByText('RAM').closest('.resource-row')! as HTMLElement;
  expect(within(ramRow).getByText('32.0 MB')).toBeTruthy();
  expect(ramRow.getAttribute('title')).toContain('main app process');
  const cacheRow = screen.getByText('Photo storage').closest('.resource-row')! as HTMLElement;
  expect(within(cacheRow).getByText('1.0 MB')).toBeTruthy();
  expect(cacheRow.getAttribute('title')).toContain('cached photos on disk');
  expect(within(cacheRow).queryByText('32.0 MB')).toBeNull();
  expect(within(ramRow).queryByText('1.0 MB')).toBeNull();
  await act(async () => { await vi.advanceTimersByTimeAsync(3000); });
  expect(invokeMock).toHaveBeenCalledTimes(2);
  // Every sample this component took came through the memory command.
  expect(invokeMock.mock.calls.every(([cmd]) => cmd === 'runtime_get_memory_usage')).toBe(true);
  expect(invokeMock).toHaveBeenCalledWith('runtime_get_memory_usage', undefined);
  view.unmount();
  await vi.advanceTimersByTimeAsync(6000);
  expect(invokeMock).toHaveBeenCalledTimes(2);
});

it('badges items GGNetwork has and disables its button when the mirror lacks the item', async () => {
  invokeMock.mockImplementation(async (cmd: string) => cmd === 'steam_browse_workshop' ? page
    : cmd === 'steam_guest_availability' ? { '1234567890': 'unavailable' } : cmd === 'steam_inspect_url' ? item : {});
  render(<><WorkshopBrowser /><WorkshopPreviewModal /></>);
  const result = await screen.findByRole('button', {name:'Preview Test mountain'});
  // The check runs in an effect after the results render.
  await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledWith('steam_guest_availability', { workshopIds: ['1234567890'] }));
  await vi.waitFor(() => expect(useAppStore.getState().guestAvailability['1234567890']).toBe('unavailable'));
  expect(screen.queryByText('GGNetwork')).toBeNull();
  await act(async () => { fireEvent.click(result); });
  const button = await screen.findByRole('button', {name:'Not on GGNetwork'});
  expect((button as HTMLButtonElement).disabled).toBe(true);
  expect(screen.getByText(/third-party mirror/)).toBeTruthy();
});

it('keeps the stale GGNetwork status and disables its button while a recheck probe is pending, then reprobes on reopen', async () => {
  useAppStore.setState({ inspectedWorkshop: item, guestAvailability: { '1234567890': 'unavailable' } });
  const probeResolvers: Array<(v: Record<string, string>) => void> = [];
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_guest_availability') return new Promise<Record<string, string>>((resolve) => { probeResolvers.push(resolve); });
    return {};
  });
  render(<WorkshopPreviewModal />);
  // The mount effect drops the cached entry and probes fresh; while that
  // probe is pending the stale "unavailable" stays on screen and the GG
  // button stays disabled (it must not flash back to enabled).
  const ggButton = await screen.findByRole('button', { name: 'Not on GGNetwork' });
  expect((ggButton as HTMLButtonElement).disabled).toBe(true);
  expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_guest_availability'))
    .toEqual([['steam_guest_availability', { workshopIds: ['1234567890'] }]]);
  expect(useAppStore.getState().guestAvailability['1234567890']).toBeUndefined();
  // Settle the first probe as unavailable again, then close and reopen the
  // preview: reopening counts a second, fresh probe.
  await act(async () => { probeResolvers[0]({ '1234567890': 'unavailable' }); });
  await act(async () => { useAppStore.getState().closeWorkshopPreview(); });
  await act(async () => { useAppStore.setState({ inspectedWorkshop: item }); });
  await vi.waitFor(() => expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_guest_availability')).toHaveLength(2));
  expect(probeResolvers).toHaveLength(2);
  // Still stale-preserved and disabled during the second pending probe.
  expect((screen.getByRole('button', { name: 'Not on GGNetwork' }) as HTMLButtonElement).disabled).toBe(true);
  await act(async () => { probeResolvers[1]({ '1234567890': 'available' }); });
  await vi.waitFor(() => expect(screen.getByRole('button', { name: 'Download via GGNetwork' })).toBeTruthy());
  expect((screen.getByRole('button', { name: 'Download via GGNetwork' }) as HTMLButtonElement).disabled).toBe(false);
});

it('guest recheck after a REAL unmount/remount (App boundary key): the stale status survives while its probe is still in flight', async () => {
  // The close/reopen pins above simulate reopening on the SAME mounted
  // instance. In the app the modal sits behind a keyed error boundary
  // (`preview:<id>` → `preview:closed` → `preview:<id>`), so closing
  // UNMOUNTS it and reopening REMOUNTS a fresh instance. The retained stale
  // status and the in-flight probe bookkeeping live in module stores
  // precisely so they survive that remount — pin the real lifecycle here:
  // unmount() then a fresh render(), not a store toggle on a live instance.
  useAppStore.setState({ inspectedWorkshop: item, guestAvailability: { '1234567890': 'unavailable' } });
  const probeResolvers: Array<(v: Record<string, string>) => void> = [];
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_guest_availability') return new Promise<Record<string, string>>((resolve) => { probeResolvers.push(resolve); });
    return {};
  });
  const boundary = (
    <WorkshopPreviewModal key={`preview:${item.workshopId}`} />
  );
  const first = render(boundary);
  const firstButton = await screen.findByRole('button', { name: 'Not on GGNetwork' });
  expect((firstButton as HTMLButtonElement).disabled).toBe(true);
  await vi.waitFor(() => expect(probeResolvers).toHaveLength(1));
  // REAL unmount (boundary key flips to closed), then a genuine remount.
  first.unmount();
  await act(async () => { useAppStore.getState().closeWorkshopPreview(); });
  await act(async () => { useAppStore.setState({ inspectedWorkshop: item }); });
  render(<WorkshopPreviewModal key={`preview:${item.workshopId}`} />);
  // The remount starts probe 2; the stale unavailable from the dead
  // instance is retained (its probe is still in flight) and GG stays disabled.
  await vi.waitFor(() => expect(probeResolvers).toHaveLength(2));
  const remounted = screen.getByRole('button', { name: 'Not on GGNetwork' }) as HTMLButtonElement;
  expect(remounted.disabled).toBe(true);
  expect(useAppStore.getState().guestAvailability['1234567890']).toBeUndefined();
  // Probe 1 (from the dead instance) resolves LATE claiming available: it is
  // superseded — it may update the DISPLAYED stale (→ Checking…) while probe
  // 2 is unsettled, but it must never publish into the store.
  await act(async () => { probeResolvers[0]({ '1234567890': 'available' }); });
  await act(async () => {});
  const checking = screen.getByRole('button', { name: 'Checking GGNetwork…' }) as HTMLButtonElement;
  expect(checking.disabled).toBe(true);
  expect(useAppStore.getState().guestAvailability['1234567890']).toBeUndefined();
  // Probe 2 (the remounted instance's own) settles: publishes and enables.
  await act(async () => { probeResolvers[1]({ '1234567890': 'available' }); });
  const enabled = await screen.findByRole('button', { name: 'Download via GGNetwork' });
  expect((enabled as HTMLButtonElement).disabled).toBe(false);
  expect(useAppStore.getState().guestAvailability['1234567890']).toBe('available');
});

it('keeps refreshing until probe 2 settles when probe 1 resolves AFTER probe 2 started, and stays disabled when probe 2 FAILS (stale probe)', async () => {
  useAppStore.setState({ inspectedWorkshop: item, guestAvailability: { '1234567890': 'unavailable' } });
  const probeResolvers: Array<(v: Record<string, string>) => void> = [];
  const probeRejecters: Array<(e: Error) => void> = [];
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_guest_availability') return new Promise<Record<string, string>>((resolve, reject) => { probeResolvers.push(resolve); probeRejecters.push(reject); });
    return {};
  });
  render(<WorkshopPreviewModal />);
  // Probe 1 in flight: stale unavailable kept, GG disabled.
  const firstButton = await screen.findByRole('button', { name: 'Not on GGNetwork' });
  expect((firstButton as HTMLButtonElement).disabled).toBe(true);
  await vi.waitFor(() => expect(probeResolvers).toHaveLength(1));
  // Close + reopen the SAME item before probe 1 settles: probe 2 starts and
  // supersedes probe 1 (per-probe token bumped by the effect cleanup).
  await act(async () => { useAppStore.getState().closeWorkshopPreview(); });
  await act(async () => { useAppStore.setState({ inspectedWorkshop: item }); });
  await vi.waitFor(() => expect(probeResolvers).toHaveLength(2));
  expect((screen.getByRole('button', { name: 'Not on GGNetwork' }) as HTMLButtonElement).disabled).toBe(true);
  // Probe 1 resolves LATE, out of order, claiming 'available': it must not
  // clear probe 2's refreshing state — GG stays disabled until probe 2 (the
  // current probe) settles. The refreshing state must WIN the label
  // disambiguation: seeded 'unavailable' + refreshing reads exactly
  // 'Checking GGNetwork…' (disabled) until the current probe settles — the
  // stale seed label returning early would claim the answer is known while
  // the recheck is still running.
  await act(async () => { probeResolvers[0]({ '1234567890': 'available' }); });
  await act(async () => {});
  const ggWhileRefreshing = screen.getByRole('button', { name: 'Checking GGNetwork…' }) as HTMLButtonElement;
  expect(ggWhileRefreshing.disabled).toBe(true);
  expect(screen.queryByRole('button', { name: 'Not on GGNetwork' })).toBeNull();
  expect(screen.queryByRole('button', { name: 'Download via GGNetwork' })).toBeNull();
  // Probe 2 now FAILS: refreshing clears, so the seeded unavailable label
  // stands again and GG stays disabled — a failed recheck must not flash
  // the enabled download offer, and must not leave a stale Checking… behind.
  await act(async () => { probeRejecters[1](new Error('probe down')); });
  await act(async () => {});
  const afterFailure = screen.getByRole('button', { name: 'Not on GGNetwork' }) as HTMLButtonElement;
  expect(afterFailure.disabled).toBe(true);
  expect(screen.queryByRole('button', { name: 'Checking GGNetwork…' })).toBeNull();
  expect(screen.queryByRole('button', { name: 'Download via GGNetwork' })).toBeNull();
  // The stale probe's 'available' never published into the store either.
  expect(useAppStore.getState().guestAvailability['1234567890']).toBe('unavailable');
});

it('keeps the stale unavailable status when probe 1 resolves available AFTER probe 2 already failed', async () => {
  useAppStore.setState({ inspectedWorkshop: item, guestAvailability: { '1234567890': 'unavailable' } });
  const probeResolvers: Array<(v: Record<string, string>) => void> = [];
  const probeRejecters: Array<(e: Error) => void> = [];
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_guest_availability') return new Promise<Record<string, string>>((resolve, reject) => { probeResolvers.push(resolve); probeRejecters.push(reject); });
    return {};
  });
  render(<WorkshopPreviewModal />);
  const firstButton = await screen.findByRole('button', { name: 'Not on GGNetwork' });
  expect((firstButton as HTMLButtonElement).disabled).toBe(true);
  await vi.waitFor(() => expect(probeResolvers).toHaveLength(1));
  // Close + reopen the same item: probe 2 supersedes probe 1.
  await act(async () => { useAppStore.getState().closeWorkshopPreview(); });
  await act(async () => { useAppStore.setState({ inspectedWorkshop: item }); });
  await vi.waitFor(() => expect(probeResolvers).toHaveLength(2));
  // Probe 2 (the CURRENT probe) FAILS first: refreshing clears and the
  // seeded unavailable label stands (GG stays disabled).
  await act(async () => { probeRejecters[1](new Error('probe down')); });
  await act(async () => {});
  expect((screen.getByRole('button', { name: 'Not on GGNetwork' }) as HTMLButtonElement).disabled).toBe(true);
  expect(screen.queryByRole('button', { name: 'Download via GGNetwork' })).toBeNull();
  // NOW probe 1 resolves LATE claiming 'available': it is superseded, so
  // its answer must be dropped — the stale unavailable is retained, GG
  // stays disabled, and nothing publishes into the store.
  await act(async () => { probeResolvers[0]({ '1234567890': 'available' }); });
  await act(async () => {});
  expect((screen.getByRole('button', { name: 'Not on GGNetwork' }) as HTMLButtonElement).disabled).toBe(true);
  expect(screen.queryByRole('button', { name: 'Checking GGNetwork…' })).toBeNull();
  expect(screen.queryByRole('button', { name: 'Download via GGNetwork' })).toBeNull();
  expect(useAppStore.getState().guestAvailability['1234567890']).toBe('unavailable');
});

it('disables the GGNetwork button as Checking… during the first probe when there is NO stale entry', async () => {
  // No guestAvailability entry at all: with the probe pending the answer is
  // unknown, so the GG button must read "Checking GGNetwork…" and be disabled
  // (not flash the enabled "Download via GGNetwork" offer).
  useAppStore.setState({ inspectedWorkshop: item, guestAvailability: {} });
  let resolveProbe!: (v: Record<string, string>) => void;
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_guest_availability') return new Promise<Record<string, string>>((resolve) => { resolveProbe = resolve; });
    return {};
  });
  render(<WorkshopPreviewModal />);
  const checking = await screen.findByRole('button', { name: 'Checking GGNetwork…' });
  expect((checking as HTMLButtonElement).disabled).toBe(true);
  expect(screen.queryByRole('button', { name: 'Download via GGNetwork' })).toBeNull();
  expect(screen.queryByRole('button', { name: 'Not on GGNetwork' })).toBeNull();
  expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_guest_availability'))
    .toEqual([['steam_guest_availability', { workshopIds: ['1234567890'] }]]);
  await act(async () => { resolveProbe({ '1234567890': 'available' }); });
  const enabled = await screen.findByRole('button', { name: 'Download via GGNetwork' });
  expect((enabled as HTMLButtonElement).disabled).toBe(false);
});

it('shows a GGNetwork badge on available results', async () => {
  invokeMock.mockImplementation(async (cmd: string) => cmd === 'steam_browse_workshop' ? page
    : cmd === 'steam_guest_availability' ? { '1234567890': 'available' } : {});
  render(<WorkshopBrowser />);
  await screen.findByRole('button', {name:'Preview Test mountain'});
  expect(await screen.findByText('GGNetwork')).toBeTruthy();
});

it('uses column counts that fill a 30-result page evenly', async () => {
  const { columnsFor } = await import('../src/components/WorkshopBrowser');
  for (const width of [300, 500, 800, 1100, 1300, 1800]) expect(30 % columnsFor(width)).toBe(0);
  expect(columnsFor(1200)).toBe(5);
  expect(columnsFor(700)).toBe(3);
  // Round-48 #95: EXACT boundary asserts — the largest count whose
  // tiles stay >=200px (width/n - 16 >= 200), at and just below each
  // threshold (1296/1080/648/432 are the exact 6/5/3/2 thresholds).
  expect(columnsFor(1296)).toBe(6); // 1296/6-16 = 200 exactly
  expect(columnsFor(1295)).toBe(5);
  expect(columnsFor(1800)).toBe(6);
  expect(columnsFor(1080)).toBe(5); // 1080/5-16 = 200 exactly
  expect(columnsFor(1079)).toBe(3);
  expect(columnsFor(648)).toBe(3); // 648/3-16 = 200 exactly
  expect(columnsFor(647)).toBe(2);
  expect(columnsFor(432)).toBe(2); // 432/2-16 = 200 exactly
  expect(columnsFor(431)).toBe(1);
  expect(columnsFor(0)).toBe(1);
});

it('wires ResizeObserver width changes to the results grid columns', async () => {
  let observerCallback: ((entries: Array<{ contentRect: { width: number }; target: Element }>) => void) | null = null;
  let observedTarget: Element | null = null;
  const disconnect = vi.fn();
  class FakeResizeObserver {
    constructor(cb: (entries: Array<{ contentRect: { width: number }; target: Element }>) => void) { observerCallback = cb; }
    observe(target: Element) { observedTarget = target; }
    unobserve() {}
    disconnect = disconnect;
  }
  vi.stubGlobal('ResizeObserver', FakeResizeObserver);
  try {
    const view = render(<WorkshopBrowser />);
    await screen.findByRole('button', {name:'Preview Test mountain'});
    const grid = document.querySelector('.workshop-browse-grid') as HTMLElement;
    expect(observerCallback).not.toBeNull();
    // The observer watches the grid element itself, and firing its callback
    // with an entry for that observed target drives the column count.
    expect(observedTarget).toBe(grid);
    // Default before any measurement.
    expect(grid.style.gridTemplateColumns).toContain('repeat(3');
    await act(async () => { observerCallback!([{ contentRect: { width: 1200 }, target: observedTarget! }]); });
    expect(grid.style.gridTemplateColumns).toContain('repeat(5');
    await act(async () => { observerCallback!([{ contentRect: { width: 700 }, target: observedTarget! }]); });
    expect(grid.style.gridTemplateColumns).toContain('repeat(3');
    view.unmount();
    expect(disconnect).toHaveBeenCalledTimes(1);
  } finally {
    vi.unstubAllGlobals();
  }
});

it('jumps back to the top of the results on Next', async () => {
  const scroller = document.createElement('div');
  scroller.style.overflowY = 'auto';
  document.body.appendChild(scroller);
  Object.defineProperty(scroller, 'scrollHeight', { value: 3000 });
  Object.defineProperty(scroller, 'clientHeight', { value: 600 });
  // Round-30 #9: the scroller is appended to <body> by hand (outside
  // RTL's container tracking), so cleanup must run even on failure —
  // wrap the leg in try/finally or a failing assert leaks the stray
  // scroll container into later tests.
  try {
    render(<WorkshopBrowser />, { container: scroller.appendChild(document.createElement('div')) });
    await screen.findByRole('button', { name: 'Preview Test mountain' });
    scroller.scrollTop = 2200;
    await act(async () => { fireEvent.click(screen.getByLabelText('Next Workshop page')); });
    expect(scroller.scrollTop).toBe(0);
  } finally {
    scroller.remove();
  }
});

it('goes straight to a typed page number, kept within the page count', async () => {
  render(<WorkshopBrowser />);
  await screen.findByRole('button', { name: 'Preview Test mountain' });
  const box = screen.getByRole('textbox', { name: 'Workshop page number' }) as HTMLInputElement;
  expect(box.value).toBe('1');
  expect(screen.getByText(/of 3/)).toBeTruthy();
  fireEvent.change(box, { target: { value: '3' } });
  await act(async () => { fireEvent.submit(box.form!); });
  expectLastBrowse({ query: expect.objectContaining({ page: 3 }) });
  expect((screen.getByRole('textbox', { name: 'Workshop page number' }) as HTMLInputElement).value).toBe('3');
  fireEvent.change(box, { target: { value: '99' } });
  await act(async () => { fireEvent.submit(box.form!); });
  // Already on the last page: no new request, and the box shows the last page.
  expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_browse_workshop')).toHaveLength(2);
  expect(box.value).toBe('3');
  fireEvent.change(box, { target: { value: '' } });
  fireEvent.blur(box);
  expect(box.value).toBe('3');
});

it('round-37 #19: PageJump INPUT blur with relatedTarget ON A STEPPER does not blur-commit (Tab input→Next/Prev guard; the stepper flushes on click)', async () => {
  render(<WorkshopBrowser />);
  await screen.findByRole('button', { name: 'Preview Test mountain' });
  const box = screen.getByRole('textbox', { name: 'Workshop page number' }) as HTMLInputElement;
  const searchInput = screen.getByLabelText('Search Steam Workshop');
  const nextBtn = () => screen.getByLabelText('Next Workshop page') as HTMLButtonElement;
  const browseCount = () => invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_browse_workshop').length;
  expect(box.value).toBe('1');
  expect(browseCount()).toBe(1);
  // Keyboard Tab from the jump box onto the Next stepper: the input blur
  // carries relatedTarget = the stepper INSIDE .workshop-pagination, so
  // PageJump must skip its blur-commit (a commit here would flip loading
  // and disable the very stepper being focused, dropping focus to <body>;
  // the stepper's own click flushes the draft via paginationBasePage).
  // (Draft '2', not '3': typing the LAST page disables Next by the
  // pagination-boundary rule, which would muddy the loading assert below.)
  fireEvent.change(box, { target: { value: '2' } });
  await act(async () => { box.focus(); });
  fireEvent.blur(box, { relatedTarget: nextBtn() });
  await act(async () => { nextBtn().focus(); });
  expect(browseCount()).toBe(1); // NO commit/navigation from the input blur
  expect(box.value).toBe('2'); // draft untouched, still flushable by the stepper
  expect(nextBtn().disabled).toBe(false); // focus landing not clobbered by a loading commit
  expect(document.activeElement).toBe(nextBtn()); // focus actually LANDED on the stepper
  expect(screen.queryByText(/Loading Steam Workshop/)).toBeNull();
  // Control: blur to OUTSIDE the pager (the search box) DOES commit to 2.
  fireEvent.blur(box, { relatedTarget: searchInput });
  expect(await screen.findByText(/Page 2/)).toBeTruthy();
  expectLastBrowse({ query: expect.objectContaining({ page: 2 }) });
  expect(browseCount()).toBe(2);
  // Round-38 #17 PREV-stepper twin: the backward Tab path (input -> Prev)
  // carries relatedTarget = the Prev stepper INSIDE .workshop-pagination,
  // so the input blur must likewise skip its commit (the Next leg above
  // cannot catch a guard that only recognizes the forward stepper).
  const prevBtn = () => screen.getByLabelText('Previous Workshop page') as HTMLButtonElement;
  await vi.waitFor(() => {
    expect(box.value).toBe('2');
    expect(prevBtn().disabled).toBe(false);
    expect(screen.queryByText(/Loading Steam Workshop/)).toBeNull();
  });
  // Draft '3' (base 3 keeps Prev enabled; on page 2 the flushed base is
  // what Prev's disabled state reads).
  fireEvent.change(box, { target: { value: '3' } });
  await act(async () => { box.focus(); });
  fireEvent.blur(box, { relatedTarget: prevBtn() });
  await act(async () => { prevBtn().focus(); });
  expect(browseCount()).toBe(2); // NO commit/navigation from the input blur
  expect(box.value).toBe('3'); // draft untouched, still flushable by the stepper
  expect(prevBtn().disabled).toBe(false);
  expect(document.activeElement).toBe(prevBtn());
  expect(screen.queryByText(/Loading Steam Workshop/)).toBeNull();
  // Control: blur to OUTSIDE the pager DOES commit the draft to page 3.
  fireEvent.blur(box, { relatedTarget: searchInput });
  expect(await screen.findByText(/Page 3/)).toBeTruthy();
  expectLastBrowse({ query: expect.objectContaining({ page: 3 }) });
  expect(browseCount()).toBe(3);
});

it('Next/Prev step from the FLUSHED typed page draft, not the stale displayed page (paginationBasePage)', async () => {
  render(<WorkshopBrowser />);
  await screen.findByRole('button', { name: 'Preview Test mountain' });
  const box = screen.getByRole('textbox', { name: 'Workshop page number' }) as HTMLInputElement;
  expect(box.value).toBe('1');
  const browseCount = () => invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_browse_workshop').length;
  expect(browseCount()).toBe(1);
  // Type 2 (uncommitted — no submit/blur), then Next: the step must flush
  // the draft first and step FROM 2 → page 3. Stepping from the stale
  // displayed page (1) would land on 2 instead.
  fireEvent.change(box, { target: { value: '2' } });
  await act(async () => { fireEvent.click(screen.getByLabelText('Next Workshop page')); });
  expectLastBrowse({ query: expect.objectContaining({ page: 3 }) });
  expect(browseCount()).toBe(2);
  // Now displayed on page 3: type 2 again (uncommitted), then Prev must
  // step FROM the flushed 2 → page 1. From the stale displayed 3 it
  // would land on 2.
  expect(box.value).toBe('3');
  fireEvent.change(box, { target: { value: '2' } });
  await act(async () => { fireEvent.click(screen.getByLabelText('Previous Workshop page')); });
  expectLastBrowse({ query: expect.objectContaining({ page: 1 }) });
  expect(browseCount()).toBe(3);
  // Pagination BOUNDARY disabled states, driven by the FLUSHED draft (the
  // same paginationBasePage the steppers use), not the displayed page:
  // on page 1, typing the LAST page (3, uncommitted) disables Next and
  // enables Prev; typing 1 again disables Prev and enables Next — all
  // without any browse firing.
  const prevBtn = () => screen.getByLabelText('Previous Workshop page') as HTMLButtonElement;
  const nextBtn = () => screen.getByLabelText('Next Workshop page') as HTMLButtonElement;
  expect(box.value).toBe('1');
  expect(prevBtn().disabled).toBe(true);
  expect(nextBtn().disabled).toBe(false);
  fireEvent.change(box, { target: { value: '3' } });
  expect(nextBtn().disabled).toBe(true);
  expect(prevBtn().disabled).toBe(false);
  expect(browseCount()).toBe(3);
  fireEvent.change(box, { target: { value: '1' } });
  expect(prevBtn().disabled).toBe(true);
  expect(nextBtn().disabled).toBe(false);
  expect(browseCount()).toBe(3);
});

it('commitJumpIfLeavingPager: tabbing OUT of the pager from Next/Prev blur-commits the draft; inside-pager blur does not; an empty draft resets', async () => {
  render(<WorkshopBrowser />);
  await screen.findByRole('button', { name: 'Preview Test mountain' });
  const box = screen.getByRole('textbox', { name: 'Workshop page number' }) as HTMLInputElement;
  const searchInput = screen.getByLabelText('Search Steam Workshop');
  const nextBtn = () => screen.getByLabelText('Next Workshop page') as HTMLButtonElement;
  const prevBtn = () => screen.getByLabelText('Previous Workshop page') as HTMLButtonElement;
  const browseCount = () => invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_browse_workshop').length;
  expect(box.value).toBe('1');
  expect(browseCount()).toBe(1);
  // Inside-pager move (Next → Prev): typed draft '3' must NOT commit.
  fireEvent.change(box, { target: { value: '3' } });
  await act(async () => { nextBtn().focus(); });
  fireEvent.blur(nextBtn(), { relatedTarget: prevBtn() });
  expect(browseCount()).toBe(1);
  expect(box.value).toBe('3');
  // Leaving the pager from Next (relatedTarget = the search box, outside
  // .workshop-pagination): the draft blur-commits to page 3.
  await act(async () => { nextBtn().focus(); });
  fireEvent.blur(nextBtn(), { relatedTarget: searchInput });
  // Wait for the page-3 LANDING (not just the invoke): commitJump skips
  // while loading, and the draft already reads '3' before the commit.
  expect(await screen.findByText(/Page 3/)).toBeTruthy();
  expectLastBrowse({ query: expect.objectContaining({ page: 3 }) });
  expect(browseCount()).toBe(2);
  // Same from PREV: on page 3, type 2 (base 2 keeps Prev enabled), tab
  // Prev → outside commits page 2. Wait for the page-3 landing to SETTLE
  // first (round-24 #94 flake ~2/70): findByText(/Page 3/) fires as soon
  // as the header text lands, but the loading flag + draft re-sync commit
  // separately — a blur-commit started in that window hits commitJump's
  // loading guard and silently no-ops. Poll the settled state (loading
  // gone: Prev enabled on page 3; draft re-synced to '3') before typing.
  await vi.waitFor(() => expect(box.value).toBe('3'));
  await vi.waitFor(() => expect(prevBtn().disabled).toBe(false));
  expect(screen.queryByText(/Loading Steam Workshop/)).toBeNull();
  fireEvent.change(box, { target: { value: '2' } });
  await act(async () => { prevBtn().focus(); });
  fireEvent.blur(prevBtn(), { relatedTarget: searchInput });
  expect(await screen.findByText(/Page 2/)).toBeTruthy();
  expect(box.value).toBe('2');
  expectLastBrowse({ query: expect.objectContaining({ page: 2 }) });
  expect(browseCount()).toBe(3);
  // Empty draft on pager exit RESETS to the displayed page (no navigation):
  // clear the box, leave via Next, and the box must show '2' again with no
  // new browse — the stale empty text must not survive to the next visit.
  // Same settled-landing poll as the PREV leg (loading guard skip race).
  // Round-34: poll the LANDING COMMIT (the header renders the landed
  // data.page only once loading clears — i.e. displayedPage changed and
  // committed) plus an effect flush, NOT box.value: the draft re-sync
  // effect keys off displayedPage separately, so the box can read '2'
  // while the landing commit (loading=false) has not flushed yet, and a
  // blur-commit started in that window hits the loading guard.
  await vi.waitFor(() => {
    expect(screen.getByText(/Page 2/)).toBeTruthy();
    expect(screen.queryByText(/Loading Steam Workshop/)).toBeNull();
    expect(prevBtn().disabled).toBe(false);
  });
  await act(async () => {}); // flush the displayedPage-keyed draft re-sync effect
  expect(box.value).toBe('2');
  fireEvent.change(box, { target: { value: '' } });
  expect(box.value).toBe('');
  await act(async () => { nextBtn().focus(); });
  fireEvent.blur(nextBtn(), { relatedTarget: searchInput });
  expect(box.value).toBe('2');
  expect(browseCount()).toBe(3);
});

it('commitJumpIfLeavingPager while a load is IN FLIGHT: the loading guard skips the blur-commit entirely (no racing browse, draft untouched)', async () => {
  // Gate the page-2 browse so loading is genuinely in flight when the
  // pager blur happens (the ungated legs above land before any blur).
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
  await screen.findByRole('button', { name: 'Preview Test mountain' });
  const box = screen.getByRole('textbox', { name: 'Workshop page number' }) as HTMLInputElement;
  const searchInput = screen.getByLabelText('Search Steam Workshop');
  const nextBtn = () => screen.getByLabelText('Next Workshop page') as HTMLButtonElement;
  const browseCount = () => invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_browse_workshop').length;
  expect(box.value).toBe('1');
  // Start the gated page-2 load: loading commits (pager disabled).
  await act(async () => { fireEvent.click(nextBtn()); });
  await vi.waitFor(() => expect(browseCount()).toBe(2));
  expect(nextBtn().disabled).toBe(true);
  // Type a draft page 3 mid-flight (jsdom dispatches change on the
  // disabled box), then blur Next → outside (the search box) — the exact
  // leaving-pager shape the ungated leg commits on.
  fireEvent.change(box, { target: { value: '3' } });
  expect(box.value).toBe('3');
  fireEvent.blur(nextBtn(), { relatedTarget: searchInput });
  // Loading guard: NO commit — no third browse racing the in-flight
  // page-2 fetch, and the draft is untouched (not reset, not flushed):
  // the guard returns before both the reset and changePage branches.
  expect(browseCount()).toBe(2);
  expect(box.value).toBe('3');
  // The gated load lands on page 2 (never 3): the draft re-syncs to the
  // displayed page and no further browse fires.
  await act(async () => { releaseSecond({ ...page, page: 2 }); });
  expect(await screen.findByText(/Page 2/)).toBeTruthy();
  expectLastBrowse({ query: expect.objectContaining({ page: 2 }) });
  expect(browseCount()).toBe(2);
});

it('round-45 #95: jump-draft SAME-PAGE signature leg — a sort change landing back on page 1 still resyncs the uncommitted typed draft', async () => {
  render(<WorkshopBrowser />);
  await screen.findByRole('button', { name: 'Preview Test mountain' });
  const box = screen.getByRole('textbox', { name: 'Workshop page number' }) as HTMLInputElement;
  expect(box.value).toBe('1');
  // Uncommitted draft typed on page 1.
  fireEvent.change(box, { target: { value: '5' } });
  expect(box.value).toBe('5');
  // Sort change: query signature changes but the landing page is the
  // SAME page number (1) — a draft resync keyed on the page number
  // alone would leave the stale '5' in the box over the new query.
  fireEvent.click(screen.getByRole('combobox', { name: 'Workshop sort' }));
  await act(async () => { fireEvent.click(await screen.findByRole('option', { name: 'Newest' })); });
  expectLastBrowse({ query: expect.objectContaining({ sort: 'newest', page: 1 }) });
  // Re-query the box: the pager unmounts while the new query loads
  // (no last-good for the new signature), so the originally captured
  // input is a detached node still showing the stale draft.
  await waitFor(() => {
    const freshBox = screen.getByRole('textbox', { name: 'Workshop page number' }) as HTMLInputElement;
    expect(freshBox.value).toBe('1');
  });
});

it('round-41 #53: EMPTY-STRING browse error — "Unknown error" banner + Retry shows, and Retry recovers', async () => {
  // A browse rejecting with '' must not store verbatim: '' is falsy, so
  // the banner would never render and the failure would pose as empty
  // results. The fallback banner + Retry leg is the only signal.
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_browse_workshop') throw '';
    return {};
  });
  render(<WorkshopBrowser />);
  const alert = await screen.findByRole('alert');
  expect(alert.textContent).toContain('Unknown error');
  const retry = within(alert).getByRole('button', { name: 'Retry' });
  expect(retry).toBeTruthy();
  // Heal + Retry recovers to real results (banner clears).
  invokeMock.mockImplementation(async (cmd: string, args?: { query?: { page: number } }) =>
    cmd === 'steam_browse_workshop' ? { ...page, page: args?.query?.page ?? 1 } : cmd === 'steam_guest_availability' ? {} : {});
  await act(async () => { fireEvent.click(retry); });
  expect(await screen.findByRole('button', { name: 'Preview Test mountain' })).toBeTruthy();
  expect(screen.queryByRole('alert')).toBeNull();
});

it('round-41 #53: EMPTY-STRING preview (inspect) error — "Unknown error" banner shows, no preview opens', async () => {
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_browse_workshop') return page;
    if (cmd === 'steam_guest_availability') return {};
    if (cmd === 'steam_inspect_url') throw '';
    return {};
  });
  render(<WorkshopBrowser />);
  const result = await screen.findByRole('button', { name: 'Preview Test mountain' });
  await act(async () => { fireEvent.click(result); });
  const alert = await screen.findByRole('alert');
  expect(alert.textContent).toContain('Unknown error');
  expect(screen.queryByRole('dialog', { name: 'Workshop Preview' })).toBeNull();
});

it('round-41 #54: preview backdrop pointercancel CLEARS the stale panel-press record (next bare backdrop mousedown closes)', async () => {
  useAppStore.setState({ inspectedWorkshop: item });
  render(<WorkshopPreviewModal />);
  const dialog = await screen.findByRole('dialog', { name: 'Workshop Preview' });
  // Panel-origin press: record = false (a following backdrop release
  // must be suppressed while the record stands)...
  fireEvent.pointerDown(screen.getByRole('heading', { name: 'Test mountain' }));
  // ...then pointercancel clears the record outright...
  fireEvent.pointerCancel(dialog);
  // ...so a bare left mousedown on the backdrop itself (target ===
  // currentTarget, record null) closes. A stale-record mutant keeps
  // false and swallows this close forever.
  await act(async () => { fireEvent.mouseDown(dialog); });
  // Store close lands synchronously (the deterministic observable —
  // the dialog ELEMENT leaves via framer's exit animation, whose
  // completion timing in jsdom full-file runs is not this leg's pin).
  await vi.waitFor(() => expect(useAppStore.getState().inspectedWorkshop).toBeNull());
});

it('round-41 #54: preview backdrop NON-LEFT press clears the stale record without closing (next left mousedown closes)', async () => {
  useAppStore.setState({ inspectedWorkshop: item });
  render(<WorkshopPreviewModal />);
  const dialog = await screen.findByRole('dialog', { name: 'Workshop Preview' });
  // Stale panel-origin record (false), then a RIGHT-button mousedown on
  // the backdrop: must clear the record and NOT close (left-button only).
  fireEvent.pointerDown(screen.getByRole('heading', { name: 'Test mountain' }));
  await act(async () => { fireEvent.mouseDown(dialog, { button: 2 }); });
  expect(screen.getByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
  expect(useAppStore.getState().inspectedWorkshop).toMatchObject({ workshopId: item.workshopId });
  // The record was cleared by the non-left press: a bare LEFT mousedown
  // on the backdrop now closes (a stale false would swallow it).
  await act(async () => { fireEvent.mouseDown(dialog, { button: 0 }); });
  await vi.waitFor(() => expect(useAppStore.getState().inspectedWorkshop).toBeNull());
});

it('round-41 #57: singular plurals — totalItems=1 reads "1 wallpaper", subscribers=1 reads "1 subscriber"', async () => {
  const onePage: WorkshopBrowsePage = { ...page, totalItems: 1, totalPages: 1, items: [{ ...item, subscribers: 1 }] };
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_browse_workshop') return onePage;
    if (cmd === 'steam_guest_availability') return {};
    return {};
  });
  render(<WorkshopBrowser />);
  expect(await screen.findByText(/1 wallpaper · Page 1/)).toBeTruthy();
  expect(screen.queryByText(/1 wallpapers/)).toBeNull();
  const tile = await screen.findByRole('button', { name: 'Preview Test mountain' });
  const descId = tile.getAttribute('aria-describedby');
  expect(descId).toBeTruthy();
  const desc = document.getElementById(descId!)?.textContent ?? '';
  expect(desc).toContain('1 subscriber');
  expect(desc).not.toContain('1 subscribers');
});

// Round-42 #95: shared cancelling registry cross-surface legs — the
// Library card surface and the Workshop preview modal read ONE registry
// (WallpaperCard's cancellingDownloads), so a cancel begun on either
// surface marks the other.
describe('round-42 #95 shared cancelling registry', () => {
  const CardSurface = ({ workshopId }: { workshopId: string }) => {
    const cancelling = useCancellingDownloads();
    return (
      <DownloadCard
        workshopId={workshopId}
        title="Test mountain"
        preview={null}
        percent={42}
        cancelling={cancelling.has(workshopId)}
        onCancel={(id) => { markDownloadCancelling(id); }}
        onRetry={() => {}}
        onDismiss={() => {}}
      />
    );
  };
  const seedDownloadingPreview = () => {
    useAppStore.setState({
      inspectedWorkshop: item as never,
      downloadsById: {
        [item.workshopId]: { workshopId: item.workshopId, title: item.title, progressPercent: 42, state: 'downloading' },
      } as never,
    });
  };
  afterEach(() => { clearDownloadCancelling(item.workshopId); });

  it('card cancel is visible in the preview: marking from the card surface disables the modal Cancel with Cancelling…', async () => {
    seedDownloadingPreview();
    render(<><CardSurface workshopId={item.workshopId} /><WorkshopPreviewModal /></>);
    const cardCancel = screen.getByRole('button', { name: 'Cancel download: Test mountain' }) as HTMLButtonElement;
    const modalCancel = screen.getByRole('button', { name: 'Cancel download' }) as HTMLButtonElement;
    expect(cardCancel.disabled).toBe(false);
    expect(modalCancel.disabled).toBe(false);
    // Cancel from the CARD surface (the registry-mark step the Library
    // view's cancelDownload performs synchronously).
    await act(async () => { fireEvent.click(cardCancel); });
    await waitFor(() => expect((screen.getByRole('button', { name: 'Cancel download: Test mountain' }) as HTMLButtonElement).disabled).toBe(true));
    expect(screen.getByRole('button', { name: 'Cancel download: Test mountain' }).textContent).toBe('Cancelling…');
    // …and the PREVIEW modal honors the same mark (its Cancel disables
    // with the Cancelling… label) — a per-surface registry copy would
    // leave the modal's cancel live for a duplicate RPC.
    const modalCancelAfter = screen.getByRole('button', { name: 'Cancelling…' }) as HTMLButtonElement;
    expect(modalCancelAfter.disabled).toBe(true);
    expect(modalCancelAfter.textContent).toBe('Cancelling…');
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'steam_cancel_download')).toBe(false);
  });

  it('modal cancel marks the cards: cancelling from the preview shows Cancelling… + disabled on the Library card', async () => {
    seedDownloadingPreview();
    // Gate the cancel RPC so the mark holds for the asserts.
    let releaseCancel!: (v: boolean) => void;
    const cancelGate = new Promise<boolean>((resolve) => { releaseCancel = resolve; });
    invokeMock.mockImplementation(async (cmd: string, args?: { urlOrId?: string }) => {
      if (cmd === 'steam_cancel_download') return cancelGate;
      if (cmd === 'steam_inspect_url') return { ...item, workshopId: args?.urlOrId ?? item.workshopId };
      if (cmd === 'steam_browse_workshop') return page;
      return {};
    });
    render(<><CardSurface workshopId={item.workshopId} /><WorkshopPreviewModal /></>);
    const cardCancel = screen.getByRole('button', { name: 'Cancel download: Test mountain' }) as HTMLButtonElement;
    expect(cardCancel.disabled).toBe(false);
    const modalCancel = screen.getByRole('button', { name: 'Cancel download' }) as HTMLButtonElement;
    await act(async () => { fireEvent.click(modalCancel); });
    expect(invokeMock.mock.calls).toContainEqual(['steam_cancel_download', { urlOrId: item.workshopId }]);
    // Modal shows its own Cancelling……
    await waitFor(() => expect((screen.getByRole('button', { name: 'Cancelling…' }) as HTMLButtonElement).disabled).toBe(true));
    expect(screen.getByRole('button', { name: 'Cancelling…' }).textContent).toBe('Cancelling…');
    // …and the CARD surface marks from the same registry write.
    await waitFor(() => expect((screen.getByRole('button', { name: 'Cancel download: Test mountain' }) as HTMLButtonElement).disabled).toBe(true));
    expect(screen.getByRole('button', { name: 'Cancel download: Test mountain' }).textContent).toBe('Cancelling…');
    await act(async () => { releaseCancel(true); });
  });
});

it('round-46 #95: malformed browse PAGE legs — null page / non-array items / NaN totalItems / non-array tagGroups each surface "Unexpected response"+Retry (no tiles, loading released); healed Retry browses', async () => {
  let payload: unknown = null;
  invokeMock.mockImplementation(async (cmd: string) => (cmd === 'steam_browse_workshop' ? payload : { residentBytes: 32 * 1024 * 1024 }));
  render(<WorkshopBrowser />);
  const browses = () => invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_browse_workshop').length;
  const alert = await screen.findByRole('alert');
  expect(alert.textContent).toContain('Unexpected response from Steam Workshop.');
  expect(screen.queryByRole('button', { name: 'Preview Test mountain' })).toBeNull();
  expect(document.querySelector('.workshop-browse-grid')?.getAttribute('aria-busy')).toBe('false');
  const malformedPayloads: unknown[] = [
    { ...page, items: 'not-an-array' },
    { ...page, totalItems: Number.NaN },
    { ...page, tagGroups: null },
    { ...page, page: 'one' },
    'a-string-page',
  ];
  for (const bad of malformedPayloads) {
    payload = bad;
    const before = browses();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Retry' })); });
    await waitFor(() => expect(browses()).toBe(before + 1));
    expect(screen.getByRole('alert').textContent).toContain('Unexpected response from Steam Workshop.');
    expect(screen.queryByRole('button', { name: 'Preview Test mountain' })).toBeNull();
    expect(document.querySelector('.workshop-browse-grid')?.getAttribute('aria-busy')).toBe('false');
  }
  // Heal: the same Retry now lands the good page and clears the banner.
  payload = page;
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Retry' })); });
  expect(await screen.findByRole('button', { name: 'Preview Test mountain' })).toBeTruthy();
  expect(screen.queryByRole('alert')).toBeNull();
});

it('round-46 #95: unchanged-search FAILED resubmit leg — resubmitting the same search while the page is in error RETRIES the fetch; once healthy the same resubmit is a no-op', async () => {
  let down = true;
  invokeMock.mockImplementation(async (cmd: string, args?: { query?: { page: number } }) => {
    if (cmd === 'steam_browse_workshop') {
      if (down) throw new Error('browse down46');
      return { ...page, page: args?.query?.page ?? 1 };
    }
    return { residentBytes: 32 * 1024 * 1024 };
  });
  render(<WorkshopBrowser />);
  const browses = () => invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_browse_workshop').length;
  expect(await screen.findByRole('alert')).toBeTruthy();
  expect(screen.getByRole('alert').textContent).toContain('browse down46');
  await waitFor(() => expect(browses()).toBe(1));
  const searchInput = screen.getByLabelText('Search Steam Workshop');
  // FAILED page + UNCHANGED search resubmit: update() sees no query
  // change but an error is showing, so it retries instead of no-oping.
  down = false;
  await act(async () => { fireEvent.submit(searchInput.closest('form')!); });
  expect(await screen.findByRole('button', { name: 'Preview Test mountain' })).toBeTruthy();
  expect(browses()).toBe(2);
  expect(screen.queryByRole('alert')).toBeNull();
  // Healthy now: the identical resubmit is a true no-op (no refetch).
  await act(async () => { fireEvent.submit(searchInput.closest('form')!); });
  await act(async () => {});
  expect(browses()).toBe(2);
  expect(screen.getByRole('button', { name: 'Preview Test mountain' })).toBeTruthy();
});

it('round-47 #95: totalPages-MALFORMED legs — NaN / fractional / negative / string / null totalPages each surface "Unexpected response"+Retry (no tiles, aria-busy released); healed Retry browses; totalPages 0 (empty) is VALID', async () => {
  let payload: unknown = { ...page, totalPages: Number.NaN };
  invokeMock.mockImplementation(async (cmd: string) => (cmd === 'steam_browse_workshop' ? payload : { residentBytes: 32 * 1024 * 1024 }));
  render(<WorkshopBrowser />);
  const browses = () => invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_browse_workshop').length;
  expect(await screen.findByRole('alert')).toBeTruthy();
  expect(screen.getByRole('alert').textContent).toContain('Unexpected response from Steam Workshop.');
  for (const badTotalPages of [1.5, -1, '3', null, Number.POSITIVE_INFINITY]) {
    payload = { ...page, totalPages: badTotalPages };
    const before = browses();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Retry' })); });
    await waitFor(() => expect(browses()).toBe(before + 1));
    expect(screen.getByRole('alert').textContent, String(badTotalPages)).toContain('Unexpected response from Steam Workshop.');
    expect(screen.queryByRole('button', { name: 'Preview Test mountain' })).toBeNull();
    expect(document.querySelector('.workshop-browse-grid')?.getAttribute('aria-busy')).toBe('false');
  }
  // totalPages 0 with no items is a VALID empty page (not malformed):
  // no error banner, empty state shows.
  payload = { ...page, items: [], totalItems: 0, totalPages: 0 };
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Retry' })); });
  expect(await screen.findByText(/No wallpapers match these filters/)).toBeTruthy();
  expect(screen.queryByRole('alert')).toBeNull();
  // HEAL: a valid page after the empty one re-renders its tile — submit
  // an unchanged search to refetch (Retry button is gone in the valid
  // state, the search resubmit drives the fetch).
  payload = page;
  const searchInput = screen.getByLabelText('Search Steam Workshop');
  await act(async () => { fireEvent.submit(searchInput.closest('form')!); });
  // Unchanged + healthy is a no-op (pinned by the round-46 leg above), so
  // force the refetch with a sort change instead.
  await act(async () => { fireEvent.click(screen.getByRole('combobox', { name: 'Workshop sort' })); });
  await act(async () => { fireEvent.click(await screen.findByRole('option', { name: 'Newest' })); });
  expect(await screen.findByRole('button', { name: 'Preview Test mountain' })).toBeTruthy();
});

it('round-49 #95: fractional/negative PAGE + totalItems legs — 1.5/-1/string/null/Infinity page or totalItems each surface "Unexpected response"+Retry (no tiles, aria-busy released, results line never renders fractional counts); healed Retry browses', async () => {
  let payload: unknown = { ...page, page: 1.5 };
  invokeMock.mockImplementation(async (cmd: string) => (cmd === 'steam_browse_workshop' ? payload : { residentBytes: 32 * 1024 * 1024 }));
  render(<WorkshopBrowser />);
  const browses = () => invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_browse_workshop').length;
  expect(await screen.findByRole('alert')).toBeTruthy();
  expect(screen.getByRole('alert').textContent).toContain('Unexpected response from Steam Workshop.');
  const badPayloads: Array<{ label: string; payload: unknown }> = [
    { label: 'page 1.5', payload: { ...page, page: 1.5 } },
    { label: 'page -1', payload: { ...page, page: -1 } },
    { label: 'page string', payload: { ...page, page: '1' } },
    { label: 'page null', payload: { ...page, page: null } },
    { label: 'page Infinity', payload: { ...page, page: Number.POSITIVE_INFINITY } },
    { label: 'totalItems 90.5', payload: { ...page, totalItems: 90.5 } },
    { label: 'totalItems -5', payload: { ...page, totalItems: -5 } },
    { label: 'totalItems string', payload: { ...page, totalItems: '90' } },
    { label: 'totalItems null', payload: { ...page, totalItems: null } },
    { label: 'totalItems Infinity', payload: { ...page, totalItems: Number.POSITIVE_INFINITY } },
  ];
  for (const { label, payload: bad } of badPayloads) {
    payload = bad;
    const before = browses();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Retry' })); });
    await waitFor(() => expect(browses(), label).toBe(before + 1));
    expect(screen.getByRole('alert').textContent, label).toContain('Unexpected response from Steam Workshop.');
    expect(screen.queryByRole('button', { name: 'Preview Test mountain' }), label).toBeNull();
    expect(document.querySelector('.workshop-browse-grid')?.getAttribute('aria-busy'), label).toBe('false');
    // The results line must never render the fractional/negative counts.
    expect(document.querySelector('.workshop-results-info')?.textContent ?? '', label).not.toMatch(/1\.5|90\.5|-5/);
  }
  // Heal: the same Retry lands the good page and clears the banner.
  payload = page;
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Retry' })); });
  expect(await screen.findByRole('button', { name: 'Preview Test mountain' })).toBeTruthy();
  expect(screen.queryByRole('alert')).toBeNull();
});

it('round-47 #95: item/tag-ENTRY malformed legs — null/id-less items skipped (good tiles render, numeric title degrades), malformed tag groups/tags sanitized without throwing', async () => {
  const goodItem = { ...item, workshopId: 'good47tile', title: 'Good47 tile' };
  const numericTitleItem = { ...item, workshopId: 'numtitle47tile', title: 42, tags: 'not-an-array' };
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_browse_workshop') {
      return {
        ...page,
        items: [null, 'a-string-item', { title: 'Id-less47' }, numericTitleItem, goodItem],
        tagGroups: [
          { name: 'Miscellaneous', tags: [null, { tag: 42, label: 'Numeric47' }, { tag: 'good-tag47', label: 5 }, { tag: 'ok-tag47', label: 'Okay47' }] },
          null,
          { name: 42, tags: [{ tag: 'dropped47', label: 'Dropped47' }] },
          { name: 'Genre', tags: 'not-an-array' },
        ],
      };
    }
    return { residentBytes: 32 * 1024 * 1024 };
  });
  render(<WorkshopBrowser />);
  // Good tile renders; the numeric-title item renders with a degraded
  // (empty) title; null/string/id-less entries are skipped, never thrown.
  expect(await screen.findByRole('button', { name: 'Preview Good47 tile' })).toBeTruthy();
  expect(document.querySelector('[data-workshop-tile="numtitle47tile"]')).toBeTruthy();
  expect(document.querySelectorAll('[data-workshop-tile]')).toHaveLength(2);
  expect(screen.queryByRole('alert')).toBeNull();
  // Tag filters: open Filters — Miscellaneous shows only the sanitized
  // string tags (numeric label falls back to the tag itself), malformed
  // groups/tags never render.
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Filters/ })); });
  expect(screen.getByLabelText('good-tag47')).toBeTruthy();
  expect(screen.getByLabelText('Okay47')).toBeTruthy();
  expect(screen.queryByLabelText('Numeric47')).toBeNull();
  expect(screen.queryByLabelText('Dropped47')).toBeNull();
});

it('round-48 #95: guest SUCCESS-after-close leg — the latest probe resolving AFTER the preview closed still publishes into the store (badge survives for tiles/reopen) and never reopens the preview', async () => {
  useAppStore.setState({ inspectedWorkshop: item, guestAvailability: {} });
  let resolveProbe!: (v: Record<string, string>) => void;
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_guest_availability') return new Promise<Record<string, string>>((resolve) => { resolveProbe = resolve; });
    return {};
  });
  const view = render(<WorkshopPreviewModal />);
  // Probe in flight: GG offer held disabled at the checking label.
  const checking = await screen.findByRole('button', { name: 'Checking GGNetwork…' });
  expect((checking as HTMLButtonElement).disabled).toBe(true);
  // CLOSE the preview while the probe is still pending (no reopen:
  // this probe stays the LATEST for the item).
  await act(async () => { useAppStore.getState().closeWorkshopPreview(); });
  expect(useAppStore.getState().inspectedWorkshop).toBeNull();
  expect(useAppStore.getState().guestAvailability['1234567890']).toBeUndefined();
  // The probe now SUCCEEDS after close: it publishes into the store
  // even though nothing is mounted to show it…
  await act(async () => { resolveProbe({ '1234567890': 'available' }); });
  await act(async () => {});
  expect(useAppStore.getState().guestAvailability['1234567890']).toBe('available');
  // …and the preview stays closed (a late settle never resurrects
  // it: the store preview stays null; the mounted component's
  // exit-animation DOM is not the pin).
  expect(useAppStore.getState().inspectedWorkshop).toBeNull();
  view.unmount();
});

it('round-48 #96: search DEBOUNCE timer-reset leg — typing again inside the 450ms window re-arms the timer: nothing browses at the first deadline, exactly one browse (latest text) at the reset deadline', async () => {
  vi.useFakeTimers();
  render(<WorkshopBrowser />);
  const input = screen.getByLabelText('Search Steam Workshop');
  await act(async () => { await vi.advanceTimersByTimeAsync(0); });
  expect(screen.getByRole('button', { name: 'Preview Test mountain' })).toBeTruthy();
  invokeMock.mockClear();
  try {
    fireEvent.change(input, { target: { value: 'moun' } });
    await act(async () => { await vi.advanceTimersByTimeAsync(449); });
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'steam_browse_workshop')).toBe(false);
    // Second keystroke batch inside the window RESETS the timer.
    fireEvent.change(input, { target: { value: 'mountain' } });
    await act(async () => { await vi.advanceTimersByTimeAsync(449); });
    // 898ms after the first change, 449ms after the second: a
    // non-resetting mutant already browsed 'moun' at 450ms.
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'steam_browse_workshop')).toBe(false);
    await act(async () => { await vi.advanceTimersByTimeAsync(1); });
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_browse_workshop')).toHaveLength(1);
    expectLastBrowse({ query: expect.objectContaining({ search: 'mountain', page: 1 }) });
  } finally {
    vi.useRealTimers();
  }
});

it('round-48 #96: sort DEFAULT + TYPE legs — initial query is trending/7d with the Period control live; most_subscribed/top_rated browse their exact sort values with Period gone, days preserved across the round trip', async () => {
  render(<WorkshopBrowser />);
  await screen.findByRole('button', { name: 'Preview Test mountain' });
  // Default leg: trending sort, 7-day period, Period control present.
  expectLastBrowse({ query: { search: '', sort: 'trending', page: 1, days: 7, tags: [] } });
  expect(screen.getByRole('combobox', { name: 'Workshop sort' }).textContent).toContain('Trending');
  expect(screen.getByRole('combobox', { name: 'Trending period' })).toBeTruthy();
  // Move Period off-default so preservation is observable.
  fireEvent.click(screen.getByRole('combobox', { name: 'Trending period' }));
  await act(async () => { fireEvent.click(await screen.findByRole('option', { name: 'This month' })); });
  expectLastBrowse({ query: { search: '', sort: 'trending', page: 1, days: 30, tags: [] } });
  // most_subscribed: exact sort value in the query, Period control gone.
  fireEvent.click(screen.getByRole('combobox', { name: 'Workshop sort' }));
  await act(async () => { fireEvent.click(await screen.findByRole('option', { name: 'Most subscribed' })); });
  expectLastBrowse({ query: { search: '', sort: 'most_subscribed', page: 1, days: 30, tags: [] } });
  expect(screen.getByRole('combobox', { name: 'Workshop sort' }).textContent).toContain('Most subscribed');
  expect(screen.queryByRole('combobox', { name: 'Trending period' })).toBeNull();
  // top_rated: same shape, its own exact value.
  fireEvent.click(screen.getByRole('combobox', { name: 'Workshop sort' }));
  await act(async () => { fireEvent.click(await screen.findByRole('option', { name: 'Top rated' })); });
  expectLastBrowse({ query: { search: '', sort: 'top_rated', page: 1, days: 30, tags: [] } });
  expect(screen.queryByRole('combobox', { name: 'Trending period' })).toBeNull();
  // Back to trending: Period returns with the preserved 30 days.
  fireEvent.click(screen.getByRole('combobox', { name: 'Workshop sort' }));
  await act(async () => { fireEvent.click(await screen.findByRole('option', { name: 'Trending' })); });
  expectLastBrowse({ query: { search: '', sort: 'trending', page: 1, days: 30, tags: [] } });
  expect(screen.getByRole('combobox', { name: 'Trending period' }).textContent).toContain('This month');
});

it('round-50 #95: WorkshopPreview first-LIVE-monitor fallback — captured + fresh selections both dead, monitors list starts [null, throwing-id, LIVE-FIRST, LIVE-SECOND]: Apply Now applies to LIVE-FIRST (first usable id), never the dead selections or the raw [0] entry', async () => {
  useFeedback.setState({ toasts: [] });
  const throwingEntry: Record<string, unknown> = {};
  Object.defineProperty(throwingEntry, 'monitorId', {
    configurable: true, enumerable: true,
    get() { throw new Error('monitorId exploded95'); },
  });
  useAppStore.setState({
    inspectedWorkshop: item,
    wallpapers: [installedItem('scene')],
    monitors: [null, throwingEntry, { monitorId: 'LIVE-FIRST95' }, { monitorId: 'LIVE-SECOND95' }] as never,
    selectedMonitorId: 'DEAD95',
    guestAvailability: { '1234567890': 'available' },
    downloadsById: {},
  });
  const selectWallpaper = vi.fn();
  const applyMonitorSource = vi.fn(async () => {});
  useAppStore.setState({ selectWallpaper, applyMonitorSource });
  invokeMock.mockImplementation(async (cmd: string) => cmd === 'steam_guest_availability' ? { '1234567890': 'available' } : {});
  render(<WorkshopPreviewModal />);
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Apply Now' })); });
  await vi.waitFor(() => expect(applyMonitorSource).toHaveBeenCalledTimes(1));
  expect(applyMonitorSource).toHaveBeenCalledWith('LIVE-FIRST95', { kind: 'workshop', wallpaperId: INSTALLED_ID });
  expect(selectWallpaper).toHaveBeenCalledWith(INSTALLED_ID);
  expect(useFeedback.getState().toasts).toEqual([]);
});

it('round-50 #95: WorkshopPreview with NO live monitor (all entries dead) — Apply Now toasts No display is available, never selects/applies a bogus id, preview stays open', async () => {
  useFeedback.setState({ toasts: [] });
  const throwingEntry: Record<string, unknown> = {};
  Object.defineProperty(throwingEntry, 'monitorId', {
    configurable: true, enumerable: true,
    get() { throw new Error('monitorId exploded95b'); },
  });
  useAppStore.setState({
    inspectedWorkshop: item,
    wallpapers: [installedItem('scene')],
    monitors: [null, throwingEntry, { monitorId: '' }] as never,
    selectedMonitorId: 'DEAD95',
    guestAvailability: { '1234567890': 'available' },
    downloadsById: {},
  });
  const selectWallpaper = vi.fn();
  const applyMonitorSource = vi.fn(async () => {});
  useAppStore.setState({ selectWallpaper, applyMonitorSource });
  invokeMock.mockImplementation(async (cmd: string) => cmd === 'steam_guest_availability' ? { '1234567890': 'available' } : {});
  render(<WorkshopPreviewModal />);
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Apply Now' })); });
  await vi.waitFor(() => expect(useFeedback.getState().toasts.at(-1)).toMatchObject({
    tone: 'error',
    message: expect.stringContaining('No display is available.'),
  }));
  expect(applyMonitorSource).not.toHaveBeenCalled();
  expect(selectWallpaper).not.toHaveBeenCalled();
  expect(screen.getByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
});

it('round-50 #95: guest/downloads HOSTILE maps — a guestAvailability entry whose getter throws and a downloadsById entry whose state getter throws both read as absent: preview renders, download buttons enabled (not stuck Checking/Downloading), no escape', async () => {
  useFeedback.setState({ toasts: [] });
  const hostileGuest: Record<string, unknown> = { '9999999999': 'available' };
  Object.defineProperty(hostileGuest, '1234567890', {
    configurable: true, enumerable: true,
    get() { throw new Error('guest entry exploded95'); },
  });
  const hostileEntry: Record<string, unknown> = { workshopId: '1234567890', title: 'Test mountain', progressPercent: 40 };
  Object.defineProperty(hostileEntry, 'state', {
    configurable: true, enumerable: true,
    get() { throw new Error('download state exploded95'); },
  });
  useAppStore.setState({
    inspectedWorkshop: item,
    wallpapers: [],
    monitors: [{ monitorId: 'M1' }] as never,
    selectedMonitorId: 'M1',
    guestAvailability: hostileGuest as never,
    downloadsById: { '1234567890': hostileEntry } as never,
  });
  invokeMock.mockImplementation(async (cmd: string) => cmd === 'steam_guest_availability' ? { '1234567890': 'available' } : {});
  render(<WorkshopPreviewModal />);
  expect(screen.getByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
  expect(screen.getByText('Test mountain')).toBeTruthy();
  const steamBtn = screen.getByRole('button', { name: 'Download with Steam' }) as HTMLButtonElement;
  expect(steamBtn.disabled).toBe(false);
  // The guest button may briefly read 'Checking GGNetwork…' while its
  // refresh effect rechecks against the hostile map (snapshot-guarded);
  // it must settle to the enabled 'Download via GGNetwork' label.
  const guestBtn = await screen.findByRole('button', { name: /GGNetwork/ }) as HTMLButtonElement;
  await vi.waitFor(() => expect(guestBtn.textContent).toBe('Download via GGNetwork'));
  expect(guestBtn.disabled).toBe(false);
  expect(screen.queryByText('Starting download…')).toBeNull();
});

it('round-53 #95: preview-modal cancel ACKED-FOUND during STARTING — the Cancelling mark stands while the start is in flight (no downloadsById entry/transition exists), then the start settle clears the local + shared marks via the acked-during-starting record; no not-running toast', async () => {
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
    expect(downloadStub).toHaveBeenCalledTimes(1);
    expect(screen.getByRole('button', { name: 'Starting download…' })).toBeTruthy();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Cancel' })); });
    await act(async () => {});
    expect(cancelStub).toHaveBeenCalledWith('1234567890');
    // Acked-found while STILL starting: the mark stands (local + shared),
    // and no downloadsById entry ever landed — there is no
    // downloading→finished transition to clear it later.
    expect(screen.getByRole('button', { name: 'Cancelling…' })).toBeTruthy();
    expect(isDownloadCancelling('1234567890')).toBe(true);
    expect(useAppStore.getState().downloadsById['1234567890']).toBeUndefined();
    // The start settles: the acked-during-starting record lets the start
    // finally clear the marks itself instead of stranding Cancelling… .
    await act(async () => { releaseDownload(); });
    await act(async () => {});
    await vi.waitFor(() => expect(screen.queryByRole('button', { name: 'Cancelling…' })).toBeNull());
    expect(isDownloadCancelling('1234567890')).toBe(false);
    expect(screen.queryByRole('button', { name: 'Starting download…' })).toBeNull();
    expect((screen.getByRole('button', { name: 'Download with Steam' }) as HTMLButtonElement).disabled).toBe(false);
    expect(useFeedback.getState().toasts.some((t) => t.message.includes('not running yet'))).toBe(false);
  } finally {
    try { releaseDownload(); } catch { /* already released */ }
    // Round-54 #92: settle-flush pair — let the released flight settle
    // (act flush) BEFORE restoring stubs, so no flight lands on the
    // restored fns after this leg.
    await act(async () => {});
    await act(async () => { useAppStore.setState({ downloadWorkshopItem: realDownload, cancelWorkshopDownload: realCancel }); });
    clearDownloadCancelling('1234567890');
  }
});

it('round-53 #95: deduped TILE-ID leg — a browse page carrying the same workshopId twice renders exactly ONE tile (first occurrence wins; unique description id; aria-describedby resolves to it); a varying id getter keeps data-attr/description-id/click-id in agreement after a flip + rerender', async () => {
  // Phase A — duplicate id on one page.
  const dupSecond = { ...item, title: 'Second95 Mountain' };
  invokeMock.mockImplementation(async (cmd: string, args?: { urlOrId?: string }) => (
    cmd === 'steam_browse_workshop' ? { ...page, items: [item, dupSecond], totalItems: 2 }
    : cmd === 'steam_inspect_url' ? { ...item, workshopId: args?.urlOrId ?? item.workshopId }
    : { residentBytes: 32 * 1024 * 1024 }
  ));
  const first = render(<WorkshopBrowser />);
  const tile = await screen.findByRole('button', { name: 'Preview Test mountain' });
  expect(document.querySelectorAll('[data-workshop-tile="1234567890"]')).toHaveLength(1);
  expect(document.querySelectorAll('[id="workshop-tile-desc-1234567890"]')).toHaveLength(1);
  expect(tile.getAttribute('aria-describedby')).toBe('workshop-tile-desc-1234567890');
  expect(screen.queryByText('Second95 Mountain')).toBeNull();
  first.unmount();
  // Phase B — varying workshopId getter (flips after the first tiles land).
  invokeMock.mockClear();
  let flipped = false;
  const varying: Record<string, unknown> = { ...item, title: 'Varying95 Mountain' };
  Object.defineProperty(varying, 'workshopId', {
    configurable: true, enumerable: true,
    get() { return flipped ? '2222222222' : '1111111111'; },
  });
  const plain222 = { ...item, workshopId: '2222222222', title: 'Plain95 Mountain' };
  invokeMock.mockImplementation(async (cmd: string, args?: { urlOrId?: string }) => (
    cmd === 'steam_browse_workshop' ? { ...page, items: [varying, plain222], totalItems: 2 }
    : cmd === 'steam_inspect_url' ? { ...item, workshopId: args?.urlOrId ?? item.workshopId }
    : { residentBytes: 32 * 1024 * 1024 }
  ));
  render(<WorkshopBrowser />);
  const varyingTile = await screen.findByRole('button', { name: 'Preview Varying95 Mountain' });
  expect(varyingTile.getAttribute('data-workshop-tile')).toBe('1111111111');
  flipped = true; // getter now disagrees with the first snapshot
  await act(async () => { fireEvent.change(screen.getByLabelText('Search Steam Workshop'), { target: { value: 'x' } }); });
  const tileAfter = screen.getByRole('button', { name: 'Preview Varying95 Mountain' });
  const dataId = tileAfter.getAttribute('data-workshop-tile');
  expect(dataId).toBeTruthy();
  // data attr, aria-describedby target and the description element all
  // agree on ONE id, and no two tiles share a data id after the flip.
  expect(tileAfter.getAttribute('aria-describedby')).toBe(`workshop-tile-desc-${dataId}`);
  expect(document.querySelector(`[id="workshop-tile-desc-${dataId}"]`)).toBeTruthy();
  const allDataIds = [...document.querySelectorAll('[data-workshop-tile]')].map((el) => el.getAttribute('data-workshop-tile'));
  expect(new Set(allDataIds).size).toBe(allDataIds.length);
  await act(async () => { fireEvent.click(tileAfter); });
  await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd, args]) => cmd === 'steam_inspect_url' && (args as { urlOrId?: string })?.urlOrId === dataId)).toBe(true));
});

it('round-54 #95: tile-id PER-READ-VARYING — a workshopId getter that returns a NEW value on every read still yields ONE agreement id: data-attr, aria-describedby target and the click inspect id are the single captured read, even though the component read the getter many times during the render', async () => {
  let reads = 0;
  const everyRead: Record<string, unknown> = { ...item, title: 'EveryRead95 Mountain' };
  Object.defineProperty(everyRead, 'workshopId', {
    configurable: true, enumerable: true,
    get() { reads += 1; return String(3000000000 + reads); },
  });
  invokeMock.mockImplementation(async (cmd: string, args?: { urlOrId?: string }) => (
    cmd === 'steam_browse_workshop' ? { ...page, items: [everyRead], totalItems: 1 }
    : cmd === 'steam_inspect_url' ? { ...item, workshopId: args?.urlOrId ?? item.workshopId }
    : { residentBytes: 32 * 1024 * 1024 }
  ));
  render(<WorkshopBrowser />);
  await screen.findByRole('button', { name: 'Preview EveryRead95 Mountain' });
  expect(reads).toBeGreaterThanOrEqual(2); // the getter really did vary under the component's reads (every read a new value)
  // ONE captured id per render everywhere: poll the LIVE tile (rerenders
  // re-snapshot) until data-attr, aria-describedby and the description
  // element all agree within a single render pass.
  await vi.waitFor(() => {
    const live = screen.queryByRole('button', { name: 'Preview EveryRead95 Mountain' });
    expect(live).toBeTruthy();
    const id = live!.getAttribute('data-workshop-tile')!;
    expect(id).toBeTruthy();
    expect(live!.getAttribute('aria-describedby')).toBe(`workshop-tile-desc-${id}`);
    expect(document.getElementById(`workshop-tile-desc-${id}`)).toBeTruthy();
    expect(document.querySelectorAll('[data-workshop-tile]')).toHaveLength(1);
  });
  const clickTile = screen.getByRole('button', { name: 'Preview EveryRead95 Mountain' });
  const clickId = clickTile.getAttribute('data-workshop-tile');
  await act(async () => { fireEvent.click(clickTile); });
  await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd, args]) => cmd === 'steam_inspect_url' && (args as { urlOrId?: string })?.urlOrId === clickId)).toBe(true));
  const inspectIds = invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_inspect_url').map(([, args]) => (args as { urlOrId?: string })?.urlOrId);
  expect(inspectIds).toEqual([clickId]); // click used that render's captured id, never a later read
});

it('round-54 #95: preview-modal cancel-acked + start-REJECTS — the acked-during-starting record still clears the Cancelling marks in the start finally (no strand), and the start error surfaces', async () => {
  useFeedback.setState({ toasts: [] });
  let releaseDownload!: () => void;
  const downloadGate = new Promise<void>((resolve) => { releaseDownload = resolve; });
  const downloadStub = vi.fn(async () => { await downloadGate; throw new Error('start exploded54'); });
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
    // The start REJECTS: the acked-found record must still let its finally
    // clear BOTH marks instead of stranding Cancelling… on a dead flight.
    await act(async () => { releaseDownload(); });
    await act(async () => {});
    await vi.waitFor(() => expect(screen.queryByRole('button', { name: 'Cancelling…' })).toBeNull());
    expect(isDownloadCancelling('1234567890')).toBe(false);
    expect(screen.queryByRole('button', { name: 'Starting download…' })).toBeNull();
    expect((screen.getByRole('button', { name: 'Download with Steam' }) as HTMLButtonElement).disabled).toBe(false);
    expect(await screen.findByText(/start exploded54/)).toBeTruthy(); // the start error surfaces
  } finally {
    try { releaseDownload(); } catch { /* already released */ }
    // Round-54 #92: settle-flush pair — let the released flight settle
    // (act flush) BEFORE restoring stubs, so no flight lands on the
    // restored fns after this leg.
    await act(async () => {});
    await act(async () => { useAppStore.setState({ downloadWorkshopItem: realDownload, cancelWorkshopDownload: realCancel }); });
    clearDownloadCancelling('1234567890');
  }
});

it('round-54 #95: cancel EAGER-CLEAR during starting — a not-found ack (and a rejecting cancel) clears the Cancelling marks IMMEDIATELY at the ack while the start is still in flight (Starting… keeps showing until the start itself settles)', async () => {
  useFeedback.setState({ toasts: [] });
  let releaseDownload!: () => void;
  const downloadGate = new Promise<void>((resolve) => { releaseDownload = resolve; });
  const downloadStub = vi.fn(async () => { await downloadGate; });
  const realDownload = useAppStore.getState().downloadWorkshopItem;
  const realCancel = useAppStore.getState().cancelWorkshopDownload;
  await act(async () => {
    useAppStore.setState({
      inspectedWorkshop: item,
      guestAvailability: { '1234567890': 'available' },
      downloadsById: {},
      downloadWorkshopItem: downloadStub as never,
    });
  });
  invokeMock.mockImplementation(async (cmd: string) => cmd === 'steam_guest_availability' ? { '1234567890': 'available' } : {});
  render(<WorkshopPreviewModal />);
  try {
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Download with Steam' })); });
    expect(screen.getByRole('button', { name: 'Starting download…' })).toBeTruthy();
    // Twin 1 — not-found ack: marks clear EAGERLY (before the start settles).
    const notFoundCancel = vi.fn(async () => false);
    await act(async () => { useAppStore.setState({ cancelWorkshopDownload: notFoundCancel as never }); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Cancel' })); });
    await act(async () => {});
    expect(screen.queryByRole('button', { name: 'Cancelling…' })).toBeNull(); // eagerly cleared
    expect(isDownloadCancelling('1234567890')).toBe(false);
    expect(screen.getByRole('button', { name: 'Starting download…' })).toBeTruthy(); // start still in flight
    expect(useFeedback.getState().toasts.some((t) => t.message.includes('not running yet'))).toBe(true);
    // Twin 2 — rejecting cancel settles the same eager way (new cancel flight).
    const rejectingCancel = vi.fn(async () => { throw new Error('cancel exploded54'); });
    await act(async () => { useAppStore.setState({ cancelWorkshopDownload: rejectingCancel as never }); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Cancel' })); });
    await act(async () => {});
    expect(screen.queryByRole('button', { name: 'Cancelling…' })).toBeNull();
    expect(isDownloadCancelling('1234567890')).toBe(false);
    expect(screen.getByRole('button', { name: 'Starting download…' })).toBeTruthy();
    expect(useFeedback.getState().toasts.some((t) => t.message.includes('cancel exploded54'))).toBe(true);
    // The start itself settles clean: marks gone, Download re-enabled.
    await act(async () => { releaseDownload(); });
    await act(async () => {});
    await vi.waitFor(() => expect(screen.queryByRole('button', { name: 'Starting download…' })).toBeNull());
    expect((screen.getByRole('button', { name: 'Download with Steam' }) as HTMLButtonElement).disabled).toBe(false);
    expect(isDownloadCancelling('1234567890')).toBe(false);
  } finally {
    try { releaseDownload(); } catch { /* already released */ }
    // Round-54 #92: settle-flush pair — let the released flight settle
    // (act flush) BEFORE restoring stubs, so no flight lands on the
    // restored fns after this leg.
    await act(async () => {});
    await act(async () => { useAppStore.setState({ downloadWorkshopItem: realDownload, cancelWorkshopDownload: realCancel }); });
    clearDownloadCancelling('1234567890');
  }
});

it('round-55 #95: browse page:0 leg — a page-0 success payload is MALFORMED (pages are 1-based): "Unexpected response"+Retry, no tiles, results line never renders Page 0; healed Retry browses', async () => {
  let payload: unknown = { ...page, page: 0 };
  invokeMock.mockImplementation(async (cmd: string) => (cmd === 'steam_browse_workshop' ? payload : { residentBytes: 32 * 1024 * 1024 }));
  render(<WorkshopBrowser />);
  const browses = () => invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_browse_workshop').length;
  expect((await screen.findByRole('alert')).textContent).toContain('Unexpected response from Steam Workshop.');
  expect(screen.queryByRole('button', { name: 'Preview Test mountain' })).toBeNull();
  expect(document.querySelector('.workshop-browse-grid')?.getAttribute('aria-busy')).toBe('false');
  expect(document.querySelector('.workshop-results-info')?.textContent ?? '').not.toContain('Page 0');
  payload = page;
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Retry' })); });
  expect(await screen.findByRole('button', { name: 'Preview Test mountain' })).toBeTruthy();
  expect(screen.queryByRole('alert')).toBeNull();
  expect(browses()).toBe(2);
});

it('round-55 #95: BLANK/THROWING label before a valid same-tag entry — the blank/throwing first entry does NOT claim the dedupe slot: the later valid entry for the same tag still enters (its label shows in Filters); a blank-only tag never renders', async () => {
  const throwingEntry: Record<string, unknown> = { tag: 'Horror' };
  Object.defineProperty(throwingEntry, 'label', {
    configurable: true, enumerable: true,
    get() { throw new Error('tag label exploded55'); },
  });
  invokeMock.mockImplementation(async (cmd: string) => (cmd === 'steam_browse_workshop'
    ? {
      ...page,
      tagGroups: [{
        name: 'Miscellaneous',
        tags: [
          { tag: 'Scene', label: '   ' },
          { tag: 'Scene', label: 'Scene Label' },
          { tag: 'OnlyBlank', label: '  ' },
          throwingEntry,
          { tag: 'Horror', label: 'Horror Label' },
        ],
      }],
    }
    : { residentBytes: 32 * 1024 * 1024 }));
  render(<WorkshopBrowser />);
  expect(await screen.findByRole('button', { name: 'Preview Test mountain' })).toBeTruthy();
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Filters/ })); });
  // Blank-first twin resolved by the later valid Scene entry.
  expect(screen.getByLabelText('Scene Label')).toBeTruthy();
  // Throwing-first twin resolved by the later valid Horror entry.
  expect(screen.getByLabelText('Horror Label')).toBeTruthy();
  // Blank-only tag: skipped entirely (no dedupe slot, no filter row).
  expect(screen.queryByLabelText('OnlyBlank')).toBeNull();
});

it('round-55 #95: BEYOND-LAST + typed draft stepping combined — on a beyond-last page (reported totalPages below the actual page), a typed jump draft flushes clamped against max(pagerTotal, actualPage), so Prev steps back from the actual page and Next-after-draft-1 lands on page 2 (never clamped to the shrunk reported total)', async () => {
  invokeMock.mockImplementation(async (cmd: string, args?: { query?: { page: number } }) => {
    if (cmd === 'steam_browse_workshop') {
      const p = args?.query?.page ?? 1;
      return p > 2
        ? { ...page, items: [], page: p, totalPages: 1 }
        : { ...page, page: p };
    }
    if (cmd === 'steam_guest_availability') return {};
    return { residentBytes: 32 * 1024 * 1024 };
  });
  render(<WorkshopBrowser />);
  expect(await screen.findByRole('button', { name: 'Preview Test mountain' })).toBeTruthy();
  // To beyond-last page 3 (retained pager total 3 from pages 1-2).
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Next Workshop page' })); });
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Next Workshop page' })); });
  expect(await screen.findByText(/No wallpapers match these filters/)).toBeTruthy();
  const box = screen.getByRole('textbox', { name: 'Workshop page number' }) as HTMLInputElement;
  expect(box.value).toBe('3');
  // Typed draft 9 (uncommitted) + Previous: flushed draft clamps to
  // max(pagerTotal 3, actualPage 3) = 3 (never below the actual page, and
  // never the shrunk reported total 1) → Prev steps 3 → 2.
  fireEvent.change(box, { target: { value: '9' } });
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Previous Workshop page' })); });
  expectLastBrowse({ query: { search: '', sort: 'trending', page: 2, days: 7, tags: [] } });
  expect(await screen.findByRole('button', { name: 'Preview Test mountain' })).toBeTruthy();
  // Back beyond-last: Next to page 3 again, then draft 1 + Next steps
  // FROM the flushed 1 → page 2 (from the stale displayed 3 it would
  // wrongly land on 4).
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Next Workshop page' })); });
  expect(await screen.findByText(/No wallpapers match these filters/)).toBeTruthy();
  const boxAgain = screen.getByRole('textbox', { name: 'Workshop page number' }) as HTMLInputElement;
  expect(boxAgain.value).toBe('3');
  fireEvent.change(boxAgain, { target: { value: '1' } });
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Next Workshop page' })); });
  expectLastBrowse({ query: { search: '', sort: 'trending', page: 2, days: 7, tags: [] } });
});
