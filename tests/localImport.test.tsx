// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
const invokeMock = vi.fn();
const openMock = vi.fn();
vi.mock('@tauri-apps/api/core', () => ({ invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args), convertFileSrc: (p: string) => p }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock('@tauri-apps/plugin-dialog', () => ({ open: (opts: unknown) => openMock(opts) }));
import { LocalImport } from '../src/components/LocalImport';
import { WorkshopImport } from '../src/components/WorkshopImport';
import { useAppStore } from '../src/store/useAppStore';
import { CancelledError, useFeedback } from '../src/store/feedback';
import type { WallpaperItem } from '../src/types/ipc';

const item = { wallpaperId: 'local:clip-1234abcd', title: 'clip', type: 'video' } as unknown as WallpaperItem;
const initial = useAppStore.getState();
beforeEach(() => {
  useAppStore.setState(initial, true);
  invokeMock.mockReset();
  openMock.mockReset();
  invokeMock.mockResolvedValue(item);
});
afterEach(cleanup);

it('imports a chosen video and selects it', async () => {
  const status = vi.fn();
  const onImported = vi.fn();
  openMock.mockResolvedValue('/Users/me/clip.mp4');
  render(<LocalImport onStatus={status} onImported={onImported} />);
  fireEvent.click(screen.getByRole('button', { name: /Import from computer/ }));
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
  expect(openMock).toHaveBeenCalledWith(expect.objectContaining({ directory: false, filters: [{ name: 'Video', extensions: ['mp4', 'webm', 'mov', 'mkv'] }] }));
  expect(invokeMock).toHaveBeenCalledWith('library_import_local', { path: '/Users/me/clip.mp4' });
  const state = useAppStore.getState();
  expect(state.selectedWallpaperId).toBe('local:clip-1234abcd');
  expect(state.wallpapers.map((w) => w.wallpaperId)).toContain('local:clip-1234abcd');
  expect(status).toHaveBeenLastCalledWith('Imported “clip”.');
  // onImported receives the imported item itself (the Library's reset
  // callback depends on this firing exactly once per successful import).
  expect(onImported).toHaveBeenCalledTimes(1);
  expect(onImported).toHaveBeenCalledWith(item);
});

it('resets the Library search and filter when an import lands through the Library view', async () => {
  const { AllWallpapersView } = await import('../src/components/views/AllWallpapersView');
  const existing = { wallpaperId: 'workshop:111', title: 'Existing Scene', type: 'scene', userProperties: {}, adjustments: {}, isFavorite: false } as unknown as WallpaperItem;
  useAppStore.setState({ wallpapers: [existing], playlists: [], loaded: true, loadFailed: false, monitors: [], downloadsById: {} });
  openMock.mockResolvedValue('/Users/me/clip.mp4');
  // invokeMock resolves `item` (title 'clip', NOT a favorite) for the import.
  render(<AllWallpapersView onOpenDetails={() => {}} onNavigate={() => {}} />);
  const search = await screen.findByRole('textbox', { name: 'Search library' });
  // Hide everything imported: a non-matching search AND the Favorites filter
  // (the imported item is not a favorite, so it must be filtered out by both).
  fireEvent.change(search, { target: { value: 'zzzz-nothing' } });
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Favorites/ })); });
  expect(screen.queryByRole('button', { name: 'Details for clip' })).toBeNull();
  // Import through the Library header control (its onImported resets the
  // search text and the filter to 'all').
  fireEvent.click(screen.getByRole('button', { name: /Import from computer/ }));
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
  expect(invokeMock).toHaveBeenCalledWith('library_import_local', { path: '/Users/me/clip.mp4' });
  // Reset effect: search cleared and filter back to All, so BOTH the
  // pre-existing wallpaper and the new import are visible again.
  await vi.waitFor(() => expect((search as HTMLInputElement).value).toBe(''));
  expect(await screen.findByRole('button', { name: 'Details for clip' })).toBeTruthy();
  expect(screen.getByRole('button', { name: 'Details for Existing Scene' })).toBeTruthy();
  expect(document.querySelector('[data-segment-value="all"]')?.getAttribute('aria-pressed')).toBe('true');
  expect(document.querySelector('[data-segment-value="favorites"]')?.getAttribute('aria-pressed')).toBe('false');
});

