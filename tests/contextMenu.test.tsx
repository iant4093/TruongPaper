// @vitest-environment jsdom
// tests/contextMenu.test.tsx — the app's own right-click menu.
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { useState } from 'react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { ContextMenu, contextMenuItems } from '../src/components/ContextMenu';
import { endPlaybackNext, tryBeginPlaybackNext } from '../src/components/SourceDetails';
import { popEscapeLayer, pushEscapeLayer } from '../src/lib/escapeStack';
import { useAppStore } from '../src/store/useAppStore';
import { useFeedback } from '../src/store/feedback';

const initialStoreState = useAppStore.getState();

const actions = (over: Partial<Parameters<typeof contextMenuItems>[1]> = {}) => ({
  next: vi.fn(),
  togglePause: vi.fn(),
  paused: false,
  canNext: true,
  openSettings: vi.fn(),
  ...over,
});

describe('context menu', () => {
  afterEach(() => {
    cleanup();
    useAppStore.setState(initialStoreState, true);
  });

  it('offers text editing on fields and wallpaper controls everywhere', () => {
    const input = document.createElement('input');
    input.value = 'hello';
    expect(contextMenuItems(input, actions()).map((i) => i.label)).toEqual([
      'Cut', 'Copy', 'Paste', 'Select all', 'Next wallpaper', 'Pause all', 'Settings',
    ]);
    const labels = contextMenuItems(document.body, actions({ paused: true })).map((i) => i.label);
    expect(labels).toEqual(['Next wallpaper', 'Resume all', 'Settings']);
  });

  it('disables Next when the display cannot rotate', () => {
    const next = contextMenuItems(document.body, actions({ canNext: false })).find((i) => i.label === 'Next wallpaper');
    expect(next?.disabled).toBe(true);
  });

  it('runs the injected next/togglePause actions (not just labels them)', () => {
    const a = actions();
    const items = contextMenuItems(document.body, a);
    items.find((i) => i.label === 'Next wallpaper')!.run();
    expect(a.next).toHaveBeenCalledTimes(1);
    items.find((i) => i.label === 'Pause all')!.run();
    expect(a.togglePause).toHaveBeenCalledTimes(1);
    // The paused label flips the toggle item; its run still calls through.
    // (The disabled-item guard lives in ContextMenu.run() — pinned by the
    // seeded-store leg below, where a disabled Next click must not fire.)
    const disabled = actions({ canNext: false, paused: true });
    contextMenuItems(document.body, disabled).find((i) => i.label === 'Resume all')!.run();
    expect(disabled.togglePause).toHaveBeenCalledTimes(1);
  });

  it('seeds the store: canNext by selected-display kind, paused=all-monitors aggregation, playbackNext/setPlaybackPaused wiring', async () => {
    const playbackNext = vi.fn(async () => {});
    const setPlaybackPaused = vi.fn(async () => {});
    const onOpenSettings = vi.fn();
    const seed = (monitors: unknown[], selectedMonitorId: string | null = 'M1') => {
      useAppStore.setState({
        monitors: monitors as never,
        selectedMonitorId,
        playbackNext,
        setPlaybackPaused,
      });
    };
    const openMenu = async () => {
      await act(async () => { fireEvent.contextMenu(document.body); });
      return screen.getByRole('menu');
    };
    const clickItem = async (name: string) => {
      await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name })); });
    };
    render(<ContextMenu onOpenSettings={onOpenSettings} />);
    const photo1 = { monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' } };
    const workshop2 = { monitorId: 'M2', userPaused: false, activeSource: { kind: 'workshop', wallpaperId: 'workshop:1' } };

    // photo_api selected: Next enabled and wired to playbackNext(selected);
    // not all paused -> "Pause all" wired to setPlaybackPaused(true) (all).
    seed([photo1, workshop2]);
    await openMenu();
    const nextItem = screen.getByRole('menuitem', { name: 'Next wallpaper' });
    expect(nextItem.className).not.toContain('is-disabled');
    expect(nextItem.getAttribute('aria-disabled')).toBeNull();
    await clickItem('Next wallpaper');
    expect(playbackNext).toHaveBeenCalledTimes(1);
    expect(playbackNext).toHaveBeenCalledWith('M1');
    await openMenu();
    expect(screen.getByRole('menuitem', { name: 'Pause all' })).toBeTruthy();
    await clickItem('Pause all');
    expect(setPlaybackPaused).toHaveBeenCalledTimes(1);
    expect(setPlaybackPaused).toHaveBeenCalledWith(true);

    // playlist selected: Next stays enabled (playlist advances rotate too).
    playbackNext.mockClear();
    seed([{ ...photo1, activeSource: { kind: 'playlist', playlistId: 'demo-playlist-1' } }, workshop2]);
    await openMenu();
    expect(screen.getByRole('menuitem', { name: 'Next wallpaper' }).className).not.toContain('is-disabled');
    await clickItem('Next wallpaper');
    expect(playbackNext).toHaveBeenCalledWith('M1');

    // workshop selected: Next disabled (a single wallpaper cannot advance);
    // clicking the disabled item must not call playbackNext.
    playbackNext.mockClear();
    seed([{ ...photo1, activeSource: { kind: 'workshop', wallpaperId: 'workshop:1' } }, { ...workshop2, monitorId: 'M2', activeSource: { kind: 'photo_api' } }]);
    await openMenu();
    const disabledNext = screen.getByRole('menuitem', { name: 'Next wallpaper' });
    expect(disabledNext.className).toContain('is-disabled');
    expect(disabledNext.getAttribute('aria-disabled')).toBe('true');
    await clickItem('Next wallpaper');
    expect(playbackNext).not.toHaveBeenCalled();
    // A disabled click is a no-op: the menu stays open for a real choice.
    expect(screen.getByRole('menu')).toBeTruthy();
    await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' }); });

    // 'none' selected: also cannot rotate.
    seed([{ ...photo1, activeSource: { kind: 'none' } }]);
    await openMenu();
    expect(screen.getByRole('menuitem', { name: 'Next wallpaper' }).className).toContain('is-disabled');
    await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' }); });

    // paused aggregation: only SOME paused -> still "Pause all"; ALL paused
    // -> "Resume all" wired to setPlaybackPaused(false).
    setPlaybackPaused.mockClear();
    seed([{ ...photo1, userPaused: true }, workshop2]);
    await openMenu();
    expect(screen.getByRole('menuitem', { name: 'Pause all' })).toBeTruthy();
    await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' }); });
    seed([{ ...photo1, userPaused: true }, { ...workshop2, userPaused: true }]);
    await openMenu();
    expect(screen.getByRole('menuitem', { name: 'Resume all' })).toBeTruthy();
    await clickItem('Resume all');
    expect(setPlaybackPaused).toHaveBeenCalledWith(false);

    // No valid selection: falls back to the first monitor for kind + wiring.
    playbackNext.mockClear();
    seed([photo1, workshop2], 'M-missing');
    await openMenu();
    expect(screen.getByRole('menuitem', { name: 'Next wallpaper' }).className).not.toContain('is-disabled');
    await clickItem('Next wallpaper');
    expect(playbackNext).toHaveBeenCalledWith('M1');
  });

  it('enables Cut/Copy only with a selection and Select all really selects', () => {
    const input = document.createElement('input');
    input.value = 'hello';
    document.body.appendChild(input);
    input.focus();
    input.setSelectionRange(0, 0);
    const collapsed = contextMenuItems(input, actions());
    expect(collapsed.find((i) => i.label === 'Cut')?.disabled).toBe(true);
    expect(collapsed.find((i) => i.label === 'Copy')?.disabled).toBe(true);
    input.setSelectionRange(1, 3);
    const selected = contextMenuItems(input, actions());
    expect(selected.find((i) => i.label === 'Cut')?.disabled).toBeFalsy();
    expect(selected.find((i) => i.label === 'Copy')?.disabled).toBeFalsy();
    selected.find((i) => i.label === 'Select all')!.run();
    expect([input.selectionStart, input.selectionEnd]).toEqual([0, 5]);
    input.remove();
  });

  it('replaces the browser menu and runs the chosen entry', async () => {
    const openSettings = vi.fn();
    render(<ContextMenu onOpenSettings={openSettings} />);
    const event = new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: 20, clientY: 20 });
    await act(async () => { document.body.dispatchEvent(event); });
    expect(event.defaultPrevented).toBe(true);
    await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Settings' })); });
    expect(openSettings).toHaveBeenCalled();
    expect(screen.queryByRole('menu')).toBeNull();
  });

  it('clamps near-edge opens inside the window (right/bottom edges pull back, left/top floor at 4px)', async () => {
    render(<ContextMenu onOpenSettings={() => {}} />);
    const openAt = async (x: number, y: number) => {
      await act(async () => {
        document.body.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: x, clientY: y }));
      });
      return screen.getByRole('menu');
    };
    const close = async () => { await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' }); }); };
    // Beyond the right/bottom clamp (jsdom rect is 0-sized, so the clamp
    // is innerWidth-4 / innerHeight-4): the menu pulls back inside.
    let menu = await openAt(window.innerWidth + 50, window.innerHeight + 50);
    expect(menu.style.left).toBe(`${window.innerWidth - 4}px`);
    expect(menu.style.top).toBe(`${window.innerHeight - 4}px`);
    await close();
    // At the very corner (0,0): floored at 4px, never off-window negative.
    menu = await openAt(0, 0);
    expect(menu.style.left).toBe('4px');
    expect(menu.style.top).toBe('4px');
    await close();
    // Interior point passes through untouched.
    menu = await openAt(100, 80);
    expect(menu.style.left).toBe('100px');
    expect(menu.style.top).toBe('80px');
    await close();
    // NON-ZERO menu rect: the clamp subtracts the MEASURED rect, not a
    // zero-rect assumption — a 120x80 menu opened past the corner lands at
    // exactly innerWidth-rect.width-4 / innerHeight-rect.height-4 (a
    // width-blind clamp would land at innerWidth-4 and overflow).
    const rectSpy = vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockImplementation(() => ({
      x: 0, y: 0, left: 0, top: 0, right: 120, bottom: 80, width: 120, height: 80,
      toJSON: () => ({}),
    }) as DOMRect);
    try {
      menu = await openAt(window.innerWidth + 50, window.innerHeight + 50);
      expect(menu.style.left).toBe(`${window.innerWidth - 120 - 4}px`);
      expect(menu.style.top).toBe(`${window.innerHeight - 80 - 4}px`);
      await close();
      // Just inside the measured clamp passes through untouched.
      menu = await openAt(window.innerWidth - 120 - 4, window.innerHeight - 80 - 4);
      expect(menu.style.left).toBe(`${window.innerWidth - 120 - 4}px`);
      expect(menu.style.top).toBe(`${window.innerHeight - 80 - 4}px`);
      await close();
    } finally {
      rectSpy.mockRestore();
    }
  });

  it('moves with ArrowDown/ArrowUp/Home/End wrapping past disabled items, focuses on open, and runs with Enter/Space', async () => {
    const openSettings = vi.fn();
    render(<ContextMenu onOpenSettings={openSettings} />);
    await act(async () => { fireEvent.contextMenu(document.body); });
    const menu = screen.getByRole('menu');
    // Opening the menu moves focus to the menu list itself.
    expect(document.activeElement).toBe(menu);
    const highlighted = () => screen.getAllByRole('menuitem').find((i) => i.className.includes('is-highlighted'))?.textContent;
    // aria-activedescendant points at the highlighted item's id on every move
    // (and is absent before the first move): screen readers announce the
    // highlighted entry from this linkage, not from the visual class alone.
    const activeDescendant = () => screen.getByRole('menu').getAttribute('aria-activedescendant');
    const highlightedId = () => screen.getAllByRole('menuitem').find((i) => i.className.includes('is-highlighted'))?.id;
    expect(activeDescendant()).toBeNull();
    // FRESH menu (no highlight yet): Enter/Space must be harmless no-ops —
    // no crash, nothing runs, and the menu stays open for a real choice.
    await act(async () => { fireEvent.keyDown(menu, { key: 'Enter' }); });
    expect(screen.getByRole('menu')).toBeTruthy();
    expect(openSettings).not.toHaveBeenCalled();
    await act(async () => { fireEvent.keyDown(menu, { key: ' ' }); });
    expect(screen.getByRole('menu')).toBeTruthy();
    expect(openSettings).not.toHaveBeenCalled();
    expect(activeDescendant()).toBeNull();
    // No display in the store here, so Next is disabled and must be skipped.
    await act(async () => { fireEvent.keyDown(menu, { key: 'ArrowDown' }); });
    expect(screen.getByRole('menuitem', { name: 'Pause all' }).className).toContain('is-highlighted');
    expect(screen.getByRole('menuitem', { name: 'Next wallpaper' }).className).not.toContain('is-highlighted');
    expect(activeDescendant()).toBe(highlightedId());
    expect(activeDescendant()).toBe(screen.getByRole('menuitem', { name: 'Pause all' }).id);
    await act(async () => { fireEvent.keyDown(menu, { key: 'ArrowDown' }); });
    expect(highlighted()).toContain('Settings');
    expect(activeDescendant()).toBe(highlightedId());
    // Past the last item wraps to the first enabled one (skipping disabled
    // Next at the wrap point), and ArrowUp wraps back the same way.
    await act(async () => { fireEvent.keyDown(menu, { key: 'ArrowDown' }); });
    expect(highlighted()).toContain('Pause all');
    await act(async () => { fireEvent.keyDown(menu, { key: 'ArrowUp' }); });
    expect(highlighted()).toContain('Settings');
    await act(async () => { fireEvent.keyDown(menu, { key: 'Home' }); });
    expect(highlighted()).toContain('Pause all');
    await act(async () => { fireEvent.keyDown(menu, { key: 'End' }); });
    expect(highlighted()).toContain('Settings');
    expect(activeDescendant()).toBe(highlightedId());
    await act(async () => { fireEvent.keyDown(menu, { key: 'Enter' }); });
    expect(openSettings).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole('menu')).toBeNull();
    // Reopen: ArrowUp from no highlight lands on the last enabled item, and
    // Space runs it just like Enter.
    await act(async () => { fireEvent.contextMenu(document.body); });
    expect(document.activeElement).toBe(screen.getByRole('menu'));
    await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'ArrowUp' }); });
    expect(highlighted()).toContain('Settings');
    await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: ' ' }); });
    expect(openSettings).toHaveBeenCalledTimes(2);
    expect(screen.queryByRole('menu')).toBeNull();
  });

  it('Enter and Space restore focus to the opener that opened the menu', async () => {
    const openSettings = vi.fn();
    const opener = document.createElement('button');
    opener.textContent = 'opener';
    document.body.appendChild(opener);
    opener.focus();
    render(<ContextMenu onOpenSettings={openSettings} />);
    try {
      // Enter path: highlight Settings, run it, focus returns to the opener.
      await act(async () => { fireEvent.contextMenu(opener); });
      expect(document.activeElement).toBe(screen.getByRole('menu'));
      await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'End' }); });
      await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'Enter' }); });
      expect(openSettings).toHaveBeenCalledTimes(1);
      expect(screen.queryByRole('menu')).toBeNull();
      expect(document.activeElement).toBe(opener);
      // Space path: same restoration.
      await act(async () => { fireEvent.contextMenu(opener); });
      await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'End' }); });
      await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: ' ' }); });
      expect(openSettings).toHaveBeenCalledTimes(2);
      expect(screen.queryByRole('menu')).toBeNull();
      expect(document.activeElement).toBe(opener);
    } finally {
      opener.remove();
    }
  });

  it('mouseEnter highlights a non-disabled item (and clears on a disabled one); mouse-click activation restores opener focus', async () => {
    const openSettings = vi.fn();
    const opener = document.createElement('button');
    opener.textContent = 'opener';
    document.body.appendChild(opener);
    opener.focus();
    render(<ContextMenu onOpenSettings={openSettings} />);
    try {
      await act(async () => { fireEvent.contextMenu(opener); });
      expect(document.activeElement).toBe(screen.getByRole('menu'));
      const highlightedText = () => screen.getAllByRole('menuitem').find((i) => i.className.includes('is-highlighted'))?.textContent;
      // Mouse-entering Pause all highlights it and links aria-activedescendant.
      // (mouseOver is how React synthesizes onMouseEnter from real pointer
      // events; fireEvent.mouseEnter alone never reaches the handler.)
      await act(async () => { fireEvent.mouseOver(screen.getByRole('menuitem', { name: 'Pause all' })); });
      expect(highlightedText()).toContain('Pause all');
      expect(screen.getByRole('menu').getAttribute('aria-activedescendant'))
        .toBe(screen.getByRole('menuitem', { name: 'Pause all' }).id);
      // Entering the disabled Next item clears the highlight (no descendant).
      const nextItem = screen.getByRole('menuitem', { name: 'Next wallpaper' });
      expect(nextItem.getAttribute('aria-disabled')).toBe('true');
      await act(async () => { fireEvent.mouseOver(nextItem); });
      expect(highlightedText()).toBeUndefined();
      expect(screen.getByRole('menu').getAttribute('aria-activedescendant')).toBeNull();
      // Mouse-click activation (not just Enter/Space) runs and restores focus
      // to the opener, exactly like the keyboard paths.
      await act(async () => { fireEvent.mouseOver(screen.getByRole('menuitem', { name: 'Settings' })); });
      expect(highlightedText()).toContain('Settings');
      await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Settings' })); });
      expect(openSettings).toHaveBeenCalledTimes(1);
      expect(screen.queryByRole('menu')).toBeNull();
      expect(document.activeElement).toBe(opener);
    } finally {
      opener.remove();
    }
  });

  it('right-click restore targets the CLICKED opener even when it never had focus (WKWebView-style target-only)', async () => {
    const openSettings = vi.fn();
    const opener = document.createElement('button');
    opener.textContent = 'opener';
    const other = document.createElement('button');
    other.textContent = 'other';
    document.body.append(opener, other);
    // The opener is deliberately NOT focused (a WKWebView right-click does
    // not focus its target first): focus sits on an unrelated control. The
    // restore target must come from the event target, not activeElement.
    other.focus();
    expect(document.activeElement).toBe(other);
    render(<ContextMenu onOpenSettings={openSettings} />);
    try {
      await act(async () => { fireEvent.contextMenu(opener); });
      expect(document.activeElement).toBe(screen.getByRole('menu'));
      // Keyboard path: Escape restores to the clicked opener, not `other`.
      await act(async () => { fireEvent.keyDown(document.activeElement!, { key: 'Escape' }); });
      expect(screen.queryByRole('menu')).toBeNull();
      expect(document.activeElement).toBe(opener);
      // Mouse path: same target-only restore on item activation.
      other.focus();
      await act(async () => { fireEvent.contextMenu(opener); });
      await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Settings' })); });
      expect(openSettings).toHaveBeenCalledTimes(1);
      expect(document.activeElement).toBe(opener);
    } finally {
      opener.remove();
      other.remove();
    }
  });

  it('right-clicking the OPEN menu itself keeps the original opener as the focus-restore target (inOwnMenu guard)', async () => {
    const opener = document.createElement('button');
    opener.textContent = 'opener';
    document.body.appendChild(opener);
    render(<ContextMenu onOpenSettings={vi.fn()} />);
    try {
      await act(async () => { fireEvent.contextMenu(opener); });
      const menu = screen.getByRole('menu');
      expect(menu).toBeTruthy();
      // Right-click ON the open menu itself: the menu <ul> is the nearest
      // [tabindex] ancestor of the target. Without the inOwnMenu guard the
      // menu subtree would be captured as the opener and Escape would try
      // to restore focus into the unmounting menu (focus lost to <body>).
      await act(async () => { fireEvent.contextMenu(menu); });
      expect(screen.getByRole('menu')).toBeTruthy();
      await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' }); });
      expect(screen.queryByRole('menu')).toBeNull();
      // Focus restored to the ORIGINAL opener, proving openerRef was kept.
      expect(document.activeElement).toBe(opener);
    } finally {
      opener.remove();
    }
  });

  it('blocks clicks on disabled items via the run() guard (menu stays open, nothing runs)', async () => {
    const openSettings = vi.fn();
    render(<ContextMenu onOpenSettings={openSettings} />);
    await act(async () => { fireEvent.contextMenu(document.body); });
    const nextItem = screen.getByRole('menuitem', { name: 'Next wallpaper' });
    expect(nextItem.getAttribute('aria-disabled')).toBe('true');
    await act(async () => { fireEvent.click(nextItem); });
    expect(screen.getByRole('menu')).toBeTruthy();
    expect(openSettings).not.toHaveBeenCalled();
    await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' }); });
    expect(screen.queryByRole('menu')).toBeNull();

    // Same guard on a password field's disabled Cut entry.
    const exec = vi.fn(() => true);
    Object.defineProperty(document, 'execCommand', { configurable: true, value: exec });
    const pw = document.createElement('input');
    pw.type = 'password';
    pw.value = 'secret';
    document.body.appendChild(pw);
    pw.focus();
    pw.setSelectionRange(0, 3);
    try {
      await act(async () => { fireEvent.contextMenu(pw); });
      const cutItem = screen.getByRole('menuitem', { name: 'Cut' });
      expect(cutItem.getAttribute('aria-disabled')).toBe('true');
      await act(async () => { fireEvent.click(cutItem); });
      expect(screen.getByRole('menu')).toBeTruthy();
      expect(exec).not.toHaveBeenCalledWith('cut');
    } finally {
      delete (document as unknown as Record<string, unknown>).execCommand;
      pw.remove();
    }
  });

  it('outside pointerdown and window blur dismiss plainly (no restore); scroll and resize dismiss via closeAndRestore; inside pointerdown does not', async () => {
    const openSettings = vi.fn();
    const opener = document.createElement('button');
    opener.textContent = 'opener';
    const outside = document.createElement('button');
    outside.textContent = 'outside';
    document.body.append(opener, outside);
    opener.focus();
    render(<ContextMenu onOpenSettings={openSettings} />);
    try {
      // Inside pointerdown (on the menu list itself) does NOT dismiss: the
      // contains() guard keeps the menu for the ensuing click/hover.
      await act(async () => { fireEvent.contextMenu(opener); });
      const menu = screen.getByRole('menu');
      await act(async () => { fireEvent.pointerDown(menu); });
      expect(screen.getByRole('menu')).toBeTruthy();
      // Inside pointerdown on a menuitem DESCENDANT (the label span/icon
      // inside an item, not the item or the menu itself) also must not
      // dismiss: a real press aimed at an item lands on its descendant,
      // and an identity/top-level-only guard would close the menu before
      // the click could run the item.
      const firstItem = screen.getAllByRole('menuitem')[0];
      const descendant = firstItem.querySelector('*');
      expect(descendant, 'menuitem should render a descendant element').toBeTruthy();
      await act(async () => { fireEvent.pointerDown(descendant!); });
      expect(screen.getByRole('menu')).toBeTruthy();
      // Outside pointerdown (capture listener): plain close — menu gone,
      // no item ran, and focus is NOT restored to the opener (that is
      // closeAndRestore's Escape/Tab/activation behaviour, not this path).
      await act(async () => { fireEvent.pointerDown(outside); });
      expect(screen.queryByRole('menu')).toBeNull();
      expect(openSettings).not.toHaveBeenCalled();
      expect(document.activeElement).not.toBe(opener);
      // Scroll anywhere (document capture listener): dismisses, no restore.
      await act(async () => { fireEvent.contextMenu(opener); });
      expect(screen.getByRole('menu')).toBeTruthy();
      await act(async () => { fireEvent.scroll(document.body); });
      expect(screen.queryByRole('menu')).toBeNull();
      expect(openSettings).not.toHaveBeenCalled();
      expect(document.activeElement).toBe(opener);
      // Window blur (window loses focus): dismisses, no restore.
      await act(async () => { fireEvent.contextMenu(opener); });
      expect(screen.getByRole('menu')).toBeTruthy();
      await act(async () => { window.dispatchEvent(new Event('blur')); });
      expect(screen.queryByRole('menu')).toBeNull();
      expect(openSettings).not.toHaveBeenCalled();
      expect(document.activeElement).not.toBe(opener);
      // Window resize: the menu's anchor geometry is stale, so it dismisses
      // via closeAndRestore (focus returns to the opener, nothing runs).
      await act(async () => { fireEvent.contextMenu(opener); });
      expect(screen.getByRole('menu')).toBeTruthy();
      await act(async () => { window.dispatchEvent(new Event('resize')); });
      expect(screen.queryByRole('menu')).toBeNull();
      expect(openSettings).not.toHaveBeenCalled();
      expect(document.activeElement).toBe(opener);
    } finally {
      opener.remove();
      outside.remove();
    }
  });

  it('a click on a menuitem DESCENDANT (label span / icon) activates the item and restores focus to the opener', async () => {
    const openSettings = vi.fn();
    const opener = document.createElement('button');
    opener.textContent = 'opener';
    document.body.appendChild(opener);
    opener.focus();
    render(<ContextMenu onOpenSettings={openSettings} />);
    try {
      await act(async () => { fireEvent.contextMenu(opener); });
      const settingsItem = screen.getByRole('menuitem', { name: 'Settings' });
      // A real press lands on the label span (or the svg icon inside it),
      // never the <li> itself: the bubbled click must run the item.
      const span = settingsItem.querySelector('.context-menu-label')!;
      expect(span).toBeTruthy();
      expect(span).not.toBe(settingsItem);
      await act(async () => { fireEvent.click(span); });
      expect(openSettings).toHaveBeenCalledTimes(1);
      expect(screen.queryByRole('menu')).toBeNull();
      expect(document.activeElement).toBe(opener);
      // The icon descendant likewise: reopen and click the svg inside the span.
      await act(async () => { fireEvent.contextMenu(opener); });
      const icon = screen.getByRole('menuitem', { name: 'Settings' }).querySelector('svg')!;
      expect(icon).toBeTruthy();
      await act(async () => { fireEvent.click(icon); });
      expect(openSettings).toHaveBeenCalledTimes(2);
      expect(screen.queryByRole('menu')).toBeNull();
      expect(document.activeElement).toBe(opener);
    } finally {
      opener.remove();
    }
  });

  it('right-click dispatched on the opener INNER span or ICON restores focus to the opener button (closest [tabindex]/control walk)', async () => {
    const opener = document.createElement('button');
    const span = document.createElement('span');
    const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
    const path = document.createElementNS('http://www.w3.org/2000/svg', 'path');
    svg.appendChild(path);
    span.appendChild(svg);
    span.appendChild(document.createTextNode('opener'));
    opener.appendChild(span);
    const other = document.createElement('button');
    other.textContent = 'other';
    document.body.append(opener, other);
    render(<ContextMenu onOpenSettings={vi.fn()} />);
    try {
      // Dispatch targets are the DESCENDANTS, not the button: opener
      // resolution must walk composedPath/closest() up to the button, or
      // Escape would try to restore focus to the (unfocusable) span/svg
      // and land on <body>.
      for (const target of [span, svg, path] as const) {
        other.focus();
        await act(async () => { fireEvent.contextMenu(target); });
        expect(screen.getByRole('menu'), target.nodeName).toBeTruthy();
        await act(async () => { fireEvent.keyDown(document.activeElement!, { key: 'Escape' }); });
        expect(screen.queryByRole('menu'), target.nodeName).toBeNull();
        expect(document.activeElement, target.nodeName).toBe(opener);
      }
      // The inOwnMenu twin at descendant depth: right-clicking the open
      // menu's item label span keeps the ORIGINAL opener (the span's
      // nearest [tabindex] ancestor is the menu <ul>, guarded), so Escape
      // still restores to the button, not into the unmounting menu.
      await act(async () => { fireEvent.contextMenu(opener); });
      const itemSpan = screen.getByRole('menuitem', { name: 'Settings' }).querySelector('.context-menu-label')!;
      expect(itemSpan).toBeTruthy();
      await act(async () => { fireEvent.contextMenu(itemSpan); });
      expect(screen.getByRole('menu')).toBeTruthy();
      await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' }); });
      expect(document.activeElement).toBe(opener);
    } finally {
      opener.remove();
      other.remove();
    }
  });

  it('closes with Escape', async () => {
    render(<ContextMenu onOpenSettings={() => {}} />);
    await act(async () => { fireEvent.contextMenu(document.body); });
    await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' }); });
    expect(screen.queryByRole('menu')).toBeNull();
    // Body right-click Escape RESTORE TARGET: with no button/[tabindex]
    // ancestor, the opener falls back to the element focused at open time
    // — Escape must restore THAT element (not strand focus on <body>,
    // and not guess some other control).
    const fallback = document.createElement('button');
    fallback.textContent = 'fallback opener';
    document.body.appendChild(fallback);
    try {
      fallback.focus();
      expect(document.activeElement).toBe(fallback);
      await act(async () => { fireEvent.contextMenu(document.body); });
      expect(document.activeElement).toBe(screen.getByRole('menu'));
      await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' }); });
      expect(screen.queryByRole('menu')).toBeNull();
      expect(document.activeElement).toBe(fallback);
    } finally {
      fallback.remove();
    }
  });

  it('Escape layer competition via the REAL escape stack: two newer layers own Escape until both pop, then Escape closes and restores focus', async () => {
    const opener = document.createElement('button');
    opener.textContent = 'opener';
    document.body.appendChild(opener);
    opener.focus();
    render(<ContextMenu onOpenSettings={() => {}} />);
    try {
      await act(async () => { fireEvent.contextMenu(opener); });
      expect(screen.getByRole('menu')).toBeTruthy();
      expect(document.activeElement).toBe(screen.getByRole('menu'));
      const layer1 = pushEscapeLayer();
      const layer2 = pushEscapeLayer();
      try {
        await act(async () => { fireEvent.keyDown(document.activeElement!, { key: 'Escape' }); });
        expect(screen.getByRole('menu'), 'top layer (layer2) owns Escape').toBeTruthy();
        popEscapeLayer(layer2);
        await act(async () => { fireEvent.keyDown(document.activeElement!, { key: 'Escape' }); });
        expect(screen.getByRole('menu'), 'layer1 still on top').toBeTruthy();
        expect(document.activeElement).toBe(screen.getByRole('menu'));
        popEscapeLayer(layer1);
        await act(async () => { fireEvent.keyDown(document.activeElement!, { key: 'Escape' }); });
        expect(screen.queryByRole('menu'), 'menu top again: Escape closes it').toBeNull();
        expect(document.activeElement).toBe(opener);
      } finally {
        popEscapeLayer(layer2);
        popEscapeLayer(layer1);
      }
    } finally {
      opener.remove();
    }
  });

  it('Tab under a NEWER escape layer does not close or restore focus until the layers pop (Tab is layer-gated like Escape)', async () => {
    const opener = document.createElement('button');
    opener.textContent = 'opener';
    document.body.appendChild(opener);
    opener.focus();
    render(<ContextMenu onOpenSettings={() => {}} />);
    try {
      await act(async () => { fireEvent.contextMenu(opener); });
      expect(screen.getByRole('menu')).toBeTruthy();
      expect(document.activeElement).toBe(screen.getByRole('menu'));
      const layer1 = pushEscapeLayer();
      const layer2 = pushEscapeLayer();
      try {
        // Tab with two newer layers on top: the menu must stand down
        // entirely — no close, no preventDefault-steal of the Tab, and
        // focus stays in the menu (not restored to the opener beneath
        // the newer layer).
        await act(async () => { fireEvent.keyDown(document.activeElement!, { key: 'Tab' }); });
        expect(screen.getByRole('menu'), 'top layer (layer2) owns Tab').toBeTruthy();
        expect(document.activeElement, 'focus not restored under layer2').toBe(screen.getByRole('menu'));
        popEscapeLayer(layer2);
        await act(async () => { fireEvent.keyDown(document.activeElement!, { key: 'Tab' }); });
        expect(screen.getByRole('menu'), 'layer1 still owns Tab').toBeTruthy();
        expect(document.activeElement, 'focus not restored under layer1').toBe(screen.getByRole('menu'));
        popEscapeLayer(layer1);
        await act(async () => { fireEvent.keyDown(document.activeElement!, { key: 'Tab' }); });
        expect(screen.queryByRole('menu'), 'menu top again: Tab closes it').toBeNull();
        expect(document.activeElement).toBe(opener);
      } finally {
        popEscapeLayer(layer2);
        popEscapeLayer(layer1);
      }
    } finally {
      opener.remove();
    }
  });

  it('STABLE layer leg: an in-menu right-click reposition must not re-push the menu layer above a newer layer (Escape still closes the newer layer, not the menu)', async () => {
    // The menu's escape layer is keyed on the open INSTANCE, not the
    // menu object: an in-menu right-click replaces the menu object
    // (reposition only). If that re-push happened, the menu would jump
    // above a newer layer pushed meanwhile and Escape would close the
    // menu out from under it. Pin: open menu → push newer layer →
    // right-click inside the menu (assert the reposition landed) →
    // Escape closes NEITHER visually (newer layer owns it; menu stays,
    // focus un-restored) → pop newer → Escape closes + restores.
    const opener = document.createElement('button');
    opener.textContent = 'opener';
    document.body.appendChild(opener);
    opener.focus();
    render(<ContextMenu onOpenSettings={() => {}} />);
    try {
      await act(async () => { fireEvent.contextMenu(opener, { clientX: 10, clientY: 10 }); });
      const menuEl = screen.getByRole('menu');
      expect(menuEl).toBeTruthy();
      expect(document.activeElement).toBe(opener);
      const newer = pushEscapeLayer();
      try {
        // Right-click INSIDE the open menu: reposition only (same
        // instance/items), proven by the clamped style landing.
        await act(async () => { fireEvent.contextMenu(menuEl, { clientX: 120, clientY: 80 }); });
        expect(screen.getByRole('menu')).toBeTruthy();
        expect(screen.getByRole('menu').style.left).toBe('120px');
        expect(screen.getByRole('menu').style.top).toBe('80px');
        // Escape belongs to the newer layer: the menu must NOT close
        // and focus must NOT be restored underneath it.
        await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' }); });
        expect(screen.getByRole('menu'), 'newer layer owns Escape after reposition').toBeTruthy();
        expect(document.activeElement).toBe(opener);
      } finally {
        popEscapeLayer(newer);
      }
      await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' }); });
      expect(screen.queryByRole('menu'), 'menu top again: Escape closes it').toBeNull();
      expect(document.activeElement).toBe(opener);
    } finally {
      opener.remove();
    }
  });

  it('GATED KEYS leg: Arrow/Home/End/Enter/Space navigation+activation stand down under a newer layer (highlight frozen, nothing runs)', async () => {
    // The menu's React keydown handler is layer-gated for EVERY key it
    // acts on, not just Escape/Tab (which the window-capture handler
    // covers): under a newer layer, Arrow/Home/End must not move the
    // highlight and Enter/Space must not run the highlighted item
    // (closing/restoring focus underneath the newer layer). Highlight
    // is set BEFORE the newer layer pushes so a missing gate is
    // observable as a highlight move / an item run.
    const onOpenSettings = vi.fn();
    const opener = document.createElement('button');
    opener.textContent = 'opener';
    document.body.appendChild(opener);
    opener.focus();
    render(<ContextMenu onOpenSettings={onOpenSettings} />);
    try {
      await act(async () => { fireEvent.contextMenu(opener); });
      const menuEl = screen.getByRole('menu');
      const descendant = () => menuEl.getAttribute('aria-activedescendant');
      // Set a highlight while the menu IS top (End → last enabled item).
      await act(async () => { fireEvent.keyDown(menuEl, { key: 'End' }); });
      const highlighted = descendant();
      expect(highlighted).toBeTruthy();
      const newer = pushEscapeLayer();
      try {
        for (const key of ['ArrowDown', 'ArrowUp', 'Home', 'End']) {
          await act(async () => { fireEvent.keyDown(menuEl, { key }); });
          expect(descendant(), `${key} under newer layer`).toBe(highlighted);
          expect(screen.getByRole('menu'), `${key} under newer layer`).toBeTruthy();
        }
        await act(async () => { fireEvent.keyDown(menuEl, { key: 'Enter' }); });
        expect(screen.getByRole('menu'), 'Enter under newer layer runs nothing').toBeTruthy();
        expect(onOpenSettings).not.toHaveBeenCalled();
        await act(async () => { fireEvent.keyDown(menuEl, { key: ' ' }); });
        expect(screen.getByRole('menu'), 'Space under newer layer runs nothing').toBeTruthy();
        expect(onOpenSettings).not.toHaveBeenCalled();
        expect(descendant()).toBe(highlighted);
        expect(document.activeElement).toBe(menuEl);
      } finally {
        popEscapeLayer(newer);
      }
      // Gate released: navigation moves again (Home → first enabled,
      // distinguishable from the End highlight as long as ≥2 enabled).
      await act(async () => { fireEvent.keyDown(menuEl, { key: 'Home' }); });
      expect(descendant()).not.toBe(highlighted);
      await act(async () => { fireEvent.keyDown(menuEl, { key: 'Escape' }); });
      expect(screen.queryByRole('menu')).toBeNull();
      expect(document.activeElement).toBe(opener);
    } finally {
      opener.remove();
    }
  });

  it('round-44 #95: top-layer MOUSE-CLICK gate — a click on a menu item under a newer escape layer neither runs the item nor closes/restores; after the layer pops the same click runs and closes', async () => {
    // Keyboard paths gate at their call sites (legs above); the CLICK
    // path gates inside activateMenuItem. Pin the mouse twin: seed the
    // newer layer, click 'Settings' with the mouse (button 0) — the
    // item must not run, the menu must stay OPEN, and focus must NOT
    // be restored to the opener underneath the newer layer.
    const onOpenSettings = vi.fn();
    const opener = document.createElement('button');
    opener.textContent = 'opener';
    document.body.appendChild(opener);
    opener.focus();
    render(<ContextMenu onOpenSettings={onOpenSettings} />);
    try {
      await act(async () => { fireEvent.contextMenu(opener); });
      const menuEl = screen.getByRole('menu');
      expect(document.activeElement).toBe(menuEl);
      const newer = pushEscapeLayer();
      try {
        await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Settings' }), { button: 0 }); });
        expect(onOpenSettings, 'click under newer layer runs nothing').not.toHaveBeenCalled();
        expect(screen.getByRole('menu'), 'menu stays open under the newer layer').toBeTruthy();
        expect(document.activeElement, 'focus not restored under the newer layer').toBe(menuEl);
      } finally {
        popEscapeLayer(newer);
      }
      // Gate released: the same mouse click now runs the item and
      // closes the menu (restoring focus to the opener).
      await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Settings' }), { button: 0 }); });
      expect(onOpenSettings).toHaveBeenCalledTimes(1);
      expect(screen.queryByRole('menu')).toBeNull();
      expect(document.activeElement).toBe(opener);
    } finally {
      opener.remove();
    }
  });

  it('Escape at window capture beats a modal competitor and restores focus to the opener; Tab closes the same way', async () => {
    const opener = document.createElement('button');
    opener.textContent = 'opener';
    document.body.appendChild(opener);
    opener.focus();
    const competitor = vi.fn((e: KeyboardEvent) => { e.stopPropagation(); });
    render(<ContextMenu onOpenSettings={() => {}} />);
    await act(async () => { fireEvent.contextMenu(opener); });
    expect(screen.getByRole('menu')).toBeTruthy();
    // A modal-style document-capture handler competing for Escape: the
    // context menu's window-capture handler must run first and stop the
    // event, so the competitor never sees it.
    document.addEventListener('keydown', competitor, true);
    try {
      await act(async () => { fireEvent.keyDown(document.activeElement!, { key: 'Escape' }); });
      expect(screen.queryByRole('menu')).toBeNull();
      expect(competitor).not.toHaveBeenCalled();
      expect(document.activeElement).toBe(opener);
      // Tab is also handled at window capture (closes + restores focus);
      // unlike Escape it does not stop propagation, so the competitor may
      // also see it — the menu-close/focus-restore is the pinned behaviour.
      await act(async () => { fireEvent.contextMenu(opener); });
      expect(screen.getByRole('menu')).toBeTruthy();
      await act(async () => { fireEvent.keyDown(document.activeElement!, { key: 'Tab' }); });
      expect(screen.queryByRole('menu')).toBeNull();
      expect(document.activeElement).toBe(opener);
    } finally {
      document.removeEventListener('keydown', competitor, true);
      opener.remove();
    }
  });

  it('offers Copy for a non-field selection and runs it', async () => {
    const div = document.createElement('div');
    div.textContent = 'hello selection';
    document.body.appendChild(div);
    const range = document.createRange();
    range.selectNodeContents(div);
    window.getSelection()?.removeAllRanges();
    window.getSelection()?.addRange(range);
    const writeText = vi.fn(async () => {});
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText, readText: vi.fn(async () => '') } });
    try {
      const items = contextMenuItems(div, actions());
      expect(items.map((i) => i.label)).toEqual(['Copy', 'Next wallpaper', 'Pause all', 'Settings']);
      await items[0].run();
      expect(writeText).toHaveBeenCalledWith('hello selection');
    } finally {
      window.getSelection()?.removeAllRanges();
      div.remove();
    }
  });

  it('clipboard FAILURE paths: readText reject toasts, missing/rejecting writeText toasts on copy, empty paste is a no-op, throwing execCommand still inserts via fallback', async () => {
    const byLabel = (items: ReturnType<typeof contextMenuItems>, label: string) => items.find((i) => i.label === label)!;
    const restoreClipboard = () => {
      // Restore a benign stub so no later test inherits a rejecting or
      // blown-away clipboard mock.
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => '') } });
    };
    const toasts = () => useFeedback.getState().toasts;
    try {
      // 1) Paste: readText REJECTS → 'Could not paste' toast, value intact.
      useFeedback.setState({ toasts: [] });
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => { throw new Error('clipboard denied'); }) } });
      const field1 = document.createElement('input');
      field1.value = 'hello';
      document.body.appendChild(field1);
      try {
        field1.focus();
        field1.setSelectionRange(1, 3);
        await byLabel(contextMenuItems(field1, actions()), 'Paste').run();
        expect(toasts()).toEqual([expect.objectContaining({ tone: 'error', message: expect.stringContaining('Could not paste') })]);
        expect(toasts()[0].message).toContain('clipboard denied');
        expect(field1.value).toBe('hello');
      } finally { field1.remove(); }

      // 2) Copy (non-field selection): navigator.clipboard UNDEFINED →
      // 'Could not copy: Clipboard is unavailable' (no synchronous throw).
      useFeedback.setState({ toasts: [] });
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: undefined });
      const div = document.createElement('div');
      div.textContent = 'hello selection';
      document.body.appendChild(div);
      const range = document.createRange();
      range.selectNodeContents(div);
      window.getSelection()?.removeAllRanges();
      window.getSelection()?.addRange(range);
      try {
        await byLabel(contextMenuItems(div, actions()), 'Copy').run();
        expect(toasts()).toEqual([expect.objectContaining({ tone: 'error', message: expect.stringContaining('Could not copy') })]);
        expect(toasts()[0].message).toContain('Clipboard is unavailable');
      } finally {
        window.getSelection()?.removeAllRanges();
        div.remove();
      }

      // 2b) Paste: navigator.clipboard UNDEFINED → clean 'Could not
      // paste: Clipboard is unavailable' toast (the readText typeof
      // guard throws into the SAME catch — no synchronous escape, the
      // value and selection intact).
      useFeedback.setState({ toasts: [] });
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: undefined });
      const fieldP = document.createElement('input');
      fieldP.value = 'hello';
      document.body.appendChild(fieldP);
      try {
        fieldP.focus();
        fieldP.setSelectionRange(1, 3);
        await byLabel(contextMenuItems(fieldP, actions()), 'Paste').run();
        expect(toasts()).toEqual([expect.objectContaining({ tone: 'error', message: expect.stringContaining('Could not paste') })]);
        expect(toasts()[0].message).toContain('Clipboard is unavailable');
        expect(fieldP.value).toBe('hello');
        expect(fieldP.selectionStart).toBe(1);
        expect(fieldP.selectionEnd).toBe(3);
      } finally { fieldP.remove(); }

      // 3) Copy: writeText REJECTS → 'Could not copy' toast with the error.
      useFeedback.setState({ toasts: [] });
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => { throw new Error('write denied'); }), readText: vi.fn(async () => '') } });
      const div2 = document.createElement('div');
      div2.textContent = 'copy me';
      document.body.appendChild(div2);
      const range2 = document.createRange();
      range2.selectNodeContents(div2);
      window.getSelection()?.removeAllRanges();
      window.getSelection()?.addRange(range2);
      try {
        await byLabel(contextMenuItems(div2, actions()), 'Copy').run();
        expect(toasts()).toEqual([expect.objectContaining({ tone: 'error', message: expect.stringContaining('Could not copy') })]);
        expect(toasts()[0].message).toContain('write denied');
      } finally {
        window.getSelection()?.removeAllRanges();
        div2.remove();
      }

      // 4) Paste with an EMPTY clipboard: exact no-op — the current
      // selection is NOT deleted (insertText('') would have removed it)
      // and execCommand is never called.
      useFeedback.setState({ toasts: [] });
      const exec = vi.fn(() => true);
      Object.defineProperty(document, 'execCommand', { configurable: true, value: exec });
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => '') } });
      const field2 = document.createElement('input');
      field2.value = 'hello';
      document.body.appendChild(field2);
      try {
        field2.focus();
        field2.setSelectionRange(1, 3);
        await byLabel(contextMenuItems(field2, actions()), 'Paste').run();
        expect(field2.value).toBe('hello');
        expect(field2.selectionStart).toBe(1);
        expect(field2.selectionEnd).toBe(3);
        expect(exec).not.toHaveBeenCalled();
        expect(toasts()).toEqual([]);
      } finally { field2.remove(); }

      // 5) execCommand THROWS (not just returns false): insertText catches
      // and the setRangeText fallback still inserts + fires input.
      useFeedback.setState({ toasts: [] });
      const throwingExec = vi.fn(() => { throw new Error('execCommand exploded'); });
      Object.defineProperty(document, 'execCommand', { configurable: true, value: throwingExec });
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => 'XYZ') } });
      const field3 = document.createElement('input');
      field3.value = 'hello';
      document.body.appendChild(field3);
      try {
        field3.focus();
        field3.setSelectionRange(1, 3);
        let inputEvents = 0;
        field3.addEventListener('input', () => { inputEvents += 1; });
        await byLabel(contextMenuItems(field3, actions()), 'Paste').run();
        expect(throwingExec).toHaveBeenCalledWith('insertText', false, 'XYZ');
        expect(field3.value).toBe('hXYZlo');
        expect(inputEvents).toBe(1);
        expect(toasts()).toEqual([]);
      } finally {
        field3.remove();
        delete (document as unknown as Record<string, unknown>).execCommand;
      }
    } finally {
      restoreClipboard();
      useFeedback.setState({ toasts: [] });
    }
  });

  it('field Cut/Copy clipboard FALLBACKS: execCommand false/throw falls back to writeText with the exact selection (cut deletes it); total failure toasts', async () => {
    // runFieldCommand (ContextMenu.tsx): execCommand result is checked;
    // false/throw falls back to navigator.clipboard.writeText(selection).
    // For Cut the fallback then insertText('') deletes the selection.
    // Only a TOTAL failure (exec + clipboard) toasts — and must not delete.
    const byLabel = (items: ReturnType<typeof contextMenuItems>, label: string) => items.find((i) => i.label === label)!;
    const makeField = (value = 'hello') => {
      const field = document.createElement('input');
      field.value = value;
      document.body.appendChild(field);
      field.focus();
      field.setSelectionRange(1, 3); // selects 'el'
      return field;
    };
    const restoreClipboard = () => {
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => '') } });
    };
    try {
      // (a) Copy, execCommand FALSE → writeText captures exactly 'el'.
      useFeedback.setState({ toasts: [] });
      const execFalseCopy = vi.fn(() => false);
      Object.defineProperty(document, 'execCommand', { configurable: true, value: execFalseCopy });
      const writeCopy = vi.fn(async () => {});
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: writeCopy, readText: vi.fn(async () => '') } });
      const fCopy = makeField();
      try {
        await byLabel(contextMenuItems(fCopy, actions()), 'Copy').run();
        expect(execFalseCopy).toHaveBeenCalledWith('copy');
        expect(writeCopy).toHaveBeenCalledTimes(1);
        expect(writeCopy).toHaveBeenCalledWith('el');
        expect(fCopy.value).toBe('hello'); // copy never modifies
        expect(useFeedback.getState().toasts).toEqual([]);
      } finally { fCopy.remove(); }

      // (b) Cut, execCommand FALSE → writeText captures 'el', then the
      // insertText('') fallback (exec 'insertText' also false) deletes
      // the selection via setRangeText and fires `input`.
      useFeedback.setState({ toasts: [] });
      const execFalseCut = vi.fn(() => false);
      Object.defineProperty(document, 'execCommand', { configurable: true, value: execFalseCut });
      const writeCut = vi.fn(async () => {});
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: writeCut, readText: vi.fn(async () => '') } });
      const fCut = makeField();
      try {
        let inputEvents = 0;
        fCut.addEventListener('input', () => { inputEvents += 1; });
        await byLabel(contextMenuItems(fCut, actions()), 'Cut').run();
        expect(execFalseCut).toHaveBeenCalledWith('cut');
        expect(writeCut).toHaveBeenCalledWith('el');
        expect(execFalseCut).toHaveBeenCalledWith('insertText', false, '');
        expect(fCut.value).toBe('hlo'); // 'el' deleted
        expect(inputEvents).toBe(1);
        expect(useFeedback.getState().toasts).toEqual([]);
      } finally { fCut.remove(); }

      // (c) execCommand THROWS → same fallback for both Copy and Cut.
      useFeedback.setState({ toasts: [] });
      const execThrow = vi.fn(() => { throw new Error('execCommand exploded'); });
      Object.defineProperty(document, 'execCommand', { configurable: true, value: execThrow });
      const writeThrow = vi.fn(async () => {});
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: writeThrow, readText: vi.fn(async () => '') } });
      const fThrowCopy = makeField();
      try {
        await byLabel(contextMenuItems(fThrowCopy, actions()), 'Copy').run();
        expect(writeThrow).toHaveBeenCalledWith('el');
        expect(fThrowCopy.value).toBe('hello');
      } finally { fThrowCopy.remove(); }
      const fThrowCut = makeField();
      try {
        await byLabel(contextMenuItems(fThrowCut, actions()), 'Cut').run();
        expect(writeThrow).toHaveBeenCalledWith('el');
        expect(fThrowCut.value).toBe('hlo'); // cut fallback still lands (insertText throw is caught internally)
        expect(useFeedback.getState().toasts).toEqual([]);
      } finally { fThrowCut.remove(); }

      // (d) TOTAL failure — exec FALSE + writeText REJECTS: Copy toasts
      // 'Could not copy' and leaves the value/selection intact.
      useFeedback.setState({ toasts: [] });
      Object.defineProperty(document, 'execCommand', { configurable: true, value: vi.fn(() => false) });
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => { throw new Error('write denied'); }), readText: vi.fn(async () => '') } });
      const fFailCopy = makeField();
      try {
        await byLabel(contextMenuItems(fFailCopy, actions()), 'Copy').run();
        expect(useFeedback.getState().toasts).toEqual([expect.objectContaining({ tone: 'error', message: expect.stringContaining('Could not copy') })]);
        expect(useFeedback.getState().toasts[0].message).toContain('write denied');
        expect(fFailCopy.value).toBe('hello');
      } finally { fFailCopy.remove(); }

      // (e) TOTAL failure for Cut toasts 'Could not cut' — and crucially
      // does NOT delete the selection (insertText only runs after a
      // successful writeText).
      useFeedback.setState({ toasts: [] });
      const fFailCut = makeField();
      try {
        await byLabel(contextMenuItems(fFailCut, actions()), 'Cut').run();
        expect(useFeedback.getState().toasts).toEqual([expect.objectContaining({ tone: 'error', message: expect.stringContaining('Could not cut') })]);
        expect(useFeedback.getState().toasts[0].message).toContain('write denied');
        expect(fFailCut.value).toBe('hello');
        expect(fFailCut.selectionStart).toBe(1);
        expect(fFailCut.selectionEnd).toBe(3);
      } finally { fFailCut.remove(); }
    } finally {
      delete (document as unknown as Record<string, unknown>).execCommand;
      restoreClipboard();
      useFeedback.setState({ toasts: [] });
    }
  });

  it('round-49 #95: execCommand NON-FUNCTION + strict-selection legs — a non-function execCommand falls back (typeof guard / caught call), and the selection-copy site (===true) treats a truthy 1 return as failure and toasts', async () => {
    const byLabel = (items: ReturnType<typeof contextMenuItems>, label: string) => items.find((i) => i.label === label)!;
    const makeField = (value = 'hello') => {
      const field = document.createElement('input');
      field.value = value;
      document.body.appendChild(field);
      field.focus();
      field.setSelectionRange(1, 3); // selects 'el'
      return field;
    };
    const restoreClipboard = () => {
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => '') } });
    };
    try {
      // B — field Copy, execCommand is a non-function string: the typeof
      // guard routes to the writeText fallback without throwing.
      {
        useFeedback.setState({ toasts: [] });
        Object.defineProperty(document, 'execCommand', { configurable: true, value: 'not-a-function' });
        const writeText = vi.fn(async () => {});
        Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText, readText: vi.fn(async () => '') } });
        const field = makeField();
        try {
          await byLabel(contextMenuItems(field, actions()), 'Copy').run();
          expect(writeText).toHaveBeenCalledWith('el');
          expect(useFeedback.getState().toasts).toEqual([]);
        } finally { field.remove(); }
      }
      // D — Paste with a non-function execCommand: the call throws
      // TypeError internally, caught, and the fallback lands the text.
      {
        Object.defineProperty(document, 'execCommand', { configurable: true, value: 42 });
        Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => 'XYZ') } });
        const field = makeField();
        try {
          await byLabel(contextMenuItems(field, actions()), 'Paste').run();
          expect(field.value).toBe('hXYZlo');
        } finally { field.remove(); }
      }
      // E — selection Copy (non-field): execCommand('copy') returning 1
      // is NOT success at the already-strict ===true site: the denied
      // writeText error toasts 'Could not copy'.
      {
        useFeedback.setState({ toasts: [] });
        Object.defineProperty(document, 'execCommand', { configurable: true, value: vi.fn(() => 1 as never) });
        Object.defineProperty(navigator, 'clipboard', {
          configurable: true,
          value: { writeText: vi.fn(async () => { throw new Error('write denied49'); }), readText: vi.fn(async () => '') },
        });
        const div = document.createElement('div');
        div.textContent = 'drift-selection';
        document.body.appendChild(div);
        const sel = window.getSelection()!;
        const range = document.createRange();
        range.selectNodeContents(div);
        sel.removeAllRanges();
        sel.addRange(range);
        try {
          await byLabel(contextMenuItems(div, actions()), 'Copy').run();
          expect(useFeedback.getState().toasts).toEqual([expect.objectContaining({ tone: 'error', message: expect.stringContaining('Could not copy') })]);
        } finally {
          sel.removeAllRanges();
          div.remove();
        }
      }
    } finally {
      delete (document as unknown as Record<string, unknown>).execCommand;
      restoreClipboard();
      useFeedback.setState({ toasts: [] });
    }
  });

  it('round-49 #95: execCommand RESULT-DRIFT legs — truthy non-true returns (1/"yes"/{}) WITHOUT acting are failures, not successes: field Copy falls back to writeText(exact selection) and Paste insertText falls back to setRangeText', async () => {
    const byLabel = (items: ReturnType<typeof contextMenuItems>, label: string) => items.find((i) => i.label === label)!;
    const makeField = (value = 'hello') => {
      const field = document.createElement('input');
      field.value = value;
      document.body.appendChild(field);
      field.focus();
      field.setSelectionRange(1, 3); // selects 'el'
      return field;
    };
    try {
      // A — field Copy, execCommand returns truthy non-true and copies
      // nothing: only a ===true result may skip the clipboard fallback.
      for (const driftValue of [1, 'yes', {}] as const) {
        useFeedback.setState({ toasts: [] });
        const execDrift = vi.fn(() => driftValue as never);
        Object.defineProperty(document, 'execCommand', { configurable: true, value: execDrift });
        const writeText = vi.fn(async () => {});
        Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText, readText: vi.fn(async () => '') } });
        const field = makeField();
        try {
          await byLabel(contextMenuItems(field, actions()), 'Copy').run();
          expect(execDrift, String(driftValue)).toHaveBeenCalledWith('copy');
          expect(writeText, String(driftValue)).toHaveBeenCalledTimes(1);
          expect(writeText, String(driftValue)).toHaveBeenCalledWith('el');
          expect(field.value, String(driftValue)).toBe('hello');
          expect(useFeedback.getState().toasts, String(driftValue)).toEqual([]);
        } finally { field.remove(); }
      }
      // C — Paste insertText returns truthy non-true without inserting:
      // the setRangeText fallback must land the text + one input event.
      for (const driftValue of [1, 'yes'] as const) {
        useFeedback.setState({ toasts: [] });
        const execDriftPaste = vi.fn(() => driftValue as never);
        Object.defineProperty(document, 'execCommand', { configurable: true, value: execDriftPaste });
        Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => 'XYZ') } });
        const field = makeField();
        let inputEvents = 0;
        field.addEventListener('input', () => { inputEvents += 1; });
        try {
          await byLabel(contextMenuItems(field, actions()), 'Paste').run();
          expect(execDriftPaste, String(driftValue)).toHaveBeenCalledWith('insertText', false, 'XYZ');
          expect(field.value, String(driftValue)).toBe('hXYZlo');
          expect(inputEvents, String(driftValue)).toBe(1);
        } finally { field.remove(); }
      }
    } finally {
      delete (document as unknown as Record<string, unknown>).execCommand;
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => '') } });
      useFeedback.setState({ toasts: [] });
    }
  });

  it('paste RECHECKS intent after readText: detached-field and focus-moved legs insert nothing, toast nothing, never yank focus', async () => {
    // Paste run captures intent at start and rechecks after the await:
    // a field unmounted (detached) during readText, or focus moved to
    // another real control during readText, must cancel the paste — a
    // late insertText would focus-yank the field back, and a late
    // rejection must not toast over whatever replaced it.
    const byLabel = (items: ReturnType<typeof contextMenuItems>, label: string) => items.find((i) => i.label === label)!;
    const restoreClipboard = () => {
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => '') } });
    };
    const exec = vi.fn(() => true);
    Object.defineProperty(document, 'execCommand', { configurable: true, value: exec });
    try {
      // (a) DETACHED during readText (resolves): no insert, no toast, no yank.
      useFeedback.setState({ toasts: [] });
      let releaseReadA!: (text: string) => void;
      const gateA = new Promise<string>((resolve) => { releaseReadA = resolve; });
      const readA = vi.fn(() => gateA);
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: readA } });
      const fieldA = document.createElement('input');
      fieldA.value = 'hello';
      document.body.appendChild(fieldA);
      fieldA.focus();
      fieldA.setSelectionRange(1, 3);
      const runA = byLabel(contextMenuItems(fieldA, actions()), 'Paste').run();
      await vi.waitFor(() => expect(readA).toHaveBeenCalledTimes(1));
      fieldA.remove(); // detached mid-read
      expect(fieldA.isConnected).toBe(false);
      releaseReadA('XYZ');
      await runA;
      expect(fieldA.value).toBe('hello');
      expect(exec).not.toHaveBeenCalledWith('insertText', false, 'XYZ');
      expect(useFeedback.getState().toasts).toEqual([]);
      expect(document.activeElement).not.toBe(fieldA);

      // (b) DETACHED during readText (REJECTS): still no toast.
      useFeedback.setState({ toasts: [] });
      let rejectReadB!: (err: Error) => void;
      const gateB = new Promise<string>((_resolve, reject) => { rejectReadB = reject; });
      const readB = vi.fn(() => gateB);
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: readB } });
      const fieldB = document.createElement('input');
      fieldB.value = 'world';
      document.body.appendChild(fieldB);
      fieldB.focus();
      fieldB.setSelectionRange(0, 2);
      const runB = byLabel(contextMenuItems(fieldB, actions()), 'Paste').run();
      await vi.waitFor(() => expect(readB).toHaveBeenCalledTimes(1));
      fieldB.remove();
      rejectReadB(new Error('clipboard denied'));
      await runB;
      expect(fieldB.value).toBe('world');
      expect(useFeedback.getState().toasts).toEqual([]);
      expect(document.activeElement).not.toBe(fieldB);

      // (c) FOCUS MOVED to another real control during readText: no
      // insert into the abandoned field, no yank back to it.
      useFeedback.setState({ toasts: [] });
      let releaseReadC!: (text: string) => void;
      const gateC = new Promise<string>((resolve) => { releaseReadC = resolve; });
      const readC = vi.fn(() => gateC);
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: readC } });
      const fieldC = document.createElement('input');
      fieldC.value = 'hello';
      const other = document.createElement('button');
      other.textContent = 'other';
      document.body.append(fieldC, other);
      try {
        fieldC.focus();
        fieldC.setSelectionRange(1, 3);
        const runC = byLabel(contextMenuItems(fieldC, actions()), 'Paste').run();
        await vi.waitFor(() => expect(readC).toHaveBeenCalledTimes(1));
        other.focus();
        expect(document.activeElement).toBe(other);
        releaseReadC('XYZ');
        await runC;
        expect(fieldC.value).toBe('hello');
        expect(exec).not.toHaveBeenCalledWith('insertText', false, 'XYZ');
        expect(document.activeElement).toBe(other); // no focus-yank back to the field
        expect(useFeedback.getState().toasts).toEqual([]);
      } finally { fieldC.remove(); other.remove(); }
    } finally {
      delete (document as unknown as Record<string, unknown>).execCommand;
      restoreClipboard();
      useFeedback.setState({ toasts: [] });
    }
  });

  it('round-47 #95: paste VALUE/SELECTION mutated during readText — intent recheck aborts (no insert, no toast incl. late reject); unmutated control lands', async () => {
    const byLabel = (items: ReturnType<typeof contextMenuItems>, label: string) => items.find((i) => i.label === label)!;
    const restoreClipboard = () => {
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => '') } });
    };
    const exec = vi.fn(() => true);
    Object.defineProperty(document, 'execCommand', { configurable: true, value: exec });
    const makeField = () => {
      const field = document.createElement('input');
      field.value = 'hello';
      document.body.appendChild(field);
      field.focus();
      field.setSelectionRange(1, 3);
      return field;
    };
    try {
      // (a) VALUE mutated during readText (resolves): paste aborts — the
      // mutated value stands verbatim, insertText never runs, no toast.
      {
        useFeedback.setState({ toasts: [] });
        exec.mockClear();
        let releaseRead!: (text: string) => void;
        const gate = new Promise<string>((resolve) => { releaseRead = resolve; });
        const read = vi.fn(() => gate);
        Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: read } });
        const field = makeField();
        try {
          const run = byLabel(contextMenuItems(field, actions()), 'Paste').run();
          await vi.waitFor(() => expect(read).toHaveBeenCalledTimes(1));
          field.value = 'mutated47'; // user (or another script) edits mid-read
          releaseRead('XYZ');
          await run;
          expect(field.value).toBe('mutated47');
          expect(exec).not.toHaveBeenCalledWith('insertText', false, 'XYZ');
          expect(useFeedback.getState().toasts).toEqual([]);
        } finally { field.remove(); }
      }
      // (b) SELECTION mutated during readText (value untouched): abort —
      // pasting would replace the NEW selection, not the snapshotted one.
      {
        useFeedback.setState({ toasts: [] });
        exec.mockClear();
        let releaseRead!: (text: string) => void;
        const gate = new Promise<string>((resolve) => { releaseRead = resolve; });
        const read = vi.fn(() => gate);
        Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: read } });
        const field = makeField();
        try {
          const run = byLabel(contextMenuItems(field, actions()), 'Paste').run();
          await vi.waitFor(() => expect(read).toHaveBeenCalledTimes(1));
          field.setSelectionRange(0, 2); // selection moved mid-read
          releaseRead('XYZ');
          await run;
          expect(field.value).toBe('hello');
          expect(exec).not.toHaveBeenCalledWith('insertText', false, 'XYZ');
          expect(useFeedback.getState().toasts).toEqual([]);
        } finally { field.remove(); }
      }
      // (c) VALUE mutated during readText + REJECTS: intent lost in the
      // catch too — a late rejection must not toast over the new value.
      {
        useFeedback.setState({ toasts: [] });
        let rejectRead!: (err: Error) => void;
        const gate = new Promise<string>((_resolve, reject) => { rejectRead = reject; });
        const read = vi.fn(() => gate);
        Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: read } });
        const field = makeField();
        try {
          const run = byLabel(contextMenuItems(field, actions()), 'Paste').run();
          await vi.waitFor(() => expect(read).toHaveBeenCalledTimes(1));
          field.value = 'mutated47c';
          rejectRead(new Error('clipboard denied47'));
          await run;
          expect(field.value).toBe('mutated47c');
          expect(useFeedback.getState().toasts).toEqual([]);
        } finally { field.remove(); }
      }
      // (d) CONTROL: unmutated paste lands (throwing exec → setRangeText
      // fallback inserts at the untouched selection).
      {
        useFeedback.setState({ toasts: [] });
        const throwingExec = vi.fn(() => { throw new Error('execCommand exploded47'); });
        Object.defineProperty(document, 'execCommand', { configurable: true, value: throwingExec });
        Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => 'XYZ') } });
        const field = makeField();
        try {
          await byLabel(contextMenuItems(field, actions()), 'Paste').run();
          expect(throwingExec).toHaveBeenCalledWith('insertText', false, 'XYZ');
          expect(field.value).toBe('hXYZlo');
          expect(useFeedback.getState().toasts).toEqual([]);
        } finally {
          field.remove();
          Object.defineProperty(document, 'execCommand', { configurable: true, value: exec });
        }
      }
    } finally {
      delete (document as unknown as Record<string, unknown>).execCommand;
      restoreClipboard();
      useFeedback.setState({ toasts: [] });
    }
  });

  it('round-47 #95: paste SURROGATE-CUT leg — maxLength truncation landing mid-pair drops the high surrogate whole (never inserts a lone half)', async () => {
    const byLabel = (items: ReturnType<typeof contextMenuItems>, label: string) => items.find((i) => i.label === label)!;
    const restoreClipboard = () => {
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => '') } });
    };
    const throwingExec = vi.fn(() => { throw new Error('execCommand exploded47s'); });
    Object.defineProperty(document, 'execCommand', { configurable: true, value: throwingExec });
    try {
      // maxLength 2 (UTF-16 units): clipboard 'a😀b' = 'a' + surrogate
      // pair (2 units) + 'b'. The cut at 2 units lands BETWEEN the pair —
      // the high half must drop whole, inserting only 'a' (a lone-half
      // insert would poison the value with an unpaired surrogate).
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => 'a\u{1F600}b') } });
      const field = document.createElement('input');
      field.value = '';
      field.maxLength = 2;
      document.body.appendChild(field);
      try {
        useFeedback.setState({ toasts: [] });
        field.focus();
        field.setSelectionRange(0, 0);
        await byLabel(contextMenuItems(field, actions()), 'Paste').run();
        expect(throwingExec).toHaveBeenCalledWith('insertText', false, 'a');
        expect(field.value).toBe('a');
        expect(field.value.length).toBe(1);
        expect(useFeedback.getState().toasts).toEqual([]);
      } finally { field.remove(); }
      // Twin: cap 3 admits the whole pair ('a' + 😀 = 3 units) — the pair
      // lands intact, proving the cut drops only a SPLIT pair.
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => 'a\u{1F600}b') } });
      const field2 = document.createElement('input');
      field2.value = '';
      field2.maxLength = 3;
      document.body.appendChild(field2);
      try {
        field2.focus();
        field2.setSelectionRange(0, 0);
        await byLabel(contextMenuItems(field2, actions()), 'Paste').run();
        expect(field2.value).toBe('a\u{1F600}');
        expect(field2.value.length).toBe(3);
      } finally { field2.remove(); }
    } finally {
      delete (document as unknown as Record<string, unknown>).execCommand;
      restoreClipboard();
      useFeedback.setState({ toasts: [] });
    }
  });

  it('Cut/Copy RECHECKS intent after writeText: detached/focus-moved legs never delete, yank, or toast (incl. late reject)', async () => {
    // Twins of the Paste recheck leg above for the writeText path
    // (runFieldCommand): execCommand reports false, so Cut/Copy fall to
    // the gated writeText await. Detaching the field or moving focus to
    // another real control during that await must cancel the post-await
    // action — for Cut that means NO insertText('') deletion of whatever
    // the selection holds now and no focus-yank back; a late writeText
    // rejection must not toast over the replacement surface either.
    const byLabel = (items: ReturnType<typeof contextMenuItems>, label: string) => items.find((i) => i.label === label)!;
    const exec = vi.fn(() => false);
    Object.defineProperty(document, 'execCommand', { configurable: true, value: exec });
    const restoreClipboard = () => {
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => '') } });
    };
    const makeField = (value = 'hello') => {
      const field = document.createElement('input');
      field.value = value;
      document.body.appendChild(field);
      field.focus();
      field.setSelectionRange(1, 3);
      return field;
    };
    try {
      // (a) CUT detached during writeText (resolves): no deletion.
      useFeedback.setState({ toasts: [] });
      exec.mockClear();
      let releaseWriteA!: () => void;
      const gateA = new Promise<void>((resolve) => { releaseWriteA = resolve; });
      const writeA = vi.fn(() => gateA);
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: writeA, readText: vi.fn(async () => '') } });
      const fieldA = makeField();
      const runA = byLabel(contextMenuItems(fieldA, actions()), 'Cut').run();
      await vi.waitFor(() => expect(writeA).toHaveBeenCalledWith('el'));
      fieldA.remove();
      expect(fieldA.isConnected).toBe(false);
      releaseWriteA();
      await runA;
      expect(fieldA.value).toBe('hello'); // selection NOT deleted post-await
      expect(exec).not.toHaveBeenCalledWith('insertText', false, '');
      expect(useFeedback.getState().toasts).toEqual([]);
      expect(document.activeElement).not.toBe(fieldA);

      // (b) CUT focus-moved during writeText: no deletion, no yank.
      useFeedback.setState({ toasts: [] });
      exec.mockClear();
      let releaseWriteB!: () => void;
      const gateB = new Promise<void>((resolve) => { releaseWriteB = resolve; });
      const writeB = vi.fn(() => gateB);
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: writeB, readText: vi.fn(async () => '') } });
      const fieldB = makeField();
      const otherB = document.createElement('button');
      otherB.textContent = 'other';
      document.body.appendChild(otherB);
      try {
        const runB = byLabel(contextMenuItems(fieldB, actions()), 'Cut').run();
        await vi.waitFor(() => expect(writeB).toHaveBeenCalledWith('el'));
        otherB.focus();
        expect(document.activeElement).toBe(otherB);
        releaseWriteB();
        await runB;
        expect(fieldB.value).toBe('hello');
        expect(exec).not.toHaveBeenCalledWith('insertText', false, '');
        expect(document.activeElement).toBe(otherB); // no focus-yank back
        expect(useFeedback.getState().toasts).toEqual([]);
      } finally { fieldB.remove(); otherB.remove(); }

      // (c) COPY writeText REJECTS late, after detach: no toast.
      useFeedback.setState({ toasts: [] });
      let rejectWriteC!: (err: Error) => void;
      const gateC = new Promise<void>((_resolve, reject) => { rejectWriteC = reject; });
      const writeC = vi.fn(() => gateC);
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: writeC, readText: vi.fn(async () => '') } });
      const fieldC = makeField();
      const runC = byLabel(contextMenuItems(fieldC, actions()), 'Copy').run();
      await vi.waitFor(() => expect(writeC).toHaveBeenCalledWith('el'));
      fieldC.remove();
      rejectWriteC(new Error('write denied late'));
      await runC;
      expect(fieldC.value).toBe('hello');
      expect(useFeedback.getState().toasts).toEqual([]);

      // (d) CUT writeText REJECTS late, after focus moved: no toast, no
      // deletion, focus stays with the other control.
      useFeedback.setState({ toasts: [] });
      exec.mockClear();
      let rejectWriteD!: (err: Error) => void;
      const gateD = new Promise<void>((_resolve, reject) => { rejectWriteD = reject; });
      const writeD = vi.fn(() => gateD);
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: writeD, readText: vi.fn(async () => '') } });
      const fieldD = makeField();
      const otherD = document.createElement('button');
      otherD.textContent = 'other';
      document.body.appendChild(otherD);
      try {
        const runD = byLabel(contextMenuItems(fieldD, actions()), 'Cut').run();
        await vi.waitFor(() => expect(writeD).toHaveBeenCalledWith('el'));
        otherD.focus();
        rejectWriteD(new Error('write denied late'));
        await runD;
        expect(fieldD.value).toBe('hello');
        expect(useFeedback.getState().toasts).toEqual([]);
        expect(document.activeElement).toBe(otherD);
      } finally { fieldD.remove(); otherD.remove(); }
    } finally {
      delete (document as unknown as Record<string, unknown>).execCommand;
      restoreClipboard();
      useFeedback.setState({ toasts: [] });
    }
  });

  it('Cut/Copy RECHECKS a MUTATED SELECTION/VALUE after writeText: no delete of the new selection, no toast on late reject (selection arm)', async () => {
    // Round-24 #95 selection arm of intentLost, distinct from the
    // detach/focus-moved legs above: the field stays CONNECTED and
    // FOCUSED throughout — only the selection (or value) changes during
    // the writeText await. The clipboard captured the OLD 'el'; a Cut
    // that proceeded would delete whatever the selection holds NOW.
    const byLabel = (items: ReturnType<typeof contextMenuItems>, label: string) => items.find((i) => i.label === label)!;
    const exec = vi.fn(() => false);
    Object.defineProperty(document, 'execCommand', { configurable: true, value: exec });
    const restoreClipboard = () => {
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => '') } });
    };
    const makeField = (value = 'hello') => {
      const field = document.createElement('input');
      field.value = value;
      document.body.appendChild(field);
      field.focus();
      field.setSelectionRange(1, 3); // 'el'
      return field;
    };
    try {
      // (a) CUT, selection mutated mid-write (still focused/connected):
      // clipboard took 'el', the user re-selected 'he' — nothing deleted,
      // the new selection untouched, no yank (focus never left the field).
      useFeedback.setState({ toasts: [] });
      exec.mockClear();
      let releaseWriteA!: () => void;
      const gateA = new Promise<void>((resolve) => { releaseWriteA = resolve; });
      const writeA = vi.fn(() => gateA);
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: writeA, readText: vi.fn(async () => '') } });
      const fieldA = makeField();
      try {
        const runA = byLabel(contextMenuItems(fieldA, actions()), 'Cut').run();
        await vi.waitFor(() => expect(writeA).toHaveBeenCalledWith('el'));
        fieldA.setSelectionRange(0, 2); // user re-selects 'he' mid-flight
        expect(document.activeElement).toBe(fieldA);
        releaseWriteA();
        await runA;
        expect(fieldA.value).toBe('hello'); // NEW selection NOT deleted
        expect(fieldA.selectionStart).toBe(0);
        expect(fieldA.selectionEnd).toBe(2);
        expect(exec).not.toHaveBeenCalledWith('insertText', false, '');
        expect(useFeedback.getState().toasts).toEqual([]);
      } finally { fieldA.remove(); }

      // (b) CUT, VALUE mutated mid-write: no deletion either.
      useFeedback.setState({ toasts: [] });
      exec.mockClear();
      let releaseWriteB!: () => void;
      const gateB = new Promise<void>((resolve) => { releaseWriteB = resolve; });
      const writeB = vi.fn(() => gateB);
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: writeB, readText: vi.fn(async () => '') } });
      const fieldB = makeField();
      try {
        const runB = byLabel(contextMenuItems(fieldB, actions()), 'Cut').run();
        await vi.waitFor(() => expect(writeB).toHaveBeenCalledWith('el'));
        fieldB.value = 'hello!'; // typed during the flight
        releaseWriteB();
        await runB;
        expect(fieldB.value).toBe('hello!');
        expect(exec).not.toHaveBeenCalledWith('insertText', false, '');
        expect(useFeedback.getState().toasts).toEqual([]);
      } finally { fieldB.remove(); }

      // (c) COPY, selection mutated mid-write AND writeText rejects late:
      // intent lost — no toast over the user's new selection state.
      useFeedback.setState({ toasts: [] });
      let rejectWriteC!: (err: Error) => void;
      const gateC = new Promise<void>((_resolve, reject) => { rejectWriteC = reject; });
      const writeC = vi.fn(() => gateC);
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: writeC, readText: vi.fn(async () => '') } });
      const fieldC = makeField();
      try {
        const runC = byLabel(contextMenuItems(fieldC, actions()), 'Copy').run();
        await vi.waitFor(() => expect(writeC).toHaveBeenCalledWith('el'));
        fieldC.setSelectionRange(3, 5);
        rejectWriteC(new Error('write denied late'));
        await runC;
        expect(fieldC.value).toBe('hello');
        expect(useFeedback.getState().toasts).toEqual([]);
      } finally { fieldC.remove(); }
    } finally {
      delete (document as unknown as Record<string, unknown>).execCommand;
      restoreClipboard();
      useFeedback.setState({ toasts: [] });
    }
  });

  it('right-clicking INSIDE a FIELD-opened menu keeps Cut/Copy/Paste/Select all (in-menu guard, field twin)', async () => {
    // The plain-opener inOwnMenu leg above pins focus restore; this is
    // the field twin: the menu was built for a text field, so an in-menu
    // right-click must keep the EDITING items exactly as they are — a
    // rebuild from the menu's own target would lose Cut/Copy/Paste/
    // Select all (and turn selection-Copy into a copy of the menu label).
    const field = document.createElement('input');
    field.value = 'hello';
    document.body.appendChild(field);
    field.focus();
    field.setSelectionRange(1, 3);
    render(<ContextMenu onOpenSettings={vi.fn()} />);
    try {
      await act(async () => { fireEvent.contextMenu(field); });
      const labels = () => screen.getAllByRole('menuitem').map((i) => i.textContent?.trim());
      expect(labels()).toEqual(['Cut', 'Copy', 'Paste', 'Select all', 'Next wallpaper', 'Pause all', 'Settings']);
      // Right-click ON the open menu list itself: reposition only.
      await act(async () => { fireEvent.contextMenu(screen.getByRole('menu')); });
      expect(labels()).toEqual(['Cut', 'Copy', 'Paste', 'Select all', 'Next wallpaper', 'Pause all', 'Settings']);
      for (const kept of ['Cut', 'Copy', 'Paste', 'Select all']) {
        expect(labels(), kept).toContain(kept);
      }
      // And on a menuITEM descendant (the label span): still the same items.
      const firstSpan = screen.getAllByRole('menuitem')[0].querySelector('.context-menu-label')!;
      await act(async () => { fireEvent.contextMenu(firstSpan); });
      expect(labels()).toEqual(['Cut', 'Copy', 'Paste', 'Select all', 'Next wallpaper', 'Pause all', 'Settings']);
      await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' }); });
      expect(screen.queryByRole('menu')).toBeNull();
      expect(document.activeElement).toBe(field); // original field opener kept
    } finally {
      field.remove();
    }
  });

  it('disabled opener is SKIPPED in the restore-target walk; a close-time-disabled opener falls back to the .view-content h2 heading', async () => {
    render(<ContextMenu onOpenSettings={vi.fn()} />);
    // --- Disabled-opener skip leg ---
    // A disabled button's focus() is a no-op, so capturing it as the
    // restore target would strand focus on <body> at close. The walk
    // must SKIP it and continue to the enabled [tabindex] ancestor.
    const wrap = document.createElement('div');
    wrap.tabIndex = -1;
    const disabledBtn = document.createElement('button');
    disabledBtn.disabled = true;
    disabledBtn.textContent = 'disabled opener';
    wrap.appendChild(disabledBtn);
    document.body.appendChild(wrap);
    try {
      await act(async () => { fireEvent.contextMenu(disabledBtn); });
      expect(screen.getByRole('menu')).toBeTruthy();
      await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' }); });
      expect(screen.queryByRole('menu')).toBeNull();
      expect(document.activeElement).toBe(wrap); // skipped the disabled button, landed on its enabled ancestor
      expect(document.activeElement).not.toBe(disabledBtn);
    } finally {
      wrap.remove();
    }
    // --- Heading-fallback leg ---
    // The opener was enabled at open but is DISABLED by close time:
    // closeAndRestore must not focus it (no-op → <body>); with focus
    // stranded in the unmounting menu it lands on the view heading
    // (.view-content h2[tabindex="-1"]).
    const content = document.createElement('div');
    content.className = 'view-content';
    const heading = document.createElement('h2');
    heading.tabIndex = -1;
    heading.textContent = 'Library';
    content.appendChild(heading);
    const opener = document.createElement('button');
    opener.textContent = 'opener';
    document.body.append(content, opener);
    try {
      await act(async () => { fireEvent.contextMenu(opener); });
      expect(screen.getByRole('menu')).toBeTruthy();
      opener.disabled = true; // disabled between open and close
      await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' }); });
      expect(screen.queryByRole('menu')).toBeNull();
      expect(document.activeElement).toBe(heading);
      expect(document.activeElement).not.toBe(opener);
      expect(document.activeElement).not.toBe(document.body);
    } finally {
      content.remove();
      opener.remove();
    }
  });

  it('editable-target matrix: search inputs and textareas are editable; checkbox/range/file are excluded', () => {
    // editableTarget (ContextMenu.tsx): HTMLTextAreaElement always;
    // HTMLInputElement only for TEXT_INPUT_TYPES (text/search/url/email/
    // tel/password/number/''). Everything else gets NO editing entries —
    // only the wallpaper controls.
    const labelsOf = (el: HTMLElement) => contextMenuItems(el, actions()).map((i) => i.label);
    const editing = ['Cut', 'Copy', 'Paste', 'Select all'];
    const controls = ['Next wallpaper', 'Pause all', 'Settings'];

    const search = document.createElement('input');
    search.type = 'search';
    search.value = 'hello';
    document.body.appendChild(search);
    try {
      search.focus();
      search.setSelectionRange(1, 3);
      const items = contextMenuItems(search, actions());
      expect(items.map((i) => i.label)).toEqual([...editing, ...controls]);
      expect(items.find((i) => i.label === 'Cut')!.disabled).toBeFalsy();
      expect(items.find((i) => i.label === 'Copy')!.disabled).toBeFalsy();
      expect(items.find((i) => i.label === 'Paste')!.disabled).toBeFalsy();
    } finally { search.remove(); }

    const textarea = document.createElement('textarea');
    textarea.value = 'hello';
    document.body.appendChild(textarea);
    try {
      textarea.focus();
      textarea.setSelectionRange(1, 3);
      const items = contextMenuItems(textarea, actions());
      expect(items.map((i) => i.label)).toEqual([...editing, ...controls]);
      expect(items.find((i) => i.label === 'Cut')!.disabled).toBeFalsy();
      expect(items.find((i) => i.label === 'Copy')!.disabled).toBeFalsy();
      expect(items.find((i) => i.label === 'Paste')!.disabled).toBeFalsy();
    } finally { textarea.remove(); }

    for (const type of ['checkbox', 'range', 'file']) {
      const excluded = document.createElement('input');
      excluded.type = type;
      if (type !== 'file') excluded.value = 'hello'; // file values are unsettable
      document.body.appendChild(excluded);
      try {
        expect(labelsOf(excluded), type).toEqual(controls);
      } finally { excluded.remove(); }
    }
  });

  it('guards password/read-only fields and really executes Cut/Copy/Paste on fields', async () => {
    const exec = vi.fn(() => false);
    Object.defineProperty(document, 'execCommand', { configurable: true, value: exec });
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => 'XYZ') } });
    const byLabel = (items: ReturnType<typeof contextMenuItems>, label: string) => items.find((i) => i.label === label)!;
    try {
      // Password field: Cut/Copy disabled even with a selection.
      const pw = document.createElement('input');
      pw.type = 'password';
      pw.value = 'secret';
      document.body.appendChild(pw);
      pw.focus();
      pw.setSelectionRange(0, 3);
      const pwItems = contextMenuItems(pw, actions());
      expect(byLabel(pwItems, 'Cut').disabled).toBe(true);
      expect(byLabel(pwItems, 'Copy').disabled).toBe(true);
      pw.remove();

      // Read-only field: Cut/Paste disabled, Copy still offered with a selection.
      const ro = document.createElement('input');
      ro.readOnly = true;
      ro.value = 'hello';
      document.body.appendChild(ro);
      ro.setSelectionRange(1, 3);
      const roItems = contextMenuItems(ro, actions());
      expect(byLabel(roItems, 'Cut').disabled).toBe(true);
      expect(byLabel(roItems, 'Paste').disabled).toBe(true);
      expect(byLabel(roItems, 'Copy').disabled).toBeFalsy();
      ro.remove();

      // DISABLED field (round-23 #95, updated round-24): `readOnly` in
      // the items builder folds in field.disabled, so Cut/Paste are
      // disabled (and Select all, keyed directly on field.disabled).
      // Copy's round-24 production semantics: disabled by field.disabled
      // too (a disabled field's selection cannot be copied from), but
      // NOT by readOnly alone (the read-only leg above keeps Copy
      // enabled). Pin the full matrix on a disabled field WITH a
      // selection, so !some cannot mask the disabled wiring.
      const dis = document.createElement('input');
      dis.disabled = true;
      dis.value = 'hello';
      document.body.appendChild(dis);
      try {
        dis.setSelectionRange(1, 3);
        const disItems = contextMenuItems(dis, actions());
        expect(byLabel(disItems, 'Cut').disabled, 'disabled field Cut').toBe(true);
        expect(byLabel(disItems, 'Paste').disabled, 'disabled field Paste').toBe(true);
        expect(byLabel(disItems, 'Select all').disabled, 'disabled field Select all').toBe(true);
        expect(byLabel(disItems, 'Copy').disabled, 'disabled field Copy (selection present)').toBe(true);
      } finally { dis.remove(); }

      // Ordinary field: Paste really replaces the selection; Cut/Copy run execCommand.
      const input = document.createElement('input');
      input.value = 'hello';
      document.body.appendChild(input);
      input.focus();
      input.setSelectionRange(1, 3);
      const items = contextMenuItems(input, actions());
      // execCommand returns false above, so Paste takes the setRangeText
      // FALLBACK — which must dispatch a bubbling `input` event (frameworks
      // listening for input would otherwise never see the paste). Assert
      // the event itself, not just the resulting value.
      let inputEvents = 0;
      const lastInputEvent: { current: Event | null } = { current: null };
      input.addEventListener('input', (event) => { inputEvents += 1; lastInputEvent.current = event; });
      await byLabel(items, 'Paste').run();
      expect(input.value).toBe('hXYZlo');
      expect(inputEvents).toBe(1);
      expect(lastInputEvent.current?.type).toBe('input');
      expect(lastInputEvent.current?.bubbles).toBe(true);
      input.setSelectionRange(0, 2);
      await byLabel(contextMenuItems(input, actions()), 'Copy').run();
      expect(exec).toHaveBeenCalledWith('copy');
      await byLabel(contextMenuItems(input, actions()), 'Cut').run();
      expect(exec).toHaveBeenCalledWith('cut');
      input.remove();
    } finally {
      delete (document as unknown as Record<string, unknown>).execCommand;
    }
  });

  it('pastes through execCommand insertText when it reports success (no setRangeText fallback)', async () => {
    const input = document.createElement('input');
    input.value = 'hello';
    document.body.appendChild(input);
    input.focus();
    input.setSelectionRange(1, 3);
    // Recording execCommand that performs the insertion like a real browser
    // and returns true: insertText must then skip its setRangeText fallback
    // (which would dispatch an extra 'input' event).
    const exec = vi.fn((cmd: string, _showUi?: boolean, text?: string) => {
      if (cmd === 'insertText' && text != null) {
        const start = input.selectionStart ?? 0;
        const end = input.selectionEnd ?? start;
        input.setRangeText(text, start, end, 'end');
      }
      return true;
    });
    Object.defineProperty(document, 'execCommand', { configurable: true, value: exec });
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => 'XYZ') } });
    let inputEvents = 0;
    input.addEventListener('input', () => { inputEvents += 1; });
    try {
      const items = contextMenuItems(input, actions());
      await items.find((i) => i.label === 'Paste')!.run();
      expect(exec).toHaveBeenCalledWith('insertText', false, 'XYZ');
      expect(input.value).toBe('hXYZlo');
      expect(inputEvents).toBe(0);
    } finally {
      delete (document as unknown as Record<string, unknown>).execCommand;
      input.remove();
    }
  });

  it('number/email field paste fallback: no selection API — the value is written directly and an input event fires', async () => {
    // Number/email inputs have no usable selection/setRangeText API (reading
    // selectionStart throws or yields null in a real browser): insertText
    // must fall back to writing the value directly, via the NATIVE setter
    // (React's tracked setter would swallow the synthetic input event),
    // instead of surfacing "Could not paste". execCommand reports failure
    // (false) so the fallback is the only path that can land the text.
    const exec = vi.fn(() => false);
    Object.defineProperty(document, 'execCommand', { configurable: true, value: exec });
    for (const [type, initial, pasted] of [
      ['number', '42', '99'],
      ['email', 'a@example.com', 'x@y.example'],
    ] as const) {
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => pasted) } });
      const field = document.createElement('input');
      field.type = type;
      field.value = initial;
      document.body.appendChild(field);
      try {
        field.focus();
        const items = contextMenuItems(field, actions());
        // Both types are editable targets with the editing entries offered.
        expect(items.map((i) => i.label).slice(0, 4), type).toEqual(['Cut', 'Copy', 'Paste', 'Select all']);
        expect(items.find((i) => i.label === 'Paste')!.disabled, type).toBeFalsy();
        let inputEvents = 0;
        field.addEventListener('input', () => { inputEvents += 1; });
        await items.find((i) => i.label === 'Paste')!.run();
        expect(exec, type).toHaveBeenCalledWith('insertText', false, pasted);
        // Direct-write fallback: the WHOLE value becomes the pasted text
        // (no selection to replace on these types), and React still sees
        // the change via the bubbling input event.
        expect(field.value, type).toBe(pasted);
        expect(inputEvents, type).toBe(1);
      } finally {
        field.remove();
      }
    }
    delete (document as unknown as Record<string, unknown>).execCommand;
  });

  it('number paste on a REAL React controlled field updates React STATE via the native-setter path (round-20 #95)', async () => {
    // The plain-DOM leg above cannot distinguish the native setter from a
    // tracked `field.value =` write: both set the DOM value and fire one
    // input event. Under React's value tracking, an ordinary setter write
    // updates the tracker, so the bubbling input event reads "unchanged"
    // and onChange never fires — the pasted number is lost on the next
    // render. Only the native-setter bypass lets React observe the change.
    // A rendered controlled component with a state mirror is the witness:
    // the mirror (pure React state) must flip to the pasted text.
    const exec = vi.fn(() => false);
    Object.defineProperty(document, 'execCommand', { configurable: true, value: exec });
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => '99') } });
    const onChangeSpy = vi.fn();
    const ControlledNumberField = () => {
      const [value, setValue] = useState('42');
      return (
        <>
          <input
            type="number"
            aria-label="Controlled number"
            value={value}
            onChange={(e) => { onChangeSpy(e.target.value); setValue(e.target.value); }}
          />
          <output data-testid="number-mirror">{value}</output>
        </>
      );
    };
    try {
      render(<ControlledNumberField />);
      const field = screen.getByLabelText('Controlled number') as HTMLInputElement;
      expect(field.value).toBe('42');
      expect(screen.getByTestId('number-mirror').textContent).toBe('42');
      field.focus();
      const items = contextMenuItems(field, actions());
      await act(async () => { await items.find((i) => i.label === 'Paste')!.run(); });
      expect(exec).toHaveBeenCalledWith('insertText', false, '99');
      // React STATE updated (onChange fired exactly once with the pasted
      // text) — the mirror proves it is not merely the DOM node that moved.
      expect(onChangeSpy).toHaveBeenCalledTimes(1);
      expect(onChangeSpy).toHaveBeenCalledWith('99');
      expect(screen.getByTestId('number-mirror').textContent).toBe('99');
      expect(field.value).toBe('99');
    } finally {
      delete (document as unknown as Record<string, unknown>).execCommand;
    }
  });

  it('round-42 #95: late-load Next — menu opened with monitors=[], monitor lands while open, refreshed Next enables and runs against the landed monitor', async () => {
    const playbackNext = vi.fn(async () => {});
    const setPlaybackPaused = vi.fn(async () => {});
    render(<ContextMenu onOpenSettings={() => {}} />);
    // Open BEFORE any monitor has landed: Next is built disabled off a
    // null monitor.
    await act(async () => {
      useAppStore.setState({
        monitors: [], selectedMonitorId: null, playbackNext, setPlaybackPaused,
      } as never);
    });
    await act(async () => { fireEvent.contextMenu(document.body); });
    const disabledNext = screen.getByRole('menuitem', { name: 'Next wallpaper' });
    expect(disabledNext.className).toContain('is-disabled');
    expect(disabledNext.getAttribute('aria-disabled')).toBe('true');
    // The monitor lands while the menu stays open: the live-refresh
    // effect re-derives the monitor (selected ?? primary ?? first),
    // persists it, and enables Next with a runner bound to it.
    await act(async () => {
      useAppStore.setState({
        monitors: [{ monitorId: 'M-late', userPaused: false, activeSource: { kind: 'photo_api' } } as never],
        selectedMonitorId: 'M-late',
      });
    });
    const enabledNext = await screen.findByRole('menuitem', { name: 'Next wallpaper' });
    expect(enabledNext.className).not.toContain('is-disabled');
    expect(enabledNext.getAttribute('aria-disabled')).toBeNull();
    await act(async () => { fireEvent.click(enabledNext); });
    expect(playbackNext).toHaveBeenCalledTimes(1);
    expect(playbackNext).toHaveBeenCalledWith('M-late');
  });

  it('round-42 #95: focus-steal gate — keyboard-invoked menu does NOT refocus on a menu-state change while a newer escape layer owns the top; refocus resumes after it pops', async () => {
    const playbackNext = vi.fn(async () => {});
    const setPlaybackPaused = vi.fn(async () => {});
    render(<ContextMenu onOpenSettings={() => {}} />);
    const photo = { monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' } };
    await act(async () => {
      useAppStore.setState({
        monitors: [photo] as never, selectedMonitorId: 'M1', playbackNext, setPlaybackPaused,
      } as never);
    });
    // Non-editable opener button; keyboard-invoked open (0,0 coords):
    // focus lands on the menu list.
    const opener = document.createElement('button');
    opener.textContent = 'Opener42';
    document.body.appendChild(opener);
    const other = document.createElement('button');
    other.textContent = 'Other42';
    document.body.appendChild(other);
    let newerToken: symbol | null = null;
    try {
      await act(async () => {
        opener.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: 0, clientY: 0 }));
      });
      const menuEl = screen.getByRole('menu');
      expect(document.activeElement).toBe(menuEl); // keyboard open focuses list
      // A newer escape layer (a confirm/modal over the menu) owns the top.
      const newerEl = document.createElement('div');
      document.body.appendChild(newerEl);
      newerToken = pushEscapeLayer(newerEl);
      await act(async () => { other.focus(); });
      expect(document.activeElement).toBe(other);
      // Menu-state change while open (pause flip rebuilds the items):
      // the layout effect re-runs, but the gate must NOT steal focus
      // back to the list while the newer layer is on top.
      await act(async () => {
        useAppStore.setState({ monitors: [{ ...photo, userPaused: true }] as never });
      });
      expect(screen.getByRole('menuitem', { name: 'Resume all' })).toBeTruthy(); // state change landed
      expect(document.activeElement).toBe(other); // …without stealing focus
      // Pop the newer layer and flip back: the same menu-state change now
      // refocuses the list (the gate opens when this menu is top again).
      popEscapeLayer(newerToken);
      newerToken = null;
      await act(async () => {
        useAppStore.setState({ monitors: [photo] as never });
      });
      expect(screen.getByRole('menuitem', { name: 'Pause all' })).toBeTruthy();
      expect(document.activeElement).toBe(menuEl);
    } finally {
      if (newerToken) popEscapeLayer(newerToken);
      opener.remove();
      other.remove();
    }
  });

  it('round-43 #95: primary-monitor fallback — monitor lands while open: stale selection picks PRIMARY (not first), absent selection picks PRIMARY, no-primary picks FIRST, valid selection beats primary', async () => {
    const playbackNext = vi.fn(async () => {});
    const setPlaybackPaused = vi.fn(async () => {});
    render(<ContextMenu onOpenSettings={() => {}} />);
    const openWithNoMonitors = async (selectedMonitorId: string | null) => {
      await act(async () => {
        useAppStore.setState({ monitors: [], selectedMonitorId, playbackNext, setPlaybackPaused } as never);
      });
      await act(async () => { fireEvent.contextMenu(document.body); });
      expect(screen.getByRole('menuitem', { name: 'Next wallpaper' }).className).toContain('is-disabled');
    };
    const landMonitors = async (monitors: unknown[], selectedMonitorId: string | null) => {
      await act(async () => {
        useAppStore.setState({ monitors: monitors as never, selectedMonitorId });
      });
    };
    const clickNext = async () => {
      const item = await screen.findByRole('menuitem', { name: 'Next wallpaper' });
      await act(async () => { fireEvent.click(item); });
    };
    const closeMenu = async () => {
      await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' }); });
    };
    const firstWorkshop = { monitorId: 'M-first', name: 'First', isPrimary: false, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: 'workshop:1' } };
    const primaryPhoto = { monitorId: 'M-primary', name: 'Primary', isPrimary: true, userPaused: false, activeSource: { kind: 'photo_api' } };
    const secondPhoto = { monitorId: 'M-second', name: 'Second', isPrimary: false, userPaused: false, activeSource: { kind: 'photo_api' } };

    // Leg 1 — STALE selection ('gone-id' not in the landed list): the
    // re-derive must pick the PRIMARY (photo → Next enabled, runs
    // against M-primary), not the first landed monitor (workshop →
    // Next would stay disabled).
    playbackNext.mockClear();
    await openWithNoMonitors('gone-id');
    await landMonitors([firstWorkshop, primaryPhoto], 'gone-id');
    await waitFor(() => expect(screen.getByRole('menuitem', { name: 'Next wallpaper' }).className).not.toContain('is-disabled'));
    await clickNext();
    expect(playbackNext).toHaveBeenCalledWith('M-primary');

    // Leg 2 — ABSENT selection (null): primary again.
    playbackNext.mockClear();
    await openWithNoMonitors(null);
    await landMonitors([firstWorkshop, primaryPhoto], null);
    await waitFor(() => expect(screen.getByRole('menuitem', { name: 'Next wallpaper' }).className).not.toContain('is-disabled'));
    await clickNext();
    expect(playbackNext).toHaveBeenCalledWith('M-primary');

    // Leg 3 — NO primary anywhere + stale selection: falls back to
    // the FIRST landed monitor (workshop → Next stays disabled even
    // though a later photo monitor exists).
    playbackNext.mockClear();
    await openWithNoMonitors('gone-id');
    await landMonitors([firstWorkshop, secondPhoto], 'gone-id');
    await act(async () => {});
    expect(screen.getByRole('menuitem', { name: 'Next wallpaper' }).className).toContain('is-disabled');
    await closeMenu();

    // Leg 4 — VALID selection beats primary: selected M-second (photo)
    // wins over the primary workshop monitor.
    playbackNext.mockClear();
    const primaryWorkshop = { ...firstWorkshop, monitorId: 'M-primary', isPrimary: true };
    await openWithNoMonitors('M-second');
    await landMonitors([primaryWorkshop, secondPhoto], 'M-second');
    await waitFor(() => expect(screen.getByRole('menuitem', { name: 'Next wallpaper' }).className).not.toContain('is-disabled'));
    await clickNext();
    expect(playbackNext).toHaveBeenCalledWith('M-second');
  });

  it('round-43 #95: field-open focus-during-open — editable opener KEEPS focus in the field while the menu is open (list not focused), keyboard nav still works, Escape close leaves focus in the field', async () => {
    const onOpenSettings = vi.fn();
    render(<ContextMenu onOpenSettings={onOpenSettings} />);
    const field = document.createElement('input');
    field.value = 'hello';
    document.body.appendChild(field);
    try {
      await act(async () => { field.focus(); field.setSelectionRange(0, 5); });
      expect(document.activeElement).toBe(field);
      // Open FROM the field: the menu must NOT move focus to the list
      // (an editable opener keeps focus/caret in the field).
      await act(async () => { fireEvent.contextMenu(field); });
      const menu = screen.getByRole('menu');
      expect(menu).toBeTruthy();
      expect(document.activeElement).toBe(field);
      expect(document.activeElement).not.toBe(menu);
      // Keyboard navigation still drives the menu from the field
      // (document-level handler): ArrowDown moves the highlight.
      await act(async () => { fireEvent.keyDown(field, { key: 'ArrowDown' }); });
      const highlighted = screen.getByRole('menuitem', { name: 'Cut' });
      expect(highlighted.className).toContain('is-highlighted');
      expect(document.activeElement).toBe(field);
      // Escape closes; focus lands back in the opener field.
      await act(async () => { fireEvent.keyDown(document, { key: 'Escape' }); });
      expect(screen.queryByRole('menu')).toBeNull();
      expect(document.activeElement).toBe(field);
    } finally {
      field.remove();
    }
  });

  it('round-45 #95: hidden-field MATRIX — every hidden/inert variant disables Cut/Copy/Paste/Select all; visible-override and fixed-null-offsetParent variants stay enabled', async () => {
    const byLabel = (items: ReturnType<typeof contextMenuItems>, label: string) => items.find((i) => i.label === label)!;
    const readText = vi.fn(async () => 'PASTE45');
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: { writeText: vi.fn(async () => {}), readText },
    });
    const makeField = (rig: (field: HTMLInputElement, wrap: HTMLDivElement) => void) => {
      const wrap = document.createElement('div');
      const field = document.createElement('input');
      field.type = 'text';
      field.value = 'hello45';
      rig(field, wrap);
      wrap.appendChild(field);
      document.body.appendChild(wrap);
      try { field.setSelectionRange(1, 3); } catch { /* selection unavailable: Paste/SelectAll still pin inertness */ }
      return { field, wrap };
    };
    const expectAllDisabled = (label: string, field: HTMLInputElement) => {
      const items = contextMenuItems(field, actions());
      for (const itemLabel of ['Cut', 'Copy', 'Paste', 'Select all']) {
        expect(byLabel(items, itemLabel).disabled, `${label}: ${itemLabel}`).toBe(true);
      }
    };
    const expectAllEnabled = (label: string, field: HTMLInputElement) => {
      const items = contextMenuItems(field, actions());
      // Paste/Select all key purely on inert/readonly state (selection
      // present here, so Cut/Copy enable too).
      expect(byLabel(items, 'Paste').disabled, `${label}: Paste`).toBeFalsy();
      expect(byLabel(items, 'Select all').disabled, `${label}: Select all`).toBeFalsy();
      expect(byLabel(items, 'Cut').disabled, `${label}: Cut`).toBeFalsy();
      expect(byLabel(items, 'Copy').disabled, `${label}: Copy`).toBeFalsy();
    };
    const variants: Array<{ label: string; rig: (f: HTMLInputElement, w: HTMLDivElement) => void; enabled: boolean }> = [
      { label: 'visible control', rig: () => {}, enabled: true },
      { label: 'field display:none', rig: (f) => { f.style.display = 'none'; }, enabled: false },
      { label: 'field visibility:hidden', rig: (f) => { f.style.visibility = 'hidden'; }, enabled: false },
      { label: 'field visibility:collapse', rig: (f) => { f.style.visibility = 'collapse'; }, enabled: false },
      { label: 'ancestor display:none', rig: (_f, w) => { w.style.display = 'none'; }, enabled: false },
      { label: 'ancestor visibility:hidden', rig: (_f, w) => { w.style.visibility = 'hidden'; }, enabled: false },
      { label: 'ancestor visibility:hidden + field visible override', rig: (f, w) => { w.style.visibility = 'hidden'; f.style.visibility = 'visible'; }, enabled: true },
      { label: 'inert ancestor', rig: (_f, w) => { w.setAttribute('inert', ''); }, enabled: false },
      { label: 'field inert property', rig: (f) => { (f as unknown as { inert: boolean }).inert = true; }, enabled: false },
      { label: 'own null offsetParent', rig: (f) => { Object.defineProperty(f, 'offsetParent', { configurable: true, value: null }); }, enabled: false },
      { label: 'own null offsetParent + fixed position', rig: (f) => { Object.defineProperty(f, 'offsetParent', { configurable: true, value: null }); f.style.position = 'fixed'; }, enabled: true },
    ];
    try {
      for (const { label, rig, enabled } of variants) {
        const { field, wrap } = makeField(rig);
        try {
          if (enabled) expectAllEnabled(label, field);
          else expectAllDisabled(label, field);
        } finally { wrap.remove(); }
      }
      // Run-level backstop: Paste.run() on a display:none field must not
      // even READ the clipboard (guard returns before readText), mutate
      // nothing, and toast nothing.
      useFeedback.setState({ toasts: [] });
      readText.mockClear();
      const { field, wrap } = makeField((f) => { f.style.display = 'none'; });
      try {
        await byLabel(contextMenuItems(field, actions()), 'Paste').run();
        expect(readText).not.toHaveBeenCalled();
        expect(field.value).toBe('hello45');
        expect(useFeedback.getState().toasts).toEqual([]);
      } finally { wrap.remove(); }
    } finally {
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => '') } });
    }
  });

  it('round-45 #95: ContextMenu button 1/2 legs — middle/right-button clicks on a menu item never run it (menu stays); left click runs', async () => {
    const playbackNext = vi.fn(async () => {});
    const setPlaybackPaused = vi.fn(async () => {});
    render(<ContextMenu onOpenSettings={vi.fn()} />);
    await act(async () => {
      useAppStore.setState({
        monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' } }] as never,
        selectedMonitorId: 'M1',
        playbackNext,
        setPlaybackPaused,
      });
    });
    await act(async () => { fireEvent.contextMenu(document.body); });
    const nextItem = screen.getByRole('menuitem', { name: 'Next wallpaper' });
    // Middle button (1): not an activation.
    await act(async () => { fireEvent.click(nextItem, { button: 1 }); });
    expect(playbackNext).not.toHaveBeenCalled();
    expect(screen.getByRole('menu')).toBeTruthy();
    // Right button (2): not an activation either (the contextmenu that
    // opened the menu must not fall through into a click-run).
    await act(async () => { fireEvent.click(nextItem, { button: 2 }); });
    expect(playbackNext).not.toHaveBeenCalled();
    expect(screen.getByRole('menu')).toBeTruthy();
    // Left button (0) runs exactly once.
    await act(async () => { fireEvent.click(nextItem, { button: 0 }); });
    expect(playbackNext).toHaveBeenCalledTimes(1);
    expect(playbackNext).toHaveBeenCalledWith('M1');
  });
});

