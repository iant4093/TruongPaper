// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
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

it('round-44 #95: hostile safeErrorText legs — throwing message getter / throwing toString degrade to Unknown error (report still lands); custom toString and empty-message Errors surface their text', async () => {
  const runLeg = async (rejection: unknown, expected: string) => {
    const status = vi.fn();
    const onError = vi.fn();
    openMock.mockResolvedValue('/bad/hostile');
    invokeMock.mockRejectedValueOnce(rejection);
    render(<LocalImport onStatus={status} onError={onError} />);
    fireEvent.click(screen.getByRole('button', { name: /Import from computer/ }));
    await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
    // The report ALWAYS lands (never swallowed by the hostile throw)
    // on the error channel with the safe text.
    expect(onError, expected).toHaveBeenCalledTimes(1);
    expect(onError, expected).toHaveBeenCalledWith(expected);
    // The error went to onError only (status sees progress text, never
    // the error report).
    expect(status.mock.calls.map((c: unknown[]) => c[0]), expected).not.toContain(expected);
    // Busy released: the trigger is usable again.
    await vi.waitFor(() => expect((screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement).disabled).toBe(false));
    cleanup();
  };
  const throwingMessage = new Error('hidden');
  Object.defineProperty(throwingMessage, 'message', {
    configurable: true,
    get: () => { throw new Error('message getter exploded44'); },
  });
  await runLeg(throwingMessage, 'Unknown error');
  await runLeg({ toString: () => { throw new Error('toString exploded44'); } }, 'Unknown error');
  await runLeg({ toString: () => 'hostile custom text44' }, 'hostile custom text44');
  await runLeg(new Error(''), 'Error');
  await runLeg(new Error('   '), 'Error:    ');
});

it('round-44 #95: hostile reportError legs — a THROWING onError (or onStatus) callback is swallowed: busy released, no fallback to the other channel, retry import succeeds', async () => {
  const status = vi.fn();
  const throwingOnError = vi.fn(() => { throw new Error('onError exploded44'); });
  openMock.mockResolvedValue('/bad/boom');
  invokeMock.mockRejectedValueOnce(new Error('import exploded44'));
  render(<LocalImport onStatus={status} onError={throwingOnError} />);
  const trigger = () => screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement;
  fireEvent.click(trigger());
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
  expect(throwingOnError).toHaveBeenCalledWith('import exploded44');
  expect(status.mock.calls.map((c: unknown[]) => c[0]), 'no fallback to onStatus when onError throws').not.toContain('import exploded44');
  await vi.waitFor(() => expect(trigger().disabled).toBe(false));
  // The flow survived the throwing callback: a retry import lands.
  invokeMock.mockResolvedValue(item);
  fireEvent.click(trigger());
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
  expect(status).toHaveBeenLastCalledWith('Imported “clip”.');
  cleanup();

  // onStatus-only twin: throwing onStatus is swallowed the same way.
  const throwingOnStatus = vi.fn(() => { throw new Error('onStatus exploded44'); });
  openMock.mockResolvedValue('/bad/boom2');
  invokeMock.mockRejectedValueOnce(new Error('second exploded44'));
  render(<LocalImport onStatus={throwingOnStatus} />);
  fireEvent.click(trigger());
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
  expect(throwingOnStatus).toHaveBeenCalledWith('second exploded44');
  await vi.waitFor(() => expect(trigger().disabled).toBe(false));
});

