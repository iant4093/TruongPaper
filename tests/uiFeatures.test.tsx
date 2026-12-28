// @vitest-environment jsdom
// tests/uiFeatures.test.tsx — toasts and confirms, favorites, keyboard grid navigation, windowing,
// the per-display "Shows" picker, playlists, backup & restore, offline retry and Workshop changes.
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { installBrowserPreviewMocksIfNeeded } from '../src/dev/mockTauri';
import { App } from '../src/App';
import { TrayApp } from '../src/tray/TrayApp';
import { FeedbackHost } from '../src/components/Feedback';
import { VirtualGrid } from '../src/components/VirtualGrid';
import { WallpaperCard } from '../src/components/WallpaperCard';
import { useAppStore } from '../src/store/useAppStore';
import { usePlaylistDrafts } from '../src/store/playlistDrafts';
import { confirmAction, toast, useFeedback } from '../src/store/feedback';

/** Wallpaper tiles (focusable, not clickable: the highlight marks the current wallpaper). */
const tileEls = () => Array.from(document.querySelectorAll<HTMLElement>('[data-grid-select]'));

const initial = useAppStore.getState();

beforeAll(() => {
  vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockImplementation(
    () =>
      new Proxy(
        {},
        {
          get: (_t, prop) =>
            prop === 'createRadialGradient' ? () => ({ addColorStop() {} }) : () => {},
        },
      ) as never,
  );
  installBrowserPreviewMocksIfNeeded();
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  usePlaylistDrafts.setState({ drafts: {} });
  localStorage.clear();
  useFeedback.setState({ toasts: [], confirm: null });
  useAppStore.setState(initial, true);
});

const NEON = 'workshop:2841928371';
const LOFI = 'workshop:1966389027';
const nav = (label: string) =>
  within(screen.getByRole('navigation', { name: 'Primary navigation' })).getByRole('button', {
    name: label,
  });
const openApp = async () => {
  await act(async () => {
    render(<App />);
  });
  await screen.findByRole('button', { name: 'Details for Neon Rain City' });
};
const goto = async (label: string, heading: RegExp | string) => {
  await act(async () => {
    fireEvent.click(nav(label));
    await vi.dynamicImportSettled();
  });
  await screen.findByRole('heading', { level: 2, name: heading });
};

describe('toasts and confirmations', () => {
  it('shows a toast, closes it after 4 seconds and keeps errors longer', async () => {
    vi.useFakeTimers();
    render(<FeedbackHost />);
    act(() => {
      toast.success('Saved');
      toast.error(new Error('Nope'), 'Could not save');
    });
    expect(screen.getByText('Saved')).toBeTruthy();
    expect(screen.getByRole('alert').textContent).toContain('Could not save: Nope');
    // 4 seconds, plus the short fade out.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(4300);
    });
    expect(screen.queryByText('Saved')).toBeNull();
    expect(screen.getByRole('alert')).toBeTruthy();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(4100);
    });
    expect(screen.queryByRole('alert')).toBeNull();
  });

  it('runs Undo once and closes the toast', async () => {
    const undo = vi.fn();
    render(<FeedbackHost />);
    act(() => {
      toast.info('Deleted', undo);
    });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Undo' }));
    });
    expect(undo).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(screen.queryByText('Deleted')).toBeNull());
  });

  it('confirmAction resolves true on confirm, false on cancel and on Escape', async () => {
    render(<FeedbackHost />);
    let result!: Promise<boolean>;
    act(() => {
      result = confirmAction('Remove it?', 'Remove', 'This deletes files.');
    });
    const dialog = screen.getByRole('alertdialog', { name: 'Remove it?' });
    expect(within(dialog).getByText('This deletes files.')).toBeTruthy();
    await act(async () => {
      fireEvent.click(within(dialog).getByRole('button', { name: 'Remove' }));
    });
    expect(await result).toBe(true);

    act(() => {
      result = confirmAction('Again?', 'Do it');
    });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    });
    expect(await result).toBe(false);

    act(() => {
      result = confirmAction('Third?', 'Do it');
    });
    await act(async () => {
      fireEvent.keyDown(document, { key: 'Escape' });
    });
    expect(await result).toBe(false);
    expect(screen.queryByRole('alertdialog')).toBeNull();
  });
});

describe('Studio in the tray', () => {
  it('releases and restores the view when WebView2 keeps the document visible', async () => {
    await openApp();
    expect(document.hidden).toBe(false);
    vi.useFakeTimers();
    const visible = (studioVisible: boolean) => act(() => useAppStore.setState({ studioVisible }));
    const advance = (ms: number) =>
      act(async () => {
        await vi.advanceTimersByTimeAsync(ms);
      });
    visible(false);
    await advance(12000);
    visible(true);
    await advance(9000);
    expect(tileEls().length).toBeGreaterThan(0);
    visible(false);
    await advance(21000);
    expect(tileEls()).toHaveLength(0);
    expect(document.hidden).toBe(false);
    visible(true);
    await advance(100);
    expect(tileEls().length).toBeGreaterThan(0);
  });
});