describe('round-51 #95 ContextMenu caret-collapse focus + repeat swallower', () => {
  afterEach(() => {
    cleanup();
    useAppStore.setState(initialStoreState, true);
  });
  const actions51 = (over: Partial<Parameters<typeof contextMenuItems>[1]> = {}) => ({
    next: vi.fn(),
    togglePause: vi.fn(),
    paused: false,
    canNext: true,
    openSettings: vi.fn(),
    ...over,
  });
  const byLabel51 = (items: ReturnType<typeof contextMenuItems>, label: string) => items.find((i) => i.label === label)!;
  const restoreClipboard51 = () => {
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => '') } });
  };

  it('caret-collapse focus() legs: a focus() that COLLAPSES the caret (WKWebView) has the pre-focus selection restored before Copy reads it (clipboard gets the original range, selection restored incl. backward direction); a focus-time VALUE rewrite owns the new caret instead (restore skipped by the same-value gate, Copy reads the NEW selection)', async () => {
    // Phase A — collapse-only focus.
    const writeText = vi.fn(async () => {});
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText, readText: vi.fn(async () => '') } });
    const field = document.createElement('input');
    field.value = 'hello';
    document.body.appendChild(field);
    try {
      field.focus();
      field.setSelectionRange(1, 3, 'backward');
      const nativeFocus = field.focus.bind(field);
      Object.defineProperty(field, 'focus', {
        configurable: true, writable: true,
        value: () => { nativeFocus(); field.setSelectionRange(4, 4); },
      });
      await byLabel51(contextMenuItems(field, actions51()), 'Copy').run();
      expect(writeText).toHaveBeenCalledTimes(1);
      expect(writeText).toHaveBeenCalledWith('el'); // original [1,3), not the collapsed caret
      expect(field.selectionStart).toBe(1);
      expect(field.selectionEnd).toBe(3);
      expect(field.selectionDirection).toBe('backward');
      expect(field.value).toBe('hello');
    } finally { field.remove(); }
    // Phase B — focus handler rewrites the VALUE: restore must skip
    // (same-value gate), so Copy reads the handler's new selection.
    const writeText2 = vi.fn(async () => {});
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: writeText2, readText: vi.fn(async () => '') } });
    const field2 = document.createElement('input');
    field2.value = 'hello';
    document.body.appendChild(field2);
    try {
      field2.focus();
      field2.setSelectionRange(1, 3);
      const nativeFocus2 = field2.focus.bind(field2);
      Object.defineProperty(field2, 'focus', {
        configurable: true, writable: true,
        value: () => { nativeFocus2(); field2.value = 'HELLO!'; field2.setSelectionRange(0, 2); },
      });
      await byLabel51(contextMenuItems(field2, actions51()), 'Copy').run();
      expect(writeText2).toHaveBeenCalledWith('HE'); // the NEW value/selection, not restored [1,3)
      expect(field2.value).toBe('HELLO!');
      expect(field2.selectionStart).toBe(0);
      expect(field2.selectionEnd).toBe(2);
    } finally {
      field2.remove();
      restoreClipboard51();
    }
  });

  const seedMenu51 = () => {
    const playbackNext = vi.fn(async () => {});
    const setPlaybackPaused = vi.fn(async () => {});
    useAppStore.setState({
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' } }] as never,
      selectedMonitorId: 'M1',
      playbackNext,
      setPlaybackPaused,
    });
    return { playbackNext, setPlaybackPaused };
  };
  const openMenu51 = async () => {
    await act(async () => { fireEvent.contextMenu(document.body); });
    return screen.getByRole('menu');
  };

  it('repeat-swallower held-key leg: Enter activation arms the swallower — held repeats and the arming keyup are swallowed (default prevented) target-blind, other keys/non-repeats pass, and the keyup disarms', async () => {
    const { playbackNext } = seedMenu51();
    render(<ContextMenu onOpenSettings={vi.fn()} />);
    try {
      const menu = await openMenu51();
      await act(async () => { fireEvent.keyDown(menu, { key: 'ArrowDown' }); });
      await act(async () => { fireEvent.keyDown(menu, { key: 'Enter' }); });
      expect(playbackNext).toHaveBeenCalledTimes(1); // activated (Next wallpaper)
      expect(screen.queryByRole('menu')).toBeNull();
      // Held-key repeats of the arming key: swallowed.
      expect(fireEvent.keyDown(document.body, { key: 'Enter', repeat: true })).toBe(false);
      expect(fireEvent.keyDown(document.body, { key: 'Enter', repeat: true })).toBe(false);
      // A different key's repeat and a fresh (non-repeat) Enter pass.
      expect(fireEvent.keyDown(document.body, { key: ' ', repeat: true })).toBe(true);
      expect(fireEvent.keyDown(document.body, { key: 'Enter', repeat: false })).toBe(true);
      // The arming press's keyup: swallowed once, then disarmed.
      expect(fireEvent.keyUp(document.body, { key: 'Enter' })).toBe(false);
      expect(fireEvent.keyUp(document.body, { key: 'Enter' })).toBe(true);
      expect(fireEvent.keyDown(document.body, { key: 'Enter', repeat: true })).toBe(true);
    } finally {
      await act(async () => { fireEvent.keyDown(document, { key: 'Escape' }); });
    }
  });

  it('repeat-swallower THROWING ARM legs: a throwing setTimeout during the arm still arms the keydown/keyup listeners and never skips the activation run; a throwing clearTimeout during the keyup cleanup still disarms (listeners removed)', async () => {
    const { playbackNext } = seedMenu51();
    render(<ContextMenu onOpenSettings={vi.fn()} />);
    const realSetTimeout = window.setTimeout;
    const realClearTimeout = window.clearTimeout;
    try {
      // Phase A — setTimeout throws only inside the arm window.
      const menu = await openMenu51();
      let armWindow = false;
      window.setTimeout = ((...args: unknown[]) => {
        // Only the swallower's 5000ms safety arm throws; every other
        // timer (act internals, restore scheduling) delegates.
        if (armWindow && args[1] === 5000) throw new Error('arm setTimeout exploded51');
        return (realSetTimeout as (...a: unknown[]) => number)(...args);
      }) as typeof window.setTimeout;
      await act(async () => { fireEvent.keyDown(menu, { key: 'ArrowDown' }); });
      try {
        armWindow = true;
        await act(async () => { fireEvent.keyDown(menu, { key: 'Enter' }); });
      } finally { armWindow = false; }
      expect(playbackNext).toHaveBeenCalledTimes(1); // run executed despite the throwing arm timer
      expect(screen.queryByRole('menu')).toBeNull();
      // Listeners still armed: repeat swallowed, keyup swallowed + disarms.
      expect(fireEvent.keyDown(document.body, { key: 'Enter', repeat: true })).toBe(false);
      expect(fireEvent.keyUp(document.body, { key: 'Enter' })).toBe(false);
      expect(fireEvent.keyUp(document.body, { key: 'Enter' })).toBe(true);
      // Phase B — re-arm normally, then clearTimeout throws during cleanup.
      const menu2 = await openMenu51();
      await act(async () => { fireEvent.keyDown(menu2, { key: 'ArrowDown' }); });
      await act(async () => { fireEvent.keyDown(menu2, { key: 'Enter' }); });
      expect(playbackNext).toHaveBeenCalledTimes(2);
      let clearWindow = false;
      window.clearTimeout = ((...args: unknown[]) => {
        if (clearWindow) throw new Error('cleanup clearTimeout exploded51');
        return (realClearTimeout as (...a: unknown[]) => void)(...(args as [number]));
      }) as typeof window.clearTimeout;
      try {
        clearWindow = true;
        expect(fireEvent.keyUp(document.body, { key: 'Enter' })).toBe(false);
      } finally { clearWindow = false; }
      // Disarmed despite the throwing clear leg.
      expect(fireEvent.keyUp(document.body, { key: 'Enter' })).toBe(true);
      expect(fireEvent.keyDown(document.body, { key: 'Enter', repeat: true })).toBe(true);
    } finally {
      window.setTimeout = realSetTimeout;
      window.clearTimeout = realClearTimeout;
      await act(async () => { fireEvent.keyDown(document, { key: 'Escape' }); });
    }
  });
});