it('round-48 #95: SUCCESS-path throwing callbacks — throwing onImported / onStatus(Copying) / onStatus(success) are each swallowed in isolation: import lands+selects, the other success callback still fires, no failure reported, busy releases, retry works', async () => {
  const trigger = () => screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement;
  const pickVideo = async () => {
    fireEvent.click(trigger());
    await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
  };
  // Phase A — onImported THROWS: success status still reported, item
  // landed+selected, no error channel fired, trigger live again.
  {
    const status = vi.fn();
    const onError = vi.fn();
    const throwingOnImported = vi.fn(() => { throw new Error('onImported exploded48'); });
    openMock.mockResolvedValue('/Users/me/clip.mp4');
    invokeMock.mockResolvedValue(item);
    render(<LocalImport onStatus={status} onError={onError} onImported={throwingOnImported} />);
    await pickVideo();
    expect(throwingOnImported).toHaveBeenCalledWith(item);
    expect(status).toHaveBeenLastCalledWith('Imported “clip”.');
    expect(onError).not.toHaveBeenCalled();
    expect(useAppStore.getState().selectedWallpaperId).toBe('local:clip-1234abcd');
    await vi.waitFor(() => expect(trigger().disabled).toBe(false));
    cleanup();
  }
  // Phase B — onStatus THROWS (both Copying and success messages):
  // the import still runs (invoke issued), onImported still fires
  // with the item, selection lands, busy releases.
  {
    const throwingOnStatus = vi.fn(() => { throw new Error('onStatus exploded48'); });
    const onImported = vi.fn();
    openMock.mockResolvedValue('/Users/me/clip.mp4');
    invokeMock.mockResolvedValue(item);
    render(<LocalImport onStatus={throwingOnStatus} onImported={onImported} />);
    await pickVideo();
    expect(invokeMock).toHaveBeenCalledWith('library_import_local', { path: '/Users/me/clip.mp4' });
    expect(throwingOnStatus.mock.calls.map((c: unknown[]) => c[0])).toEqual([
      'Copying into your library…',
      'Imported “clip”.',
    ]);
    expect(onImported).toHaveBeenCalledTimes(1);
    expect(onImported).toHaveBeenCalledWith(item);
    expect(useAppStore.getState().selectedWallpaperId).toBe('local:clip-1234abcd');
    await vi.waitFor(() => expect(trigger().disabled).toBe(false));
    cleanup();
  }
  // Phase C — onStatus throws ONLY on the Copying message, then
  // recovers: the success message is delivered normally.
  {
    const status = vi.fn((msg: string | null) => {
      if (msg?.startsWith('Copying')) throw new Error('copying status exploded48');
    });
    openMock.mockResolvedValue('/Users/me/clip.mp4');
    invokeMock.mockResolvedValue(item);
    render(<LocalImport onStatus={status} />);
    await pickVideo();
    expect(status).toHaveBeenLastCalledWith('Imported “clip”.');
    expect(useAppStore.getState().selectedWallpaperId).toBe('local:clip-1234abcd');
    await vi.waitFor(() => expect(trigger().disabled).toBe(false));
    // And a second full import cycle still works (no wedged flight).
    openMock.mockResolvedValue('/Users/me/clip.mp4');
    invokeMock.mockResolvedValue(item);
    await pickVideo();
    expect(status).toHaveBeenLastCalledWith('Imported “clip”.');
  }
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
  try {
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
  // focus to <body> when the focused element becomes disabled). Replay the
  // drop WITHOUT a focusin on <body>: a real disable-drop fires blur/
  // focusout on the trigger and lands on <body> with NO focusin anywhere,
  // whereas document.body.focus() fires a focusin that the production
  // away-tracker (round-20) reads as a user move away mid-flight and
  // cancels the very recovery this leg pins. Temporarily un-disabling
  // lets jsdom's blur() run its real drop path (focusout only), then the
  // disabled attribute is restored before the settle.
  document.body.tabIndex = -1;
  await act(async () => {
    triggers()[0].removeAttribute('disabled');
    triggers()[0].blur();
    triggers()[0].setAttribute('disabled', '');
  });
  expect(document.activeElement).toBe(document.body);
  await act(async () => { releaseImport(item); });
  await vi.waitFor(() => expect(triggers().every((b) => !b.disabled)).toBe(true));
  expect(useAppStore.getState().selectedWallpaperId).toBe('local:clip-1234abcd');
  // …so focus is RESTORED to that (now re-enabled) trigger when the
  // import settles, instead of being stranded on <body> after the
  // disabled-while-busy render dropped it.
  await vi.waitFor(() => expect(document.activeElement).toBe(triggers()[0]));
  } finally {
    // Release the gated import even if an assertion above threw, so a
    // failed leg cannot leak a pending import into later tests (round-24).
    releaseImport?.(item);
    document.body.removeAttribute('tabindex');
  }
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

it('drag-off dismissal: pointerup outside the pressed item, pointercancel, window blur and visibilitychange all close the menu', async () => {
  render(<LocalImport />);
  const trigger = screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement;
  const openMenu = () => {
    fireEvent.click(trigger);
    expect(screen.queryByRole('menu')).toBeTruthy();
    expect(trigger.getAttribute('aria-expanded')).toBe('true');
    return screen.getAllByRole('menuitem');
  };
  const pressItem = (itemEl: HTMLElement, pointerId = 7) => {
    fireEvent.pointerDown(itemEl, { pointerId, pointerType: 'mouse', button: 0 });
  };
  const closed = () => {
    expect(screen.queryByRole('menu')).toBeNull();
    expect(trigger.getAttribute('aria-expanded')).toBe('false');
    expect(invokeMock).not.toHaveBeenCalled();
  };

  // 1) Drag-OFF pointerup: pressed on the Video item, released on <body>
  // (capture handler at document): item ≠ pressed item → close, no pick.
  let items = openMenu();
  pressItem(items[1], 11);
  fireEvent.pointerUp(document.body, { pointerId: 11, pointerType: 'mouse', button: 0, clientX: 9999, clientY: 9999 });
  closed();

  // 2) Contrast: pointerup on the SAME item inside its rect keeps the menu
  // (jsdom rects are 0×0 at the origin, so 0,0 is inside) and the click lands.
  items = openMenu();
  pressItem(items[1], 12);
  fireEvent.pointerUp(items[1], { pointerId: 12, pointerType: 'mouse', button: 0, clientX: 0, clientY: 0 });
  expect(screen.queryByRole('menu')).toBeTruthy();
  openMock.mockResolvedValue('/Users/me/clip.mp4');
  await act(async () => { fireEvent.click(items[1]); });
  expect(invokeMock).toHaveBeenCalledWith('library_import_local', { path: '/Users/me/clip.mp4' });
  invokeMock.mockClear();
  openMock.mockReset();

  // 3) pointercancel after an item press (same pointer): close, no pick.
  items = openMenu();
  pressItem(items[0], 13);
  fireEvent.pointerCancel(document.body, { pointerId: 13, pointerType: 'mouse' });
  closed();

  // 4) Window blur mid-press: a release outside the window may never reach
  // the document, so blur closes and clears the press.
  items = openMenu();
  pressItem(items[1], 14);
  await act(async () => { window.dispatchEvent(new Event('blur')); });
  closed();

  // 5) visibilitychange to hidden: the page-hide dismissal closes it too.
  items = openMenu();
  pressItem(items[0], 15);
  Object.defineProperty(document, 'hidden', { configurable: true, get: () => true });
  try {
    await act(async () => { document.dispatchEvent(new Event('visibilitychange')); });
    closed();
  } finally {
    Object.defineProperty(document, 'hidden', { configurable: true, get: () => false });
  }

  // Legs 6-9 need REAL pointerId/button/clientX values: this jsdom's
  // fireEvent.pointer* drops them (probed: the dispatched event carries
  // none of the init props), which would silently bypass the very
  // pointerId/button guards under test (the coord-based trigger-origin
  // rect check silently took the "no coords → within rect" fallback).
  // Dispatch plain bubbling events with the props assigned instead.
  const dispatchPointer = (type: string, target: Element, init: { pointerId?: number; pointerType?: string; button?: number; clientX?: number; clientY?: number }) => {
    const ev = new Event(type, { bubbles: true, cancelable: true });
    Object.assign(ev, init);
    act(() => { target.dispatchEvent(ev); });
  };

  // 6) TRIGGER-origin drag-off (round-23 #94): the press began on the
  // trigger (inside the root, not on an item), released far outside the
  // trigger's rect — no click will land, so the menu closes. Contrast:
  // the same trigger-origin press released INSIDE the trigger rect
  // (0,0 in jsdom) keeps the menu.
  openMenu();
  dispatchPointer('pointerdown', trigger, { pointerId: 16, pointerType: 'mouse', button: 0 });
  dispatchPointer('pointerup', document.body, { pointerId: 16, pointerType: 'mouse', button: 0, clientX: 9999, clientY: 9999 });
  closed();
  openMenu();
  dispatchPointer('pointerdown', trigger, { pointerId: 17, pointerType: 'mouse', button: 0 });
  dispatchPointer('pointerup', trigger, { pointerId: 17, pointerType: 'mouse', button: 0, clientX: 0, clientY: 0 });
  expect(screen.queryByRole('menu')).toBeTruthy();
  expect(trigger.getAttribute('aria-expanded')).toBe('true');
  fireEvent.click(trigger);
  expect(screen.queryByRole('menu')).toBeNull();

  // 7) MISMATCHED-pointer guards: a pointerup/pointercancel from a
  // DIFFERENT pointer id must not close the tracked press; the matching
  // id then closes it (item drag-off; the cancel guard shares the id gate).
  items = openMenu();
  dispatchPointer('pointerdown', items[1], { pointerId: 21, pointerType: 'mouse', button: 0 });
  dispatchPointer('pointerup', document.body, { pointerId: 22, pointerType: 'mouse', button: 0, clientX: 9999, clientY: 9999 });
  expect(screen.queryByRole('menu')).toBeTruthy();
  dispatchPointer('pointercancel', document.body, { pointerId: 22, pointerType: 'mouse' });
  expect(screen.queryByRole('menu')).toBeTruthy();
  dispatchPointer('pointerup', document.body, { pointerId: 21, pointerType: 'mouse', button: 0, clientX: 9999, clientY: 9999 });
  closed();

  // 8) Mismatched pointerDOWN hijack: a second finger pressing another
  // item mid-press is ignored (the tracked item/pointer stand), so its
  // drag-off release does not close; the original pointer's release does.
  items = openMenu();
  dispatchPointer('pointerdown', items[1], { pointerId: 23, pointerType: 'mouse', button: 0 });
  dispatchPointer('pointerdown', items[0], { pointerId: 24, pointerType: 'touch', button: 0 });
  dispatchPointer('pointerup', document.body, { pointerId: 24, pointerType: 'touch', button: 0, clientX: 9999, clientY: 9999 });
  expect(screen.queryByRole('menu')).toBeTruthy();
  dispatchPointer('pointerup', document.body, { pointerId: 23, pointerType: 'mouse', button: 0, clientX: 9999, clientY: 9999 });
  closed();

  // 9) NON-PRIMARY guards: a right-button (button:2) press is never
  // tracked (its primary release far outside keeps the menu), and a
  // right-button RELEASE does not hijack a tracked left press — only
  // the primary release drags off and closes.
  items = openMenu();
  dispatchPointer('pointerdown', items[1], { pointerId: 31, pointerType: 'mouse', button: 2 });
  dispatchPointer('pointerup', document.body, { pointerId: 31, pointerType: 'mouse', button: 0, clientX: 9999, clientY: 9999 });
  expect(screen.queryByRole('menu')).toBeTruthy();
  dispatchPointer('pointerdown', items[1], { pointerId: 32, pointerType: 'mouse', button: 0 });
  dispatchPointer('pointerup', document.body, { pointerId: 32, pointerType: 'mouse', button: 2, clientX: 9999, clientY: 9999 });
  expect(screen.queryByRole('menu')).toBeTruthy();
  dispatchPointer('pointerup', document.body, { pointerId: 32, pointerType: 'mouse', button: 0, clientX: 9999, clientY: 9999 });
  closed();
});

it('does not steal focus on settle when the user moved to a real control during the import', async () => {
  // Negative twin of the focus-restore pin above: hadTriggerFocusAtStart is
  // true, but mid-flight the user deliberately focuses ANOTHER control.
  // The settle refocus must leave that real control alone (refocusTrigger
  // only reclaims <body>/unset focus), never yank focus back to the trigger.
  openMock.mockResolvedValue('/Users/me/clip.mp4');
  let releaseImport!: (v: typeof item) => void;
  invokeMock.mockImplementation(() => new Promise((resolve) => { releaseImport = resolve; }));
  render(<><LocalImport /><button type="button">Outside control</button></>);
  const trigger = screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement;
  const outside = screen.getByRole('button', { name: 'Outside control' });
  fireEvent.click(trigger);
  trigger.focus();
  expect(document.activeElement).toBe(trigger);
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
  try {
  await vi.waitFor(() => expect(trigger.disabled).toBe(true));
  // Mid-flight, focus moves to the real outside control and stays there.
  await act(async () => { outside.focus(); });
  expect(document.activeElement).toBe(outside);
  await act(async () => { releaseImport(item); });
  await vi.waitFor(() => expect(trigger.disabled).toBe(false));
  // Give the settle rAF its chance to (not) steal, then prove focus stands.
  await act(async () => { await new Promise((r) => setTimeout(r, 50)); });
  expect(document.activeElement).toBe(outside);
  expect(document.activeElement).not.toBe(trigger);
  } finally {
    releaseImport?.(item);
  }
});

it.each([
  ['pointerdown', (awayEl: HTMLElement) => fireEvent.pointerDown(awayEl)],
  ['wheel', (awayEl: HTMLElement) => fireEvent.wheel(awayEl)],
  ['touchmove', (awayEl: HTMLElement) => fireEvent.touchMove(awayEl)],
  ['scroll', (awayEl: HTMLElement) => fireEvent.scroll(awayEl)],
  ['scroll-key', (_awayEl: HTMLElement) => fireEvent.keyDown(document.body, { key: 'ArrowDown' })],
] as const)('away-tracker %s leg: an outside %s while focus is on <body> mid-flight cancels the settle refocus (no steal)', async (_label, fireAway) => {
  // The away tracker (LocalImport.tsx mount effect): a pointer/wheel/
  // touch/scroll/scroll-key move OUTSIDE the import while it is in flight
  // marks the user as having moved on, so the settle must NOT reclaim
  // focus to the trigger — even though focus is stranded on <body> (the
  // exact state where the positive restore pin DOES refocus). Deleting
  // any one listener (or the scroll-key activeElement===body gate) lets
  // that leg's settle steal focus back to the trigger.
  openMock.mockResolvedValue('/Users/me/clip.mp4');
  let releaseImport!: (v: typeof item) => void;
  invokeMock.mockImplementation(() => new Promise((resolve) => { releaseImport = resolve; }));
  try {
  render(<><LocalImport /><div data-testid="away-zone">Outside zone</div></>);
  const trigger = screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement;
  const awayEl = screen.getByTestId('away-zone');
  fireEvent.click(trigger);
  trigger.focus();
  expect(document.activeElement).toBe(trigger);
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
  await vi.waitFor(() => expect(trigger.disabled).toBe(true));
  document.body.tabIndex = -1;
  try {
    // Replay the browser disable-drop to <body> WITHOUT a focusin (the
    // temporarily-un-disable blur path from the positive restore pin):
    // a focusin would itself trip the away tracker and mask the leg.
    await act(async () => {
      trigger.removeAttribute('disabled');
      trigger.blur();
      trigger.setAttribute('disabled', '');
    });
    expect(document.activeElement).toBe(document.body);
    // The outside away move, with focus stranded on <body>.
    await act(async () => { fireAway(awayEl); });
    expect(document.activeElement).toBe(document.body);
    await act(async () => { releaseImport(item); });
    await vi.waitFor(() => expect(trigger.disabled).toBe(false));
    // Give the settle rAF its chance to (not) steal, then prove focus
    // was NOT reclaimed to the trigger.
    await act(async () => { await new Promise((r) => setTimeout(r, 50)); });
    expect(document.activeElement).toBe(document.body);
    expect(document.activeElement).not.toBe(trigger);
  } finally {
    document.body.removeAttribute('tabindex');
  }
  } finally {
    // Release the gated import even if an assertion above threw (round-24).
    releaseImport?.(item);
  }
});

it('isCancelled NAME-ONLY leg: a plain { name: "CancelledError" } rejection is silent on both channels (dialog and import)', async () => {
  // The isCancelled check (LocalImport.tsx:70-73) is instanceof OR
  // name === 'CancelledError': a cross-realm/serialized rejection that is
  // NOT a CancelledError instance must still stay silent. Deleting the
  // name arm would report '[object Object]' through onError/toast.
  const status = vi.fn();
  const onError = vi.fn();
  const onImported = vi.fn();
  openMock.mockRejectedValue({ name: 'CancelledError' });
  render(<LocalImport onStatus={status} onError={onError} onImported={onImported} />);
  fireEvent.click(screen.getByRole('button', { name: /Import from computer/ }));
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
  expect(onError).not.toHaveBeenCalled();
  expect(status.mock.calls.map((c) => String(c[0])).join(' ')).not.toContain('Cancelled');
  expect(invokeMock).not.toHaveBeenCalled();
  expect(onImported).not.toHaveBeenCalled();
  cleanup();
  // Import-path name-only rejection through WorkshopImport: no error toast.
  useFeedback.setState({ toasts: [] });
  openMock.mockReset();
  openMock.mockResolvedValue('/Users/me/clip.mp4');
  invokeMock.mockReset();
  invokeMock.mockRejectedValue({ name: 'CancelledError' });
  render(<WorkshopImport />);
  fireEvent.click(screen.getByRole('button', { name: /Import from computer/ }));
  await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
  expect(invokeMock).toHaveBeenCalledWith('library_import_local', { path: '/Users/me/clip.mp4' });
  expect(useFeedback.getState().toasts).toEqual([]);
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

it('held Escape: auto-repeats are swallowed until keyup (the drawer beneath stays), then a fresh Escape passes through', async () => {
  // The first Escape closes the menu and unregisters its handler, so
  // held-key auto-repeats would sail through to the DetailsDrawer beneath
  // and close it too. The mount-level capture guard stays armed until
  // the Escape KEYUP, swallowing repeats meanwhile. A drawer sentinel
  // (bubble listener on an outside element) records every Escape that
  // reaches beneath the menu.
  render(<><LocalImport /><div data-testid="drawer-sentinel">Drawer</div></>);
  const sentinel = screen.getByTestId('drawer-sentinel');
  const drawerEscapes = vi.fn();
  sentinel.addEventListener('keydown', drawerEscapes);
  try {
    const trigger = screen.getByRole('button', { name: /Import from computer/ });
    fireEvent.click(trigger);
    const firstItem = screen.getAllByRole('menuitem')[0];
    firstItem.focus();
    expect(document.activeElement).toBe(firstItem);
    // The genuine first Escape (no repeat): closes the menu, restores
    // focus to the trigger, and arms the repeat guard.
    await act(async () => { fireEvent.keyDown(firstItem, { key: 'Escape' }); });
    expect(screen.queryByRole('menu')).toBeNull();
    expect(document.activeElement).toBe(trigger);
    expect(drawerEscapes).not.toHaveBeenCalled();
    // Held-key auto-repeats (repeat:true) before keyup: swallowed at
    // capture — the drawer beneath never sees them and stays open.
    for (let i = 0; i < 3; i += 1) {
      await act(async () => { fireEvent.keyDown(sentinel, { key: 'Escape', repeat: true }); });
    }
    expect(drawerEscapes).not.toHaveBeenCalled();
    expect(screen.queryByTestId('drawer-sentinel')).toBeTruthy();
    // Keyup disarms the guard…
    await act(async () => { fireEvent.keyUp(document, { key: 'Escape' }); });
    // …and a FRESH Escape now reaches the drawer beneath exactly once.
    await act(async () => { fireEvent.keyDown(sentinel, { key: 'Escape' }); });
    expect(drawerEscapes).toHaveBeenCalledTimes(1);
  } finally {
    sentinel.removeEventListener('keydown', drawerEscapes);
  }
});

it('held-Escape failsafes: window blur and visibilitychange-to-hidden each clear the suppression so the next REPEAT (and fresh) Escape passes', async () => {
  // The keyup leg above covers the normal disarm. A MISSED keyup (key
  // released in another app, a native dialog/iframe swallowing it) would
  // leave the guard armed forever, swallowing the next fresh Escape —
  // unless blur/page-hide clear it (LocalImport mount effect). Each cycle
  // re-arms the guard with a genuine menu-closing Escape, proves repeats
  // are swallowed, trips ONE failsafe, and then probes with a REPEAT
  // Escape FIRST (round-23 #94): a fresh Escape self-disarms even when
  // the failsafe is deleted (the mount guard lets non-repeats through),
  // so only a repeat distinguishes a failsafe that really cleared the
  // guard from one that never fired. The fresh Escape is asserted too,
  // after the repeat.
  render(<><LocalImport /><div data-testid="drawer-sentinel">Drawer</div></>);
  const sentinel = screen.getByTestId('drawer-sentinel');
  const drawerEscapes = vi.fn();
  sentinel.addEventListener('keydown', drawerEscapes);
  const armGuardByClosingMenu = async () => {
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Import from computer/ })); });
    const firstItem = screen.getAllByRole('menuitem')[0];
    firstItem.focus();
    await act(async () => { fireEvent.keyDown(firstItem, { key: 'Escape' }); });
    expect(screen.queryByRole('menu')).toBeNull();
    await act(async () => { fireEvent.keyDown(sentinel, { key: 'Escape', repeat: true }); });
  };
  try {
    // Cycle 1 — window blur clears the guard. The REPEAT probe comes
    // FIRST: still swallowed if the blur failsafe is deleted.
    await armGuardByClosingMenu();
    expect(drawerEscapes).not.toHaveBeenCalled();
    await act(async () => { window.dispatchEvent(new Event('blur')); });
    await act(async () => { fireEvent.keyDown(sentinel, { key: 'Escape', repeat: true }); });
    expect(drawerEscapes).toHaveBeenCalledTimes(1);
    await act(async () => { fireEvent.keyDown(sentinel, { key: 'Escape' }); });
    expect(drawerEscapes).toHaveBeenCalledTimes(2);
    // Cycle 2 — visibilitychange to hidden clears the guard.
    await armGuardByClosingMenu();
    expect(drawerEscapes).toHaveBeenCalledTimes(2);
    Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => 'hidden' });
    try {
      await act(async () => { document.dispatchEvent(new Event('visibilitychange')); });
    } finally {
      delete (document as unknown as Record<string, unknown>).visibilityState;
    }
    // Repeat probe FIRST again (distinguishing), then fresh.
    await act(async () => { fireEvent.keyDown(sentinel, { key: 'Escape', repeat: true }); });
    expect(drawerEscapes).toHaveBeenCalledTimes(3);
    await act(async () => { fireEvent.keyDown(sentinel, { key: 'Escape' }); });
    expect(drawerEscapes).toHaveBeenCalledTimes(4);
  } finally {
    sentinel.removeEventListener('keydown', drawerEscapes);
  }
});