describe('Library cards', () => {
  it('survives a saved Type sort and search for unsupported projects and keeps removal available', async () => {
    localStorage.setItem('truongpaper.library', JSON.stringify({ sort: 'type', filter: 'all' }));
    await openApp();
    const previous = useAppStore.getState().wallpapers;
    const unknown = {
      ...previous[0],
      title: 'Broken preset',
      wallpaperId: 'local:bad',
      type: 'preset' as never,
    };
    act(() => useAppStore.setState({ wallpapers: [...previous, unknown] }));
    fireEvent.change(screen.getByRole('searchbox', { name: 'Search library' }), {
      target: { value: 'unsupported' },
    });
    fireEvent.click(await screen.findByRole('button', { name: 'Details for Broken preset' }));
    const dialog = within(screen.getByRole('dialog', { name: 'Wallpaper details' }));
    expect(dialog.getByText(/cannot play/)).toBeTruthy();
    expect(dialog.queryByRole('button', { name: 'Set as wallpaper' })).toBeNull();
    expect(dialog.getByRole('button', { name: /Remove from library/ })).toBeTruthy();
    act(() => useAppStore.setState({ wallpapers: previous, selectedWallpaperId: null }));
    expect(screen.queryByRole('dialog', { name: 'Wallpaper details' })).toBeNull();
    act(() => useAppStore.getState().selectWallpaper(NEON));
    expect(screen.queryByRole('dialog', { name: 'Wallpaper details' })).toBeNull();
  });

  it('does not offer Creator or cosmetic edits while removal is in progress', async () => {
    await openApp();
    fireEvent.click(screen.getByRole('button', { name: 'Details for Neon Rain City' }));
    act(() => useAppStore.setState({ removingWallpaperIds: [NEON] }));
    const dialog = within(screen.getByRole('dialog', { name: 'Wallpaper details' }));
    expect(dialog.getByText(/Removing wallpaper/)).toBeTruthy();
    expect(
      dialog.queryByRole('button', { name: /creator|remove from library|favorite/i }),
    ).toBeNull();
    expect(dialog.queryByText('Master Volume')).toBeNull();
  });
  it('applies from the full-width button and confirms with a toast', async () => {
    await openApp();
    const before = useAppStore.getState().monitors[0].activeSource;
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Set as wallpaper: Lo-fi Train Window' }));
    });
    await waitFor(() => expect(useAppStore.getState().monitors[0].activeWallpaperId).toBe(LOFI));
    expect(await screen.findByText('Now showing Lo-fi Train Window')).toBeTruthy();
    await act(async () => {
      await useAppStore.getState().applyMonitorSource('DISPLAY-1', before);
    });
  });

  it('no longer has a delete icon on tiles; removal is in the dialog behind a confirm', async () => {
    await openApp();
    expect(screen.queryByRole('button', { name: /^Delete / })).toBeNull();
    // Remove a throwaway import so the shared preview backend keeps its sample data.
    await act(async () => {
      await useAppStore.getState().importLocalWallpaper('/Users/me/Videos/temp.mp4');
    });
    await act(async () => {
      fireEvent.click(await screen.findByRole('button', { name: 'Details for temp' }));
    });
    const details = within(screen.getByRole('dialog', { name: 'Wallpaper details' }));
    await act(async () => {
      fireEvent.click(details.getByRole('button', { name: /Remove from library/ }));
    });
    const dialog = screen.getByRole('alertdialog');
    expect(within(dialog).getByText(/Remove “temp” from your library\?/)).toBeTruthy();
    await act(async () => {
      fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }));
    });
    expect(useAppStore.getState().wallpapers.some((w) => w.title === 'temp')).toBe(true);

    await act(async () => {
      fireEvent.click(details.getByRole('button', { name: /Remove from library/ }));
    });
    await act(async () => {
      fireEvent.click(
        within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Remove' }),
      );
    });
    await waitFor(() =>
      expect(useAppStore.getState().wallpapers.some((w) => w.title === 'temp')).toBe(false),
    );
    expect(await screen.findByText('Removed temp')).toBeTruthy();
  });

  it('stars a wallpaper from a tile and filters the Library to favorites', async () => {
    await openApp();
    expect(screen.getByText('Favorites')).toBeTruthy();
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Add Neon Rain City to favorites' }));
    });
    expect(useAppStore.getState().wallpapers.find((w) => w.wallpaperId === NEON)?.isFavorite).toBe(
      true,
    );
    expect(
      screen
        .getByRole('button', { name: 'Remove Neon Rain City from favorites' })
        .getAttribute('aria-pressed'),
    ).toBe('true');

    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: /^Favorites/ }));
    });
    const names = tileEls().map((b) => b.getAttribute('aria-label'));
    expect(names).toEqual(['Neon Rain City']);

    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Remove Neon Rain City from favorites' }));
    });
    expect(screen.getByText(/No favorites yet/)).toBeTruthy();
    expect(useAppStore.getState().wallpapers.find((w) => w.wallpaperId === NEON)?.isFavorite).toBe(
      false,
    );
  });

  it('stars from the details dialog', async () => {
    await openApp();
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Details for Lo-fi Train Window' }));
    });
    const details = within(screen.getByRole('dialog', { name: 'Wallpaper details' }));
    await act(async () => {
      fireEvent.click(details.getByRole('button', { name: /Add to favorites/ }));
    });
    expect(useAppStore.getState().wallpapers.find((w) => w.wallpaperId === LOFI)?.isFavorite).toBe(
      true,
    );
    expect(details.getByRole('button', { name: /Favorited/ })).toBeTruthy();
    await act(async () => {
      fireEvent.click(details.getByRole('button', { name: /Favorited/ }));
    });
    expect(useAppStore.getState().wallpapers.find((w) => w.wallpaperId === LOFI)?.isFavorite).toBe(
      false,
    );
  });

  it('shows a helpful message and a way out when a search matches nothing', async () => {
    await openApp();
    fireEvent.change(screen.getByRole('searchbox', { name: 'Search library' }), {
      target: { value: 'zzzz' },
    });
    expect(await screen.findByText(/No matches for/)).toBeTruthy();
    const empty = (await screen.findByText(/No matches for/)).closest(
      '.empty-state',
    ) as HTMLElement;
    fireEvent.click(within(empty).getByRole('button', { name: 'Clear search' }));
    expect(screen.queryByText(/No matches for/)).toBeNull();
  });

  it('lists saved playlists under Playlists without a No matches box', async () => {
    await openApp();
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: /^Playlists \(/ }));
    });
    expect(tileEls().length).toBeGreaterThan(0);
    expect(screen.queryByText(/No matches/)).toBeNull();
  });

  it('does not remember the search text between launches', async () => {
    await openApp();
    fireEvent.change(screen.getByRole('searchbox', { name: 'Search library' }), {
      target: { value: 'neon' },
    });
    expect(JSON.parse(localStorage.getItem('truongpaper.library')!)).not.toHaveProperty('query');
  });

  it('guides an empty library to the Workshop', async () => {
    await openApp();
    await act(async () => {
      useAppStore.setState({ wallpapers: [] });
    });
    expect(screen.getByText(/Your library is empty/)).toBeTruthy();
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Browse Workshop' }));
    });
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
    target.focus();
    await act(async () => {
      fireEvent.keyDown(target, { key: 'Enter' });
    });
    // The tile after Photography is a playlist, set straight from the Library.
    await waitFor(() =>
      expect(useAppStore.getState().monitors[0].activeSource.kind).toBe('playlist'),
    );
    await act(async () => {
      await useAppStore.getState().applyMonitorSource('DISPLAY-1', before);
    });

    (document.activeElement as HTMLElement).blur();
    fireEvent.keyDown(document.body, { key: '/' });
    expect(document.activeElement).toBe(screen.getByRole('searchbox', { name: 'Search library' }));
  });
});