describe('round-52 #95 ContextMenu Space swallower + expiry/re-arm + blur + throwing arm', () => {
  afterEach(() => {
    cleanup();
    useAppStore.setState(initialStoreState, true);
  });
  const seedMenu52 = () => {
    const playbackNext = vi.fn(async () => {});
    const setPlaybackPaused = vi.fn(async () => {});
    useAppStore.setState({
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' } }] as never,
      selectedMonitorId: 'M1',
      playbackNext,
      setPlaybackPaused,
    });
    return { playbackNext, setPlaybackPaused };
  };
  const openMenu52 = async () => {
    // Right-click a fresh button target (global menu path): a body
    // target can be gated by state a prior describe leaves behind.
    const target = document.createElement('button');
    target.textContent = 'ctx52-target';
    document.body.appendChild(target);
    try {
      await act(async () => { fireEvent.contextMenu(target); });
      return screen.getByRole('menu');
    } finally {
      target.remove();
    }
  };
  const activateWithSpace52 = async () => {
    const menu = await openMenu52();
    await act(async () => { fireEvent.keyDown(menu, { key: 'ArrowDown' }); });
    await act(async () => { fireEvent.keyDown(menu, { key: ' ' }); });
    return menu;
  };

  it('SPACE swallower: Space activation arms it — held Space repeats and the arming Space keyup are swallowed target-blind, other keys/non-repeats pass, keyup disarms', async () => {
    const { playbackNext } = seedMenu52();
    render(<ContextMenu onOpenSettings={vi.fn()} />);
    try {
      await activateWithSpace52();
      expect(playbackNext).toHaveBeenCalledTimes(1);
      expect(screen.queryByRole('menu')).toBeNull();
      expect(fireEvent.keyDown(document.body, { key: ' ', repeat: true })).toBe(false);
      expect(fireEvent.keyDown(document.body, { key: ' ', repeat: true })).toBe(false);
      // Other keys and fresh (non-repeat) Space presses pass untouched.
      expect(fireEvent.keyDown(document.body, { key: 'Enter', repeat: true })).toBe(true);
      expect(fireEvent.keyDown(document.body, { key: ' ', repeat: false })).toBe(true);
      // The arming press's Space keyup: swallowed once, then disarmed.
      expect(fireEvent.keyUp(document.body, { key: ' ' })).toBe(false);
      expect(fireEvent.keyUp(document.body, { key: ' ' })).toBe(true);
      expect(fireEvent.keyDown(document.body, { key: ' ', repeat: true })).toBe(true);
    } finally {
      await act(async () => { fireEvent.keyDown(document, { key: 'Escape' }); });
    }
  });

  it('5s EXPIRY + RE-ARM: the safety deadline is re-armed on EACH swallowed repeat (clearing the prior timer) — firing the superseded timer is a no-op, firing the live one disarms', async () => {
    seedMenu52();
    render(<ContextMenu onOpenSettings={vi.fn()} />);
    const realSetTimeout = window.setTimeout;
    const realClearTimeout = window.clearTimeout;
    // Registry stub for the 5000ms safety timers only (all other
    // timers delegate): clearTimeout removes by id, like a browser.
    const timers = new Map<number, () => void>();
    const clearedIds: number[] = [];
    let nextId = 0;
    window.setTimeout = ((cb: () => void, delay?: number, ...rest: unknown[]) => {
      if (delay === 5000) { const id = ++nextId; timers.set(id, cb); return id; }
      return (realSetTimeout as (...a: unknown[]) => number)(cb, delay, ...rest);
    }) as typeof window.setTimeout;
    window.clearTimeout = ((id?: number) => {
      if (id !== undefined && timers.has(id)) { timers.delete(id); clearedIds.push(id); return; }
      return (realClearTimeout as (i?: number) => void)(id);
    }) as typeof window.clearTimeout;
    try {
      await activateWithSpace52();
      expect([...timers.keys()]).toEqual([1]); // initial 5s arm
      // Each swallowed repeat clears the prior id and arms a fresh one.
      expect(fireEvent.keyDown(document.body, { key: ' ', repeat: true })).toBe(false);
      expect(clearedIds).toEqual([1]);
      expect([...timers.keys()]).toEqual([2]);
      expect(fireEvent.keyDown(document.body, { key: ' ', repeat: true })).toBe(false);
      expect(clearedIds).toEqual([1, 2]);
      expect([...timers.keys()]).toEqual([3]);
      // The superseded timer id was cleared: firing it does nothing.
      timers.get(1)?.();
      expect(fireEvent.keyDown(document.body, { key: ' ', repeat: true })).toBe(false); // still armed (and re-arms to 4)
      // Firing the LIVE deadline expires the swallow.
      const liveId = [...timers.keys()][0];
      timers.get(liveId)?.();
      expect(fireEvent.keyDown(document.body, { key: ' ', repeat: true })).toBe(true);
      expect(fireEvent.keyUp(document.body, { key: ' ' })).toBe(true);
    } finally {
      window.setTimeout = realSetTimeout;
      window.clearTimeout = realClearTimeout;
      await act(async () => { fireEvent.keyDown(document, { key: 'Escape' }); });
    }
  });

  it('BLUR disarm: a window blur while armed disarms the swallower (missed-keyup safety) — repeats and keyup pass afterwards', async () => {
    seedMenu52();
    render(<ContextMenu onOpenSettings={vi.fn()} />);
    try {
      await activateWithSpace52();
      expect(fireEvent.keyDown(document.body, { key: ' ', repeat: true })).toBe(false); // armed
      await act(async () => { fireEvent.blur(window); });
      expect(fireEvent.keyDown(document.body, { key: ' ', repeat: true })).toBe(true);
      expect(fireEvent.keyUp(document.body, { key: ' ' })).toBe(true);
    } finally {
      await act(async () => { fireEvent.keyDown(document, { key: 'Escape' }); });
    }
  });

  it('THROWING arm legs (Space): a throwing 5000ms setTimeout during the arm still activates + arms the listeners; a throwing clearTimeout during a repeat re-arm keeps the swallow armed until the keyup disarms', async () => {
    const { playbackNext } = seedMenu52();
    render(<ContextMenu onOpenSettings={vi.fn()} />);
    const realSetTimeout = window.setTimeout;
    const realClearTimeout = window.clearTimeout;
    let armWindow = false;
    window.setTimeout = ((...args: unknown[]) => {
      if (armWindow && args[1] === 5000) throw new Error('arm setTimeout exploded52');
      return (realSetTimeout as (...a: unknown[]) => number)(...args);
    }) as typeof window.setTimeout;
    try {
      const menu = await openMenu52();
      await act(async () => { fireEvent.keyDown(menu, { key: 'ArrowDown' }); });
      try {
        armWindow = true;
        await act(async () => { fireEvent.keyDown(menu, { key: ' ' }); });
      } finally { armWindow = false; }
      expect(playbackNext).toHaveBeenCalledTimes(1); // activation ran despite the throwing arm
      expect(fireEvent.keyDown(document.body, { key: ' ', repeat: true })).toBe(false); // armed anyway
      // Throwing clearTimeout during the repeat re-arm: guarded, the
      // repeat is still swallowed and the keyup still disarms.
      let clearWindow = false;
      window.clearTimeout = ((...args: unknown[]) => {
        if (clearWindow) throw new Error('re-arm clearTimeout exploded52');
        return (realClearTimeout as (...a: unknown[]) => void)(...(args as [number]));
      }) as typeof window.clearTimeout;
      try {
        clearWindow = true;
        expect(fireEvent.keyDown(document.body, { key: ' ', repeat: true })).toBe(false);
      } finally { clearWindow = false; }
      expect(fireEvent.keyUp(document.body, { key: ' ' })).toBe(false);
      expect(fireEvent.keyUp(document.body, { key: ' ' })).toBe(true);
      expect(fireEvent.keyDown(document.body, { key: ' ', repeat: true })).toBe(true);
    } finally {
      window.setTimeout = realSetTimeout;
      window.clearTimeout = realClearTimeout;
      await act(async () => { fireEvent.keyDown(document, { key: 'Escape' }); });
    }
  });
});

