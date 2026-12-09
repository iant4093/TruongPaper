// @vitest-environment jsdom
// tests/contextMenu.test.tsx — the app's own right-click menu.
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { ContextMenu, contextMenuItems } from '../src/components/ContextMenu';

const actions = (over: Partial<Parameters<typeof contextMenuItems>[1]> = {}) => ({
  next: vi.fn(),
  togglePause: vi.fn(),
  paused: false,
  canNext: true,
  openSettings: vi.fn(),
  ...over,
});

describe('context menu', () => {
  afterEach(cleanup);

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

  it('moves with the arrow keys (skipping disabled Next) and runs the highlighted entry with Enter', async () => {
    const openSettings = vi.fn();
    render(<ContextMenu onOpenSettings={openSettings} />);
    await act(async () => { fireEvent.contextMenu(document.body); });
    const menu = screen.getByRole('menu');
    // No display in the store here, so Next is disabled and must be skipped.
    await act(async () => { fireEvent.keyDown(menu, { key: 'ArrowDown' }); });
    expect(screen.getByRole('menuitem', { name: 'Pause all' }).className).toContain('is-highlighted');
    expect(screen.getByRole('menuitem', { name: 'Next wallpaper' }).className).not.toContain('is-highlighted');
    await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'ArrowDown' }); });
    expect(screen.getByRole('menuitem', { name: 'Settings' }).className).toContain('is-highlighted');
    await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'Enter' }); });
    expect(openSettings).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole('menu')).toBeNull();
  });

  it('closes with Escape', async () => {
    render(<ContextMenu onOpenSettings={() => {}} />);
    await act(async () => { fireEvent.contextMenu(document.body); });
    await act(async () => { fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' }); });
    expect(screen.queryByRole('menu')).toBeNull();
  });
});