it('held-Escape failsafe timeout: held repeats refresh the 5s bound, then a REPEAT after expiry (no keyup, no fresh) passes', async () => {
  // The last failsafe bounds a missed keyup even when neither blur nor
  // page-hide fires: arming sets a 5000ms timer that clears the
  // suppression — and EVERY swallowed repeat re-arms it, so a physically
  // held key stays suppressed well past the original 5s (round-23 #94).
  // Fake timers are installed BEFORE render so the timer is the fake
  // clock's. Timeline pinned here:
  //  - repeats every 900ms of fake time for >5s of hold: all swallowed
  //    (deleting the refresh lets the original timer fire mid-hold and a
  //    repeat leaks through);
  //  - repeats stop: 4999ms after the LAST repeat a repeat is STILL
  //    swallowed (that repeat itself refreshes the bound again);
  //  - 5000ms after that last repeat, with NO keyup and NO fresh press,
  //    a REPEAT passes through — only the expired failsafe timer can
  //    explain it (a fresh Escape would self-disarm and mask a deleted
  //    timer; deleting the timeout arm leaves the repeat swallowed).
  vi.useFakeTimers();
  try {
    render(<><LocalImport /><div data-testid="drawer-sentinel">Drawer</div></>);
    const sentinel = screen.getByTestId('drawer-sentinel');
    const drawerEscapes = vi.fn();
    sentinel.addEventListener('keydown', drawerEscapes);
    const repeatEscape = async () => { await act(async () => { fireEvent.keyDown(sentinel, { key: 'Escape', repeat: true }); }); };
    try {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Import from computer/ })); });
      const firstItem = screen.getAllByRole('menuitem')[0];
      firstItem.focus();
      await act(async () => { fireEvent.keyDown(firstItem, { key: 'Escape' }); });
      expect(screen.queryByRole('menu')).toBeNull();
      // Hold the key: a repeat every 900ms of fake time. Cumulative hold
      // 6*900=5400ms exceeds the original 5000ms arm — still swallowed
      // only because each repeat refreshed the failsafe.
      await repeatEscape();
      for (let i = 0; i < 6; i += 1) {
        await act(async () => { await vi.advanceTimersByTimeAsync(900); });
        await repeatEscape();
        expect(drawerEscapes).not.toHaveBeenCalled();
      }
      // Repeats stop. 4999ms after the last repeat the guard is still
      // armed (repeat swallowed) — and THIS repeat refreshes the bound.
      await act(async () => { await vi.advanceTimersByTimeAsync(4999); });
      await repeatEscape();
      expect(drawerEscapes).not.toHaveBeenCalled();
      // 5000ms after that last repeat the failsafe fires. A REPEAT now
      // (still no keyup, no fresh press) must pass through to beneath.
      await act(async () => { await vi.advanceTimersByTimeAsync(5000); });
      await repeatEscape();
      expect(drawerEscapes).toHaveBeenCalledTimes(1);
      // And a fresh Escape passes too, unremarkably.
      await act(async () => { fireEvent.keyDown(sentinel, { key: 'Escape' }); });
      expect(drawerEscapes).toHaveBeenCalledTimes(2);
    } finally {
      sentinel.removeEventListener('keydown', drawerEscapes);
    }
  } finally {
    vi.useRealTimers();
  }
});