it('empty-library LocalImport onImported resets search and filter (the empty-state instance, not just the header one)', async () => {
  const { AllWallpapersView } = await import('../src/components/views/AllWallpapersView');
  // Empty library: the empty state renders its OWN LocalImport instance
  // ("Import a video or folder") alongside the header one. Its onImported
  // must reset search/filter exactly like the header instance's — pinned
  // here through the empty-state button specifically.
  useAppStore.setState({ wallpapers: [], playlists: [], loaded: true, loadFailed: false, playlistsLoaded: true, monitors: [], downloadsById: {} });
  openMock.mockResolvedValue('/Users/me/clip.mp4');
  render(<AllWallpapersView onOpenDetails={() => {}} onNavigate={() => {}} />);
  expect(screen.getByText('Your library is empty besides Photography.')).toBeTruthy();
  const search = await screen.findByRole('textbox', { name: 'Search library' });
  fireEvent.change(search, { target: { value: 'zzzz-nothing' } });
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Favorites/ })); });
  expect(document.querySelector('[data-segment-value="favorites"]')?.getAttribute('aria-pressed')).toBe('true');
  // Import through the EMPTY-STATE instance (distinct label from the header's).
  fireEvent.click(screen.getByRole('button', { name: 'Import a video or folder' }));
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
  expect(invokeMock).toHaveBeenCalledWith('library_import_local', { path: '/Users/me/clip.mp4' });
  // Reset: search cleared, filter back to All, imported item visible and
  // the empty state gone.
  await vi.waitFor(() => expect((search as HTMLInputElement).value).toBe(''));
  expect(document.querySelector('[data-segment-value="all"]')?.getAttribute('aria-pressed')).toBe('true');
  expect(document.querySelector('[data-segment-value="favorites"]')?.getAttribute('aria-pressed')).toBe('false');
  expect(await screen.findByRole('button', { name: 'Details for clip' })).toBeTruthy();
  expect(screen.queryByText('Your library is empty besides Photography.')).toBeNull();
});

it('imports a chosen folder and selects it', async () => {
  const status = vi.fn();
  const folderItem = { wallpaperId: 'local:folder-9', title: 'My Wallpaper', type: 'scene' } as unknown as WallpaperItem;
  openMock.mockResolvedValue('/Users/me/MyWallpaper');
  invokeMock.mockResolvedValue(folderItem);
  render(<LocalImport onStatus={status} />);
  fireEvent.click(screen.getByRole('button', { name: /Import from computer/ }));
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Folder with project.json' })); });
  expect(openMock).toHaveBeenCalledWith(expect.objectContaining({ directory: true, multiple: false }));
  expect(invokeMock).toHaveBeenCalledWith('library_import_local', { path: '/Users/me/MyWallpaper' });
  const state = useAppStore.getState();
  expect(state.selectedWallpaperId).toBe('local:folder-9');
  expect(state.wallpapers.map((w) => w.wallpaperId)).toContain('local:folder-9');
  expect(status).toHaveBeenLastCalledWith('Imported “My Wallpaper”.');
  expect(screen.queryByRole('menu')).toBeNull();
});

it('opens a directory picker for folders and does nothing when cancelled', async () => {
  openMock.mockResolvedValue(null);
  render(<LocalImport />);
  const trigger = screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement;
  fireEvent.click(trigger);
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Folder with project.json' })); });
  expect(openMock).toHaveBeenCalledWith(expect.objectContaining({ directory: true }));
  expect(invokeMock).not.toHaveBeenCalled();
  // Cancelling the dialog leaves the trigger usable (not stuck Importing…/disabled).
  await vi.waitFor(() => expect(trigger.disabled).toBe(false));
  expect(trigger.textContent).not.toContain('Importing');
});