describe('VirtualGrid windowing', () => {
  const sizes = { w: 1000, h: 600 };
  let scrollTop = 0;
  let realRect: () => DOMRect;
  const defineSize = () => {
    scrollTop = 0;
    // Without layout every rect is 0; make the grid move up as its scroller scrolls, like in a browser.
    realRect = HTMLElement.prototype.getBoundingClientRect;
    HTMLElement.prototype.getBoundingClientRect = function (this: HTMLElement) {
      const top = this.getAttribute('role') === 'group' ? -scrollTop : 0;
      return {
        top,
        bottom: top,
        left: 0,
        right: 0,
        width: 0,
        height: 0,
        x: 0,
        y: top,
        toJSON() {},
      } as DOMRect;
    };
    Object.defineProperty(HTMLElement.prototype, 'scrollTop', {
      configurable: true,
      get: () => scrollTop,
      set: (v: number) => {
        scrollTop = v;
      },
    });
    Object.defineProperty(HTMLElement.prototype, 'clientWidth', {
      configurable: true,
      get: () => sizes.w,
    });
    Object.defineProperty(HTMLElement.prototype, 'clientHeight', {
      configurable: true,
      get: () => sizes.h,
    });
  };
  const restoreSize = () => {
    HTMLElement.prototype.getBoundingClientRect = realRect;
    delete (HTMLElement.prototype as unknown as Record<string, unknown>).scrollTop;
    delete (HTMLElement.prototype as unknown as Record<string, unknown>).clientWidth;
    delete (HTMLElement.prototype as unknown as Record<string, unknown>).clientHeight;
  };
  const items = Array.from({ length: 200 }, (_, i) => ({ id: `item-${i}`, title: `Item ${i}` }));
  const Harness = () => (
    <div data-testid="scroller" style={{ overflowY: 'auto', height: 600 }}>
      <VirtualGrid
        items={items}
        getKey={(i) => i.id}
        label="Test grid"
        renderItem={(item, cell) => (
          <WallpaperCard
            id={item.id}
            title={item.title}
            preview={null}
            kind="Scene"
            canApply
            tabIndex={cell.tabIndex}
            onApply={() => {}}
          />
        )}
      />
    </div>
  );

  it('renders only the rows near the viewport and follows the scroll position', async () => {
    defineSize();
    try {
      render(<Harness />);
      await waitFor(() => expect(tileEls().length).toBeLessThan(40));
      const rendered = () => tileEls();
      expect(rendered().length).toBeGreaterThanOrEqual(8);
      expect(rendered()[0].getAttribute('aria-label')).toBe('Item 0');
      const grid = screen.getByRole('group', { name: 'Test grid' });
      expect(parseFloat(grid.style.paddingBottom)).toBeGreaterThan(1000);

      const scroller = screen.getByTestId('scroller');
      scroller.scrollTop = 6000;
      fireEvent.scroll(scroller);
      await waitFor(() => expect(rendered()[0].getAttribute('aria-label')).not.toBe('Item 0'));
      expect(rendered().length).toBeLessThan(40);
    } finally {
      restoreSize();
    }
  });

  it('keyboard End scrolls to and focuses a tile that was not rendered', async () => {
    defineSize();
    try {
      render(<Harness />);
      await waitFor(() => expect(tileEls().length).toBeLessThan(40));
      const first = tileEls().find((t) => t.getAttribute('aria-label') === 'Item 0')!;
      first.focus();
      fireEvent.keyDown(first, { key: 'End' });
      fireEvent.scroll(screen.getByTestId('scroller'));
      await waitFor(() =>
        expect(document.activeElement?.getAttribute('aria-label')).toBe('Item 199'),
      );
    } finally {
      restoreSize();
    }
  });

  it('renders small lists completely', () => {
    render(
      <VirtualGrid
        items={items.slice(0, 20)}
        getKey={(i) => i.id}
        label="Small"
        renderItem={(item) => (
          <WallpaperCard
            id={item.id}
            title={item.title}
            preview={null}
            kind="Scene"
            canApply
            onApply={() => {}}
          />
        )}
      />,
    );
    expect(tileEls()).toHaveLength(20);
  });
});