it('item-origin rect branch with REAL PointerEvents: release ON the pressed item but OUTSIDE its rect closes; inside stays and the click lands', async () => {
  // Round-24 #94: legs 1-2 of the drag-off test above dispatch the release
  // with fireEvent.pointerUp, which this jsdom drops the clientX/Y init
  // from (see the legs 6-9 comment) — so the item-origin RECT branch
  // (LocalImport.tsx pointerUp, `releaseItem !== pressedItem ||
  // !withinRect`) only ever saw its no-coords fallback. Here a REAL
  // `new PointerEvent` carries clientX/Y + pointerId through dispatch.
  // jsdom has no PointerEvent constructor, so install a MouseEvent
  // subclass polyfill (clientX/Y come from the native MouseEvent init;
  // pointerId/pointerType are carried on the instance) — the event still
  // goes through `new PointerEvent(...)` + dispatchEvent, never fireEvent.
  const hadNativePointerEvent = typeof (globalThis as { PointerEvent?: unknown }).PointerEvent === 'function';
  if (!hadNativePointerEvent) {
    class PointerEventPolyfill extends MouseEvent {
      pointerId: number;
      pointerType: string;
      isPrimary = false;
      width = 0;
      height = 0;
      pressure = 0;
      constructor(type: string, init: PointerEventInit = {}) {
        super(type, init);
        this.pointerId = init.pointerId ?? 0;
        this.pointerType = init.pointerType ?? '';
      }
    }
    (globalThis as { PointerEvent?: unknown }).PointerEvent = PointerEventPolyfill;
  }
  expect(typeof PointerEvent).toBe('function');
  const dispatchReal = (type: string, target: Element, init: { pointerId: number; button?: number; clientX: number; clientY: number }) => {
    const ev = new PointerEvent(type, {
      bubbles: true, cancelable: true, composed: true,
      pointerId: init.pointerId, pointerType: 'mouse', button: init.button ?? 0,
      clientX: init.clientX, clientY: init.clientY,
    });
    // The real constructor must actually carry the init (the whole point):
    expect(ev.clientX).toBe(init.clientX);
    expect(ev.pointerId).toBe(init.pointerId);
    act(() => { target.dispatchEvent(ev); });
  };
  render(<LocalImport />);
  const trigger = screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement;
  const openMenu = () => {
    fireEvent.click(trigger);
    expect(screen.queryByRole('menu')).toBeTruthy();
    return screen.getAllByRole('menuitem');
  };
  // Outside-rect leg: press Video, release ON Video itself (the target
  // branch passes: releaseItem === pressedItem) at 9999,9999 — far
  // outside its jsdom rect (0x0 at the origin) — so ONLY the rect branch
  // can close. Nocoords-fallback would keep the menu (old fireEvent leg).
  let items = openMenu();
  dispatchReal('pointerdown', items[1], { pointerId: 41, clientX: 0, clientY: 0 });
  dispatchReal('pointerup', items[1], { pointerId: 41, clientX: 9999, clientY: 9999 });
  expect(screen.queryByRole('menu')).toBeNull();
  expect(trigger.getAttribute('aria-expanded')).toBe('false');
  expect(invokeMock).not.toHaveBeenCalled();
  // Inside-rect leg: press Video, release ON Video at 0,0 (inside the
  // 0x0 rect: left<=0<=right) — menu stays and the click lands the pick.
  items = openMenu();
  dispatchReal('pointerdown', items[1], { pointerId: 42, clientX: 0, clientY: 0 });
  dispatchReal('pointerup', items[1], { pointerId: 42, clientX: 0, clientY: 0 });
  expect(screen.queryByRole('menu')).toBeTruthy();
  expect(trigger.getAttribute('aria-expanded')).toBe('true');
  openMock.mockResolvedValue('/Users/me/clip.mp4');
  await act(async () => { fireEvent.click(items[1]); });
  expect(invokeMock).toHaveBeenCalledWith('library_import_local', { path: '/Users/me/clip.mp4' });
  expect(screen.queryByRole('menu')).toBeNull();
  if (!hadNativePointerEvent) delete (globalThis as { PointerEvent?: unknown }).PointerEvent;
});