it('does nothing (no error) when the dialog is cancelled, with onError handlers and through WorkshopImport', async () => {
  const onError = vi.fn();
  const onImported = vi.fn();
  const status = vi.fn();
  openMock.mockResolvedValue(null);
  render(<LocalImport onStatus={status} onError={onError} onImported={onImported} />);
  fireEvent.click(screen.getByRole('button', { name: /Import from computer/ }));
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
  // A cancelled dialog is not an error: onError/onStatus error reporting,
  // and no backend import, at all.
  expect(onError).not.toHaveBeenCalled();
  expect(status.mock.calls.map((c) => String(c[0]))).not.toContain('null');
  expect(invokeMock).not.toHaveBeenCalled();
  // onImported is success-only: a cancelled dialog must not fire the
  // Library's reset callback (nothing was imported).
  expect(onImported).not.toHaveBeenCalled();
  cleanup();

  // Through the production WorkshopImport caller (which wires onError to an
  // error toast): cancelling the folder dialog surfaces no toast either.
  useFeedback.setState({ toasts: [] });
  render(<WorkshopImport />);
  fireEvent.click(screen.getByRole('button', { name: /Import from computer/ }));
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Folder with project.json' })); });
  expect(invokeMock).not.toHaveBeenCalled();
  expect(useFeedback.getState().toasts.filter((t) => t.tone === 'error')).toEqual([]);
  expect(useFeedback.getState().toasts).toEqual([]);
});

it('CancelledError silence: a REJECTED file dialog (CancelledError) reports NOTHING — no onError, no status error, no import', async () => {
  // isCancelled (LocalImport.tsx) checks instanceof/name BEFORE extracting a
  // message: a CancelledError rejection must stay silent on BOTH channels
  // (a plain Error rejection reports through onError — pinned above).
  const status = vi.fn();
  const onError = vi.fn();
  const onImported = vi.fn();
  openMock.mockRejectedValue(new CancelledError());
  render(<LocalImport onStatus={status} onError={onError} onImported={onImported} />);
  fireEvent.click(screen.getByRole('button', { name: /Import from computer/ }));
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Folder with project.json' })); });
  expect(onError).not.toHaveBeenCalled();
  expect(status.mock.calls.map((c) => String(c[0])).join(' ')).not.toContain('Cancelled');
  expect(invokeMock).not.toHaveBeenCalled();
  expect(onImported).not.toHaveBeenCalled();
  cleanup();
  // Through WorkshopImport (onError -> toast.error): no error toast either.
  useFeedback.setState({ toasts: [] });
  render(<WorkshopImport />);
  fireEvent.click(screen.getByRole('button', { name: /Import from computer/ }));
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
  expect(invokeMock).not.toHaveBeenCalled();
  expect(useFeedback.getState().toasts).toEqual([]);
});

it('CancelledError silence: a REJECTED import (CancelledError via WorkshopImport) shows NO error toast', async () => {
  // The store throws CancelledError for tombstone-suppressed imports; the
  // import catch in LocalImport must silence it before reportError, or
  // WorkshopImport's onError would toast a spurious red "Cancelled".
  useFeedback.setState({ toasts: [] });
  openMock.mockResolvedValue('/Users/me/clip.mp4');
  invokeMock.mockRejectedValue(new CancelledError());
  render(<WorkshopImport />);
  fireEvent.click(screen.getByRole('button', { name: /Import from computer/ }));
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
  expect(invokeMock).toHaveBeenCalledWith('library_import_local', { path: '/Users/me/clip.mp4' });
  expect(useFeedback.getState().toasts).toEqual([]);
  cleanup();
  // Direct channel too: no onError, and no Imported status (nothing landed).
  invokeMock.mockRejectedValue(new CancelledError());
  const onError = vi.fn();
  const status = vi.fn();
  render(<LocalImport onStatus={status} onError={onError} />);
  fireEvent.click(screen.getByRole('button', { name: /Import from computer/ }));
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
  expect(onError).not.toHaveBeenCalled();
  expect(status.mock.calls.map((c) => String(c[0])).join(' ')).not.toContain('Cancelled');
  expect(status.mock.calls.map((c) => String(c[0])).join(' ')).not.toContain('Imported');
});

