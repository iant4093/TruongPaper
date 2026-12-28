// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
const invokeMock = vi.fn();
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args),
  convertFileSrc: (p: string) => p,
}));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}) }));
import { WorkshopBrowser } from '../src/components/WorkshopBrowser';
import { WorkshopPreviewModal } from '../src/components/WorkshopPreviewModal';
import { useResidentMemory } from '../src/components/ResourceUsage';
import { formatBytes } from '../src/lib/format';

const Ram = () => {
  const ram = useResidentMemory();
  return <span>{ram === null ? '—' : formatBytes(ram)}</span>;
};
import { useAppStore } from '../src/store/useAppStore';
import type { WorkshopBrowsePage } from '../src/types/ipc';
const item = {
  workshopId: '1234567890',
  title: 'Test mountain',
  author: 'Artist',
  subscribers: 2000,
  rating: 4,
  tags: ['Scene'],
  previewUrl: '',
  description: '',
  fileSizeBytes: 1,
  timeUpdated: 0,
};
const page: WorkshopBrowsePage = {
  items: [item],
  page: 1,
  totalPages: 3,
  totalItems: 90,
  tagGroups: [{ name: 'Type', tags: [{ tag: 'Scene', label: 'Scene' }] }],
};
// Like Steam: 3 pages that each come up short (28 of 30), 84 results in all.
const steamPage = (n: number): WorkshopBrowsePage => ({
  ...page,
  page: n,
  totalItems: 84,
  items: Array.from({ length: 28 }, (_, i) =>
    n === 1 && i === 0
      ? item
      : { ...item, workshopId: String(2000 + n * 100 + i), title: `Steam ${n}.${i}` },
  ),
});
const shown = () =>
  screen
    .getAllByRole('button', { name: /^Preview / })
    .map((b) => b.getAttribute('aria-label')!.slice(8));
const initial = useAppStore.getState();
const expectBrowsed = (args: unknown) => {
  expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_browse_workshop')).toContainEqual([
    'steam_browse_workshop',
    args,
  ]);
};
beforeEach(() => {
  useAppStore.setState(initial, true);
  invokeMock.mockReset();
  invokeMock.mockImplementation(async (cmd: string, args?: { query?: { page: number } }) =>
    cmd === 'steam_browse_workshop'
      ? steamPage(args?.query?.page ?? 1)
      : cmd === 'steam_inspect_url'
        ? item
        : { residentBytes: 32 * 1024 * 1024 },
  );
});
afterEach(() => {
  cleanup();
  vi.useRealTimers();
});
it('browses, filters, and pages without a login or download', async () => {
  render(<WorkshopBrowser />);
  await screen.findByRole('button', { name: 'Preview Test mountain' });
  expect(
    invokeMock.mock.calls.every(
      ([cmd]) => cmd === 'steam_browse_workshop' || cmd === 'steam_guest_availability',
    ),
  ).toBe(true);
  fireEvent.click(screen.getByRole('button', { name: /^Filters/ }));
  fireEvent.click(screen.getByRole('combobox', { name: 'Workshop type' }));
  await act(async () => {
    fireEvent.click(screen.getByRole('option', { name: 'Scene' }));
  });
  expectBrowsed({ query: expect.objectContaining({ page: 1, tags: ['Scene'] }) });
  expect(shown()).toHaveLength(30);
  await act(async () => {
    fireEvent.click(screen.getByLabelText('Next Workshop page'));
  });
  // Steam's pages hold 28 here, yet every page but the last shows exactly 30.
  await screen.findByRole('button', { name: 'Preview Steam 2.2' });
  expect(shown()).toHaveLength(30);
  expect(shown()[0]).toBe('Steam 2.2');
  await act(async () => {
    fireEvent.click(screen.getByLabelText('Next Workshop page'));
  });
  await screen.findByRole('button', { name: 'Preview Steam 3.4' });
  expect(shown()).toHaveLength(24);
  expect(shown()[0]).toBe('Steam 3.4');
  fireEvent.click(screen.getByRole('combobox', { name: 'Workshop sort' }));
  await act(async () => {
    fireEvent.click(screen.getByRole('option', { name: 'Newest' }));
  });
  expectBrowsed({ query: expect.objectContaining({ page: 1, sort: 'newest' }) });
});
it('previews a result and downloads only after the explicit button', async () => {
  render(
    <>
      <WorkshopBrowser />
      <WorkshopPreviewModal />
    </>,
  );
  const result = await screen.findByRole('button', { name: 'Preview Test mountain' });
  await act(async () => {
    fireEvent.click(result);
  });
  expect(screen.getByRole('dialog', { name: 'Workshop Preview' })).toBeTruthy();
  expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'steam_download_workshop_item')).toBe(false);
  invokeMock.mockImplementation(async (cmd) => {
    if (cmd === 'steam_download_workshop_item') throw new Error('Steam login required');
    return item;
  });
  await act(async () => {
    fireEvent.click(screen.getByRole('button', { name: 'Download with Steam' }));
  });
  expect(useAppStore.getState().authModalOpen).toBe(true);
});
it('offers both download methods immediately after removing a completed item', async () => {
  const wallpaperId = `workshop:${item.workshopId}`;
  invokeMock.mockImplementation(async () => ({}));
  useAppStore.setState({
    inspectedWorkshop: item,
    downloadsById: { [item.workshopId]: { ...item, state: 'completed', progressPercent: 100 } },
    wallpapers: [{ ...item, wallpaperId } as never],
  });
  render(<WorkshopPreviewModal />);
  expect(screen.getByText('Added to your library')).toBeTruthy();
  await act(async () => {
    await useAppStore.getState().deleteWallpaper(wallpaperId);
  });
  expect(screen.getByRole('button', { name: 'Download with Steam' })).toBeTruthy();
  expect(screen.getByRole('button', { name: 'Download via GGNetwork' })).toBeTruthy();
});