describe('round-45 #95 LocalImport throwing rect/timer doubles', () => {
  // Real PointerEvent dispatch (clientX/Y + pointerId survive), the
  // pattern of the round-24 rect-branch leg above.
  const dispatchRealPointer = (type: string, target: Element, init: { pointerId: number; button?: number; clientX: number; clientY: number }) => {
    const ev = new MouseEvent(type, {
      bubbles: true, cancelable: true, composed: true,
      button: init.button ?? 0, clientX: init.clientX, clientY: init.clientY,
    }) as MouseEvent & { pointerId: number; pointerType: string };
    Object.defineProperties(ev, {
      pointerId: { value: init.pointerId },
      pointerType: { value: 'mouse' },
    });
    act(() => { target.dispatchEvent(ev); });
  };
  const openMenu = () => {
    const trigger = screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement;
    fireEvent.click(trigger);
    expect(screen.queryByRole('menu')).toBeTruthy();
    return { trigger, items: screen.getAllByRole('menuitem') };
  };

  it('throwing getBoundingClientRect (item press + padding press): reads as outside — menu closes, focus restored, nothing escapes', () => {
    render(<LocalImport />);
    // Item-origin leg: release ON the pressed item at inside coords,
    // but its rect read throws -> treated as outside -> close.
    let { trigger, items } = openMenu();
    const rectSpy = vi.spyOn(items[1], 'getBoundingClientRect').mockImplementation(() => { throw new Error('rect exploded45'); });
    try {
      dispatchRealPointer('pointerdown', items[1], { pointerId: 51, clientX: 0, clientY: 0 });
      dispatchRealPointer('pointerup', items[1], { pointerId: 51, clientX: 0, clientY: 0 });
    } finally { rectSpy.mockRestore(); }
    expect(screen.queryByRole('menu')).toBeNull();
    expect(trigger.getAttribute('aria-expanded')).toBe('false');
    expect(document.activeElement).toBe(trigger);
    expect(invokeMock).not.toHaveBeenCalled();
    // Padding-origin leg (pressedInside branch): press on the popover
    // padding, its rect throws on release -> close + trigger focus.
    ({ trigger, items } = openMenu());
    const popover = document.querySelector('.menu-popover')!;
    const padSpy = vi.spyOn(popover, 'getBoundingClientRect').mockImplementation(() => { throw new Error('padding rect exploded45'); });
    try {
      dispatchRealPointer('pointerdown', popover, { pointerId: 52, clientX: 0, clientY: 0 });
      dispatchRealPointer('pointerup', popover, { pointerId: 52, clientX: 0, clientY: 0 });
    } finally { padSpy.mockRestore(); }
    expect(screen.queryByRole('menu')).toBeNull();
    expect(trigger.getAttribute('aria-expanded')).toBe('false');
    expect(document.activeElement).toBe(trigger);
  });

  it('throwing setTimeout doubles: (a) Escape-guard arm failure leaves the guard DISARMED (repeat passes, never swallowed forever)', async () => {
    render(<><LocalImport /><div data-testid="drawer-sentinel45">Drawer</div></>);
    const sentinel = screen.getByTestId('drawer-sentinel45');
    const drawerEscapes = vi.fn();
    sentinel.addEventListener('keydown', drawerEscapes);
    try {
      const { items } = openMenu();
      items[0].focus();
      expect(document.activeElement).toBe(items[0]);
      const timerSpy = vi.spyOn(window, 'setTimeout').mockImplementation((() => { throw new Error('setTimeout exploded45'); }) as never);
      try {
        await act(async () => { fireEvent.keyDown(items[0], { key: 'Escape' }); });
      } finally { timerSpy.mockRestore(); }
      // Menu still closed on the genuine Escape…
      expect(screen.queryByRole('menu')).toBeNull();
      // …but the guard never armed (arming is flag-after-timer-install),
      // so a held-key REPEAT reaches the drawer beneath instead of
      // being swallowed by a timer-less latch forever.
      await act(async () => { fireEvent.keyDown(sentinel, { key: 'Escape', repeat: true }); });
      expect(drawerEscapes).toHaveBeenCalledTimes(1);
    } finally {
      sentinel.removeEventListener('keydown', drawerEscapes);
    }
  });

  it('throwing setTimeout doubles: (b) pointerup clear-scheduling failure clears press state SYNCHRONOUSLY (a following untracked pointercancel cannot close)', async () => {
    render(<LocalImport />);
    const { trigger, items } = openMenu();
    dispatchRealPointer('pointerdown', items[1], { pointerId: 61, clientX: 0, clientY: 0 });
    const timerSpy = vi.spyOn(window, 'setTimeout').mockImplementation((() => { throw new Error('setTimeout exploded45'); }) as never);
    try {
      dispatchRealPointer('pointerup', items[1], { pointerId: 61, clientX: 0, clientY: 0 });
    } finally { timerSpy.mockRestore(); }
    // Inside-rect release keeps the menu…
    expect(screen.queryByRole('menu')).toBeTruthy();
    // …and the press state was cleared synchronously despite the throw:
    // a stray pointercancel for that pointer is now UNTRACKED and must
    // not close the menu (a stranded press state would let it close).
    fireEvent.pointerCancel(document.body, { pointerId: 61, pointerType: 'mouse' });
    expect(screen.queryByRole('menu')).toBeTruthy();
    // The click still lands the pick afterwards.
    openMock.mockResolvedValue('/Users/me/clip.mp4');
    await act(async () => { fireEvent.click(items[1]); });
    expect(invokeMock).toHaveBeenCalledWith('library_import_local', { path: '/Users/me/clip.mp4' });
    expect(trigger.getAttribute('aria-expanded')).toBe('false');
  });

  it('throwing requestAnimationFrame double: refocus scheduling falls back to the synchronous settle (flight settles, second import cycle runs)', async () => {
    const hadRaf = typeof (globalThis as { requestAnimationFrame?: unknown }).requestAnimationFrame === 'function';
    const origRaf = (globalThis as { requestAnimationFrame?: unknown }).requestAnimationFrame;
    render(<LocalImport />);
    const trigger = screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement;
    openMock.mockResolvedValue('/Users/me/clip.mp4');
    // Direct assignment (the uiFeatures stub pattern): spyOn(globalThis)
    // does not intercept the window rAF the component reads.
    globalThis.requestAnimationFrame = (() => { throw new Error('rAF exploded45'); }) as typeof globalThis.requestAnimationFrame;
    try {
      expect(() => globalThis.requestAnimationFrame(() => {})).toThrow('rAF exploded45');
      fireEvent.click(trigger);
      await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
    } finally {
      if (!hadRaf) delete (globalThis as { requestAnimationFrame?: unknown }).requestAnimationFrame;
      else (globalThis as { requestAnimationFrame?: unknown }).requestAnimationFrame = origRaf;
    }
    expect(invokeMock).toHaveBeenCalledWith('library_import_local', { path: '/Users/me/clip.mp4' });
    expect(screen.queryByRole('menu')).toBeNull();
    // The flight SETTLED despite the scheduling throw (the guarded
    // sync fallback in refocusTrigger's catch): a second import cycle
    // runs cleanly — a stranded flight flag/busy mark would block it.
    // (Focus landing itself is NOT pinned here: the synchronous
    // fallback runs before the busy-clear re-render enables the
    // trigger, so its focus() can legitimately no-op on the still-
    // disabled button; the settle is the load-bearing behavior.)
    invokeMock.mockClear();
    openMock.mockResolvedValue('/Users/me/clip.mp4');
    await act(async () => { fireEvent.click(trigger); });
    await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
    expect(invokeMock).toHaveBeenCalledWith('library_import_local', { path: '/Users/me/clip.mp4' });
  });
});