it('reports import errors', async () => {
  const status = vi.fn();
  const onImported = vi.fn();
  openMock.mockResolvedValue('/bad');
  invokeMock.mockRejectedValue('That folder has no project.json.');
  render(<LocalImport onStatus={status} onImported={onImported} />);
  fireEvent.click(screen.getByRole('button', { name: /Import from computer/ }));
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Folder with project.json' })); });
  expect(status).toHaveBeenLastCalledWith('That folder has no project.json.');
  // onImported is success-only: a failed import must not fire the Library's
  // reset callback (it would clear the user's search/filter for nothing).
  expect(onImported).not.toHaveBeenCalled();
});

it('disables every instance while an import is pending, then re-enables them', async () => {
  openMock.mockResolvedValue('/Users/me/clip.mp4');
  let releaseImport!: (v: typeof item) => void;
  invokeMock.mockImplementation(() => new Promise((resolve) => { releaseImport = resolve; }));
  render(<><LocalImport /><LocalImport label="Import a video or folder" /></>);
  const triggers = () => screen.getAllByRole('button', { name: /Import/ }) as HTMLButtonElement[];
  // Reach the trigger-focus restore branch HONESTLY: opening the menu by
  // click AUTO-FOCUSES the first menuitem (the choosing effect), so merely
  // focusing the trigger before opening would leave activeElement on the
  // menuitem at pick() time and the hadTriggerFocusAtStart branch would
  // never be taken. Instead open the menu, then move focus BACK to the
  // trigger (the keyboard Shift+Tab return path: focusout's relatedTarget
  // is inside the root, so the menu stays open) and activate the item
  // programmatically — focus stays on the trigger, which is exactly the
  // state pick() samples.
  fireEvent.click(triggers()[0]);
  expect(screen.getAllByRole('menuitem', { name: 'Video file' })[0]).toBeTruthy();
  triggers()[0].focus();
  expect(document.activeElement).toBe(triggers()[0]);
  // The menu survived the focus return (still open for activation)…
  expect(screen.getAllByRole('menuitem', { name: 'Video file' })[0]).toBeTruthy();
  await act(async () => { fireEvent.click(screen.getAllByRole('menuitem', { name: 'Video file' })[0]); });
  // Busy is shared: both instances are inert and say so while the import hangs.
  await vi.waitFor(() => expect(triggers().every((b) => b.disabled)).toBe(true));
  expect(triggers()[0].textContent).toContain('Importing…');
  expect(triggers()[1].textContent).toContain('Importing…');
  // Simulate the real-browser focus drop MID-FLIGHT: disabling the
  // FOCUSED trigger drops focus to <body> in a real browser, but jsdom
  // keeps activeElement on the now-disabled button. Blur the disabled,
  // still-focused trigger here (the browser's own drop, replayed) so the
  // restore below is proven against an actually-lost focus — the trigger
  // must be BOTH disabled and focused at blur time, exactly the
  // real-browser starting state.
  expect(triggers()[0].disabled).toBe(true);
  expect(document.activeElement).toBe(triggers()[0]);
  // jsdom's blur() on a disabled element is a no-op (a real browser drops
  // focus to <body> when the focused element becomes disabled), so blur
  // the trigger AND focus the body — together they replay the browser
  // drop; either alone is not the mid-flight state being simulated.
  document.body.tabIndex = -1;
  await act(async () => { triggers()[0].blur(); document.body.focus(); });
  expect(document.activeElement).toBe(document.body);
  await act(async () => { releaseImport(item); });
  await vi.waitFor(() => expect(triggers().every((b) => !b.disabled)).toBe(true));
  expect(useAppStore.getState().selectedWallpaperId).toBe('local:clip-1234abcd');
  // …so focus is RESTORED to that (now re-enabled) trigger when the
  // import settles, instead of being stranded on <body> after the
  // disabled-while-busy render dropped it.
  await vi.waitFor(() => expect(document.activeElement).toBe(triggers()[0]));
  document.body.removeAttribute('tabindex');
});