describe('Displays: Shows picker', () => {
  it('copies the selected source and explains independent rotation on different displays', async () => {
    await openApp();
    await goto('Displays', /^Displays$/);
    const { monitors } = useAppStore.getState();
    expect(monitors[0].activeSource).not.toEqual(monitors[1].activeSource);
    const apply = vi.fn().mockResolvedValue(undefined);
    act(() =>
      useAppStore.setState({
        selectedMonitorId: monitors[0].monitorId,
        applyMonitorSource: apply,
      }),
    );
    expect(screen.getByText(/each display rotates photos and playlists separately/)).toBeTruthy();
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Copy source to all displays' }));
    });
    expect(apply.mock.calls).toEqual([[monitors[1].monitorId, monitors[0].activeSource]]);
  });

  it('shows the Windows mixer hint instead of an ineffective volume control for a program', async () => {
    await openApp();
    await goto('Displays', /^Displays$/);
    const { monitors, wallpapers } = useAppStore.getState();
    const program = { ...wallpapers[0], type: 'application' as const };
    act(() =>
      useAppStore.setState({
        selectedMonitorId: monitors[0].monitorId,
        wallpapers: [program],
        monitors: [
          {
            ...monitors[0],
            volume: 0.6,
            activeSource: { kind: 'workshop', wallpaperId: program.wallpaperId },
            activeWallpaperId: program.wallpaperId,
          },
        ],
      }),
    );
    expect(screen.getByText(/Windows volume mixer/)).toBeTruthy();
    expect(screen.queryByRole('slider', { name: /Volume for/ })).toBeNull();
  });
  it('lets each display show photos, one wallpaper or a playlist', async () => {
    await openApp();
    await goto('Displays', /^Displays$/);
    const picker = await screen.findByRole('combobox', { name: /Shows on Monitor 1/ });
    expect(picker.textContent).toBe('Photos');
    const before = useAppStore.getState().monitors[0].activeSource;
    try {
      fireEvent.click(picker);
      await act(async () => {
        fireEvent.click(screen.getByRole('option', { name: 'Playlist: Evening Mix' }));
      });
      await waitFor(() =>
        expect(useAppStore.getState().monitors[0].activeSource).toEqual({
          kind: 'playlist',
          playlistId: 'demo-playlist-1',
        }),
      );
      expect(await screen.findByText(/Monitor 1.* now shows Playlist: Evening Mix/)).toBeTruthy();

      fireEvent.click(screen.getByRole('combobox', { name: /Shows on Monitor 1/ }));
      await act(async () => {
        fireEvent.click(screen.getByRole('option', { name: 'Lo-fi Train Window' }));
      });
      await waitFor(() =>
        expect(useAppStore.getState().monitors[0].activeSource).toEqual({
          kind: 'workshop',
          wallpaperId: LOFI,
        }),
      );

      fireEvent.click(screen.getByRole('combobox', { name: /Shows on Monitor 1/ }));
      await act(async () => {
        fireEvent.click(screen.getByRole('option', { name: 'Photos' }));
      });
      await waitFor(() =>
        expect(useAppStore.getState().monitors[0].activeSource.kind).toBe('photo_api'),
      );

      fireEvent.click(screen.getByRole('combobox', { name: /Shows on Monitor 1/ }));
      await act(async () => {
        fireEvent.click(screen.getByRole('option', { name: 'No wallpaper (system wallpaper)' }));
      });
      await waitFor(() =>
        expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'none' }),
      );
    } finally {
      await act(async () => {
        await useAppStore.getState().applyMonitorSource('DISPLAY-1', before);
      });
    }
  });
});

describe('No wallpaper', () => {
  it('hands the selected display back to the system wallpaper from the playback bar', async () => {
    await openApp();
    const before = useAppStore.getState().monitors[0].activeSource;
    try {
      await act(async () => {
        fireEvent.click(screen.getByRole('button', { name: 'No wallpaper' }));
      });
      await waitFor(() =>
        expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'none' }),
      );
      expect(document.querySelector('.now-playing-title')?.textContent).toBe('No wallpaper');
      expect(
        (screen.getByRole('button', { name: 'No wallpaper' }) as HTMLButtonElement).disabled,
      ).toBe(true);
    } finally {
      await act(async () => {
        await useAppStore.getState().applyMonitorSource('DISPLAY-1', before);
      });
    }
  });
});