it('keeps a GGNetwork availability error in the preview', async () => {
  useAppStore.setState({ inspectedWorkshop: item });
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'steam_download_workshop_item')
      throw new Error('GGNetwork requires its own account for this wallpaper.');
    return {};
  });
  render(<WorkshopPreviewModal />);
  await act(async () => {
    fireEvent.click(screen.getByRole('button', { name: 'Download via GGNetwork' }));
  });
  expect(invokeMock).toHaveBeenCalledWith('steam_download_workshop_item', {
    urlOrId: item.workshopId,
    source: 'ggnetwork',
  });
  expect(useAppStore.getState().authModalOpen).toBe(false);
  expect(screen.getByRole('alert').textContent).toContain('GGNetwork requires its own account');
});
it('supports a direct Workshop link inside Discover and keyword search', async () => {
  render(<WorkshopBrowser />);
  const input = screen.getByLabelText('Search Steam Workshop');
  await screen.findByRole('button', { name: 'Preview Test mountain' });
  fireEvent.change(input, { target: { value: 'mountain' } });
  await act(async () => {
    fireEvent.submit(input.closest('form')!);
  });
  expectBrowsed({ query: expect.objectContaining({ search: 'mountain', page: 1 }) });
  fireEvent.change(input, {
    target: { value: 'https://steamcommunity.com/sharedfiles/filedetails/?id=1234567890' },
  });
  await act(async () => {
    fireEvent.submit(input.closest('form')!);
  });
  expect(invokeMock).toHaveBeenLastCalledWith('steam_inspect_url', { urlOrId: '1234567890' });
});
it('keeps newer catalog results when an older request resolves late', async () => {
  let resolveOld!: (value: WorkshopBrowsePage) => void;
  invokeMock.mockImplementationOnce(
    () =>
      new Promise((resolve) => {
        resolveOld = resolve;
      }),
  );
  render(<WorkshopBrowser />);
  const sort = screen.getByRole('combobox', { name: 'Workshop sort' });
  fireEvent.keyDown(sort, { key: 'n' });
  await act(async () => {
    fireEvent.keyDown(sort, { key: 'Enter' });
  });
  await screen.findByRole('button', { name: 'Preview Test mountain' });
  await act(async () => {
    resolveOld({ ...page, items: [{ ...item, title: 'Stale item' }] });
  });
  expect(screen.queryByRole('button', { name: 'Preview Stale item' })).toBeNull();
});
it('does not reopen a preview closed while metadata is still loading', async () => {
  let resolve!: (value: typeof item) => void;
  invokeMock.mockImplementation(
    () =>
      new Promise((done) => {
        resolve = done;
      }),
  );
  const pending = useAppStore.getState().inspectWorkshopUrl('1234567890');
  useAppStore.getState().closeWorkshopPreview();
  resolve(item);
  await pending;
  expect(useAppStore.getState().inspectedWorkshop).toBeNull();
});
it('reports offline errors and retries without showing fake catalog entries', async () => {
  invokeMock.mockRejectedValueOnce(new Error('Cannot reach Steam Workshop'));
  render(<WorkshopBrowser />);
  expect(await screen.findByRole('alert')).toBeTruthy();
  expect(screen.queryByRole('button', { name: 'Preview Test mountain' })).toBeNull();
  await act(async () => {
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
  });
  expect(await screen.findByRole('button', { name: 'Preview Test mountain' })).toBeTruthy();
});
it('reads the process RAM every 3 seconds and stops sampling after unmount', async () => {
  vi.useFakeTimers();
  const view = render(<Ram />);
  await act(async () => {});
  expect(screen.getByText('32.0 MB')).toBeTruthy();
  await act(async () => {
    await vi.advanceTimersByTimeAsync(3000);
  });
  expect(invokeMock).toHaveBeenCalledTimes(2);
  view.unmount();
  await vi.advanceTimersByTimeAsync(6000);
  expect(invokeMock).toHaveBeenCalledTimes(2);
});