it('reports failures through onError when the caller provides one', async () => {
  const status = vi.fn();
  const onError = vi.fn();
  const onImported = vi.fn();
  openMock.mockResolvedValue('/bad');
  invokeMock.mockRejectedValue(new Error('That folder has no project.json.'));
  render(<LocalImport onStatus={status} onError={onError} onImported={onImported} />);
  fireEvent.click(screen.getByRole('button', { name: /Import from computer/ }));
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Folder with project.json' })); });
  expect(onError).toHaveBeenCalledWith('That folder has no project.json.');
  expect(onImported).not.toHaveBeenCalled();
  // The error must not be reported as a status message instead.
  expect(status.mock.calls.map((c) => String(c[0]))).not.toContain('That folder has no project.json.');
});

it('reports a rejected file dialog through onError, not as a status message', async () => {
  const status = vi.fn();
  const onError = vi.fn();
  const onImported = vi.fn();
  openMock.mockRejectedValue(new Error('Dialog unavailable'));
  render(<LocalImport onStatus={status} onError={onError} onImported={onImported} />);
  fireEvent.click(screen.getByRole('button', { name: /Import from computer/ }));
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Folder with project.json' })); });
  expect(onError).toHaveBeenCalledWith('Dialog unavailable');
  expect(status.mock.calls.map((c) => String(c[0]))).not.toContain('Dialog unavailable');
  expect(invokeMock).not.toHaveBeenCalled();
  // onImported is success-only: a rejected dialog imported nothing.
  expect(onImported).not.toHaveBeenCalled();
});

it('reports a rejected VIDEO file dialog through onError and does not call onImported (both menu kinds)', async () => {
  // The folder-kind rejection pin above; this is the missing matrix cell —
  // the VIDEO menu kind's dialog rejecting must behave identically:
  // onError channel, no status error text, no backend import, and crucially
  // no onImported (the Library reset callback must not fire for a dialog
  // that never produced a file).
  const status = vi.fn();
  const onError = vi.fn();
  const onImported = vi.fn();
  openMock.mockRejectedValue(new Error('Dialog unavailable'));
  render(<LocalImport onStatus={status} onError={onError} onImported={onImported} />);
  fireEvent.click(screen.getByRole('button', { name: /Import from computer/ }));
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
  expect(openMock).toHaveBeenCalledWith(expect.objectContaining({ directory: false }));
  expect(onError).toHaveBeenCalledWith('Dialog unavailable');
  expect(status.mock.calls.map((c) => String(c[0]))).not.toContain('Dialog unavailable');
  expect(invokeMock).not.toHaveBeenCalled();
  expect(onImported).not.toHaveBeenCalled();
});

it('does not call onImported when the folder dialog is cancelled either', async () => {
  const onImported = vi.fn();
  openMock.mockResolvedValue(null);
  render(<LocalImport onImported={onImported} />);
  fireEvent.click(screen.getByRole('button', { name: /Import from computer/ }));
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Folder with project.json' })); });
  expect(invokeMock).not.toHaveBeenCalled();
  expect(onImported).not.toHaveBeenCalled();
});

it('imports successfully through WorkshopImport: Copying status is filtered, Imported becomes a toast', async () => {
  useFeedback.setState({ toasts: [] });
  openMock.mockResolvedValue('/Users/me/clip.mp4');
  // invokeMock resolves `item` (title 'clip') from beforeEach.
  render(<WorkshopImport />);
  fireEvent.click(screen.getByRole('button', { name: /Import from computer/ }));
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
  expect(openMock).toHaveBeenCalledWith(expect.objectContaining({ directory: false, filters: [{ name: 'Video', extensions: ['mp4', 'webm', 'mov', 'mkv'] }] }));
  expect(invokeMock).toHaveBeenCalledWith('library_import_local', { path: '/Users/me/clip.mp4' });
  const toasts = useFeedback.getState().toasts;
  // The 'Copying into your library…' status is filtered out by WorkshopImport
  // (no toast for it); only the Imported confirmation toasts.
  expect(toasts.some((t) => t.message.includes('Copying'))).toBe(false);
  expect(toasts).toHaveLength(1);
  expect(toasts[0]).toMatchObject({ tone: 'info' });
  expect(toasts[0].message).toBe('Imported “clip”.');
  expect(useAppStore.getState().selectedWallpaperId).toBe('local:clip-1234abcd');
});