describe('Playlists', () => {
  it('creates several playlists, shows which displays use them and deletes with undo', async () => {
    await openApp();
    await goto('Playlists', /^Playlists$/);
    const evening = useAppStore
      .getState()
      .playlists.find((p) => p.playlistId === 'demo-playlist-1')!;
    await act(async () => {
      await useAppStore
        .getState()
        .applyMonitorSource('DISPLAY-2', { kind: 'playlist', playlistId: 'demo-playlist-1' });
    });
    expect(await screen.findByText(/Playing on: Monitor 2/)).toBeTruthy();
    expect(screen.getByText(/Photos \+ wallpapers · 3 items · every 15 min/)).toBeTruthy();

    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'New playlist' }));
    });
    fireEvent.change(screen.getByRole('textbox', { name: 'Playlist name' }), {
      target: { value: 'Calm' },
    });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Save playlist' }));
    });
    await waitFor(() =>
      expect(useAppStore.getState().playlists.map((p) => p.name)).toContain('Calm'),
    );
    expect(screen.getByText('Not used by any display')).toBeTruthy();

    // Rename an existing one.
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Edit Calm' }));
    });
    fireEvent.change(screen.getByRole('textbox', { name: 'Playlist name' }), {
      target: { value: 'Calmer' },
    });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Save playlist' }));
    });
    await waitFor(() =>
      expect(useAppStore.getState().playlists.map((p) => p.name)).toContain('Calmer'),
    );

    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Delete Calmer' }));
    });
    expect(screen.getByRole('alertdialog')).toBeTruthy();
    await act(async () => {
      fireEvent.click(
        within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Delete playlist' }),
      );
    });
    await waitFor(() =>
      expect(useAppStore.getState().playlists.map((p) => p.name)).not.toContain('Calmer'),
    );

    await act(async () => {
      fireEvent.click(await screen.findByRole('button', { name: 'Undo' }));
    });
    await waitFor(() =>
      expect(useAppStore.getState().playlists.map((p) => p.name)).toContain('Calmer'),
    );

    // Deleting the playlist a display plays sends that display back to photos.
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Delete Evening Mix' }));
    });
    await act(async () => {
      fireEvent.click(
        within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Delete playlist' }),
      );
    });
    await waitFor(() =>
      expect(useAppStore.getState().monitors[1].activeSource.kind).toBe('photo_api'),
    );
    // Put the shared sample data back for later tests.
    await act(async () => {
      await useAppStore.getState().savePlaylist(evening);
      await useAppStore
        .getState()
        .applyMonitorSource('DISPLAY-2', { kind: 'workshop', wallpaperId: NEON });
    });
  });

  it('keeps an unsaved playlist through navigation and blocks unattended updates until discard', async ({
    onTestFinished,
  }) => {
    const api = (
      window as unknown as {
        __TAURI_INTERNALS__: {
          invoke(cmd: string, args?: { reason?: string | null }): Promise<unknown>;
        };
      }
    ).__TAURI_INTERNALS__;
    const ipc = vi.spyOn(api, 'invoke');
    onTestFinished(() => {
      ipc.mockRestore();
    });
    const updateReason = () =>
      ipc.mock.calls.filter(([cmd]) => cmd === 'set_auto_update_busy').at(-1)?.[1]?.reason;
    await openApp();
    await goto('Playlists', /^Playlists$/);
    await act(async () => {
      useAppStore.setState({ playlists: [] });
    });
    expect(screen.getByText('No playlists yet.')).toBeTruthy();
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Create your first playlist' }));
    });
    fireEvent.change(screen.getByRole('textbox', { name: 'Playlist name' }), {
      target: { value: 'Unsaved rotation' },
    });
    await goto('Photography', /^Ian Truong Photography$/);
    await goto('Playlists', /^Playlists$/);
    const editor = screen.getByRole('textbox', { name: 'Playlist name' }) as HTMLInputElement;
    expect(editor.value).toBe('Unsaved rotation');
    expect(localStorage.getItem('truongpaper.playlistDrafts')).toContain('Unsaved rotation');
    await waitFor(() => expect(updateReason()).toBe('A playlist has unsaved changes'));
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    expect(localStorage.getItem('truongpaper.playlistDrafts')).toBeNull();
    await waitFor(() => expect(updateReason()).toBeNull());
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
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: /Save backup/ }));
    });
    expect(await screen.findByText('Backup saved')).toBeTruthy();
  });

  it('restores, summarizes and downloads the missing Workshop wallpapers', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    const downloads: string[] = [];
    const real = useAppStore.getState().downloadWorkshopItem;
    useAppStore.setState({
      downloadWorkshopItem: async (id, source) => {
        downloads.push(id);
        return real(id, source);
      },
    });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: /Restore from backup/ }));
    });
    await act(async () => {
      fireEvent.click(
        within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Restore' }),
      );
    });
    const summary = await screen.findByText(/Restored settings, \d+ playlists?/);
    expect(summary.textContent).toMatch(/\d+ wallpapers?/);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Download missing (2)' }));
    });
    expect(downloads).toEqual(['3800000001', '3800000002']);
  });

  it('does not restore when the confirmation is cancelled', async () => {
    await openApp();
    await goto('Settings', /^Settings$/);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: /Restore from backup/ }));
    });
    await act(async () => {
      fireEvent.click(
        within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Cancel' }),
      );
    });
    expect(screen.queryByText(/Restored/)).toBeNull();
  });

  it('confirms before signing out of Steam and says when a setting was saved', async () => {
    await openApp();
    useAppStore.setState({ steamAccount: 'ian' });
    await goto('Settings', /^Settings$/);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Sign out' }));
    });
    await act(async () => {
      fireEvent.click(
        within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Cancel' }),
      );
    });
    expect(useAppStore.getState().steamAccount).toBe('ian');
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Match display' }));
    });
    expect(await screen.findByText('Saved')).toBeTruthy();
    expect(useAppStore.getState().settings!.fpsCap).toBe('display_native');
    await act(async () => {
      await useAppStore.getState().updateSettings({ fpsCap: 60 });
    });
  });
});

describe('offline mode', () => {
  it('offers Retry now in Photography and the Library', async () => {
    await openApp();
    const retry = vi.fn(async () => {});
    useAppStore.setState({
      retryPhotoNow: retry,
      photoStatus: { ...useAppStore.getState().photoStatus!, offline: true },
    });
    await act(async () => {
      fireEvent.click(await screen.findByRole('button', { name: 'Retry now' }));
    });
    expect(retry).toHaveBeenCalledTimes(1);
    await goto('Photography', /^Ian Truong Photography$/);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Retry now' }));
    });
    expect(retry).toHaveBeenCalledTimes(2);
  });
});