it('badges items GGNetwork has and disables its button when the mirror lacks the item', async () => {
  invokeMock.mockImplementation(async (cmd: string) =>
    cmd === 'steam_browse_workshop'
      ? page
      : cmd === 'steam_guest_availability'
        ? { '1234567890': 'unavailable' }
        : cmd === 'steam_inspect_url'
          ? item
          : {},
  );
  render(
    <>
      <WorkshopBrowser />
      <WorkshopPreviewModal />
    </>,
  );
  const result = await screen.findByRole('button', { name: 'Preview Test mountain' });
  // The check runs in an effect after the results render.
  await vi.waitFor(() =>
    expect(invokeMock).toHaveBeenCalledWith('steam_guest_availability', {
      workshopIds: ['1234567890'],
    }),
  );
  await vi.waitFor(() =>
    expect(useAppStore.getState().guestAvailability['1234567890']).toBe('unavailable'),
  );
  expect(screen.queryByText('GGNetwork')).toBeNull();
  await act(async () => {
    fireEvent.click(result);
  });
  const button = await screen.findByRole('button', { name: 'Not on GGNetwork' });
  expect((button as HTMLButtonElement).disabled).toBe(true);
  expect(screen.getByText(/third-party mirror/)).toBeTruthy();
});

it('shows a GGNetwork badge on available results', async () => {
  invokeMock.mockImplementation(async (cmd: string) =>
    cmd === 'steam_browse_workshop'
      ? page
      : cmd === 'steam_guest_availability'
        ? { '1234567890': 'available' }
        : {},
  );
  render(<WorkshopBrowser />);
  await screen.findByRole('button', { name: 'Preview Test mountain' });
  expect(await screen.findByText('GGNetwork')).toBeTruthy();
});

it('uses column counts that fill a 30-result page evenly', async () => {
  const { columnsFor } = await import('../src/components/WorkshopBrowser');
  for (const width of [300, 500, 800, 1100, 1300, 1800]) expect(30 % columnsFor(width)).toBe(0);
  expect(columnsFor(1200)).toBe(5);
  expect(columnsFor(700)).toBe(3);
});

it('jumps back to the top of the results on Next', async () => {
  const scroller = document.createElement('div');
  scroller.style.overflowY = 'auto';
  document.body.appendChild(scroller);
  Object.defineProperty(scroller, 'scrollHeight', { value: 3000 });
  Object.defineProperty(scroller, 'clientHeight', { value: 600 });
  render(<WorkshopBrowser />, { container: scroller.appendChild(document.createElement('div')) });
  await screen.findByRole('button', { name: 'Preview Test mountain' });
  scroller.scrollTop = 2200;
  await act(async () => {
    fireEvent.click(screen.getByLabelText('Next Workshop page'));
  });
  expect(scroller.scrollTop).toBe(0);
  scroller.remove();
});

it('goes straight to a typed page number, kept within the page count', async () => {
  // The pager starts reading Steam page 3 in the background. Hold it until
  // the jump is submitted so the grid cannot accidentally be ready already.
  let finishPage!: () => void;
  const pending = new Promise<void>((resolve) => {
    finishPage = resolve;
  });
  const reply = invokeMock.getMockImplementation()!;
  invokeMock.mockImplementation(async (cmd, args) => {
    if (cmd === 'steam_browse_workshop' && args.query.page === 3) await pending;
    return reply(cmd, args);
  });
  render(<WorkshopBrowser />);
  await screen.findByRole('button', { name: 'Preview Test mountain' });
  const box = screen.getByRole('textbox', { name: 'Workshop page number' }) as HTMLInputElement;
  expect(box.value).toBe('1');
  expect(screen.getByText(/of 3/)).toBeTruthy();
  fireEvent.change(box, { target: { value: '3' } });
  await act(async () => {
    fireEvent.submit(box.form!);
  });
  expect(box.disabled).toBe(true);
  expect(shown()[0]).toBe('Test mountain');
  finishPage();
  await screen.findByRole('button', { name: 'Preview Steam 3.4' });
  expect(shown()[0]).toBe('Steam 3.4');
  expect(box.disabled).toBe(false);
  expect(
    (screen.getByRole('textbox', { name: 'Workshop page number' }) as HTMLInputElement).value,
  ).toBe('3');
  fireEvent.change(box, { target: { value: '99' } });
  await act(async () => {
    fireEvent.submit(box.form!);
  });
  // Already on the last page: no new request, and the box shows the last page. Steam pages 1-3 were read once.
  expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_browse_workshop')).toHaveLength(3);
  expect(box.value).toBe('3');
  fireEvent.change(box, { target: { value: '' } });
  fireEvent.blur(box);
  expect(box.value).toBe('3');
});
