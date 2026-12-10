// @vitest-environment jsdom
// tests/windowsCaption.test.tsx — Windows-style minimize / maximize / close buttons (issue #7).
import { afterEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';

type ResizeHandler = () => void | Promise<void>;
let resizeHandler: ResizeHandler | null = null;
const resizeUnlisten = vi.fn();

const win = {
  minimize: vi.fn(async () => {}),
  toggleMaximize: vi.fn(async () => { win.max = !win.max; }),
  isMaximized: vi.fn(async () => win.max),
  hide: vi.fn(async () => {}),
  close: vi.fn(async () => {}),
  // Capture the component's resize callback (instead of discarding it) so a
  // test can fire a window resize and watch the button label follow.
  onResized: vi.fn(async (cb: ResizeHandler) => { resizeHandler = cb; return resizeUnlisten; }),
  max: false,
};
vi.mock('@tauri-apps/api/window', () => ({ getCurrentWindow: () => win }));

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke: (...args: unknown[]) => invokeMock(...args) }));

import { WindowsCaptionButtons } from '../src/components/WindowControls';

afterEach(() => { cleanup(); vi.clearAllMocks(); win.max = false; resizeHandler = null; });

describe('WindowsCaptionButtons', () => {
  it('shows minimize, maximize and close in Windows order', async () => {
    await act(async () => { render(<WindowsCaptionButtons />); });
    const labels = screen.getAllByRole('button').map((b) => b.getAttribute('aria-label'));
    expect(labels).toEqual(['Minimize window', 'Maximize window', 'Hide window']);
  });

  it('starts as Restore when the window is already maximized', async () => {
    win.max = true;
    await act(async () => { render(<WindowsCaptionButtons />); });
    expect(screen.getByRole('button', { name: 'Restore window' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Maximize window' })).toBeNull();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Restore window' })); });
    expect(win.toggleMaximize).toHaveBeenCalledTimes(1);
    expect(await screen.findByRole('button', { name: 'Maximize window' })).toBeTruthy();
  });

  it('flips Maximize to Restore when a window resize reports the window maximized', async () => {
    await act(async () => { render(<WindowsCaptionButtons />); });
    expect(screen.getByRole('button', { name: 'Maximize window' })).toBeTruthy();
    expect(win.onResized).toHaveBeenCalledTimes(1);
    expect(resizeHandler).not.toBeNull();
    // The OS maximized the window behind our back; the resize event is how
    // the caption buttons learn about it.
    win.max = true;
    await act(async () => { await resizeHandler!(); });
    expect(screen.getByRole('button', { name: 'Restore window' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Maximize window' })).toBeNull();
    win.max = false;
    await act(async () => { await resizeHandler!(); });
    expect(screen.getByRole('button', { name: 'Maximize window' })).toBeTruthy();
  });

  it('unsubscribes immediately when the resize subscription resolves after unmount', async () => {
    const lateUnlisten = vi.fn();
    let lateResolve!: (fn: () => void) => void;
    win.onResized.mockImplementationOnce((() => new Promise<() => void>((resolve) => { lateResolve = resolve; })) as never);
    const { unmount } = render(<WindowsCaptionButtons />);
    unmount();
    // The subscription lands after unmount: it must be torn down at once
    // instead of leaking a live resize handler on a dead component.
    await act(async () => { lateResolve(lateUnlisten); });
    expect(lateUnlisten).toHaveBeenCalledTimes(1);
  });

  it('unsubscribes from resize events on unmount', async () => {
    let unmount: () => void = () => {};
    await act(async () => { ({ unmount } = render(<WindowsCaptionButtons />)); });
    await act(async () => {});
    expect(resizeHandler).not.toBeNull();
    unmount();
    expect(resizeUnlisten).toHaveBeenCalledTimes(1);
  });

  it('minimizes, toggles maximize to restore, and close hides to the tray', async () => {
    invokeMock.mockResolvedValue(true);
    await act(async () => { render(<WindowsCaptionButtons />); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Minimize window' })); });
    expect(win.minimize).toHaveBeenCalledTimes(1);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Maximize window' })); });
    expect(win.toggleMaximize).toHaveBeenCalledTimes(1);
    expect(await screen.findByRole('button', { name: 'Restore window' })).toBeTruthy();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Hide window' })); });
    expect(win.hide).toHaveBeenCalledTimes(1);
    expect(win.close).not.toHaveBeenCalled();
  });

  it('close quits for real when no reopenable tray exists', async () => {
    invokeMock.mockResolvedValue(false);
    await act(async () => { render(<WindowsCaptionButtons />); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Hide window' })); });
    expect(win.close).toHaveBeenCalledTimes(1);
    expect(win.hide).not.toHaveBeenCalled();
  });

  it('close fails closed (quits) when the reopenable query rejects', async () => {
    invokeMock.mockRejectedValue(new Error('ipc down'));
    await act(async () => { render(<WindowsCaptionButtons />); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Hide window' })); });
    expect(win.close).toHaveBeenCalledTimes(1);
    expect(win.hide).not.toHaveBeenCalled();
  });
});