describe('round-54 #95 ContextMenu CE rendered-menu verify-first', () => {
  // Placed BEFORE the round-46 describe below: its rejected-but-landed
  // leg leaves the act environment unsettled for later renders in this
  // file (passive effects stop registering document listeners), which
  // would strand this rendered-menu leg; running first keeps it honest.
  afterEach(() => {
    cleanup();
    window.getSelection()?.removeAllRanges();
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => '') } });
    useAppStore.setState(initialStoreState, true);
  });
  const setClipboard = (value: unknown) => Object.defineProperty(navigator, 'clipboard', { configurable: true, value });
  const selectRange = (node: Node, start: number, end: number) => {
    const range = document.createRange();
    range.setStart(node, start);
    range.setEnd(node, end);
    window.getSelection()?.removeAllRanges();
    window.getSelection()?.addRange(range);
    return range;
  };
  const makeHost = (text: string) => {
    const host = document.createElement('div');
    host.setAttribute('contenteditable', 'true');
    const mid = document.createElement('div');
    const span = document.createElement('span');
    span.textContent = text;
    mid.appendChild(span);
    host.appendChild(mid);
    document.body.appendChild(host);
    return { host, mid, span, textNode: span.firstChild! };
  };

  it('round-54 #95 CE RENDERED-MENU verify-first: selection drift behind the open menu blocks Paste at activation (menu STAYS OPEN, clipboard never read, text intact); inerting the host behind the menu blocks Copy the same way; an undrifted control click pastes and closes', async () => {
    const readText = vi.fn(async () => 'PASTED54');
    const writeText = vi.fn(async () => {});
    setClipboard({ writeText, readText });
    const { host, span, textNode } = makeHost('hello brave world');
    render(<ContextMenu onOpenSettings={vi.fn()} />);
    try {
      selectRange(textNode, 0, 5);
      await act(async () => { fireEvent.contextMenu(span); });
      expect(screen.getByRole('menu')).toBeTruthy();
      // Drift: selection moves while the menu is open.
      selectRange(textNode, 6, 11);
      await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Paste' })); });
      expect(readText).not.toHaveBeenCalled(); // verify-first aborted BEFORE the run
      expect(host.textContent).toBe('hello brave world');
      expect(screen.getByRole('menu')).toBeTruthy(); // blocked activation never closes the menu

      // Inert flip behind the still-open menu blocks Copy at verify-first.
      selectRange(textNode, 0, 5);
      host.setAttribute('inert', '');
      await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Copy' })); });
      expect(writeText).not.toHaveBeenCalled();
      expect(screen.getByRole('menu')).toBeTruthy();
      host.removeAttribute('inert');

      // Control: reopen (fresh build snapshot at the caret), then an
      // undrifted Paste activation pastes and closes.
      await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' }); });
      await waitFor(() => expect(screen.queryByRole('menu')).toBeNull());
      selectRange(textNode, 5, 5);
      await act(async () => { fireEvent.contextMenu(span); });
      expect(screen.getByRole('menu')).toBeTruthy();
      // Opening the menu collapses the live caret (host focus), while the
      // build snapshot holds the pre-open caret — re-apply that exact
      // caret so the activation is undrifted.
      selectRange(textNode, 5, 5);
      await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Paste' })); });
      await waitFor(() => expect(readText).toHaveBeenCalledTimes(1));
      expect(host.textContent).toBe('helloPASTED54 brave world');
      await waitFor(() => expect(screen.queryByRole('menu')).toBeNull());
    } finally {
      host.remove();
    }
  });

  it('round-55 #95: SHADOW-DOM composedPath ENTRY RETARGET — a contextmenu on a contentEditable deep inside a shadow root resolves the CE host via composedPath (event.target retargets to the shadow host): CE items offered, Copy copies the shadow selection; a NON-composed dispatch (target = shadow host only) sees no CE host and offers no editing items', async () => {
    const writeText = vi.fn(async () => {});
    setClipboard({ writeText, readText: vi.fn(async () => '') });
    const shadowHost = document.createElement('div');
    document.body.appendChild(shadowHost);
    const shadow = shadowHost.attachShadow({ mode: 'open' });
    const ceHost = document.createElement('div');
    ceHost.setAttribute('contenteditable', 'true');
    const ceSpan = document.createElement('span');
    ceSpan.textContent = 'shadow brave words';
    ceHost.appendChild(ceSpan);
    shadow.appendChild(ceHost);
    render(<ContextMenu onOpenSettings={vi.fn()} />);
    // jsdom's window selection drops shadow-tree ranges (rangeCount 0);
    // real browsers hold them document-globally. Back window.getSelection
    // with a facade over the real shadow Range for this leg only.
    const shadowRange = document.createRange();
    shadowRange.setStart(ceSpan.firstChild!, 0);
    shadowRange.setEnd(ceSpan.firstChild!, 6);
    const fakeSelection = {
      rangeCount: 1,
      getRangeAt: () => shadowRange,
      toString: () => shadowRange.toString(),
      removeAllRanges: () => undefined,
      addRange: () => undefined,
    };
    const selSpy = vi.spyOn(window, 'getSelection').mockImplementation(() => fakeSelection as unknown as Selection);
    try {
      const textNode = ceSpan.firstChild!;
      selectRange(textNode, 0, 6);
      // Composed dispatch (real right-clicks compose out of shadow trees):
      // the document handler's composedPath first element is the deep span,
      // so entry-target CE detection resolves the shadow-internal host.
      const composed = new MouseEvent('contextmenu', { bubbles: true, cancelable: true, composed: true, clientX: 10, clientY: 10 });
      await act(async () => { ceSpan.dispatchEvent(composed); });
      expect(screen.getByRole('menu')).toBeTruthy();
      const copyItem = screen.getByRole('menuitem', { name: 'Copy' });
      expect(copyItem.className).not.toContain('is-disabled');
      expect(screen.getByRole('menuitem', { name: 'Cut' }).className).not.toContain('is-disabled');
      await act(async () => { fireEvent.click(copyItem); });
      await waitFor(() => expect(writeText).toHaveBeenCalledWith('shadow'));
      // NON-composed twin: a dispatch that does not cross the shadow
      // boundary retargets to the shadow HOST (outside the CE subtree) —
      // no CE host resolves, so no editing items are offered.
      const plainDispatch = new MouseEvent('contextmenu', { bubbles: true, cancelable: true, composed: false, clientX: 10, clientY: 10 });
      await act(async () => { ceSpan.dispatchEvent(plainDispatch); });
      if (screen.queryByRole('menu')) {
        expect(screen.queryByRole('menuitem', { name: 'Copy' })).toBeNull();
        expect(screen.queryByRole('menuitem', { name: 'Paste' })).toBeNull();
      }
    } finally {
      selSpy.mockRestore();
      shadowHost.remove();
    }
  });

});