describe('round-49 #95 LocalImport listener + foreign-dialog legs', () => {
  it('throwing document.addEventListener on ONE mount leg (wheel) does not abort the remaining registrations: trigger renders, away pointerdown still closes the menu, unmount is clean', async () => {
    const realAdd = document.addEventListener.bind(document);
    const addSpy = vi.spyOn(document, 'addEventListener').mockImplementation((type: string, listener: EventListenerOrEventListenerObject, options?: boolean | AddEventListenerOptions) => {
      if (type === 'wheel') throw new Error('wheel add exploded49');
      realAdd(type, listener, options);
    });
    try {
      const view = render(<LocalImport />);
      const trigger = screen.getByRole('button', { name: /Import from computer/ });
      expect(trigger).toBeTruthy();
      // The pointerdown away leg SURVIVED the throwing wheel leg:
      // open the menu, pointerdown outside closes it.
      await act(async () => { fireEvent.click(trigger); });
      expect(screen.getByRole('menu')).toBeTruthy();
      await act(async () => { fireEvent.pointerDown(document.body); });
      expect(screen.queryByRole('menu')).toBeNull();
      // Later legs registered too (keydown): reopen and Escape closes.
      await act(async () => { fireEvent.click(trigger); });
      expect(screen.getByRole('menu')).toBeTruthy();
      await act(async () => { fireEvent.keyDown(document, { key: 'Escape' }); });
      expect(screen.queryByRole('menu')).toBeNull();
      expect(() => view.unmount()).not.toThrow();
    } finally {
      addSpy.mockRestore();
    }
  });

  it('throwing MENU-effect addEventListener (pointerup) does not abort later menu legs: Escape still closes the open menu', async () => {
    const realAdd = document.addEventListener.bind(document);
    let armed = false;
    const addSpy = vi.spyOn(document, 'addEventListener').mockImplementation((type: string, listener: EventListenerOrEventListenerObject, options?: boolean | AddEventListenerOptions) => {
      if (armed && type === 'pointerup') throw new Error('pointerup add exploded49');
      realAdd(type, listener, options);
    });
    try {
      render(<LocalImport />);
      armed = true; // only the menu-open effect's registrations throw
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Import from computer/ })); });
      expect(screen.getByRole('menu')).toBeTruthy();
      // The keydown leg registered AFTER pointerup still closes on Escape.
      await act(async () => { fireEvent.keyDown(document, { key: 'Escape' }); });
      expect(screen.queryByRole('menu')).toBeNull();
    } finally {
      addSpy.mockRestore();
    }
  });

  it('throwing removeEventListener on cleanup does not skip the remaining removals or the trailing state clear: unmount + menu-close are clean and a remount works', async () => {
    const realRemove = document.removeEventListener.bind(document);
    const removeSpy = vi.spyOn(document, 'removeEventListener').mockImplementation((type: string, listener: EventListenerOrEventListenerObject, options?: boolean | EventListenerOptions) => {
      if (type === 'pointerdown') throw new Error('pointerdown remove exploded49');
      realRemove(type, listener, options);
    });
    try {
      const view = render(<LocalImport />);
      const trigger = screen.getByRole('button', { name: /Import from computer/ });
      await act(async () => { fireEvent.click(trigger); });
      expect(screen.getByRole('menu')).toBeTruthy();
      // Close via trigger: the menu-effect cleanup runs with a throwing
      // pointerdown removal — the trailing clear + later removals must
      // still run and nothing escapes.
      await act(async () => { fireEvent.click(trigger); });
      expect(screen.queryByRole('menu')).toBeNull();
      // Every later menu-effect removal was still ATTEMPTED after the
      // throwing pointerdown leg (keydown/focusout/focusin/visibilitychange).
      const removedTypes = removeSpy.mock.calls.map(([type]) => type);
      expect(removedTypes).toContain('keydown');
      expect(removedTypes).toContain('focusout');
      expect(() => view.unmount()).not.toThrow();
    } finally {
      removeSpy.mockRestore();
    }
    // Remount after the throwing cleanups: away/Escape legs all work.
    render(<LocalImport />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Import from computer/ })); });
    expect(screen.getByRole('menu')).toBeTruthy();
    await act(async () => { fireEvent.pointerDown(document.body); });
    expect(screen.queryByRole('menu')).toBeNull();
  });

  it('foreign DIALOG result shapes: number/object/array-of-non-strings resolve as silent cancel (no import invoke, no error status, busy released); array-of-string imports its first element; throwing index getter surfaces the error status with no import', async () => {
    const silentShapes: Array<{ label: string; value: unknown }> = [
      { label: 'number 42', value: 42 },
      { label: 'plain object', value: { path: '/Users/me/clip.mp4' } },
      { label: 'array of number', value: [42] },
      { label: 'empty string in array', value: [''] },
      { label: 'empty array', value: [] },
      { label: 'boolean true', value: true },
    ];
    for (const { label, value } of silentShapes) {
      const status = vi.fn();
      openMock.mockReset();
      openMock.mockResolvedValue(value as never);
      invokeMock.mockClear();
      render(<LocalImport onStatus={status} />);
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Import from computer/ })); });
      await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
      expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'library_import_local'), label).toBe(false);
      expect(status, label).not.toHaveBeenCalled();
      // Busy released: trigger live again with the default label.
      const trigger = screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement;
      expect(trigger.disabled, label).toBe(false);
      expect(screen.queryByRole('menu'), label).toBeNull();
      cleanup();
    }
    // Array-of-string (multiple-selection shape): the FIRST element is
    // the path and imports normally.
    {
      const status = vi.fn();
      openMock.mockReset();
      openMock.mockResolvedValue(['/Users/me/from-array.mp4', '/Users/me/second.mp4'] as never);
      invokeMock.mockClear();
      render(<LocalImport onStatus={status} />);
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Import from computer/ })); });
      await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
      expect(invokeMock).toHaveBeenCalledWith('library_import_local', { path: '/Users/me/from-array.mp4' });
      cleanup();
    }
    // Throwing array-index getter: extraction failure surfaces via the
    // error status channel, imports nothing, and busy releases.
    {
      const status = vi.fn();
      const hostileArray: unknown[] = ['/unused.mp4'];
      Object.defineProperty(hostileArray, '0', {
        configurable: true, enumerable: true,
        get() { throw new Error('dialog index getter exploded49'); },
      });
      openMock.mockReset();
      openMock.mockResolvedValue(hostileArray as never);
      invokeMock.mockClear();
      render(<LocalImport onStatus={status} />);
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Import from computer/ })); });
      await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
      expect(status).toHaveBeenCalledWith(expect.stringContaining('dialog index getter exploded49'));
      expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'library_import_local')).toBe(false);
      expect((screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement).disabled).toBe(false);
      cleanup();
    }
  });
});

describe('round-50 #95 LocalImport hostile rect fields + guarded title', () => {
  const dispatchRealPointer = (type: string, target: Element, init: { pointerId: number; clientX: number; clientY: number }) => {
    const ev = new MouseEvent(type, {
      bubbles: true, cancelable: true, composed: true,
      button: 0, clientX: init.clientX, clientY: init.clientY,
    }) as MouseEvent & { pointerId: number; pointerType: string };
    Object.defineProperties(ev, {
      pointerId: { value: init.pointerId },
      pointerType: { value: 'mouse' },
    });
    act(() => { target.dispatchEvent(ev); });
  };
  const openMenuLocal = () => {
    const trigger = screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement;
    fireEvent.click(trigger);
    expect(screen.queryByRole('menu')).toBeTruthy();
    return { trigger, items: screen.getAllByRole('menuitem') };
  };
  const rectSpyOn = (el: Element, rect: unknown) =>
    vi.spyOn(el, 'getBoundingClientRect').mockImplementation(() => rect as DOMRect);

  it('hostile rect FIELDS degrade to outside (throwing left / string left / NaN right / Infinity top): release on the pressed item closes the menu, nothing escapes, no import', () => {
    render(<LocalImport />);
    const hostileRects: Array<{ label: string; make: () => Record<string, unknown> }> = [
      {
        label: 'throwing left getter',
        make: () => {
          const r: Record<string, unknown> = { right: 10, top: 0, bottom: 10, x: 0, y: 0, width: 10, height: 10 };
          Object.defineProperty(r, 'left', { configurable: true, enumerable: true, get() { throw new Error('left exploded95'); } });
          return r;
        },
      },
      { label: 'string left', make: () => ({ left: '0', right: 10, top: 0, bottom: 10, x: 0, y: 0, width: 10, height: 10 }) },
      { label: 'NaN right', make: () => ({ left: 0, right: Number.NaN, top: 0, bottom: 10, x: 0, y: 0, width: 10, height: 10 }) },
      { label: 'Infinity top', make: () => ({ left: 0, right: 10, top: Number.POSITIVE_INFINITY, bottom: 10, x: 0, y: 0, width: 10, height: 10 }) },
    ];
    let pointerId = 950;
    for (const { label, make } of hostileRects) {
      const { trigger, items } = openMenuLocal();
      const spy = rectSpyOn(items[1], make());
      try {
        dispatchRealPointer('pointerdown', items[1], { pointerId, clientX: 5, clientY: 5 });
        dispatchRealPointer('pointerup', items[1], { pointerId, clientX: 5, clientY: 5 });
      } finally { spy.mockRestore(); }
      expect(screen.queryByRole('menu'), label).toBeNull();
      expect(trigger.getAttribute('aria-expanded'), label).toBe('false');
      expect(document.activeElement, label).toBe(trigger);
      expect(invokeMock, label).not.toHaveBeenCalled();
      pointerId += 1;
    }
  });

  it('per-read-varying rect fields are snapshotted ONCE: a left getter that flips 0→9999 after the first read still rules the release INSIDE (menu stays, click lands), with exactly one left read', async () => {
    render(<LocalImport />);
    const { trigger, items } = openMenuLocal();
    let leftReads = 0;
    const varyingRect: Record<string, unknown> = { right: 100, top: 0, bottom: 100, x: 0, y: 0, width: 100, height: 100 };
    Object.defineProperty(varyingRect, 'left', {
      configurable: true, enumerable: true,
      get() { leftReads += 1; return leftReads === 1 ? 0 : 9999; },
    });
    const spy = rectSpyOn(items[1], varyingRect);
    try {
      dispatchRealPointer('pointerdown', items[1], { pointerId: 975, clientX: 50, clientY: 50 });
      dispatchRealPointer('pointerup', items[1], { pointerId: 975, clientX: 50, clientY: 50 });
    } finally { spy.mockRestore(); }
    expect(leftReads).toBe(1);
    expect(screen.queryByRole('menu')).toBeTruthy();
    expect(trigger.getAttribute('aria-expanded')).toBe('true');
    openMock.mockResolvedValue('/Users/me/clip.mp4');
    await act(async () => { fireEvent.click(items[1]); });
    expect(invokeMock).toHaveBeenCalledWith('library_import_local', { path: '/Users/me/clip.mp4' });
  });

  it('guarded SUCCESS title: throwing / non-string / blank titles still SEND the success status with the generic fallback (item lands + selects, onImported fires with the item)', async () => {
    const phases: Array<{ label: string; makeItem: () => Record<string, unknown> }> = [
      {
        label: 'throwing title getter',
        makeItem: () => {
          const it: Record<string, unknown> = { wallpaperId: 'local:title-throw95', type: 'video', userProperties: {}, adjustments: {} };
          Object.defineProperty(it, 'title', { configurable: true, enumerable: true, get() { throw new Error('title exploded95'); } });
          return it;
        },
      },
      { label: 'numeric title', makeItem: () => ({ wallpaperId: 'local:title-num95', title: 42, type: 'video', userProperties: {}, adjustments: {} }) },
      { label: 'blank title', makeItem: () => ({ wallpaperId: 'local:title-blank95', title: '   ', type: 'video', userProperties: {}, adjustments: {} }) },
      { label: 'empty title', makeItem: () => ({ wallpaperId: 'local:title-empty95', title: '', type: 'video', userProperties: {}, adjustments: {} }) },
    ];
    for (const { label, makeItem } of phases) {
      const hostileItem = makeItem();
      // Stub the STORE action directly: the real action repairs ack
      // titles from the path before the component ever sees them, so
      // only a seeded hostile return value exercises the component's
      // guarded-title fallback itself.
      await act(async () => {
        useAppStore.setState({ importLocalWallpaper: (async () => hostileItem) as never });
      });
      openMock.mockResolvedValue('/Users/me/clip.mp4');
      const status = vi.fn();
      const onImported = vi.fn();
      render(<LocalImport onStatus={status} onImported={onImported} />);
      fireEvent.click(screen.getByRole('button', { name: /Import from computer/ }));
      await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
      expect(status, label).toHaveBeenLastCalledWith('Imported “wallpaper”.');
      expect(onImported, label).toHaveBeenCalledWith(hostileItem);
      cleanup();
      useAppStore.setState(initial, true);
    }
  });
});