describe('Photography page', () => {
  it('puts the current wallpaper first and offers "Use photos here" when needed', async () => {
    await openApp();
    await goto('Photography', /^Ian Truong Photography$/);
    const titles = [...document.querySelectorAll('.section-title')].map((e) => e.textContent);
    expect(titles.slice(0, 3)).toEqual(['Current wallpaper', 'Storage & history', 'Saved albums']);
    expect(screen.getByText('Photo source').closest('.card')?.nextElementSibling?.textContent).toBe(
      'Storage & history',
    );
    expect(screen.queryByRole('button', { name: 'Use photos here' })).toBeNull();
    const before = useAppStore.getState().monitors[0].activeSource;
    await act(async () => {
      await useAppStore
        .getState()
        .applyMonitorSource('DISPLAY-1', { kind: 'workshop', wallpaperId: LOFI });
    });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Use photos here' }));
    });
    await waitFor(() =>
      expect(useAppStore.getState().monitors[0].activeSource.kind).toBe('photo_api'),
    );
    await act(async () => {
      await useAppStore.getState().applyMonitorSource('DISPLAY-1', before);
    });
  });

  it('identifies the photo from a playlist before offering to switch its source', async () => {
    await openApp();
    await goto('Photography', /^Ian Truong Photography$/);
    const { monitors, photoStatus } = useAppStore.getState();
    const display = monitors[0];
    const source = { kind: 'playlist' as const, playlistId: 'demo-playlist-1' };
    expect(photoStatus?.currentPhotoByMonitor[display.monitorId]).toBeTruthy();
    act(() =>
      useAppStore.setState({
        monitors: [
          { ...display, activeSource: source, activeWallpaperId: null },
          ...monitors.slice(1),
        ],
      }),
    );
    expect(screen.getByText(/is showing a photo from a playlist/)).toBeTruthy();
    expect(screen.queryByText(/is not showing photos/)).toBeNull();
    expect(screen.getByRole('button', { name: 'Switch to Photos' })).toBeTruthy();
    expect(useAppStore.getState().monitors[0].activeSource).toEqual(source);
  });

  it('saves only the final storage limit when leaving Photography immediately', async () => {
    const setCacheLimit = vi.fn().mockResolvedValue(undefined);
    useAppStore.setState({ setCacheLimit });
    await openApp();
    await goto('Photography', /^Ian Truong Photography$/);
    const slider = screen.getByRole('slider', { name: 'Storage limit' });
    fireEvent.change(slider, { target: { value: String(500 * 1024 ** 2) } });
    fireEvent.change(slider, { target: { value: String(600 * 1024 ** 2) } });
    expect(setCacheLimit).not.toHaveBeenCalled();
    await act(async () => {
      fireEvent.click(nav('Library'));
    });
    expect(setCacheLimit).toHaveBeenCalledExactlyOnceWith(600 * 1024 ** 2);
  });

  it('confirms before clearing the cache and renames the history reset', async () => {
    await openApp();
    await goto('Photography', /^Ian Truong Photography$/);
    expect(screen.getByRole('button', { name: /Show all photos again/ })).toBeTruthy();
    expect(screen.queryByText(/API requests/)).toBeNull();
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: /Clear cache/ }));
    });
    await act(async () => {
      fireEvent.click(
        within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Cancel' }),
      );
    });
    const bytes = useAppStore.getState().photoStatus!.cachedBytes;
    expect(bytes).toBeGreaterThan(0);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: /Clear cache/ }));
    });
    await act(async () => {
      fireEvent.click(
        within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Clear cache' }),
      );
    });
    expect(await screen.findByText('Cache cleared')).toBeTruthy();
  });

  it('explains an empty album selection and resumes controls after an album is enabled', async () => {
    await openApp();
    await goto('Photography', /^Ian Truong Photography$/);
    const select = (name: string) => screen.getByRole('button', { name });
    const album = screen.getByRole('checkbox', { name: /Use Bald Mountain/ });
    const next = () => screen.getAllByRole('button', { name: 'Next photo' }) as HTMLButtonElement[];
    try {
      await act(async () => {
        fireEvent.click(select('Selected saved albums'));
      });
      await act(async () => {
        fireEvent.click(album);
      });
      expect(await screen.findByText(/Add or enable a saved album/)).toBeTruthy();
      expect(next().every((b) => b.disabled)).toBe(true);
      expect((select('Get new photos') as HTMLButtonElement).disabled).toBe(true);
      fireEvent.click(select('Manage albums'));
      expect(document.activeElement).toBe(screen.getByLabelText(/album link or slug/));
      await act(async () => {
        fireEvent.click(album);
      });
      expect(screen.queryByText(/Add or enable a saved album/)).toBeNull();
      expect(next().every((b) => !b.disabled)).toBe(true);
    } finally {
      await act(async () => {
        await useAppStore.getState().toggleAlbum('bald-mountain-11-1', true);
        await useAppStore.getState().setPhotoFilter('featured', true);
      });
    }
  });

  it('shows saved albums with missing native metadata and distinguishes a known zero count', async () => {
    await openApp();
    const album = {
      albumUrl: 'https://iantruongphotography.com/',
      isEnabled: false,
      addedAt: 0,
      coverThumbnailUrl: null,
    };
    await act(async () => {
      useAppStore.setState({
        savedAlbums: [
          { ...album, albumSlug: 'older', displayName: 'Older album', imageCount: null },
          { ...album, albumSlug: 'empty', displayName: 'Empty album', imageCount: 0 },
        ],
      });
    });
    await goto('Photography', /^Ian Truong Photography$/);
    const card = (name: string) => screen.getByText(name).closest('.card')!.textContent;
    expect(card('Older album')).not.toContain('photos');
    expect(card('Empty album')).toContain('0 photos');
  });

  it('confirms before removing a saved album', async () => {
    await openApp();
    useAppStore.setState({
      savedAlbums: [
        {
          albumSlug: 'cape-horn-11-7',
          displayName: 'Cape Horn',
          albumUrl: 'https://x',
          isEnabled: true,
          addedAt: 0,
        },
      ],
    });
    await goto('Photography', /^Ian Truong Photography$/);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Remove Cape Horn' }));
    });
    expect(screen.getByRole('alertdialog')).toBeTruthy();
    await act(async () => {
      fireEvent.click(
        within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Cancel' }),
      );
    });
    expect(useAppStore.getState().savedAlbums.length).toBe(1);
  });
});

