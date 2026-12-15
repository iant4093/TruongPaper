// @vitest-environment jsdom
// tests/windowsCaption.test.tsx — Windows-style minimize / maximize / close buttons (issue #7).
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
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
const getterThrows = { value: false };
vi.mock('@tauri-apps/api/window', () => ({ getCurrentWindow: () => { if (getterThrows.value) throw new Error('window getter down'); return win; } }));

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke: (...args: unknown[]) => invokeMock(...args) }));

import { WindowControls, WindowsCaptionButtons, isWindowsPlatform } from '../src/components/WindowControls';

/** Restore every win/invoke mock to its DEFAULT implementation (round-20
 *  #96): vi.clearAllMocks alone keeps implementations installed by earlier
 *  tests (mockResolvedValue/mockImplementation), so a later test's
 *  "invoke unset" or default-toggle assumption silently breaks. mockReset
 *  drops impls + queues + calls; the defaults are then re-installed. */
const restoreMockDefaults = () => {
  win.minimize.mockReset();
  win.minimize.mockImplementation(async () => {});
  win.toggleMaximize.mockReset();
  win.toggleMaximize.mockImplementation(async () => { win.max = !win.max; });
  win.isMaximized.mockReset();
  win.isMaximized.mockImplementation(async () => win.max);
  win.hide.mockReset();
  win.hide.mockImplementation(async () => {});
  win.close.mockReset();
  win.close.mockImplementation(async () => {});
  resizeUnlisten.mockReset();
  win.onResized.mockReset();
  win.onResized.mockImplementation(async (cb: ResizeHandler) => { resizeHandler = cb; return resizeUnlisten; });
  invokeMock.mockReset();
  win.max = false;
  resizeHandler = null;
  getterThrows.value = false;
};

beforeEach(restoreMockDefaults);
afterEach(() => { cleanup(); restoreMockDefaults(); });