describe('round-51 #95 LocalImport touch drag-off retargeted click + same-tick second instance', () => {
  const dispatchPointer51 = (type: string, target: Element, init: { pointerId: number; clientX: number; clientY: number; pointerType: string }) => {
    const ev = new MouseEvent(type, {
      bubbles: true, cancelable: true, composed: true,
      button: 0, clientX: init.clientX, clientY: init.clientY,
    }) as MouseEvent & { pointerId: number; pointerType: string };
    Object.defineProperties(ev, {
      pointerId: { value: init.pointerId },
      pointerType: { value: init.pointerType },
    });
    target.dispatchEvent(ev);
    return ev;
  };
  const dispatchClick51 = (target: Element) => {
    target.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, composed: true, button: 0 }));
  };

  it('touch drag-off RETARGETED click leg: a touch press on a menu item released OUTSIDE its rect (retargeted to the item by implicit capture) closes the menu and arms suppression — the imminent retargeted click in the SAME task picks nothing (no dialog/invoke); the mouse twin (no suppression armed) DOES pick on the retargeted click, proving suppression is touch/pen-only', async () => {
    render(<LocalImport />);
    // TOUCH phase — raw same-task dispatch sequence (no act flush between
    // pointerup and the compatibility click, exactly like a browser task).
    const trigger = screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement;
    fireEvent.click(trigger);
    expect(screen.queryByRole('menu')).toBeTruthy();
    const item = screen.getAllByRole('menuitem')[1];
    const rectSpy = vi.spyOn(item, 'getBoundingClientRect').mockImplementation(() => ({ left: 0, right: 100, top: 0, bottom: 100, x: 0, y: 0, width: 100, height: 100 }) as DOMRect);
    try {
      dispatchPointer51('pointerdown', item, { pointerId: 991, clientX: 50, clientY: 50, pointerType: 'touch' });
      // Release outside the rect, retargeted onto the pressed item itself.
      dispatchPointer51('pointerup', item, { pointerId: 991, clientX: 500, clientY: 50, pointerType: 'touch' });
      // The compatibility click that follows in the same task.
      dispatchClick51(item);
    } finally { rectSpy.mockRestore(); }
    await act(async () => {});
    expect(screen.queryByRole('menu')).toBeNull();
    expect(trigger.getAttribute('aria-expanded')).toBe('false');
    expect(openMock).not.toHaveBeenCalled();
    expect(invokeMock).not.toHaveBeenCalled();
    // MOUSE twin: same geometry, mouse pointer — no suppression is armed,
    // so the (synthetic) retargeted click DOES pick.
    openMock.mockResolvedValue('/Users/me/clip.mp4');
    fireEvent.click(trigger);
    expect(screen.queryByRole('menu')).toBeTruthy();
    const item2 = screen.getAllByRole('menuitem')[1];
    const rectSpy2 = vi.spyOn(item2, 'getBoundingClientRect').mockImplementation(() => ({ left: 0, right: 100, top: 0, bottom: 100, x: 0, y: 0, width: 100, height: 100 }) as DOMRect);
    try {
      dispatchPointer51('pointerdown', item2, { pointerId: 992, clientX: 50, clientY: 50, pointerType: 'mouse' });
      dispatchPointer51('pointerup', item2, { pointerId: 992, clientX: 500, clientY: 50, pointerType: 'mouse' });
      dispatchClick51(item2);
    } finally { rectSpy2.mockRestore(); }
    await act(async () => {});
    expect(openMock).toHaveBeenCalledTimes(1);
    expect(invokeMock).toHaveBeenCalledWith('library_import_local', { path: '/Users/me/clip.mp4' });
  });

  it('same-tick SECOND-INSTANCE busy leg: instance 1\'s pick claims the shared busy SYNCHRONOUSLY (dialog gated, no re-render flushed yet); instance 2 — opened and clicked in that same tick window, its busyRef NOT yet re-rendered — is refused by the module flag (exactly one dialog); after the flight settles a fresh pick on instance 2 works', async () => {
    let releaseDialog!: (v: string | null) => void;
    const dialogGate = new Promise<string | null>((resolve) => { releaseDialog = resolve; });
    openMock.mockImplementation(() => dialogGate);
    render(<><LocalImport /><LocalImport label="Import a video or folder" /></>);
    const triggers = screen.getAllByRole('button', { name: /Import/ }) as HTMLButtonElement[];
    fireEvent.click(triggers[0]);
    const item1 = screen.getByRole('menuitem', { name: 'Video file' });
    // Raw same-task sequence (no act/flush between): pick on instance 1
    // claims the module busy and awaits the gated dialog; instance 2's
    // trigger (still enabled in the DOM — its busy re-render has not
    // landed) is clicked next, opening its menu on the flush below.
    dispatchClick51(item1);
    expect(openMock).toHaveBeenCalledTimes(1);
    dispatchClick51(triggers[1]);
    await act(async () => {});
    const item2 = screen.getByRole('menuitem', { name: 'Video file' });
    // Instance 2's pick in the flight window: refused by the shared
    // module claim — still exactly one dialog.
    await act(async () => { fireEvent.click(item2); });
    expect(openMock).toHaveBeenCalledTimes(1);
    expect(invokeMock).not.toHaveBeenCalled();
    // Settle the gated dialog (cancel): the flight clears its mark…
    await act(async () => { releaseDialog(null); });
    await act(async () => {});
    // …and a fresh pick on the second instance now opens its dialog.
    openMock.mockResolvedValue('/Users/me/clip.mp4');
    await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' })); });
    expect(openMock).toHaveBeenCalledTimes(2);
    expect(invokeMock).toHaveBeenCalledWith('library_import_local', { path: '/Users/me/clip.mp4' });
  });
});