it('surfaces import failures as an error toast through the production WorkshopImport caller', async () => {
  useFeedback.setState({ toasts: [] });
  openMock.mockResolvedValue('/bad');
  invokeMock.mockRejectedValue(new Error('That folder has no project.json.'));
  render(<WorkshopImport />);
  fireEvent.click(screen.getByRole('button', { name: /Import from computer/ }));
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Folder with project.json' })); });
  const toasts = useFeedback.getState().toasts;
  expect(toasts.some((t) => t.tone === 'error' && t.message.includes('That folder has no project.json.'))).toBe(true);
});

it('WKWebView sequence: pointerdown on a menu item then a null-relatedTarget focusout keeps the menu for the click; the same focusout without the pointerdown closes it', async () => {
  openMock.mockResolvedValue('/Users/me/clip.mp4');
  render(<LocalImport />);
  const trigger = screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement;
  fireEvent.click(trigger);
  expect(screen.queryByRole('menu')).toBeTruthy();
  expect(trigger.getAttribute('aria-expanded')).toBe('true');
  const videoItem = screen.getAllByRole('menuitem')[1];
  // The WKWebView/WebKit sequence: opening the menu AUTO-FOCUSES the FIRST
  // item (the choosing effect), so when the pointer presses the SECOND
  // item, the control that blurs with relatedTarget null is the FIRST
  // item — not the pressed one. Fire the focusOut on that first item in
  // BOTH legs (firing it on the pressed item, as this test used to,
  // models a sequence no browser produces).
  let firstItem = screen.getAllByRole('menuitem')[0];
  expect(document.activeElement).toBe(firstItem);
  // pointerdown on the item FIRST (the document capture handler records
  // menuPointerDownRef), THEN the previously focused (first) control
  // blurs with relatedTarget null — before any click. The focusOut guard
  // (LocalImport.tsx:200) must treat that blur as internal and keep the
  // menu mounted for the click.
  fireEvent.pointerDown(videoItem);
  fireEvent.focusOut(firstItem, { relatedTarget: null });
  expect(screen.queryByRole('menu')).toBeTruthy();
  expect(trigger.getAttribute('aria-expanded')).toBe('true');
  // The click the sequence was protecting lands the pick normally.
  await act(async () => { fireEvent.pointerUp(videoItem); fireEvent.click(videoItem); });
  expect(invokeMock).toHaveBeenCalledWith('library_import_local', { path: '/Users/me/clip.mp4' });
  expect(screen.queryByRole('menu')).toBeNull();
  // Contrast: reopen and fire the SAME null-relatedTarget focusout with
  // NO preceding pointerdown inside the root — the guard is off, so
  // focus leaving closes the menu (aria-expanded must not lie).
  fireEvent.click(trigger);
  expect(screen.queryByRole('menu')).toBeTruthy();
  // Reopen also auto-focuses the (new) first item; the no-pointerdown
  // null-relatedTarget focusOut lands on it, exactly as leg 1.
  firstItem = screen.getAllByRole('menuitem')[0];
  expect(document.activeElement).toBe(firstItem);
  fireEvent.focusOut(firstItem, { relatedTarget: null });
  expect(screen.queryByRole('menu')).toBeNull();
  expect(trigger.getAttribute('aria-expanded')).toBe('false');
});

it('shows the two choices in a menu that closes on Escape', () => {
  render(<LocalImport />);
  const trigger = screen.getByRole('button', { name: /Import from computer/ });
  expect(screen.queryByRole('menu')).toBeNull();
  fireEvent.click(trigger);
  expect(screen.getAllByRole('menuitem').map((i) => i.textContent)).toEqual(['Folder with project.json', 'Video file']);
  // Focus inside the menu, Escape: the menu closes AND focus is restored
  // to the trigger (stranded on <body> would fail keyboard users).
  screen.getAllByRole('menuitem')[0].focus();
  expect(document.activeElement).toBe(screen.getAllByRole('menuitem')[0]);
  fireEvent.keyDown(document, { key: 'Escape' });
  expect(screen.queryByRole('menu')).toBeNull();
  expect(document.activeElement).toBe(trigger);
});