describe('WindowsCaptionButtons', () => {
  it('shows minimize, maximize and close in Windows order', async () => {
    await act(async () => { render(<WindowsCaptionButtons />); });
    const labels = screen.getAllByRole('button').map((b) => b.getAttribute('aria-label'));
    // No tray query answered (invoke unset here): the close button must not
    // promise "Hide" when the click would actually quit, so its label is
    // 'Close window' until tray_is_reopenable confirms hide-to-tray.
    expect(labels).toEqual(['Minimize window', 'Maximize window', 'Close window']);
  });

  it('minimize/close GLYPHS and the Hide TITLE are pinned (not just aria-labels)', async () => {
    // Glyph kinds are structurally distinct paths — a minimize/close
    // kind mix-up under correct labels would pass label-only pins.
    // With a reopenable tray confirmed, the close button's TITLE must
    // promise 'Close (hide to tray)' to match its 'Hide window' label
    // (and Minimize's title is 'Minimize').
    invokeMock.mockResolvedValue(true);
    await act(async () => { render(<WindowsCaptionButtons />); });
    const minimizeBtn = await screen.findByRole('button', { name: 'Minimize window' });
    expect(minimizeBtn.getAttribute('title')).toBe('Minimize');
    const minimizePath = minimizeBtn.querySelector('svg path')!;
    expect(minimizePath.getAttribute('d')).toBe('M0 5.5h10');
    expect(minimizeBtn.querySelectorAll('svg rect')).toHaveLength(0);
    const hideBtn = await screen.findByRole('button', { name: 'Hide window' });
    expect(hideBtn.getAttribute('title')).toBe('Close (hide to tray)');
    const closePath = hideBtn.querySelector('svg path')!;
    expect(closePath.getAttribute('d')).toBe('M0.5 0.5l9 9M9.5 0.5l-9 9');
    expect(hideBtn.querySelectorAll('svg rect')).toHaveLength(0);
    // The two glyphs are not interchangeable.
    expect(minimizePath.getAttribute('d')).not.toBe(closePath.getAttribute('d'));
  });

  it('starts as Restore when the window is already maximized', async () => {
    win.max = true;
    await act(async () => { render(<WindowsCaptionButtons />); });
    expect(screen.getByRole('button', { name: 'Restore window' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Maximize window' })).toBeNull();
    // GLYPH kind pinned DISTINCTLY (not just the aria-label): the restore
    // glyph is the overlapping-squares pair (a 7×7 rect PLUS a path),
    // structurally different from the maximize glyph's single 9×9 rect.
    // Neither carries a stroke-dasharray (that belongs to the unknown
    // pre-sync glyph) — a kind mix-up rendering maximize's rect under the
    // Restore label would fail these, not just the label assertions.
    const restoreBtn = screen.getByRole('button', { name: 'Restore window' });
    const restoreSvg = restoreBtn.querySelector('svg')!;
    expect(restoreSvg.querySelectorAll('rect')).toHaveLength(1);
    expect(restoreSvg.querySelector('rect')!.getAttribute('width')).toBe('7');
    expect(restoreSvg.querySelector('rect')!.getAttribute('x')).toBe('0.5');
    expect(restoreSvg.querySelector('rect')!.getAttribute('y')).toBe('2.5');
    expect(restoreSvg.querySelectorAll('path')).toHaveLength(1);
    // The restore path's geometry pinned exactly (round-23 #96): the
    // overlapping-squares shoulder path, not merely "some path".
    expect(restoreSvg.querySelector('path')!.getAttribute('d')).toBe('M2.5 2.5V1.5a1 1 0 0 1 1-1h5a1 1 0 0 1 1 1v5a1 1 0 0 1-1 1h-1');
    expect(restoreSvg.querySelector('[stroke-dasharray]')).toBeNull();
    const restoreHTML = restoreSvg.innerHTML; // snapshot: the same node re-renders in place
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Restore window' })); });
    expect(win.toggleMaximize).toHaveBeenCalledTimes(1);
    expect(await screen.findByRole('button', { name: 'Maximize window' })).toBeTruthy();
    const maximizeSvg = screen.getByRole('button', { name: 'Maximize window' }).querySelector('svg')!;
    expect(maximizeSvg.querySelectorAll('rect')).toHaveLength(1);
    expect(maximizeSvg.querySelector('rect')!.getAttribute('width')).toBe('9');
    expect(maximizeSvg.querySelector('rect')!.getAttribute('y')).toBe('0.5');
    expect(maximizeSvg.querySelectorAll('path')).toHaveLength(0);
    expect(maximizeSvg.querySelector('[stroke-dasharray]')).toBeNull();
    expect(maximizeSvg.innerHTML).not.toBe(restoreHTML);
  });

  it('toggle click RE-QUERIES isMaximized after toggleMaximize (a toggle that does not flip win.max leaves the label unchanged) — both variants', async () => {
    // The default mock toggle flips win.max, so the toggle-click test above
    // cannot distinguish a genuine re-query from an optimistic local flip.
    // Here the toggle mock does NOT flip win.max: only a post-toggle
    // isMaximized() re-query can leave the label correct.
    win.max = true;
    await act(async () => { render(<WindowsCaptionButtons />); });
    expect(screen.getByRole('button', { name: 'Restore window' })).toBeTruthy();
    win.isMaximized.mockClear();
    win.toggleMaximize.mockImplementationOnce(async () => {});
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Restore window' })); });
    expect(win.toggleMaximize).toHaveBeenCalledTimes(1);
    expect(win.isMaximized).toHaveBeenCalledTimes(1); // exactly the re-query
    expect(screen.getByRole('button', { name: 'Restore window' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Maximize window' })).toBeNull();
    // Traffic-light twin: maximized=false, toggle does not flip, the
    // re-query (false) keeps Maximize (an optimistic flip would show Restore).
    cleanup();
    win.max = false;
    await act(async () => { render(<WindowControls />); });
    expect(screen.getByRole('button', { name: 'Maximize window' })).toBeTruthy();
    win.isMaximized.mockClear();
    win.toggleMaximize.mockClear();
    win.toggleMaximize.mockImplementationOnce(async () => {});
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Maximize window' })); });
    expect(win.toggleMaximize).toHaveBeenCalledTimes(1);
    expect(win.isMaximized).toHaveBeenCalledTimes(1);
    expect(screen.getByRole('button', { name: 'Maximize window' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Restore window' })).toBeNull();
  });

  it('toggle click-path REJECTIONS: toggleMaximize reject skips the re-query; a rejecting re-query leaves the previous label (both swallowed)', async () => {
    // Toggle rejects: the async click handler throws BEFORE the re-query,
    // run()'s catch swallows it — label unchanged, isMaximized NOT called.
    await act(async () => { render(<WindowsCaptionButtons />); });
    expect(screen.getByRole('button', { name: 'Maximize window' })).toBeTruthy();
    win.isMaximized.mockClear();
    win.toggleMaximize.mockRejectedValueOnce(new Error('toggle down'));
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Maximize window' })); });
    await act(async () => {});
    expect(win.toggleMaximize).toHaveBeenCalledTimes(1);
    expect(win.isMaximized).not.toHaveBeenCalled();
    expect(screen.getByRole('button', { name: 'Maximize window' })).toBeTruthy();
    // Re-query rejects (toggle itself flips win.max to true): setMaximized
    // never runs, so the label stays at the PREVIOUS state (Maximize) —
    // an optimistic flip would wrongly show Restore here.
    win.isMaximized.mockClear();
    win.isMaximized.mockRejectedValueOnce(new Error('query down'));
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Maximize window' })); });
    await act(async () => {});
    expect(win.toggleMaximize).toHaveBeenCalledTimes(2);
    expect(win.max).toBe(true); // the (default mock) toggle did flip it
    expect(win.isMaximized).toHaveBeenCalledTimes(1);
    expect(screen.getByRole('button', { name: 'Maximize window' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Restore window' })).toBeNull();

    // Traffic-light TWINS (round-20 #96): WindowControls carries its own
    // copy of the toggle handler — the same two rejection legs must hold
    // there (toggle reject skips the re-query; re-query reject keeps the
    // previous label), not just on the Windows caption variant above.
    cleanup();
    win.max = false;
    await act(async () => { render(<WindowControls />); });
    expect(screen.getByRole('button', { name: 'Maximize window' })).toBeTruthy();
    win.isMaximized.mockClear();
    win.toggleMaximize.mockClear();
    win.toggleMaximize.mockRejectedValueOnce(new Error('toggle down'));
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Maximize window' })); });
    await act(async () => {});
    expect(win.toggleMaximize).toHaveBeenCalledTimes(1);
    expect(win.isMaximized).not.toHaveBeenCalled();
    expect(screen.getByRole('button', { name: 'Maximize window' })).toBeTruthy();
    // Re-query rejects on the traffic light: previous label stands.
    win.isMaximized.mockClear();
    win.isMaximized.mockRejectedValueOnce(new Error('query down'));
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Maximize window' })); });
    await act(async () => {});
    expect(win.toggleMaximize).toHaveBeenCalledTimes(2);
    expect(win.max).toBe(true);
    expect(win.isMaximized).toHaveBeenCalledTimes(1);
    expect(screen.getByRole('button', { name: 'Maximize window' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Restore window' })).toBeNull();
  });

  it('pending isMaximized (pre-flush): label is "Toggle window size" with the unknown dashed glyph until the sync lands', async () => {
    // Gate the mount sync: maximized stays null, so BOTH variants must
    // show the unknown state — 'Toggle window size' / 'Window size' with
    // the dashed-rect glyph — never a guessed Maximize/Restore.
    let resolveMax!: (v: boolean) => void;
    win.isMaximized.mockImplementationOnce(() => new Promise<boolean>((resolve) => { resolveMax = resolve; }));
    await act(async () => { render(<WindowsCaptionButtons />); });
    const pendingBtn = screen.getByRole('button', { name: 'Toggle window size' });
    expect(pendingBtn.getAttribute('title')).toBe('Window size');
    expect(screen.queryByRole('button', { name: 'Maximize window' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Restore window' })).toBeNull();
    const pendingRect = pendingBtn.querySelector('svg rect');
    expect(pendingRect?.getAttribute('stroke-dasharray')).toBe('2 2');
    // The sync lands false: flips to Maximize with the plain rect glyph.
    await act(async () => { resolveMax(false); });
    const maxBtn = await screen.findByRole('button', { name: 'Maximize window' });
    expect(maxBtn.getAttribute('title')).toBe('Maximize');
    expect(maxBtn.querySelector('svg rect')?.getAttribute('stroke-dasharray')).toBeNull();

    // Traffic-light copy: same pending unknown state, then Restore on true.
    cleanup();
    let resolveMax2!: (v: boolean) => void;
    win.isMaximized.mockImplementationOnce(() => new Promise<boolean>((resolve) => { resolveMax2 = resolve; }));
    await act(async () => { render(<WindowControls />); });
    const pendingDot = screen.getByRole('button', { name: 'Toggle window size' });
    expect(pendingDot.getAttribute('title')).toBe('Window size');
    // The traffic-light dot carries no glyph svg (its unknown state is
    // the label/title only, unlike the Windows caption glyph above).
    expect(pendingDot.querySelector('svg')).toBeNull();
    await act(async () => { resolveMax2(true); });
    expect(await screen.findByRole('button', { name: 'Restore window' })).toBeTruthy();
  });

  it('sync REJECTION keeps the unknown state (mount) / previous state (resize), and a later successful sync recovers', async () => {
    // Mount sync rejects: maximized stays null (Toggle + dashed glyph) —
    // a missing .catch on the sync promise would surface as an unhandled
    // rejection and/or a guessed label.
    win.isMaximized.mockRejectedValueOnce(new Error('window gone'));
    await act(async () => { render(<WindowsCaptionButtons />); });
    await act(async () => {});
    const toggleBtn = screen.getByRole('button', { name: 'Toggle window size' });
    expect(toggleBtn.querySelector('svg rect')?.getAttribute('stroke-dasharray')).toBe('2 2');
    // A later resize sync succeeds (win.max=false): recovers to Maximize.
    win.max = false;
    await act(async () => { await resizeHandler!(); });
    expect(screen.getByRole('button', { name: 'Maximize window' })).toBeTruthy();
    // A resize sync that REJECTS keeps the previous known state (no flip
    // to Toggle/unknown, no flip to the unconfirmed maximized=true).
    win.isMaximized.mockRejectedValueOnce(new Error('window gone again'));
    win.max = true;
    await act(async () => { await resizeHandler!(); });
    expect(screen.getByRole('button', { name: 'Maximize window' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Toggle window size' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Restore window' })).toBeNull();

    // Traffic-light twin (WindowControls shares the sync logic, not tested
    // by the legs above): mount rejection keeps Toggle/unknown, a later
    // successful resize sync recovers, and a resize rejection keeps the
    // previous known state.
    cleanup();
    win.max = false;
    win.isMaximized.mockRejectedValueOnce(new Error('window gone'));
    await act(async () => { render(<WindowControls />); });
    await act(async () => {});
    expect(screen.getByRole('button', { name: 'Toggle window size' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Toggle window size' }).getAttribute('title')).toBe('Window size');
    // Recovery via a successful resize sync (win.max=false -> Maximize)…
    await act(async () => { await resizeHandler!(); });
    expect(screen.getByRole('button', { name: 'Maximize window' })).toBeTruthy();
    // …then a rejecting resize sync keeps that previous state.
    win.isMaximized.mockRejectedValueOnce(new Error('window gone again'));
    win.max = true;
    await act(async () => { await resizeHandler!(); });
    expect(screen.getByRole('button', { name: 'Maximize window' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Toggle window size' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Restore window' })).toBeNull();
  });

  it('sync-throwing getCurrentWindow: mount stays unknown (no crash), a throwing resize sync keeps the previous label, recovery works (both variants)', async () => {
    // Desired behavior (round-23 #96 production fix): the layout-effect
    // sync/subscribe must wrap getCurrentWindow() calls so a
    // SYNCHRONOUSLY throwing getter (window unavailable at first paint,
    // a foreign bridge) degrades to the unknown state instead of
    // crashing the effect — the async-rejection twins above cannot
    // catch it because `.catch` never sees a sync throw. Mount throw →
    // 'Toggle window size' unknown; resize throw after a healthy sync
    // keeps the previous known label; a later healthy sync recovers.
    getterThrows.value = true;
    await act(async () => { render(<WindowsCaptionButtons />); });
    const pendingBtn = screen.getByRole('button', { name: 'Toggle window size' });
    expect(pendingBtn.getAttribute('title')).toBe('Window size');
    expect(pendingBtn.querySelector('svg rect')?.getAttribute('stroke-dasharray')).toBe('2 2');
    expect(screen.queryByRole('button', { name: 'Maximize window' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Restore window' })).toBeNull();
    // Traffic-light twin: same mount-throw degradation.
    cleanup();
    getterThrows.value = true;
    await act(async () => { render(<WindowControls />); });
    expect(screen.getByRole('button', { name: 'Toggle window size' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Toggle window size' }).getAttribute('title')).toBe('Window size');

    // Resize leg (Windows variant): healthy mount lands Maximize, then
    // the getter starts throwing — the resize sync must keep Maximize
    // (no crash, no flip to unknown/Restore) — then recovery to Restore.
    cleanup();
    getterThrows.value = false;
    win.max = false;
    await act(async () => { render(<WindowsCaptionButtons />); });
    expect(screen.getByRole('button', { name: 'Maximize window' })).toBeTruthy();
    getterThrows.value = true;
    await act(async () => { await resizeHandler!(); });
    expect(screen.getByRole('button', { name: 'Maximize window' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Toggle window size' })).toBeNull();
    getterThrows.value = false;
    win.max = true;
    await act(async () => { await resizeHandler!(); });
    expect(screen.getByRole('button', { name: 'Restore window' })).toBeTruthy();

    // Resize leg (traffic-light twin): same keep-previous on throw.
    cleanup();
    getterThrows.value = false;
    win.max = false;
    restoreMockDefaults();
    getterThrows.value = false;
    await act(async () => { render(<WindowControls />); });
    expect(screen.getByRole('button', { name: 'Maximize window' })).toBeTruthy();
    getterThrows.value = true;
    await act(async () => { await resizeHandler!(); });
    expect(screen.getByRole('button', { name: 'Maximize window' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Toggle window size' })).toBeNull();
    // Traffic-light healthy-sync RECOVERY after the throw (round-24 #96):
    // the Windows twin above recovers to Restore; the traffic-light resize
    // handler must do the same once the getter is healthy again.
    getterThrows.value = false;
    win.max = true;
    await act(async () => { await resizeHandler!(); });
    expect(screen.getByRole('button', { name: 'Restore window' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Maximize window' })).toBeNull();
  });

  it('traffic-light DOM order and dot colours are pinned (close/minimize/maximize, red/yellow/green)', async () => {
    // macOS order is close · minimize · zoom left-to-right; a swapped
    // pair (or a wrong dot colour) passes label-only pins. Colours are
    // matched against either serialization (hex in cssText or the
    // rgb() the CSSOM may normalize to).
    await act(async () => { render(<WindowControls />); });
    const buttons = screen.getAllByRole('button');
    expect(buttons.map((b) => b.getAttribute('aria-label'))).toEqual(['Close window', 'Minimize window', 'Maximize window']);
    const painted = (el: HTMLElement, hex: string, rgb: string) => {
      const style = el.getAttribute('style') ?? '';
      return style.includes(hex) || style.replace(/\s+/g, '').includes(rgb);
    };
    expect(painted(buttons[0], '#ff5f57', 'rgb(255,95,87)'), 'close dot is red').toBe(true);
    expect(painted(buttons[1], '#febc2e', 'rgb(254,188,46)'), 'minimize dot is yellow').toBe(true);
    expect(painted(buttons[2], '#28c840', 'rgb(40,200,64)'), 'maximize dot is green').toBe(true);
  });

  it('onResized subscription REJECTION keeps the mount-synced label and registers no handler (both variants)', async () => {
    // Windows variant: the mount sync lands (Maximize) even though the
    // resize subscription rejects — the .catch on onResized must swallow it
    // (no unhandled rejection) and no resize handler is captured.
    win.onResized.mockRejectedValueOnce(new Error('resize subscription down'));
    await act(async () => { render(<WindowsCaptionButtons />); });
    await act(async () => {});
    expect(win.onResized).toHaveBeenCalledTimes(1);
    expect(screen.getByRole('button', { name: 'Maximize window' })).toBeTruthy();
    expect(resizeHandler).toBeNull();
    // Traffic-light variant: same swallow + mount-synced label.
    cleanup();
    win.isMaximized.mockClear();
    win.onResized.mockRejectedValueOnce(new Error('resize subscription down'));
    await act(async () => { render(<WindowControls />); });
    await act(async () => {});
    expect(screen.getByRole('button', { name: 'Maximize window' })).toBeTruthy();
    expect(resizeHandler).toBeNull();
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
    // Reopenable confirmed by the MOUNT query: the label flips to 'Hide window'.
    const hideButton = await screen.findByRole('button', { name: 'Hide window' });
    // Clear between mount and click so the assertion below pins the
    // CLICK-path query (name + exact count), not the mount-time label query.
    invokeMock.mockClear();
    await act(async () => { fireEvent.click(hideButton); });
    expect(invokeMock.mock.calls).toEqual([['tray_is_reopenable']]);
    expect(win.hide).toHaveBeenCalledTimes(1);
    expect(win.close).not.toHaveBeenCalled();
  });

  it('close quits for real when no reopenable tray exists', async () => {
    invokeMock.mockResolvedValue(false);
    await act(async () => { render(<WindowsCaptionButtons />); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Close window' })); });
    expect(invokeMock).toHaveBeenCalledWith('tray_is_reopenable');
    expect(win.close).toHaveBeenCalledTimes(1);
    expect(win.hide).not.toHaveBeenCalled();
  });

  it('close fails closed (quits) when the reopenable query rejects', async () => {
    invokeMock.mockRejectedValue(new Error('ipc down'));
    await act(async () => { render(<WindowsCaptionButtons />); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Close window' })); });
    expect(invokeMock).toHaveBeenCalledWith('tray_is_reopenable');
    expect(win.close).toHaveBeenCalledTimes(1);
    expect(win.hide).not.toHaveBeenCalled();
  });

  it('closeStudio requires === true: a truthy NON-BOOLEAN reopenable answer (1) closes for real, never hides', async () => {
    // Desired behavior (round-22 production fix): closeStudio must
    // check `reopenable === true`, mirroring the label hook. A truthy
    // non-boolean (1, "yes", an object from a foreign/bridge invoke)
    // is NOT confirmation a tray can reopen the window — hide() on
    // that basis could strand a windowless process. The mount label
    // already reads Close for 1 (v === true); the CLICK must agree.
    invokeMock.mockResolvedValue(1);
    await act(async () => { render(<WindowsCaptionButtons />); });
    // Clear mount-time calls so only the click-path query is observed.
    expect(screen.getByRole('button', { name: 'Close window' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Hide window' })).toBeNull();
    invokeMock.mockClear();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Close window' })); });
    expect(invokeMock.mock.calls).toEqual([['tray_is_reopenable']]);
    expect(win.close).toHaveBeenCalledTimes(1);
    expect(win.hide).not.toHaveBeenCalled();
  });

  it('run() swallows SYNCHRONOUS window-method throws (minimize/close sync throw = no crash, no unhandled handler error)', async () => {
    // Desired behavior (round-22 production fix): the caption click
    // wrapper must convert a synchronously-throwing window method
    // into a swallowed rejection — `fn(getCurrentWindow()).catch()`
    // alone lets a sync throw escape the click handler. Minimize is
    // the direct leg; Close (via closeStudio) is the async twin.
    invokeMock.mockResolvedValue(false);
    await act(async () => { render(<WindowsCaptionButtons />); });
    win.minimize.mockImplementationOnce(() => { throw new Error('minimize sync boom'); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Minimize window' })); });
    expect(win.minimize).toHaveBeenCalledTimes(1);
    // Close path: w.close() throws synchronously inside closeStudio.
    win.close.mockImplementationOnce(() => { throw new Error('close sync boom'); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Close window' })); });
    expect(win.close).toHaveBeenCalledTimes(1);
    expect(win.hide).not.toHaveBeenCalled();
    // Still mounted and usable afterwards (no handler crash wedge).
    expect(screen.getByRole('button', { name: 'Minimize window' })).toBeTruthy();
  });

  it('close re-queries on click instead of trusting the stale Hide label (quits when the tray vanished)', async () => {
    // Mount with a reopenable tray: the label promises 'Hide window'.
    invokeMock.mockResolvedValue(true);
    await act(async () => { render(<WindowsCaptionButtons />); });
    const hideButton = await screen.findByRole('button', { name: 'Hide window' });
    // The tray then vanishes (label is now stale) and the mock is cleared so
    // ONLY the click-path query can be observed below.
    invokeMock.mockClear();
    invokeMock.mockResolvedValue(false);
    await act(async () => { fireEvent.click(hideButton); });
    // The click re-queried tray_is_reopenable (exactly once) and, on false,
    // QUIT for real — a stale-label implementation would have hidden instead.
    expect(invokeMock.mock.calls).toEqual([['tray_is_reopenable']]);
    expect(win.close).toHaveBeenCalledTimes(1);
    expect(win.hide).not.toHaveBeenCalled();
  });

  it('Hide label → FAILING focus re-query flips back to Close fail-closed (and the click then quits, never hides)', async () => {
    // Mount succeeds: label promises Hide. A focus re-query that REJECTS
    // (not resolves false) must flip the label fail-closed to Close — the
    // catch path sets reopenable false. The resolves-false focus leg is
    // pinned inside the backoff test; this is the rejection twin starting
    // from the Hide state specifically.
    invokeMock.mockResolvedValue(true);
    await act(async () => { render(<WindowsCaptionButtons />); });
    expect(await screen.findByRole('button', { name: 'Hide window' })).toBeTruthy();
    invokeMock.mockClear();
    invokeMock.mockRejectedValue(new Error('ipc down'));
    await act(async () => { window.dispatchEvent(new Event('focus')); });
    await act(async () => {});
    expect(invokeMock).toHaveBeenCalledWith('tray_is_reopenable');
    expect(screen.getByRole('button', { name: 'Close window' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Hide window' })).toBeNull();
    // Fail-closed ACTION too: clicking now re-queries (still rejecting →
    // false) and quits for real instead of hiding on the stale promise.
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Close window' })); });
    expect(win.close).toHaveBeenCalledTimes(1);
    expect(win.hide).not.toHaveBeenCalled();
  });

  it('retries a failing reopenable query with bounded backoff, and re-queries on focus (cancelling the pending retry)', async () => {
    vi.useFakeTimers();
    try {
      let calls = 0;
      invokeMock.mockImplementation(async () => {
        calls += 1;
        if (calls <= 2) throw new Error('ipc down');
        return true;
      });
      await act(async () => { render(<WindowsCaptionButtons />); });
      // Mount query failed (#1): label fails closed to Close, retry in 500ms.
      expect(calls).toBe(1);
      expect(screen.getByRole('button', { name: 'Close window' })).toBeTruthy();
      await act(async () => { await vi.advanceTimersByTimeAsync(499); });
      expect(calls).toBe(1); // no retry before the backoff elapses
      await act(async () => { await vi.advanceTimersByTimeAsync(1); }); // retry #2 fails, next in 1000ms
      expect(calls).toBe(2);
      expect(screen.getByRole('button', { name: 'Close window' })).toBeTruthy();
      await act(async () => { await vi.advanceTimersByTimeAsync(999); });
      expect(calls).toBe(2);
      await act(async () => { await vi.advanceTimersByTimeAsync(1); }); // retry #3 succeeds
      expect(calls).toBe(3);
      expect(screen.getByRole('button', { name: 'Hide window' })).toBeTruthy();
      // Focus re-query: no timer advance needed, the label tracks the tray.
      invokeMock.mockImplementation(async () => false);
      await act(async () => { window.dispatchEvent(new Event('focus')); });
      expect(screen.getByRole('button', { name: 'Close window' })).toBeTruthy();
      // Focus also cancels a PENDING retry and resets the backoff: fail one
      // query (retry scheduled), focus again to succeed immediately, then
      // advancing well past the old retry delay fires nothing more.
      let fail = true;
      invokeMock.mockImplementation(async () => {
        if (fail) throw new Error('ipc down');
        return true;
      });
      await act(async () => { window.dispatchEvent(new Event('focus')); });
      fail = false;
      await act(async () => { window.dispatchEvent(new Event('focus')); });
      expect(screen.getByRole('button', { name: 'Hide window' })).toBeTruthy();
      const callsAfterFocusSuccess = invokeMock.mock.calls.length;
      await act(async () => { await vi.advanceTimersByTimeAsync(5000); });
      expect(invokeMock.mock.calls.length).toBe(callsAfterFocusSuccess);
    } finally {
      invokeMock.mockReset();
      vi.useRealTimers();
    }
  });

  it('backoff ATTEMPT RESET on success: fail → success → fail retries after 500ms again (not the escalated 2000ms)', async () => {
    // The backoff attempt counter resets on any success: after a success
    // lands mid-backoff, the NEXT failure restarts the ladder at 500ms.
    // Without the reset that failure would retry at 2000ms (attempt 2's
    // rung), stranding the label fail-closed four times longer.
    vi.useFakeTimers();
    try {
      let calls = 0;
      invokeMock.mockImplementation(async () => {
        calls += 1;
        // #1 mount fail, #2 retry success, #3 focus fail, #4 retry success.
        if (calls === 1 || calls === 3) throw new Error('ipc down');
        return true;
      });
      await act(async () => { render(<WindowsCaptionButtons />); });
      expect(calls).toBe(1);
      expect(screen.getByRole('button', { name: 'Close window' })).toBeTruthy();
      await act(async () => { await vi.advanceTimersByTimeAsync(500); }); // retry #2 succeeds
      expect(calls).toBe(2);
      expect(screen.getByRole('button', { name: 'Hide window' })).toBeTruthy();
      // A NEW failure after the success (focus re-query): attempt must
      // have reset, so its retry is due in 500ms — not 1000/2000ms.
      await act(async () => { window.dispatchEvent(new Event('focus')); });
      expect(calls).toBe(3);
      expect(screen.getByRole('button', { name: 'Close window' })).toBeTruthy();
      await act(async () => { await vi.advanceTimersByTimeAsync(499); });
      expect(calls).toBe(3); // nothing before 500ms…
      await act(async () => { await vi.advanceTimersByTimeAsync(1); }); // …retry fires at 500ms
      expect(calls).toBe(4);
      expect(screen.getByRole('button', { name: 'Hide window' })).toBeTruthy();
    } finally {
      invokeMock.mockReset();
      vi.useRealTimers();
    }
  });

  it('a SYNCHRONOUSLY-throwing tray_is_reopenable invoke fails closed into the backoff retry (mount) and swallows at the click', async () => {
    vi.useFakeTimers();
    try {
      // Mount query: invoke throws SYNCHRONOUSLY (not a rejected promise).
      // The query wrapper (Promise.resolve().then(() => invoke(...)))
      // converts it to a rejection, so the label fails closed to Close
      // and the bounded backoff retry is armed — without the wrapper the
      // throw would escape the effect and no retry would ever fire.
      invokeMock.mockImplementationOnce(() => { throw new Error('sync ipc throw'); });
      invokeMock.mockResolvedValue(true);
      await act(async () => { render(<WindowsCaptionButtons />); });
      await act(async () => {});
      expect(invokeMock.mock.calls.length).toBe(1);
      expect(screen.getByRole('button', { name: 'Close window' })).toBeTruthy();
      await act(async () => { await vi.advanceTimersByTimeAsync(499); });
      expect(invokeMock.mock.calls.length).toBe(1);
      await act(async () => { await vi.advanceTimersByTimeAsync(1); });
      expect(invokeMock.mock.calls.length).toBe(2);
      expect(screen.getByRole('button', { name: 'Hide window' })).toBeTruthy();
      // Click path: closeStudio now uses the same async wrapper as the
      // mount query, so a synchronous throw from invoke fails closed to
      // close() exactly like an async rejection (round-20 #96 fix).
      invokeMock.mockClear();
      invokeMock.mockImplementationOnce(() => { throw new Error('sync ipc throw at click'); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Hide window' })); });
      expect(invokeMock.mock.calls).toEqual([['tray_is_reopenable']]);
      expect(win.hide).not.toHaveBeenCalled();
      expect(win.close).toHaveBeenCalledTimes(1);
    } finally {
      invokeMock.mockReset();
      vi.useRealTimers();
    }
  });

  it('focus DURING an in-flight query does not start a second one (single-flight)', async () => {
    let resolveQuery!: (v: boolean) => void;
    let calls = 0;
    invokeMock.mockImplementation(() => {
      calls += 1;
      if (calls === 1) return new Promise<boolean>((resolve) => { resolveQuery = resolve; });
      return Promise.resolve(true);
    });
    await act(async () => { render(<WindowsCaptionButtons />); });
    await act(async () => {});
    expect(calls).toBe(1);
    expect(screen.getByRole('button', { name: 'Close window' })).toBeTruthy(); // not yet answered
    // Focus events while the mount query is still in flight: the
    // single-flight guard must refuse to mint concurrent queries whose
    // slower, older results could land after (and overwrite) the fresh one.
    await act(async () => { window.dispatchEvent(new Event('focus')); });
    await act(async () => { window.dispatchEvent(new Event('focus')); });
    expect(calls).toBe(1);
    // The in-flight query settles: its answer lands (Hide) — focus during
    // flight neither lost nor duplicated it.
    await act(async () => { resolveQuery(true); });
    await act(async () => {});
    expect(screen.getByRole('button', { name: 'Hide window' })).toBeTruthy();
    expect(calls).toBe(1);
    // And once nothing is in flight, focus queries again normally.
    await act(async () => { window.dispatchEvent(new Event('focus')); });
    expect(calls).toBe(2);
  });

  it('a focus DISCARDED during an in-flight query is not queued as a later re-query, and the failure settle arms the focus-reset 500ms backoff', async () => {
    vi.useFakeTimers();
    try {
      let calls = 0;
      let rejectSecond!: (error: Error) => void;
      invokeMock.mockImplementation(() => {
        calls += 1;
        if (calls === 1) return Promise.reject(new Error('ipc down'));
        if (calls === 2) return new Promise<boolean>((_resolve, reject) => { rejectSecond = reject; });
        return Promise.resolve(true);
      });
      await act(async () => { render(<WindowsCaptionButtons />); });
      await act(async () => {});
      expect(calls).toBe(1); // mount query failed; retry armed at 500ms (ladder attempt now 1)
      await act(async () => { await vi.advanceTimersByTimeAsync(500); });
      expect(calls).toBe(2); // retry in flight (gated)
      // Focus while in flight: single-flight discards it as a QUERY…
      await act(async () => { window.dispatchEvent(new Event('focus')); });
      await act(async () => { window.dispatchEvent(new Event('focus')); });
      expect(calls).toBe(2);
      // …and it is not QUEUED either: when the in-flight query fails, no
      // immediate re-query fires at settle — only the backoff retry does.
      // The focus handler DID reset the ladder (attempt=0), so that retry
      // is armed at 500ms, not the 1000ms the next ladder step would use.
      await act(async () => { rejectSecond(new Error('ipc down')); });
      await act(async () => {});
      expect(calls).toBe(2);
      await act(async () => { await vi.advanceTimersByTimeAsync(499); });
      expect(calls).toBe(2);
      await act(async () => { await vi.advanceTimersByTimeAsync(1); });
      expect(calls).toBe(3);
      await act(async () => {});
      expect(screen.getByRole('button', { name: 'Hide window' })).toBeTruthy();
      await act(async () => { await vi.advanceTimersByTimeAsync(60000); });
      expect(calls).toBe(3);
    } finally {
      invokeMock.mockReset();
      vi.useRealTimers();
    }
  });

  it('unmount with a retry pending cancels it: no invoke fires after unmount', async () => {
    vi.useFakeTimers();
    try {
      invokeMock.mockRejectedValue(new Error('ipc down'));
      const { unmount } = render(<WindowsCaptionButtons />);
      await act(async () => {});
      expect(invokeMock.mock.calls.length).toBe(1); // mount query failed, retry armed at 500ms
      // Unmount while the backoff retry is pending: the cleanup must cancel
      // the timer (a leaked retry would invoke into a dead component).
      await act(async () => { unmount(); });
      await act(async () => { await vi.advanceTimersByTimeAsync(120000); });
      expect(invokeMock.mock.calls.length).toBe(1);
    } finally {
      invokeMock.mockReset();
      vi.useRealTimers();
    }
  });

  it('focus AFTER unmount is inert: the removed listener never re-queries', async () => {
    invokeMock.mockResolvedValue(true);
    let unmount: () => void = () => {};
    await act(async () => { ({ unmount } = render(<WindowsCaptionButtons />)); });
    await act(async () => {});
    expect(invokeMock.mock.calls.length).toBe(1); // mount query only
    expect(screen.getByRole('button', { name: 'Hide window' })).toBeTruthy();
    await act(async () => { unmount(); });
    // A lingering focus listener would re-query here (and setState on a
    // dead component); the cleanup removed it, so nothing fires.
    await act(async () => { window.dispatchEvent(new Event('focus')); });
    await act(async () => {});
    expect(invokeMock.mock.calls.length).toBe(1);
  });

  it('an in-flight query settling after unmount schedules no retry and applies nothing', async () => {
    vi.useFakeTimers();
    try {
      let rejectQuery!: (e: Error) => void;
      invokeMock.mockImplementationOnce(() => new Promise<boolean>((_resolve, reject) => { rejectQuery = reject; }));
      const { unmount } = render(<WindowsCaptionButtons />);
      await act(async () => {});
      expect(invokeMock.mock.calls.length).toBe(1);
      await act(async () => { unmount(); });
      // The dead query rejects late: cleanup bumped the seq/alive flags, so
      // its settle must not schedule a backoff retry into the void.
      await act(async () => { rejectQuery(new Error('ipc down')); });
      await act(async () => { await vi.advanceTimersByTimeAsync(120000); });
      expect(invokeMock.mock.calls.length).toBe(1);
    } finally {
      invokeMock.mockReset();
      vi.useRealTimers();
    }
  });

  it('backoff EXHAUSTION: after MAX_RETRIES the queries stop and the close label settles (fail-closed)', async () => {
    vi.useFakeTimers();
    try {
      invokeMock.mockRejectedValue(new Error('ipc down'));
      await act(async () => { render(<WindowsCaptionButtons />); });
      // Initial query (#1) failed at mount; retries back off 500/1000/2000/
      // 4000/8000ms. MAX_RETRIES=5 retries => 6 calls total, then it stops.
      expect(invokeMock.mock.calls.length).toBe(1);
      expect(screen.getByRole('button', { name: 'Close window' })).toBeTruthy();
      const delays = [500, 1000, 2000, 4000, 8000];
      for (let i = 0; i < delays.length; i += 1) {
        await act(async () => { await vi.advanceTimersByTimeAsync(delays[i] - 1); });
        expect(invokeMock.mock.calls.length).toBe(1 + i); // nothing before the delay
        await act(async () => { await vi.advanceTimersByTimeAsync(1); });
        expect(invokeMock.mock.calls.length).toBe(2 + i); // retry fires exactly at the delay
        expect(screen.getByRole('button', { name: 'Close window' })).toBeTruthy();
      }
      // Exhausted: 6 calls total, and advancing far past the last backoff
      // (and several would-be next delays) fires NOTHING more — the retry
      // loop has stopped instead of polling the failing query forever.
      expect(invokeMock.mock.calls.length).toBe(6);
      await act(async () => { await vi.advanceTimersByTimeAsync(120000); });
      expect(invokeMock.mock.calls.length).toBe(6);
      // The label settles fail-closed ('Close window', never 'Hide window').
      expect(screen.getByRole('button', { name: 'Close window' })).toBeTruthy();
      expect(screen.queryByRole('button', { name: 'Hide window' })).toBeNull();
    } finally {
      invokeMock.mockReset();
      vi.useRealTimers();
    }
  });

  it('focus AFTER backoff exhaustion re-queries and RESETS the retry budget (a fresh 500ms backoff runs)', async () => {
    vi.useFakeTimers();
    try {
      invokeMock.mockRejectedValue(new Error('ipc down'));
      await act(async () => { render(<WindowsCaptionButtons />); });
      // Drive to exhaustion exactly as the exhaustion test above: initial
      // query + 5 retries (500/1000/2000/4000/8000) = 6 calls, then stopped.
      for (const delay of [500, 1000, 2000, 4000, 8000]) {
        await act(async () => { await vi.advanceTimersByTimeAsync(delay); });
      }
      expect(invokeMock.mock.calls.length).toBe(6);
      await act(async () => { await vi.advanceTimersByTimeAsync(60000); });
      expect(invokeMock.mock.calls.length).toBe(6); // exhausted: nothing fires
      // Focus after exhaustion: the handler resets attempt=0 and re-queries
      // IMMEDIATELY (call #7, still failing → fail-closed Close label)…
      await act(async () => { window.dispatchEvent(new Event('focus')); });
      expect(invokeMock.mock.calls.length).toBe(7);
      expect(screen.getByRole('button', { name: 'Close window' })).toBeTruthy();
      // …and because the budget reset, a FRESH backoff is armed: nothing at
      // 499ms, the retry fires at exactly 500ms (call #8). Without the reset
      // (attempt still at MAX_RETRIES) the post-focus failure would schedule
      // nothing and #8 would never happen.
      await act(async () => { await vi.advanceTimersByTimeAsync(499); });
      expect(invokeMock.mock.calls.length).toBe(7);
      await act(async () => { await vi.advanceTimersByTimeAsync(1); });
      expect(invokeMock.mock.calls.length).toBe(8);
      // The reset ladder continues: next retry at 1000ms (#9), where a now-
      // succeeding query flips the label to Hide and stops the ladder.
      invokeMock.mockResolvedValue(true);
      await act(async () => { await vi.advanceTimersByTimeAsync(1000); });
      expect(invokeMock.mock.calls.length).toBe(9);
      expect(screen.getByRole('button', { name: 'Hide window' })).toBeTruthy();
      await act(async () => { await vi.advanceTimersByTimeAsync(60000); });
      expect(invokeMock.mock.calls.length).toBe(9);
    } finally {
      invokeMock.mockReset();
      vi.useRealTimers();
    }
  });

  it('the mac/linux traffic-light variant tracks maximized state (mount sync, resize events, toggle clicks)', async () => {
    // WindowControls carries its OWN mount-sync + onResized effect (the
    // Windows variant's pin above covers the sibling component only): the
    // green traffic light must flip Maximize/Restore exactly like it.
    invokeMock.mockResolvedValue(true);
    win.max = false;
    let unmountControls: () => void = () => {};
    await act(async () => { ({ unmount: unmountControls } = render(<WindowControls />)); });
    expect(await screen.findByRole('button', { name: 'Maximize window' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Restore window' })).toBeNull();
    expect(win.onResized).toHaveBeenCalledTimes(1);
    expect(resizeHandler).not.toBeNull();
    // The traffic-light copy minimizes through the same window handle
    // (its yellow dot), exactly like the Windows caption Minimize pin.
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Minimize window' })); });
    expect(win.minimize).toHaveBeenCalledTimes(1);
    // OS maximizes behind our back: the resize callback re-syncs the label.
    win.max = true;
    await act(async () => { await resizeHandler!(); });
    expect(screen.getByRole('button', { name: 'Restore window' })).toBeTruthy();
    win.max = false;
    await act(async () => { await resizeHandler!(); });
    expect(screen.getByRole('button', { name: 'Maximize window' })).toBeTruthy();
    // Toggle clicks drive the same label through toggleMaximize+re-sync.
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Maximize window' })); });
    expect(win.toggleMaximize).toHaveBeenCalledTimes(1);
    expect(await screen.findByRole('button', { name: 'Restore window' })).toBeTruthy();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Restore window' })); });
    expect(win.toggleMaximize).toHaveBeenCalledTimes(2);
    expect(await screen.findByRole('button', { name: 'Maximize window' })).toBeTruthy();
    // RESIZE CLEANUP copy: unmounting the traffic-light variant must
    // unsubscribe its resize listener (the Windows variant's pin above
    // covers the sibling component only — a missing cleanup here would
    // leak a live handler on a dead component).
    await act(async () => { unmountControls(); });
    expect(resizeUnlisten).toHaveBeenCalledTimes(1);
  });

  it('traffic-light variant unsubscribes immediately when the resize subscription resolves after unmount', async () => {
    // The Windows variant's late-resolve pin above covers the sibling
    // component only: WindowControls must tear down a subscription that
    // lands AFTER unmount at once (its .then sees the dead alive flag),
    // instead of leaking a live resize handler on the dead component.
    const lateUnlisten = vi.fn();
    let lateResolve!: (fn: () => void) => void;
    win.onResized.mockImplementationOnce((() => new Promise<() => void>((resolve) => { lateResolve = resolve; })) as never);
    const { unmount } = render(<WindowControls />);
    unmount();
    await act(async () => { lateResolve(lateUnlisten); });
    expect(lateUnlisten).toHaveBeenCalledTimes(1);
  });

  it('the mac/linux traffic-light variant closes through the same reopenable gate', async () => {
    // Platform stub: App picks WindowsCaptionButtons only on Windows
    // (isWindowsPlatform reads navigator.platform); elsewhere the traffic
    // lights (WindowControls) render. Pin both the predicate and the
    // variant's close behaviour under a non-Windows platform.
    const originalPlatform = navigator.platform;
    const stubPlatform = (value: string) => {
      Object.defineProperty(navigator, 'platform', { value, configurable: true });
    };
    try {
      stubPlatform('Win32');
      expect(isWindowsPlatform()).toBe(true);
      for (const platform of ['MacIntel', 'Linux x86_64']) {
        stubPlatform(platform);
        expect(isWindowsPlatform(), platform).toBe(false);
        cleanup();
        invokeMock.mockReset();
        // Per-iteration counts (round-20 #96): clear hide/close so each
        // platform iteration asserts its OWN single hide, never a cumulative
        // total coupled to iteration order.
        win.hide.mockClear();
        win.close.mockClear();
        invokeMock.mockResolvedValue(true);
        await act(async () => { render(<WindowControls />); });
        await act(async () => { fireEvent.click(await screen.findByRole('button', { name: 'Hide window' })); });
        expect(invokeMock, platform).toHaveBeenCalledWith('tray_is_reopenable');
        expect(win.hide, platform).toHaveBeenCalledTimes(1);
        expect(win.close, platform).not.toHaveBeenCalled();
      }
      // And non-reopenable on the variant quits for real, like Windows.
      stubPlatform('MacIntel');
      cleanup();
      invokeMock.mockReset();
      invokeMock.mockResolvedValue(false);
      await act(async () => { render(<WindowControls />); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Close window' })); });
      expect(invokeMock).toHaveBeenCalledWith('tray_is_reopenable');
      expect(win.close).toHaveBeenCalledTimes(1);
    } finally {
      stubPlatform(originalPlatform);
      cleanup();
    }
  });

  it('round-44 #96: isWindowsPlatform throwing-getter predicate — the predicate itself PROPAGATES the throw (unguarded read; App\'s module-eval wrapper and the per-view boundaries are the guards), and recovers when healed', () => {
    const originalPlatform = navigator.platform;
    try {
      Object.defineProperty(navigator, 'platform', {
        configurable: true,
        get() { throw new Error('platform getter exploded44'); },
      });
      expect(() => isWindowsPlatform()).toThrow('platform getter exploded44');
      // Healed value getter (per-read): predicate follows the value.
      Object.defineProperty(navigator, 'platform', {
        configurable: true,
        get: () => 'Win32',
      });
      expect(isWindowsPlatform()).toBe(true);
      Object.defineProperty(navigator, 'platform', {
        configurable: true,
        get: () => 'MacIntel',
      });
      expect(isWindowsPlatform()).toBe(false);
    } finally {
      Object.defineProperty(navigator, 'platform', { value: originalPlatform, configurable: true });
    }
    expect(navigator.platform).toBe(originalPlatform);
  });

  // ---- Round-24 #96 legs ----
  it('mount-throw has NO resize handler (subscription never landed), and a toggle CLICK recovers the label once the getter is healthy (both variants)', async () => {
    // Mount with the getter throwing: sync() fails closed AND the
    // onResized subscription (inside its own try) never registers — so
    // there is no resize handler to recover through. Recovery comes from
    // the toggle click's own isMaximized re-query once healthy.
    getterThrows.value = true;
    win.max = false;
    await act(async () => { render(<WindowsCaptionButtons />); });
    expect(screen.getByRole('button', { name: 'Toggle window size' })).toBeTruthy();
    expect(win.onResized).not.toHaveBeenCalled();
    expect(resizeHandler).toBeNull();
    getterThrows.value = false;
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Toggle window size' })); });
    expect(win.toggleMaximize).toHaveBeenCalledTimes(1);
    expect(screen.getByRole('button', { name: 'Restore window' })).toBeTruthy();

    cleanup();
    restoreMockDefaults();
    getterThrows.value = true;
    await act(async () => { render(<WindowControls />); });
    expect(screen.getByRole('button', { name: 'Toggle window size' })).toBeTruthy();
    expect(win.onResized).not.toHaveBeenCalled();
    expect(resizeHandler).toBeNull();
    getterThrows.value = false;
    win.max = true;
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Toggle window size' })); });
    expect(win.toggleMaximize).toHaveBeenCalledTimes(1);
    // toggle flips max true->false; the re-query lands Maximize.
    expect(screen.getByRole('button', { name: 'Maximize window' })).toBeTruthy();
  });

  it('titles matrix: Restore Down + fail-closed Close title + Minimize title (both variants)', async () => {
    // Maximized: title 'Restore Down' (not 'Restore window' — the aria
    // label and the title are DIFFERENT strings; pin both, both variants).
    win.max = true;
    invokeMock.mockResolvedValue(false); // tray query answers NOT reopenable
    await act(async () => { render(<WindowsCaptionButtons />); });
    const restoreBtn = await screen.findByRole('button', { name: 'Restore window' });
    expect(restoreBtn.getAttribute('title')).toBe('Restore Down');
    // Fail-closed close: reopenable=false -> aria 'Close window' AND title
    // 'Close window' (never the hide promise).
    const closeBtn = screen.getByRole('button', { name: 'Close window' });
    expect(closeBtn.getAttribute('title')).toBe('Close window');
    expect(screen.getByRole('button', { name: 'Minimize window' }).getAttribute('title')).toBe('Minimize');

    // Traffic-light twins: same titles (Restore Down / Minimize), and the
    // reopenable=true close title flips to the hide promise there too.
    cleanup();
    restoreMockDefaults();
    win.max = true;
    invokeMock.mockResolvedValue(true);
    await act(async () => { render(<WindowControls />); });
    expect((await screen.findByRole('button', { name: 'Restore window' })).getAttribute('title')).toBe('Restore Down');
    expect(screen.getByRole('button', { name: 'Hide window' }).getAttribute('title')).toBe('Close (hide to tray)');
    expect(screen.getByRole('button', { name: 'Minimize window' }).getAttribute('title')).toBe('Minimize');
    // Traffic-light fail-closed: query rejects -> 'Close window' title.
    cleanup();
    restoreMockDefaults();
    invokeMock.mockRejectedValue(new Error('tray query down'));
    await act(async () => { render(<WindowControls />); });
    await act(async () => {});
    expect(screen.getByRole('button', { name: 'Close window' }).getAttribute('title')).toBe('Close window');
  });

  it('traffic-light dot GEOMETRY: 24px hit area, 50% radius, radial-gradient 6px dot -> transparent 6.5px stops', async () => {
    await act(async () => { render(<WindowControls />); });
    const buttons = screen.getAllByRole('button') as HTMLElement[];
    const stops: Array<[string, string]> = [
      ['#ff5f57', 'rgb(255, 95, 87)'],
      ['#febc2e', 'rgb(254, 188, 46)'],
      ['#28c840', 'rgb(40, 200, 64)'],
    ];
    buttons.forEach((btn, i) => {
      const [hex, rgb] = stops[i];
      const style = btn.getAttribute('style') ?? '';
      // The painted dot is a radial-gradient: solid colour to 6px, then a
      // hard transparent stop at 6.5px — a hex-only check (the older
      // painted() legs) would pass a flat fill or a different radius.
      expect(style, `dot ${i} gradient`).toContain('radial-gradient(circle');
      expect(style, `dot ${i} colour`).toMatch(new RegExp(`${hex.replace('#', '#')}|${rgb.replace(/[()]/g, '\\$&')}`));
      expect(style, `dot ${i} 6px stop`).toContain('6px');
      expect(style, `dot ${i} 6.5px transparent stop`).toContain('transparent 6.5px');
      expect(btn.style.width).toBe('24px');
      expect(btn.style.height).toBe('24px');
      expect(btn.style.borderRadius).toBe('50%');
    });
  });
});

describe('round-55 #96 caption unlisten-throw legs', () => {
  it('round-55 #96: WindowsCaptionButtons UNMOUNT with a THROWING resize unlisten — cleanup must not throw out of unmount (the component already rendered and synced fine); KEPT prod-owned failure: the layout-effect cleanup calls `unlisten?.()` unguarded (WindowControls.tsx), so a throwing unlisten escapes the unmount', async () => {
    resizeUnlisten.mockImplementation(() => { throw new Error('resize unlisten exploded55'); });
    const view = await act(async () => render(<WindowsCaptionButtons />));
    expect(await screen.findByRole('button', { name: 'Minimize window' })).toBeTruthy();
    expect(() => view.unmount()).not.toThrow();
    expect(resizeUnlisten).toHaveBeenCalledTimes(1);
  });

  it('round-55 #96: WindowControls UNMOUNT with a THROWING resize unlisten — same guarded-cleanup expectation for the traffic-light twin; KEPT prod-owned failure (unguarded `unlisten?.()` in the cleanup)', async () => {
    resizeUnlisten.mockImplementation(() => { throw new Error('resize unlisten exploded55-wc'); });
    const view = await act(async () => render(<WindowControls />));
    expect(await screen.findByRole('button', { name: 'Minimize window' })).toBeTruthy();
    expect(() => view.unmount()).not.toThrow();
    expect(resizeUnlisten).toHaveBeenCalledTimes(1);
  });

  it('round-55 #96: onResized resolving AFTER unmount with a THROWING unlisten — the late fn() call is contained by the chained catch (no throw escapes, no unhandled rejection surfaces)', async () => {
    let releaseResize!: (fn: () => void) => void;
    const resizeGate = new Promise<() => void>((resolve) => { releaseResize = resolve; });
    win.onResized.mockImplementationOnce((async () => resizeGate) as never);
    const view = await act(async () => render(<WindowsCaptionButtons />));
    expect(await screen.findByRole('button', { name: 'Minimize window' })).toBeTruthy();
    await act(async () => { view.unmount(); });
    const throwingLate = vi.fn(() => { throw new Error('late unlisten exploded55'); });
    await act(async () => { releaseResize(throwingLate); });
    await act(async () => {});
    expect(throwingLate).toHaveBeenCalledTimes(1); // late cleanup attempted and contained
    expect(screen.queryByRole('button', { name: 'Minimize window' })).toBeNull();
  });
});