describe('round-46 #95 ContextMenu Next claim + field flips', () => {
  afterEach(() => {
    cleanup();
    useAppStore.setState(initialStoreState, true);
  });

  it('field flip rechecks: readOnly flip behind the menu blocks Cut at activation (Copy still allowed); disabled flip blocks every field command', async () => {
    const exec = vi.fn(() => true);
    render(<ContextMenu onOpenSettings={vi.fn()} />);
    Object.defineProperty(document, 'execCommand', { configurable: true, value: exec });
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => 'XYZ') } });
    const makeField = () => {
      const input = document.createElement('input');
      input.value = 'hello';
      document.body.appendChild(input);
      return input;
    };
    try {
      // Phase A — readOnly flip: Cut activation rechecks CURRENT state and
      // aborts (no execCommand, menu stays open, Cut re-disabled); Copy
      // from a readOnly field remains allowed.
      {
        const input = makeField();
        try {
          await act(async () => { input.focus(); input.setSelectionRange(1, 3); });
          await act(async () => { fireEvent.contextMenu(input); });
          expect((await screen.findByRole('menuitem', { name: 'Cut' })).className).not.toContain('is-disabled');
          input.readOnly = true; // flip behind the open menu (no event)
          await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Cut' })); });
          expect(exec).not.toHaveBeenCalled();
          expect(screen.getByRole('menu')).toBeTruthy(); // activation aborted, menu stays open
          expect(screen.getByRole('menuitem', { name: 'Cut' }).className).toContain('is-disabled');
          await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Copy' })); });
          expect(exec.mock.calls).toEqual([['copy']]);
        } finally { input.remove(); }
      }
      // Phase B — disabled flip: EVERY field command aborts at activation
      // (Copy included) and all field items re-disable.
      {
        exec.mockClear();
        const input = makeField();
        try {
          await act(async () => { input.focus(); input.setSelectionRange(1, 3); });
          await act(async () => { fireEvent.contextMenu(input); });
          expect((await screen.findByRole('menuitem', { name: 'Copy' })).className).not.toContain('is-disabled');
          input.disabled = true; // flip behind the open menu
          await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Copy' })); });
          expect(exec).not.toHaveBeenCalled();
          expect(screen.getByRole('menu')).toBeTruthy();
          await act(async () => {});
          for (const label of ['Cut', 'Copy', 'Paste', 'Select all']) {
            expect(screen.getByRole('menuitem', { name: label }).className, label).toContain('is-disabled');
          }
          await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Cut' })); });
          expect(exec).not.toHaveBeenCalled();
        } finally { input.remove(); }
      }
    } finally {
      delete (document as unknown as Record<string, unknown>).execCommand;
    }
  });

  it('span-routed Next: the claim keys on the DRAWN span source (M1), not the selected carrier (M2) — a held M1 claim refuses the menu Next; releasing it lets the advance target the carrier', async () => {
    const playbackNext = vi.fn(async () => {});
    const setPlaybackPaused = vi.fn(async () => {});
    render(<ContextMenu onOpenSettings={() => {}} />);
    let token: number | null = null;
    try {
      await act(async () => {
        useAppStore.setState({
          settings: { multiMonitorMode: 'span' } as never,
          monitors: [
            { monitorId: 'M1', name: 'Span source', isPrimary: true, userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: 'wp-span-source46' },
            { monitorId: 'M2', name: 'Spanned', userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null, spanSourceId: 'M1' },
          ] as never,
          selectedMonitorId: 'M2',
          playbackNext, setPlaybackPaused,
        } as never);
      });
      // Another surface holds the shared claim for the DRAWN display (M1).
      token = tryBeginPlaybackNext('M1');
      expect(token).not.toBeNull();
      await act(async () => { fireEvent.contextMenu(document.body); });
      const nextItem = screen.getByRole('menuitem', { name: 'Next wallpaper' });
      await act(async () => { fireEvent.click(nextItem); });
      // Keyed on the carrier (M2) this would have advanced; keyed on the
      // drawn span source (M1) the item renders disabled (round-55):
      // clicking it is an inert no-op — no advance, no busy toast.
      expect(playbackNext).not.toHaveBeenCalled();
      expect(useFeedback.getState().toasts.some((t) => t.tone === 'error' && t.message.includes('already in progress'))).toBe(false);
      // Release the drawn claim: the same menu Next now advances — still
      // TARGETING the carrier M2 (only the claim keys on the drawn entry).
      endPlaybackNext('M1', token);
      token = null;
      await act(async () => { fireEvent.contextMenu(document.body); });
      await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Next wallpaper' })); });
      expect(playbackNext).toHaveBeenCalledTimes(1);
      expect(playbackNext).toHaveBeenCalledWith('M2');
    } finally {
      if (token !== null) endPlaybackNext('M1', token);
    }
  });

  it('rejected-but-landed Next: item moved under the rejection → warn-only, no error toast; same item + landed → error toast; same item + never lands (3 attempts) → error toast', async () => {
    const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const setPlaybackPaused = vi.fn(async () => {});
    render(<ContextMenu onOpenSettings={() => {}} />);
    const baseMonitor = { monitorId: 'M1', name: 'M1', userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: 'wp-before46' };
    const seed = async (playbackNext: ReturnType<typeof vi.fn>, refreshLive: ReturnType<typeof vi.fn>) => {
      useFeedback.setState({ toasts: [], confirm: null, confirmQueue: [] });
      await act(async () => {
        useAppStore.setState({
          monitors: [{ ...baseMonitor }] as never,
          selectedMonitorId: 'M1',
          playbackNext, setPlaybackPaused, refreshLive,
        } as never);
      });
      await act(async () => { fireEvent.contextMenu(document.body); });
      await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Next wallpaper' })); });
    };
    try {
      // Phase A — rejected BUT LANDED (drawn item moved during the flight):
      // warn-only; the error toast would false-error over a working advance.
      {
        const refreshLive = vi.fn(async () => {
          await act(async () => {
            useAppStore.setState((s) => ({
              monitors: s.monitors.map((m) => (m.monitorId === 'M1' ? { ...m, name: 'M1 landed46' } : m)),
            }));
          });
        });
        const playbackNext = vi.fn(async () => {
          await act(async () => {
            useAppStore.setState((s) => ({
              monitors: s.monitors.map((m) => (m.monitorId === 'M1' ? { ...m, activeWallpaperId: 'wp-after46' } : m)),
            }));
          });
          throw new Error('advance report failed46-A');
        });
        await seed(playbackNext, refreshLive);
        await waitFor(() => expect(warnSpy).toHaveBeenCalledWith('Advanced but the next-item report failed', expect.any(Error)));
        await act(async () => {});
        expect(refreshLive).toHaveBeenCalledTimes(1);
        expect(useFeedback.getState().toasts.filter((t) => t.tone === 'error')).toEqual([]);
      }
      // Phase B — rejected, item UNCHANGED, but the refresh lands a fresh
      // snapshot: break out of the loop and toast the original error.
      {
        const refreshLive = vi.fn(async () => {
          await act(async () => {
            useAppStore.setState((s) => ({
              monitors: s.monitors.map((m) => (m.monitorId === 'M1' ? { ...m, name: 'M1 landed46-B' } : m)),
            }));
          });
        });
        const playbackNext = vi.fn(async () => { throw new Error('advance failed46-B'); });
        await seed(playbackNext, refreshLive);
        await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error' && t.message.includes('advance failed46-B'))).toBe(true));
        expect(refreshLive).toHaveBeenCalledTimes(1);
      }
      // Phase C — rejected, item unchanged, refresh NEVER lands (tuple
      // identical): exactly 3 verification attempts, then the error toast.
      {
        const refreshLive = vi.fn(async () => {});
        const playbackNext = vi.fn(async () => { throw new Error('advance failed46-C'); });
        await seed(playbackNext, refreshLive);
        await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error' && t.message.includes('advance failed46-C'))).toBe(true));
        expect(refreshLive).toHaveBeenCalledTimes(3);
      }
    } finally {
      warnSpy.mockRestore();
    }
  });

  it('round-48 #95: editable-flip DURING await legs — readOnly/type/disabled flips landing while the clipboard await is pending lose intent: no paste, no cut-insert, no late toast', async () => {
    const byLabel = (items: ReturnType<typeof contextMenuItems>, label: string) => items.find((i) => i.label === label)!;
    const exec = vi.fn(() => false);
    Object.defineProperty(document, 'execCommand', { configurable: true, value: exec });
    const restoreClipboard = () => {
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => '') } });
    };
    const makeField = () => {
      const field = document.createElement('input');
      field.value = 'hello';
      document.body.appendChild(field);
      field.focus();
      field.setSelectionRange(1, 3);
      return field;
    };
    try {
      // Phase A — PASTE, readOnly flips during the readText await:
      // the clipboard agonist resolves 'XYZ' but nothing is pasted.
      {
        useFeedback.setState({ toasts: [] });
        let releaseRead!: (v: string) => void;
        const readGate = new Promise<string>((resolve) => { releaseRead = resolve; });
        const readText = vi.fn(() => readGate);
        Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText } });
        const field = makeField();
        try {
          const run = byLabel(contextMenuItems(field, actions()), 'Paste').run();
          await vi.waitFor(() => expect(readText).toHaveBeenCalledTimes(1));
          field.readOnly = true; // flip DURING the await
          releaseRead('XYZ');
          await run;
          expect(field.value).toBe('hello'); // no paste landed
          expect(useFeedback.getState().toasts).toEqual([]);
        } finally { field.remove(); }
      }
      // Phase B — PASTE, type flips text→checkbox during the await:
      // fieldStillEditable fails — no paste into the flipped control.
      {
        useFeedback.setState({ toasts: [] });
        let releaseRead!: (v: string) => void;
        const readGate = new Promise<string>((resolve) => { releaseRead = resolve; });
        const readText = vi.fn(() => readGate);
        Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText } });
        const field = makeField();
        try {
          const run = byLabel(contextMenuItems(field, actions()), 'Paste').run();
          await vi.waitFor(() => expect(readText).toHaveBeenCalledTimes(1));
          field.type = 'checkbox'; // flip DURING the await
          releaseRead('XYZ');
          await run;
          expect(field.value).not.toContain('XYZ'); // flipped control not pasted into
          expect(useFeedback.getState().toasts).toEqual([]);
        } finally { field.remove(); }
      }
      // Phase C — CUT fallback (execCommand false), disabled flips
      // during the writeText await: insertText('') must NOT run —
      // value and selection intact, no toast.
      {
        useFeedback.setState({ toasts: [] });
        exec.mockClear();
        let releaseWrite!: () => void;
        const writeGate = new Promise<void>((resolve) => { releaseWrite = resolve; });
        const writeText = vi.fn(() => writeGate);
        Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText, readText: vi.fn(async () => '') } });
        const field = makeField();
        try {
          const run = byLabel(contextMenuItems(field, actions()), 'Cut').run();
          await vi.waitFor(() => expect(writeText).toHaveBeenCalledWith('el'));
          field.disabled = true; // flip DURING the await
          releaseWrite();
          await run;
          expect(field.value).toBe('hello'); // selection NOT deleted
          expect(exec).not.toHaveBeenCalledWith('insertText', false, '');
          expect(useFeedback.getState().toasts).toEqual([]);
          field.disabled = false;
          expect(field.selectionStart).toBe(1);
          expect(field.selectionEnd).toBe(3);
        } finally { field.remove(); }
      }
      // Phase D — COPY fallback, type flips to password during the
      // writeText await AND the write rejects late: intent lost —
      // no toast over the flipped field.
      {
        useFeedback.setState({ toasts: [] });
        let rejectWrite!: (err: Error) => void;
        const writeGate = new Promise<void>((_resolve, reject) => { rejectWrite = reject; });
        const writeText = vi.fn(() => writeGate);
        Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText, readText: vi.fn(async () => '') } });
        const field = makeField();
        try {
          const run = byLabel(contextMenuItems(field, actions()), 'Copy').run();
          await vi.waitFor(() => expect(writeText).toHaveBeenCalledWith('el'));
          field.type = 'password'; // flip DURING the await
          rejectWrite(new Error('write denied late48'));
          await run;
          expect(field.value).toBe('hello');
          expect(useFeedback.getState().toasts).toEqual([]);
        } finally { field.remove(); }
      }
    } finally {
      delete (document as unknown as Record<string, unknown>).execCommand;
      restoreClipboard();
      useFeedback.setState({ toasts: [] });
    }
  });

});