describe('Workshop page', () => {
  it('has one Steam status line and no duplicate account buttons', async () => {
    await openApp();
    await goto('Workshop', /^Workshop$/);
    expect(screen.getByText('Not signed in to Steam.')).toBeTruthy();
    expect(screen.getAllByRole('button', { name: 'Sign in' })).toHaveLength(1);
    expect(screen.queryByRole('button', { name: 'Steam account' })).toBeNull();
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Installed' }));
    });
    expect(screen.queryByText('Steam Account')).toBeNull();
    expect(screen.getByRole('button', { name: /Refresh library/ })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'From Steam app' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Reacts to sound' })).toBeTruthy();
  });

  it('never pops the Steam sign-in on its own; it offers a Sign in button instead', async () => {
    await openApp();
    await goto('Workshop', /^Workshop$/);
    const input = await screen.findByRole('searchbox', { name: 'Search Steam Workshop' });
    const original = useAppStore.getState().inspectWorkshopUrl;
    useAppStore.setState({
      inspectWorkshopUrl: async () => {
        throw new Error('Steam login required');
      },
    });
    fireEvent.change(input, { target: { value: '2841928371' } });
    await act(async () => {
      fireEvent.submit(input.closest('form')!);
    });
    expect(await screen.findByText('Steam login required')).toBeTruthy();
    expect(useAppStore.getState().authModalOpen).toBe(false);
    useAppStore.setState({ inspectWorkshopUrl: original });
    const signIn = screen.getAllByRole('button', { name: 'Sign in' });
    await act(async () => {
      fireEvent.click(signIn[signIn.length - 1]);
    });
    expect(useAppStore.getState().authModalOpen).toBe(true);
  });

  it('pages with Previous and Next only', async () => {
    await openApp();
    await goto('Workshop', /^Workshop$/);
    await screen.findAllByRole('button', { name: /^Preview / });
    expect(screen.getByRole('button', { name: 'Next Workshop page' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'First' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Last' })).toBeNull();
    expect(screen.queryByRole('spinbutton')).toBeNull();
    expect(screen.queryByText('Public catalog')).toBeNull();
  });

  it('shows an empty Installed tab with a way to browse', async () => {
    await openApp();
    await goto('Workshop', /^Workshop$/);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Installed' }));
    });
    fireEvent.change(screen.getByRole('searchbox', { name: 'Search Workshop library' }), {
      target: { value: 'zzzz' },
    });
    expect(screen.getByText('No installed wallpapers match.')).toBeTruthy();
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Browse Discover' }));
    });
    expect(await screen.findByRole('searchbox', { name: 'Search Steam Workshop' })).toBeTruthy();
  });

  it('retries or dismisses a failed download', async () => {
    await openApp();
    await goto('Workshop', /^Workshop$/);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Installed' }));
    });
    await act(async () => {
      useAppStore.setState({
        downloadsById: {
          '77': {
            workshopId: '77',
            title: 'Broken',
            progressPercent: 10,
            state: 'error',
            error: 'Disk full',
          },
        },
      });
    });
    expect(screen.getByText('Disk full')).toBeTruthy();
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Dismiss' }));
    });
    // Mock downloads started by earlier tests can still report progress, so check only this one.
    expect(useAppStore.getState().downloadsById['77']).toBeUndefined();
  });
});

describe('shell', () => {
  it('has no breadcrumb and a labelled display picker; the dialog overlays instead of resizing the grid', async () => {
    await openApp();
    expect(document.querySelector('.breadcrumb')).toBeNull();
    expect(screen.getByText('Display:')).toBeTruthy();
    expect(screen.queryByText('Workspace')).toBeNull();
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Details for Neon Rain City' }));
    });
    expect(document.querySelector('.inspector-backdrop')).toBeTruthy();
  });

  it('explains why Next photo is unavailable', async () => {
    await openApp();
    await act(async () => {
      await useAppStore
        .getState()
        .applyMonitorSource('DISPLAY-1', { kind: 'workshop', wallpaperId: LOFI });
    });
    useAppStore.setState((s) => ({
      photoStatus: {
        ...s.photoStatus!,
        currentPhotoByMonitor: { ...s.photoStatus!.currentPhotoByMonitor, 'DISPLAY-1': null },
      },
    }));
    const next = await screen.findByRole('button', { name: 'Next photo' });
    expect((next as HTMLButtonElement).disabled).toBe(true);
    expect(screen.getByText('Next is for photos and playlists.')).toBeTruthy();
    await act(async () => {
      await useAppStore.getState().applyMonitorSource('DISPLAY-1', { kind: 'photo_api' });
    });
  });

  it('reports a failed debounced write as a toast', async () => {
    await openApp();
    await act(async () => {
      useAppStore.setState({ writeError: 'Could not save the change: boom' });
    });
    expect(await screen.findByText('Could not save the change: boom')).toBeTruthy();
    expect(useAppStore.getState().writeError).toBeNull();
  });
});