describe('round-52 #95 LocalImport CLOSED-trigger drag-off (touch/pen arm + throwing-setTimeout arm-gate)', () => {
  const dispatchPointer52 = (type: string, target: Element, init: { pointerId: number; clientX: number; clientY: number; pointerType: string }) => {
    const ev = new MouseEvent(type, {
      bubbles: true, cancelable: true, composed: true,
      button: 0, clientX: init.clientX, clientY: init.clientY,
    }) as MouseEvent & { pointerId: number; pointerType: string };
    Object.defineProperties(ev, {
      pointerId: { value: init.pointerId },
      pointerType: { value: init.pointerType },
    });
    target.dispatchEvent(ev);
    return ev;
  };
  const dispatchClick52 = (target: Element) => {
    target.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, composed: true, button: 0 }));
  };

  it('touch + pen closed-trigger drag-off: press on the CLOSED trigger released outside arms suppression — the retargeted click does NOT open the menu; after the 0ms failsafe a genuine click opens it', async () => {
    for (const pointerType of ['touch', 'pen'] as const) {
      render(<LocalImport />);
      const trigger = screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement;
      expect(trigger.getAttribute('aria-expanded')).toBe('false');
      // Press on the closed trigger, release far outside its rect
      // (jsdom rect is all-zero; (500,50) is outside any spelling).
      dispatchPointer52('pointerdown', trigger, { pointerId: 52, clientX: 10, clientY: 10, pointerType });
      dispatchPointer52('pointerup', document.body, { pointerId: 52, clientX: 500, clientY: 50, pointerType });
      // The capture-retargeted click, same task: consumed, no reopen.
      dispatchClick52(trigger);
      await act(async () => {});
      expect(trigger.getAttribute('aria-expanded'), pointerType).toBe('false');
      expect(screen.queryByRole('menu'), pointerType).toBeNull();
      // Failsafe timer (0ms) clears the arm: a genuine later click opens.
      await act(async () => { await new Promise<void>((r) => { setTimeout(r, 5); }); });
      await act(async () => { fireEvent.click(trigger); });
      expect(trigger.getAttribute('aria-expanded'), pointerType).toBe('true');
      expect(screen.queryByRole('menu'), pointerType).toBeTruthy();
      cleanup();
    }
  });

  it('mouse closed-trigger drag-off control: no press is recorded for mouse — the click after an outside release OPENS the menu (suppression is touch/pen-only)', async () => {
    render(<LocalImport />);
    const trigger = screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement;
    dispatchPointer52('pointerdown', trigger, { pointerId: 53, clientX: 10, clientY: 10, pointerType: 'mouse' });
    dispatchPointer52('pointerup', document.body, { pointerId: 53, clientX: 500, clientY: 50, pointerType: 'mouse' });
    dispatchClick52(trigger);
    await act(async () => {});
    expect(trigger.getAttribute('aria-expanded')).toBe('true');
    expect(screen.queryByRole('menu')).toBeTruthy();
  });

  it('throwing-setTimeout ARM-GATE: with window.setTimeout throwing during the drag-off release, suppression stays DISARMED — the retargeted click opens the menu (no forever-swallowed genuine click)', async () => {
    render(<LocalImport />);
    const trigger = screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement;
    dispatchPointer52('pointerdown', trigger, { pointerId: 54, clientX: 10, clientY: 10, pointerType: 'touch' });
    const timerSpy = vi.spyOn(window, 'setTimeout').mockImplementation(() => { throw new Error('setTimeout exploded52'); });
    try {
      dispatchPointer52('pointerup', document.body, { pointerId: 54, clientX: 500, clientY: 50, pointerType: 'touch' });
    } finally {
      timerSpy.mockRestore();
    }
    // Arm was gated on a successful failsafe install: disarmed, so the
    // retargeted click is treated as genuine and opens the menu.
    dispatchClick52(trigger);
    await act(async () => {});
    expect(trigger.getAttribute('aria-expanded')).toBe('true');
    expect(screen.queryByRole('menu')).toBeTruthy();
  });

  it('round-53 #95: closed-trigger BLUR between press and release — a window blur after the touch press (before any release) drops the pending press, so the later outside release arms NO suppression and the retargeted click OPENS the menu; the next genuine click closes it (no stale arm swallowed)', async () => {
    render(<LocalImport />);
    const trigger = screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement;
    expect(trigger.getAttribute('aria-expanded')).toBe('false');
    // Touch press on the CLOSED trigger records the pending press...
    dispatchPointer52('pointerdown', trigger, { pointerId: 95, clientX: 10, clientY: 10, pointerType: 'touch' });
    // ...window BLUR lands between press and release: pending press dropped.
    await act(async () => { window.dispatchEvent(new Event('blur')); });
    // The release lands far outside the snapshot rect — with no pending
    // press left, it must arm nothing.
    dispatchPointer52('pointerup', document.body, { pointerId: 95, clientX: 500, clientY: 50, pointerType: 'touch' });
    // The capture-retargeted click is therefore treated as genuine: opens.
    dispatchClick52(trigger);
    await act(async () => {});
    expect(trigger.getAttribute('aria-expanded')).toBe('true');
    expect(screen.queryByRole('menu')).toBeTruthy();
    // No stale suppression arm survives: the next genuine click closes.
    await act(async () => { fireEvent.click(trigger); });
    expect(trigger.getAttribute('aria-expanded')).toBe('false');
    expect(screen.queryByRole('menu')).toBeNull();
  });

  it('round-54 #95: closed-trigger POINTERCANCEL between press and release — a same-pointer pointercancel drops the pending press (later outside release arms nothing, retargeted click OPENS); a DIFFERENT-pointer cancel does NOT drop it (release still arms suppression, click swallowed)', async () => {
    render(<LocalImport />);
    const trigger = screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement;
    expect(trigger.getAttribute('aria-expanded')).toBe('false');
    // Same-pointer cancel (touch press id 96): pending dropped.
    dispatchPointer52('pointerdown', trigger, { pointerId: 96, clientX: 10, clientY: 10, pointerType: 'touch' });
    dispatchPointer52('pointercancel', document.body, { pointerId: 96, clientX: 10, clientY: 10, pointerType: 'touch' });
    dispatchPointer52('pointerup', document.body, { pointerId: 96, clientX: 500, clientY: 50, pointerType: 'touch' });
    dispatchClick52(trigger);
    await act(async () => {});
    expect(trigger.getAttribute('aria-expanded')).toBe('true');
    expect(screen.queryByRole('menu')).toBeTruthy();
    await act(async () => { fireEvent.click(trigger); }); // close it
    expect(trigger.getAttribute('aria-expanded')).toBe('false');
    // Different-pointer cancel (press 97, cancel 98): pending SURVIVES the
    // cancel (pointer-id guard), so the outside release still arms.
    dispatchPointer52('pointerdown', trigger, { pointerId: 97, clientX: 10, clientY: 10, pointerType: 'touch' });
    dispatchPointer52('pointercancel', document.body, { pointerId: 98, clientX: 10, clientY: 10, pointerType: 'touch' });
    dispatchPointer52('pointerup', document.body, { pointerId: 97, clientX: 500, clientY: 50, pointerType: 'touch' });
    dispatchClick52(trigger);
    await act(async () => {});
    expect(trigger.getAttribute('aria-expanded')).toBe('false'); // swallowed by the still-armed suppression
    expect(screen.queryByRole('menu')).toBeNull();
  });

  it('round-54 #95: closed-trigger VISIBILITYCHANGE (hidden) between press and release — hiding the document drops the pending press (later outside release arms nothing, retargeted click OPENS; next genuine click closes)', async () => {
    render(<LocalImport />);
    const trigger = screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement;
    expect(trigger.getAttribute('aria-expanded')).toBe('false');
    dispatchPointer52('pointerdown', trigger, { pointerId: 99, clientX: 10, clientY: 10, pointerType: 'touch' });
    Object.defineProperty(document, 'hidden', { configurable: true, get() { return true; } });
    try {
      await act(async () => { document.dispatchEvent(new Event('visibilitychange')); });
    } finally {
      Reflect.deleteProperty(document, 'hidden');
    }
    dispatchPointer52('pointerup', document.body, { pointerId: 99, clientX: 500, clientY: 50, pointerType: 'touch' });
    dispatchClick52(trigger);
    await act(async () => {});
    expect(trigger.getAttribute('aria-expanded')).toBe('true');
    expect(screen.queryByRole('menu')).toBeTruthy();
    await act(async () => { fireEvent.click(trigger); });
    expect(trigger.getAttribute('aria-expanded')).toBe('false');
    expect(screen.queryByRole('menu')).toBeNull();
  });

  it('round-55 #95: closed-trigger VISIBILITYCHANGE to VISIBLE between press and release — becoming visible does NOT drop the pending press (only hidden does): the outside release still arms suppression and the retargeted click is swallowed', async () => {
    render(<LocalImport />);
    const trigger = screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement;
    expect(trigger.getAttribute('aria-expanded')).toBe('false');
    dispatchPointer52('pointerdown', trigger, { pointerId: 100, clientX: 10, clientY: 10, pointerType: 'touch' });
    Object.defineProperty(document, 'hidden', { configurable: true, get() { return false; } });
    try {
      await act(async () => { document.dispatchEvent(new Event('visibilitychange')); });
    } finally {
      Reflect.deleteProperty(document, 'hidden');
    }
    dispatchPointer52('pointerup', document.body, { pointerId: 100, clientX: 500, clientY: 50, pointerType: 'touch' });
    dispatchClick52(trigger);
    await act(async () => {});
    expect(trigger.getAttribute('aria-expanded')).toBe('false'); // swallowed: pending survived the visible transition
    expect(screen.queryByRole('menu')).toBeNull();
  });

  it('round-55 #95: closed-trigger POINTERCANCEL arriving AFTER the outside release already armed suppression — the late cancel is a no-op (pending already consumed): the retargeted click is still swallowed', async () => {
    render(<LocalImport />);
    const trigger = screen.getByRole('button', { name: /Import from computer/ }) as HTMLButtonElement;
    expect(trigger.getAttribute('aria-expanded')).toBe('false');
    dispatchPointer52('pointerdown', trigger, { pointerId: 101, clientX: 10, clientY: 10, pointerType: 'touch' });
    dispatchPointer52('pointerup', document.body, { pointerId: 101, clientX: 500, clientY: 50, pointerType: 'touch' });
    dispatchPointer52('pointercancel', document.body, { pointerId: 101, clientX: 500, clientY: 50, pointerType: 'touch' });
    dispatchClick52(trigger);
    await act(async () => {});
    expect(trigger.getAttribute('aria-expanded')).toBe('false'); // suppression survived the late cancel
    expect(screen.queryByRole('menu')).toBeNull();
    // And the next genuine click still opens (suppression was consumed once).
    await act(async () => { fireEvent.click(trigger); });
    expect(trigger.getAttribute('aria-expanded')).toBe('true');
  });
});