describe('round-53 #95 ContextMenu CE branch legs', () => {
  afterEach(() => {
    cleanup();
    window.getSelection()?.removeAllRanges();
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => '') } });
    useAppStore.setState(initialStoreState, true);
  });
  const byLabel = (items: ReturnType<typeof contextMenuItems>, label: string) => items.find((i) => i.label === label)!;
  const setClipboard = (value: unknown) => Object.defineProperty(navigator, 'clipboard', { configurable: true, value });
  const selectRange = (node: Node, start: number, end: number) => {
    const range = document.createRange();
    range.setStart(node, start);
    range.setEnd(node, end);
    window.getSelection()?.removeAllRanges();
    window.getSelection()?.addRange(range);
    return range;
  };
  const makeHost = (text: string) => {
    const host = document.createElement('div');
    host.setAttribute('contenteditable', 'true');
    const mid = document.createElement('div');
    const span = document.createElement('span');
    span.textContent = text;
    mid.appendChild(span);
    host.appendChild(mid);
    document.body.appendChild(host);
    return { host, mid, span, textNode: span.firstChild! };
  };

  it('CE nested host: element AND text-node targets deep inside the host offer the CE items; Copy copies the host subrange, Cut deletes it + fires input, Select all ranges the host contents', async () => {
    const writeText = vi.fn(async () => {});
    setClipboard({ writeText, readText: vi.fn(async () => '') });
    const { host, span, textNode } = makeHost('hello brave world');
    try {
      selectRange(textNode, 0, 5);
      for (const target of [span, textNode] as EventTarget[]) {
        const items = contextMenuItems(target, actions());
        expect(items.map((i) => i.label)).toEqual(['Cut', 'Copy', 'Paste', 'Select all', 'Next wallpaper', 'Pause all', 'Settings']);
        expect(byLabel(items, 'Cut').disabled).toBe(false);
        expect(byLabel(items, 'Copy').disabled).toBe(false);
        expect(byLabel(items, 'Paste').disabled).toBe(false);
        expect(byLabel(items, 'Select all').disabled).toBe(false);
      }
      await byLabel(contextMenuItems(span, actions()), 'Copy').run();
      expect(writeText).toHaveBeenCalledWith('hello');
      const inputs: Event[] = [];
      host.addEventListener('input', (e) => inputs.push(e));
      await byLabel(contextMenuItems(span, actions()), 'Cut').run();
      expect(host.textContent).toBe(' brave world');
      expect(inputs).toHaveLength(1);
      await byLabel(contextMenuItems(span, actions()), 'Select all').run();
      expect(window.getSelection()?.toString()).toBe(' brave world');
    } finally {
      host.remove();
    }
  });

  it('CE inert disables: an inert ancestor (then the host itself inert, then inert flipped AFTER build) disables Cut/Copy/Paste/Select all and makes their runs no-ops', async () => {
    const writeText = vi.fn(async () => {});
    setClipboard({ writeText, readText: vi.fn(async () => 'XX') });
    const wrapper = document.createElement('div');
    const { host, span, textNode } = makeHost('hello inert world');
    document.body.appendChild(wrapper);
    wrapper.appendChild(host);
    try {
      selectRange(textNode, 0, 5);
      // Inert ANCESTOR at build: every CE item disabled.
      wrapper.setAttribute('inert', '');
      const inertItems = contextMenuItems(span, actions());
      for (const label of ['Cut', 'Copy', 'Paste', 'Select all']) {
        expect(byLabel(inertItems, label).disabled, label).toBe(true);
      }
      await byLabel(inertItems, 'Copy').run();
      expect(writeText).not.toHaveBeenCalled();
      expect(host.textContent).toBe('hello inert world');
      // Host ITSELF inert (ancestor cleared first).
      wrapper.removeAttribute('inert');
      host.setAttribute('inert', '');
      const selfInertItems = contextMenuItems(span, actions());
      for (const label of ['Cut', 'Copy', 'Paste', 'Select all']) {
        expect(byLabel(selfInertItems, label).disabled, label).toBe(true);
      }
      // Post-build flip: built enabled, inerted behind the menu — run is a no-op.
      host.removeAttribute('inert');
      const built = contextMenuItems(span, actions());
      expect(byLabel(built, 'Cut').disabled).toBe(false);
      host.setAttribute('inert', '');
      await byLabel(built, 'Cut').run();
      expect(writeText).not.toHaveBeenCalled();
      expect(host.textContent).toBe('hello inert world');
    } finally {
      wrapper.remove();
      host.remove();
    }
  });

  it('CE paste range legs: a collapsed caret in the host pastes + fires input; a range reaching OUTSIDE the host and a range inside a contenteditable=false island are both rejected (no clipboard read/write, text intact)', async () => {
    // Happy path first.
    {
      const readText = vi.fn(async () => 'XYZ');
      const writeText = vi.fn(async () => {});
      setClipboard({ writeText, readText });
      const { host, span, textNode } = makeHost('hello world');
      try {
        selectRange(textNode, 5, 5);
        const inputs: Event[] = [];
        host.addEventListener('input', (e) => inputs.push(e));
        await byLabel(contextMenuItems(span, actions()), 'Paste').run();
        expect(readText).toHaveBeenCalledTimes(1);
        expect(host.textContent).toBe('helloXYZ world');
        expect(inputs).toHaveLength(1);
      } finally { host.remove(); }
    }
    // Cross-boundary range: start in host, end outside -> Paste never reads.
    {
      const readText = vi.fn(async () => 'XYZ');
      setClipboard({ writeText: vi.fn(async () => {}), readText });
      const { host, span, textNode } = makeHost('inside text');
      const outside = document.createElement('div');
      outside.textContent = 'outside';
      document.body.appendChild(outside);
      try {
        const range = document.createRange();
        range.setStart(textNode, 0);
        range.setEnd(outside.firstChild!, 3);
        window.getSelection()?.removeAllRanges();
        window.getSelection()?.addRange(range);
        await byLabel(contextMenuItems(span, actions()), 'Paste').run();
        expect(readText).not.toHaveBeenCalled();
        expect(host.textContent).toBe('inside text');
        expect(outside.textContent).toBe('outside');
      } finally { host.remove(); outside.remove(); }
    }
    // Island range: fully inside the host DOM but inside a
    // contenteditable=false island -> not an editable selection.
    {
      const writeText = vi.fn(async () => {});
      setClipboard({ writeText, readText: vi.fn(async () => '') });
      const { host, span } = makeHost('host text');
      const island = document.createElement('div');
      island.setAttribute('contenteditable', 'false');
      island.textContent = 'island words';
      host.appendChild(island);
      try {
        selectRange(island.firstChild!, 0, 6);
        const items = contextMenuItems(span, actions());
        expect(byLabel(items, 'Copy').disabled).toBe(true); // some=false: island range rejected
        expect(byLabel(items, 'Cut').disabled).toBe(true);
        await byLabel(items, 'Copy').run();
        expect(writeText).not.toHaveBeenCalled();
        expect(host.textContent).toBe('host textisland words');
      } finally { host.remove(); }
    }
  });

  it('round-54 #95 CE MUTATION-DURING-AWAIT cut: selection moved to a DIFFERENT range holding the SAME text during the clipboard await aborts the cut (range-identity recheck) — neither occurrence is deleted and no input fires; the unmoved control twin cuts', async () => {
    let releaseWrite!: () => void;
    const writeGate = new Promise<void>((resolve) => { releaseWrite = resolve; });
    const writeText = vi.fn(async () => { await writeGate; });
    setClipboard({ writeText, readText: vi.fn(async () => '') });
    const { host, span, textNode } = makeHost('hello brave hello world');
    try {
      const inputs: Event[] = [];
      host.addEventListener('input', (e) => inputs.push(e));
      selectRange(textNode, 0, 5); // first "hello"
      const items = contextMenuItems(span, actions());
      const cutting = byLabel(items, 'Cut').run() as unknown as Promise<void>;
      await vi.waitFor(() => expect(writeText).toHaveBeenCalledTimes(1));
      // During the await the selection moves to the SECOND "hello" (same
      // text, different range identity):
      selectRange(textNode, 12, 17);
      releaseWrite();
      await cutting;
      expect(host.textContent).toBe('hello brave hello world'); // nothing deleted anywhere
      expect(inputs).toHaveLength(0);
      // Control: unmoved selection cuts the captured range.
      selectRange(textNode, 0, 5);
      setClipboard({ writeText: vi.fn(async () => {}), readText: vi.fn(async () => '') });
      await byLabel(contextMenuItems(span, actions()), 'Cut').run();
      expect(host.textContent).toBe(' brave hello world');
      expect(inputs).toHaveLength(1);
    } finally {
      host.remove();
    }
  });

  it('round-54 #95 CE MUTATION-DURING-AWAIT paste: caret moved during the clipboard read aborts the paste (snapshot recheck) — nothing inserted at either position and no input fires; the unmoved control twin pastes at the caret', async () => {
    let releaseRead!: () => void;
    const readGate = new Promise<void>((resolve) => { releaseRead = resolve; });
    const readText = vi.fn(async () => { await readGate; return 'PASTE54'; });
    setClipboard({ writeText: vi.fn(async () => {}), readText });
    const { host, span, textNode } = makeHost('hello brave world');
    try {
      const inputs: Event[] = [];
      host.addEventListener('input', (e) => inputs.push(e));
      selectRange(textNode, 5, 5); // caret after "hello"
      const pasting = byLabel(contextMenuItems(span, actions()), 'Paste').run() as unknown as Promise<void>;
      await vi.waitFor(() => expect(readText).toHaveBeenCalledTimes(1));
      selectRange(textNode, 11, 11); // caret moves during the await
      releaseRead();
      await pasting;
      expect(host.textContent).toBe('hello brave world'); // inserted NOWHERE
      expect(inputs).toHaveLength(0);
      // Control: unmoved caret pastes.
      selectRange(textNode, 5, 5);
      setClipboard({ writeText: vi.fn(async () => {}), readText: vi.fn(async () => 'PASTE54') });
      await byLabel(contextMenuItems(span, actions()), 'Paste').run();
      expect(host.textContent).toBe('helloPASTE54 brave world');
      expect(inputs).toHaveLength(1);
    } finally {
      host.remove();
    }
  });

  it('round-55 #95 CE paste REJECTING-read drift twin: a clipboard read that REJECTS after the caret moved during the await surfaces NO toast (drift-check in the rejection leg); the unmoved control twin toasts the failure', async () => {
    const { host, span, textNode } = makeHost('hello brave world');
    try {
      useFeedback.setState({ toasts: [] });
      let rejectRead!: (e: unknown) => void;
      const readGate = new Promise<string>((_resolve, reject) => { rejectRead = reject; });
      const readText = vi.fn(() => readGate);
      setClipboard({ writeText: vi.fn(async () => {}), readText });
      selectRange(textNode, 5, 5);
      const pasting = byLabel(contextMenuItems(span, actions()), 'Paste').run() as unknown as Promise<void>;
      await vi.waitFor(() => expect(readText).toHaveBeenCalledTimes(1));
      selectRange(textNode, 11, 11); // caret drifts during the read
      rejectRead(new Error('clipboard read exploded55'));
      await pasting;
      expect(host.textContent).toBe('hello brave world');
      expect(useFeedback.getState().toasts.some((t) => t.message.includes('clipboard read exploded55'))).toBe(false); // NO toast over drift
      // Control: same rejection with the caret unmoved DOES toast.
      useFeedback.setState({ toasts: [] });
      selectRange(textNode, 5, 5);
      setClipboard({
        writeText: vi.fn(async () => {}),
        readText: vi.fn(async () => { throw new Error('clipboard read exploded55'); }),
      });
      await byLabel(contextMenuItems(span, actions()), 'Paste').run();
      expect(useFeedback.getState().toasts.some((t) => t.message.includes('clipboard read exploded55'))).toBe(true);
      expect(host.textContent).toBe('hello brave world');
    } finally {
      host.remove();
    }
  });

  it('round-56 #95 CE valid-value variants: only the enumerated true states ("", "true", "plaintext-only", ASCII case/whitespace-insensitive) claim an editable host — "yes"/"1"/"tru"/"plaintext"/"truex" spellings fall through to the generic menu with NO editing items', async () => {
    setClipboard({ writeText: vi.fn(async () => {}), readText: vi.fn(async () => '') });
    const variants: Array<[string, boolean]> = [
      ['', true],
      ['true', true],
      ['TRUE', true],
      [' true ', true],
      ['plaintext-only', true],
      ['PlainText-Only', true],
      ['yes', false],
      ['1', false],
      ['tru', false],
      ['plaintext', false],
      ['truex', false],
    ];
    for (const [attr, editable] of variants) {
      const host = document.createElement('div');
      host.setAttribute('contenteditable', attr);
      const span = document.createElement('span');
      span.textContent = 'variant text56';
      host.appendChild(span);
      document.body.appendChild(host);
      try {
        selectRange(span.firstChild!, 0, 7);
        const items = contextMenuItems(span, actions());
        const labels = items.map((i) => i.label);
        if (editable) {
          expect(labels, JSON.stringify(attr)).toEqual(['Cut', 'Copy', 'Paste', 'Select all', 'Next wallpaper', 'Pause all', 'Settings']);
          expect(byLabel(items, 'Copy').disabled, JSON.stringify(attr)).toBe(false);
        } else {
          // Not an editable host: no CE editing items — only the generic
          // selection-Copy entry (the selected text is still copyable).
          expect(labels, JSON.stringify(attr)).toEqual(['Copy', 'Next wallpaper', 'Pause all', 'Settings']);
        }
      } finally {
        host.remove();
      }
    }
  });

  it('round-56 #95 fieldset-disabled leg: an input inside a disabled <fieldset> (past its first legend) builds DISABLED editing items and its runs no-op, while a legend-contained input stays enabled; disabling the fieldset AFTER build also blocks the run (shared :disabled recheck)', async () => {
    const writeText = vi.fn(async () => {});
    setClipboard({ writeText, readText: vi.fn(async () => 'XX') });
    const fieldset = document.createElement('fieldset');
    fieldset.disabled = true;
    const legend = document.createElement('legend');
    const legendInput = document.createElement('input');
    legendInput.value = 'legend56';
    legend.appendChild(legendInput);
    fieldset.appendChild(legend);
    const bodyInput = document.createElement('input');
    bodyInput.value = 'fieldset56';
    fieldset.appendChild(bodyInput);
    document.body.appendChild(fieldset);
    try {
      // Past-legend input: fieldset-disabled at build (its own IDL
      // `disabled` is false — only :disabled matching sees it).
      expect(bodyInput.disabled).toBe(false);
      expect(bodyInput.matches(':disabled')).toBe(true);
      bodyInput.focus();
      bodyInput.setSelectionRange(0, 5);
      const items = contextMenuItems(bodyInput, actions());
      for (const label of ['Cut', 'Copy', 'Paste', 'Select all']) {
        expect(byLabel(items, label).disabled, label).toBe(true);
      }
      await byLabel(items, 'Copy').run();
      expect(writeText).not.toHaveBeenCalled();
      expect(bodyInput.value).toBe('fieldset56');
      // Legend-contained input: fieldset disabling does not reach it.
      legendInput.focus();
      legendInput.setSelectionRange(0, 6);
      const legendItems = contextMenuItems(legendInput, actions());
      expect(byLabel(legendItems, 'Copy').disabled).toBe(false);
      expect(byLabel(legendItems, 'Cut').disabled).toBe(false);
      await byLabel(legendItems, 'Copy').run();
      expect(writeText).toHaveBeenCalledWith('legend');
      // Post-build flip: built enabled, fieldset disabled behind the
      // menu — the run recheck (shared fieldIsDisabled) blocks it.
      fieldset.disabled = false;
      bodyInput.focus();
      bodyInput.setSelectionRange(0, 5);
      const built = contextMenuItems(bodyInput, actions());
      expect(byLabel(built, 'Cut').disabled).toBe(false);
      fieldset.disabled = true;
      writeText.mockClear();
      await byLabel(built, 'Cut').run();
      expect(writeText).not.toHaveBeenCalled();
      expect(bodyInput.value).toBe('fieldset56');
    } finally {
      fieldset.remove();
    }
  });
});