describe('Tray popover', () => {
  it('retries the selected display’s video without taking it off its playlist', async () => {
    await act(async () => {
      render(<TrayApp />);
    });
    await screen.findByRole('button', { name: 'Next photo' });
    const apply = vi.fn(async () => {});
    const { monitors } = useAppStore.getState();
    const m = monitors[1];
    const source = { kind: 'playlist' as const, playlistId: 'demo-playlist-1' };
    act(() =>
      useAppStore.setState({
        applyMonitorSource: apply,
        selectedMonitorId: m.monitorId,
        monitors: [monitors[0], { ...m, activeSource: source, activeWallpaperId: NEON }],
        wallpaperErrors: { [m.monitorId]: { wallpaperId: NEON, message: 'Decoder stopped' } },
      }),
    );
    const retry = await screen.findByRole('button', { name: 'Try again' });
    await act(async () => {
      fireEvent.click(retry);
    });
    expect(apply.mock.calls).toEqual([[m.monitorId, source, NEON]]);
    expect(screen.getByRole('button', { name: 'Try again' })).toBe(retry);
  });

  it('shows the system wallpaper with Next disabled until albums are available', async () => {
    await act(async () => {
      render(<TrayApp />);
    });
    const next = (await screen.findByRole('button', { name: 'Next photo' })) as HTMLButtonElement;
    const setEmpty = (noAlbumsSelected: boolean) =>
      act(() => {
        useAppStore.setState((s) => ({
          photoStatus: {
            ...s.photoStatus!,
            noAlbumsSelected,
            currentPhotoByMonitor: { 'DISPLAY-1': null },
          },
        }));
      });
    await setEmpty(true);
    expect(screen.getByText('System wallpaper')).toBeTruthy();
    expect(screen.getByText('Choose a saved album in Photography')).toBeTruthy();
    expect(next.disabled).toBe(true);
    await setEmpty(false);
    expect(next.disabled).toBe(false);
  });

  it('uses a display dropdown, a bigger preview slot, wrapped errors and a retry for offline mode', async () => {
    await act(async () => {
      render(<TrayApp />);
    });
    await screen.findByRole('button', { name: 'Next photo' });
    expect(screen.getByRole('combobox', { name: 'Display' })).toBeTruthy();
    expect(screen.queryByRole('combobox', { name: /Transition/ })).toBeNull();
    const retry = vi.fn(async () => {});
    await act(async () => {
      useAppStore.setState({
        retryPhotoNow: retry,
        photoStatus: { ...useAppStore.getState().photoStatus!, offline: true },
      });
    });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Retry now' }));
    });
    expect(retry).toHaveBeenCalled();
  });
});

describe('status banner and photo timer', () => {
  it('shows only the newest message in the sidebar, not as floating toasts', async () => {
    await openApp();
    const { toast } = await import('../src/store/feedback');
    await act(async () => {
      toast.success('First');
      toast.success('Saved');
    });
    const banner = document.querySelector('.app-sidebar .status-banner');
    expect(banner?.textContent).toContain('Saved');
    expect(banner?.textContent).not.toContain('First');
    expect(document.querySelector('.toast-stack')).toBeNull();
  });

  it('sets how often photos change from Photography', async () => {
    await openApp();
    await goto('Photography', /^Ian Truong Photography$/);
    const picker = screen.getByRole('combobox', { name: 'Change photo every' });
    fireEvent.click(picker);
    await act(async () => {
      fireEvent.click(screen.getByRole('option', { name: '5 min' }));
    });
    expect(useAppStore.getState().settings!.rotationIntervalSeconds).toBe(300);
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
    const { PHOTO_ROTATION_INTERVALS, ROTATION_INTERVALS } = await import('../src/lib/paperFormat');
    expect(ROTATION_INTERVALS.some((r) => r.seconds === 60)).toBe(true);
    expect(PHOTO_ROTATION_INTERVALS.every((r) => r.seconds === 0 || r.seconds >= 300)).toBe(true);
  });

  it('downloads 48 new photos a day by default and keeps Unlimited as a choice', async () => {
    await openApp();
    await goto('Photography', /^Ian Truong Photography$/);
    const picker = screen.getByRole('combobox', { name: 'New photos' });
    expect(picker.textContent).toContain('48 a day');
    expect(screen.getByText(/of 48 today/)).toBeTruthy();
    expect(screen.queryByText(/Full-resolution originals/)).toBeNull();
    fireEvent.click(picker);
    await act(async () => {
      fireEvent.click(screen.getByRole('option', { name: 'Unlimited' }));
    });
    expect(useAppStore.getState().settings!.photoDownloadsPerDay).toBe(0);
    expect(screen.getByText(/Unlimited uses more of the photographer’s bandwidth/)).toBeTruthy();
    fireEvent.click(screen.getByRole('combobox', { name: 'New photos' }));
    await act(async () => {
      fireEvent.click(screen.getByRole('option', { name: '48 a day' }));
    });
    expect(useAppStore.getState().settings!.photoDownloadsPerDay).toBe(48);
    expect(screen.getByText(/of 48 today/)).toBeTruthy();
  });
});

describe('playlist form', () => {
  it('picks wallpapers from picture tiles and saves an own transition', async () => {
    await openApp();
    await goto('Playlists', /^Playlists$/);
    await act(async () => {
      fireEvent.click(
        screen.getByRole('button', { name: /New playlist|Create your first playlist/ }),
      );
    });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Wallpapers' }));
    });
    const picks = within(screen.getByRole('group', { name: 'Wallpapers in this playlist' }));
    const first = picks.getAllByRole('button')[0];
    await act(async () => {
      fireEvent.click(first);
    });
    expect(first.getAttribute('aria-pressed')).toBe('true');
    fireEvent.click(screen.getByRole('combobox', { name: 'Playlist transition' }));
    await act(async () => {
      fireEvent.click(screen.getByRole('option', { name: 'Crossfade' }));
    });
    expect(screen.getByRole('combobox', { name: 'Playlist effect length' })).toBeTruthy();
    const before = useAppStore.getState().playlists.length;
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Save playlist' }));
    });
    const saved = useAppStore.getState().playlists;
    expect(saved.length).toBe(before + 1);
    const created = saved.find((p) => p.name === 'New playlist')!;
    expect(created.transition?.type).toBe('crossfade');
    expect(created.items.some((i) => i.kind === 'workshop')).toBe(true);
    await act(async () => {
      await useAppStore.getState().deletePlaylist(created.playlistId);
    });
  });

  it('sets the photo transition from Photography', async () => {
    await openApp();
    await goto('Photography', /^Ian Truong Photography$/);
    fireEvent.click(screen.getByRole('combobox', { name: 'Photo transition' }));
    await act(async () => {
      fireEvent.click(screen.getByRole('option', { name: 'Blur dissolve' }));
    });
    expect(useAppStore.getState().settings!.transitionType).toBe('blur_dissolve');
  });
});
