// @vitest-environment jsdom
// tests/photoCaption.test.tsx — photo caption on every display or per display (Photography).
import { useState } from 'react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';

// Round-32 #42: a stateful settings backend so CaptionControls can be
// driven through the REAL PhotosApiView host (its onChange is the view's
// gated saveSettings → store updateSettings, which verifies via
// settings_get). settings_update merges into backendSettings;
// settings_get returns it — a null-returning mock would publish null
// settings back over the store and mask every landing below.
let backendSettings: Record<string, unknown> = {};
const invokeMock = vi.fn(async (cmd: string, args?: { settings?: Record<string, unknown> }) => {
  if (cmd === 'settings_update') { backendSettings = { ...backendSettings, ...(args?.settings ?? {}) }; return null; }
  if (cmd === 'settings_get') return structuredClone(backendSettings);
  if (cmd === 'photo_list_albums') return [];
  return null;
});
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args as never),
  convertFileSrc: (p: string) => p,
}));

import { CaptionControls, PhotosApiView } from '../src/components/views/PhotosApiView';
import { FeedbackHost } from '../src/components/Feedback';
import { ALL_DISPLAYS, captionFor, captionPatch, followDefaultCaptionPatch, hasOwnCaption } from '../src/lib/photoCaption';
import { photoAlbumTitle } from '../src/lib/format';
import { useAppStore } from '../src/store/useAppStore';
import { useFeedback } from '../src/store/feedback';
import { getSettingsBusyState, setSettingsBusy } from '../src/components/settingsBusy';
import type { AppSettings, MonitorInfo } from '../src/types/ipc';

const initialAppState = useAppStore.getState();
const initialBusyState = getSettingsBusyState();

// Round-40 #41: full harness reset (confirmQueue + store/busy/
// localStorage), mirroring the improvements/views/libraryDownloads
// resets — a queued confirm, busy flag, or storage leak from one test
// must not strand the next (orphan-promote / gated controls).
afterEach(() => {
  cleanup();
  localStorage.clear();
  useFeedback.setState({ toasts: [], confirm: null, confirmQueue: [] });
  useAppStore.setState(initialAppState, true);
  setSettingsBusy({ ...initialBusyState });
});

const monitor = (monitorId: string, name: string): MonitorInfo => ({
  monitorId, name, width: 1920, height: 1080, scaleFactor: 1, refreshRateHz: 60, isPrimary: monitorId === 'A',
  isPortrait: false, userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null,
});
const two = [monitor('A', 'Left'), monitor('B', 'Right')];
const settings = (extra: Partial<AppSettings> = {}) =>
  ({ photoShowTime: true, photoShowAlbum: false, photoShowExif: false, ...extra }) as AppSettings;

describe('caption settings', () => {
  it('displays follow the default until they have their own', () => {
    const s = settings({ photoCaptionByMonitor: { B: { time: false, album: true, exif: true } } });
    expect(captionFor(s, ALL_DISPLAYS)).toEqual({ time: true, album: false, exif: false });
    expect(captionFor(s, 'A')).toEqual({ time: true, album: false, exif: false });
    expect(captionFor(s, 'B')).toEqual({ time: false, album: true, exif: true });
    expect(hasOwnCaption(s, 'A')).toBe(false);
    expect(hasOwnCaption(s, 'B')).toBe(true);
  });

  it('PARTIAL per-monitor override: missing fields default to false (never undefined) — unit + checkbox', () => {
    // Desired behavior (round-22 production fix): captionFor must
    // normalize a partial stored override ({time:true} with album/exif
    // ABSENT) to explicit booleans. Returning the raw partial leaves
    // album/exif `undefined` — checkboxes render unchecked either way,
    // so the COMPONENT leg alone cannot distinguish; the unit leg
    // pins the values themselves (=== false, own keys present via
    // toStrictEqual), and captionPatch must not propagate undefined.
    const s = settings({
      photoShowTime: false, photoShowAlbum: true, photoShowExif: true,
      photoCaptionByMonitor: { B: { time: true } as never },
    });
    const parts = captionFor(s, 'B');
    expect(parts.time).toBe(true);
    expect(parts.album).toBe(false); // NOT the default (true), NOT undefined
    expect(parts.exif).toBe(false);
    expect(parts).toStrictEqual({ time: true, album: false, exif: false });
    expect(captionPatch(s, 'B', 'album', true)).toEqual({
      photoCaptionByMonitor: { B: { time: true, album: true, exif: false } },
    });
    // Component leg: single-display B scope — the partial override's
    // missing parts render UNCHECKED, its present part checked.
    render(<CaptionControls settings={s} monitors={[monitor('B', 'Right')]} onChange={vi.fn()} />);
    expect((screen.getByRole('checkbox', { name: 'Time and date' }) as HTMLInputElement).checked).toBe(true);
    expect((screen.getByRole('checkbox', { name: 'Album name' }) as HTMLInputElement).checked).toBe(false);
    expect((screen.getByRole('checkbox', { name: /^Camera settings/ }) as HTMLInputElement).checked).toBe(false);
  });

  it('treats missing caption fields as off', () => {
    const bare = {} as AppSettings;
    expect(captionFor(bare, 'A')).toEqual({ time: false, album: false, exif: false });
    expect(captionFor(null, 'A')).toEqual({ time: false, album: false, exif: false });
    expect(captionFor(undefined, '')).toEqual({ time: false, album: false, exif: false });
    expect(hasOwnCaption(bare, 'A')).toBe(false);
    // Only the fields actually set are on.
    expect(captionFor({ photoShowExif: true } as AppSettings, 'B')).toEqual({ time: false, album: false, exif: true });
    // The "All displays" scope never counts as its own caption.
    expect(hasOwnCaption({ photoCaptionByMonitor: { '': { time: true, album: true, exif: true } } } as unknown as AppSettings, '')).toBe(false);
  });

  it('monitor ids colliding with Object.prototype (toString/constructor) are not phantom overrides', () => {
    const s = settings(); // default: time on, album/exif off; no overrides
    // Inherited members must not count as a display's own caption…
    expect(hasOwnCaption(s, 'toString')).toBe(false);
    expect(hasOwnCaption(s, 'constructor')).toBe(false);
    expect(hasOwnCaption(null, 'toString')).toBe(false);
    // …and captionFor those ids falls back to the DEFAULT, never to the
    // inherited function/object on Object.prototype.
    expect(captionFor(s, 'toString')).toEqual({ time: true, album: false, exif: false });
    expect(captionFor(s, 'constructor')).toEqual({ time: true, album: false, exif: false });
    // An OWN override under the same name is a real override, though.
    const withOwn = settings({
      photoCaptionByMonitor: Object.fromEntries([
        ['toString', { time: false, album: true, exif: true }],
        ['constructor', { time: false, album: false, exif: true }],
      ]),
    });
    expect(hasOwnCaption(withOwn, 'toString')).toBe(true);
    expect(hasOwnCaption(withOwn, 'constructor')).toBe(true);
    expect(captionFor(withOwn, 'toString')).toEqual({ time: false, album: true, exif: true });
    expect(captionFor(withOwn, 'constructor')).toEqual({ time: false, album: false, exif: true });
    // Patching a prototype-named display creates a genuine own entry copied
    // from the default (not a write onto Object.prototype).
    expect(captionPatch(s, 'toString', 'album', true)).toEqual({
      photoCaptionByMonitor: { toString: { time: true, album: true, exif: false } },
    });
  });

  it('__proto__ OWN entry is a real override (no phantom without one, no prototype write on patch); a null-valued own entry reads all-off', () => {
    // Round-23 #96 twins of the toString/constructor leg above:
    // '__proto__' is the dangerous spelling — an object literal entry
    // would invoke the setter, and a spread/patch that assigns (rather
    // than defines) could mutate the result's prototype or pollute
    // Object.prototype for every later caption lookup.
    const protoParts = { time: false, album: true, exif: true };
    const withProto = settings({
      photoCaptionByMonitor: Object.fromEntries([['__proto__', protoParts]]) as never,
    });
    expect(hasOwnCaption(withProto, '__proto__')).toBe(true);
    expect(captionFor(withProto, '__proto__')).toEqual(protoParts);
    // Patching it keeps an OWN entry with the patched parts, on a
    // normal-prototype map (the computed-key write must DEFINE, not set).
    const patched = captionPatch(withProto, '__proto__', 'exif', false);
    const patchedMap = patched.photoCaptionByMonitor!;
    expect(Object.hasOwn(patchedMap, '__proto__')).toBe(true);
    expect(patchedMap['__proto__']).toEqual({ time: false, album: true, exif: false });
    expect(Object.getPrototypeOf(patchedMap)).toBe(Object.prototype);
    // No pollution leaked to unrelated objects.
    expect(({} as Record<string, unknown>).album).toBeUndefined();
    // Without an own entry, '__proto__' is NOT a phantom override: it
    // falls back to the default, and patching mints a genuine own entry.
    const bare = settings();
    expect(hasOwnCaption(bare, '__proto__')).toBe(false);
    expect(captionFor(bare, '__proto__')).toEqual({ time: true, album: false, exif: false });
    const minted = captionPatch(bare, '__proto__', 'album', true);
    expect(Object.hasOwn(minted.photoCaptionByMonitor!, '__proto__')).toBe(true);
    expect(Object.getPrototypeOf(minted.photoCaptionByMonitor!)).toBe(Object.prototype);

    // Null-valued OWN entry: hasOwn is true (the display HAS an override
    // record), captionFor normalizes it to all-off (never the default,
    // never a crash reading .time of null), and patch/follow operate on
    // it like any other entry.
    const nullS = settings({ photoCaptionByMonitor: { B: null } as never });
    expect(hasOwnCaption(nullS, 'B')).toBe(true);
    expect(captionFor(nullS, 'B')).toEqual({ time: false, album: false, exif: false });
    expect(captionPatch(nullS, 'B', 'album', true)).toEqual({
      photoCaptionByMonitor: { B: { time: false, album: true, exif: false } },
    });
    expect(followDefaultCaptionPatch(nullS, 'B')).toEqual({ photoCaptionByMonitor: {} });
  });

  it('a change for one display copies the default and leaves the others alone', () => {
    const s = settings({ photoCaptionByMonitor: { B: { time: false, album: true, exif: false } } });
    expect(captionPatch(s, 'A', 'exif', true)).toEqual({
      photoCaptionByMonitor: { A: { time: true, album: false, exif: true }, B: { time: false, album: true, exif: false } },
    });
    expect(captionPatch(s, ALL_DISPLAYS, 'album', true)).toEqual({ photoShowAlbum: true });
    expect(captionPatch(s, ALL_DISPLAYS, 'time', false)).toEqual({ photoShowTime: false });
    expect(captionPatch(s, ALL_DISPLAYS, 'exif', true)).toEqual({ photoShowExif: true });
    expect(followDefaultCaptionPatch(s, 'B')).toEqual({ photoCaptionByMonitor: {} });
    // With a second display's override present, following the default clears
    // only the named display and leaves the other override untouched.
    const withC = settings({
      photoCaptionByMonitor: {
        B: { time: false, album: true, exif: false },
        C: { time: false, album: false, exif: true },
      },
    });
    expect(followDefaultCaptionPatch(withC, 'B')).toEqual({
      photoCaptionByMonitor: { C: { time: false, album: false, exif: true } },
    });
  });

  it('__proto__ mint VALUE + followDefaultCaptionPatch("__proto__") removes only that entry, prototype intact (round-24 #96)', () => {
    const bare = settings(); // default {time:true, album:false, exif:false}
    // Minted value: captionPatch copies the DEFAULT then applies the part.
    const minted = captionPatch(bare, '__proto__', 'album', true);
    const mintedMap = minted.photoCaptionByMonitor!;
    expect(Object.hasOwn(mintedMap, '__proto__')).toBe(true);
    expect(mintedMap['__proto__']).toEqual({ time: true, album: true, exif: false });
    expect(Object.getPrototypeOf(mintedMap)).toBe(Object.prototype);
    // followDefault on a map holding an own __proto__ entry PLUS a normal
    // sibling: removes ONLY __proto__ (destructuring rest must DEFINE the
    // survivor and DROP the proto key without setting the prototype),
    // sibling intact, result prototype normal, no pollution.
    const withBoth = settings({
      photoCaptionByMonitor: {
        ...Object.fromEntries([['__proto__', { time: false, album: true, exif: true }]]),
        B: { time: false, album: true, exif: false },
      } as never,
    });
    expect(hasOwnCaption(withBoth, '__proto__')).toBe(true);
    const followed = followDefaultCaptionPatch(withBoth, '__proto__');
    const followedMap = followed.photoCaptionByMonitor!;
    expect(Object.hasOwn(followedMap, '__proto__')).toBe(false);
    expect(followedMap).toEqual({ B: { time: false, album: true, exif: false } });
    expect(Object.getPrototypeOf(followedMap)).toBe(Object.prototype);
    expect(({} as Record<string, unknown>).album).toBeUndefined();
    // And after following, '__proto__' reads the default again.
    const afterFollow = settings({ photoCaptionByMonitor: followedMap });
    expect(hasOwnCaption(afterFollow, '__proto__')).toBe(false);
    expect(captionFor(afterFollow, '__proto__')).toEqual({ time: true, album: false, exif: false });
  });
});

describe('CaptionControls', () => {
  it('has no display picker with one display', () => {
    render(<CaptionControls settings={settings()} monitors={[two[0]]} onChange={vi.fn()} />);
    expect(screen.queryByRole('combobox', { name: 'Caption display' })).toBeNull();
    expect((screen.getByRole('checkbox', { name: 'Time and date' }) as HTMLInputElement).checked).toBe(true);
  });

  it('zero monitors (transient [] before the display list lands): no picker, defaults shown, toggle patches the All-displays DEFAULT', () => {
    // The empty-list transient: monitors=[] must not crash scope
    // resolution (monitors[0] access) or mint a per-monitor scope — the
    // scope falls back to ALL_DISPLAYS, checkboxes show the defaults, and
    // a toggle writes photoShow* (never a photoCaptionByMonitor entry for
    // a display that does not exist).
    const onChange = vi.fn();
    render(<CaptionControls settings={settings()} monitors={[]} onChange={onChange} />);
    expect(screen.queryByRole('combobox', { name: 'Caption display' })).toBeNull();
    expect((screen.getByRole('checkbox', { name: 'Time and date' }) as HTMLInputElement).checked).toBe(true);
    expect((screen.getByRole('checkbox', { name: 'Album name' }) as HTMLInputElement).checked).toBe(false);
    expect((screen.getByRole('checkbox', { name: /^Camera settings/ }) as HTMLInputElement).checked).toBe(false);
    expect(screen.queryByRole('button', { name: 'Use All displays setting' })).toBeNull();
    fireEvent.click(screen.getByRole('checkbox', { name: 'Album name' }));
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(onChange).toHaveBeenLastCalledWith({ photoShowAlbum: true });
    expect(onChange.mock.calls.some(([patch]) => 'photoCaptionByMonitor' in (patch as object))).toBe(false);
  });

  it('single display with NO own override: toggling routes to the All-displays DEFAULT (photoShow*), not a per-monitor override', () => {
    // The twin of the own-override pin below: with one display and NO
    // stored override for it, the scope is ALL_DISPLAYS (it follows the
    // default), so a toggle must emit the photoShow* default patch — a
    // scope-always-monitorId implementation would mint a shadowing
    // photoCaptionByMonitor override for the only display instead.
    const onChange = vi.fn();
    render(<CaptionControls settings={settings()} monitors={[two[0]]} onChange={onChange} />);
    expect(screen.queryByRole('combobox', { name: 'Caption display' })).toBeNull();
    expect((screen.getByRole('checkbox', { name: 'Album name' }) as HTMLInputElement).checked).toBe(false);
    fireEvent.click(screen.getByRole('checkbox', { name: 'Album name' }));
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(onChange).toHaveBeenLastCalledWith({ photoShowAlbum: true });
    fireEvent.click(screen.getByRole('checkbox', { name: 'Time and date' }));
    expect(onChange).toHaveBeenCalledTimes(2);
    expect(onChange).toHaveBeenLastCalledWith({ photoShowTime: false });
    // No call may carry a per-monitor override map.
    expect(onChange.mock.calls.some(([patch]) => 'photoCaptionByMonitor' in (patch as object))).toBe(false);
    // And no own-override reset affordance in this scope.
    expect(screen.queryByRole('button', { name: 'Use All displays setting' })).toBeNull();
  });

  it("single display: that display's own override drives the checkboxes and toggle patches it (not the default)", () => {
    // With exactly one display there is no picker, but a stored per-monitor
    // override for that display still governs what it shows (captionFor):
    // the controls must reflect the OVERRIDE, and toggling must patch the
    // override — patching the All-displays default would leave the override
    // shadowing the change on the only display that exists.
    const onChange = vi.fn();
    const s = settings({ photoCaptionByMonitor: { A: { time: false, album: true, exif: true } } });
    render(<CaptionControls settings={s} monitors={[two[0]]} onChange={onChange} />);
    expect(screen.queryByRole('combobox', { name: 'Caption display' })).toBeNull();
    expect((screen.getByRole('checkbox', { name: 'Time and date' }) as HTMLInputElement).checked).toBe(false);
    expect((screen.getByRole('checkbox', { name: 'Album name' }) as HTMLInputElement).checked).toBe(true);
    expect((screen.getByRole('checkbox', { name: /^Camera settings/ }) as HTMLInputElement).checked).toBe(true);
    fireEvent.click(screen.getByRole('checkbox', { name: 'Time and date' }));
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(onChange).toHaveBeenCalledWith({
      photoCaptionByMonitor: { A: { time: true, album: true, exif: true } },
    });
    // Own-override RESET in single-display mode, exercised WITHOUT any
    // picker/fallback mask: the reset patch must name THIS display (A) —
    // a patch computed against the ALL_DISPLAYS fallback would leave A's
    // override in place (followDefaultCaptionPatch on '' removes nothing),
    // so the exact {} map proves the destination really is A.
    fireEvent.click(screen.getByRole('button', { name: 'Use All displays setting' }));
    expect(onChange).toHaveBeenCalledTimes(2);
    expect(onChange).toHaveBeenLastCalledWith({ photoCaptionByMonitor: {} });
  });

  it('renders with settings=null (not loaded): every part off AND disabled, no crash', () => {
    render(<CaptionControls settings={null} monitors={[two[0]]} onChange={vi.fn()} />);
    for (const name of ['Time and date', 'Album name', /^Camera settings/]) {
      const box = screen.getByRole('checkbox', { name }) as HTMLInputElement;
      expect(box.checked, String(name)).toBe(false);
      // Null settings pose as loaded-but-off for {} — the null leg must
      // additionally be DISABLED so no edit can fire pre-load.
      expect(box.disabled, String(name)).toBe(true);
    }
  });

  it('settings=null with MULTIPLE displays: picker present, every part off AND disabled in All and per-display scopes', () => {
    // Multi-monitor twin of the single-display null leg above: with >1
    // displays the scope picker renders pre-load, but captionFor(null,*)
    // is all-off in EVERY scope and the toggles stay disabled — switching
    // scope must not enable or pre-check anything before settings land.
    const onChange = vi.fn();
    render(<CaptionControls settings={null} monitors={two} onChange={onChange} />);
    const boxesOffAndDisabled = () => {
      for (const name of ['Time and date', 'Album name', /^Camera settings/]) {
        const box = screen.getByRole('checkbox', { name }) as HTMLInputElement;
        expect(box.checked, String(name)).toBe(false);
        expect(box.disabled, String(name)).toBe(true);
      }
    };
    expect(screen.getByRole('combobox', { name: 'Caption display' })).toBeTruthy();
    boxesOffAndDisabled();
    // Switching scope to a single display pre-load changes nothing:
    // still all-off and disabled (captionFor(null, 'B') is all-off, no
    // own override exists to show).
    fireEvent.click(screen.getByRole('combobox', { name: 'Caption display' }));
    fireEvent.click(screen.getByRole('option', { name: 'Right' }));
    boxesOffAndDisabled();
    expect(onChange).not.toHaveBeenCalled();
  });

  it('starts with every part off when the settings carry no caption fields', () => {
    render(<CaptionControls settings={{} as AppSettings} monitors={[two[0]]} onChange={vi.fn()} />);
    expect((screen.getByRole('checkbox', { name: 'Time and date' }) as HTMLInputElement).checked).toBe(false);
    expect((screen.getByRole('checkbox', { name: 'Album name' }) as HTMLInputElement).checked).toBe(false);
    expect((screen.getByRole('checkbox', { name: /^Camera settings/ }) as HTMLInputElement).checked).toBe(false);
  });

  it('turns a part on for one display only', async () => {
    const onChange = vi.fn();
    render(<CaptionControls settings={settings()} monitors={two} onChange={onChange} />);
    await act(async () => { fireEvent.click(screen.getByRole('combobox', { name: 'Caption display' })); });
    await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Right' })); });
    expect(screen.getByText(/follows All displays/)).toBeTruthy();
    // Follows-scope: no own override yet on Right, so the reset affordance
    // ("Use All displays setting") must be ABSENT in this scope.
    expect(screen.queryByRole('button', { name: 'Use All displays setting' })).toBeNull();
    fireEvent.click(screen.getByRole('checkbox', { name: 'Album name' }));
    expect(onChange).toHaveBeenCalledWith({
      photoCaptionByMonitor: { B: { time: true, album: true, exif: false } },
    });
    // RE-SELECT All displays (round-20 #96 scope-reset leg): returning the
    // picker to All must reset the scope — checkboxes show the DEFAULTS
    // again, the every-display text returns, the reset button stays absent,
    // and the next toggle writes the photoShow* default patch (a scope
    // stuck on Right would keep patching B's override instead).
    await act(async () => { fireEvent.click(screen.getByRole('combobox', { name: 'Caption display' })); });
    await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'All displays' })); });
    expect(screen.getByRole('combobox', { name: 'Caption display' }).textContent).toContain('All displays');
    expect(screen.getByText('Every display shows the same caption. Pick a display to change only that one.')).toBeTruthy();
    expect((screen.getByRole('checkbox', { name: 'Time and date' }) as HTMLInputElement).checked).toBe(true);
    expect((screen.getByRole('checkbox', { name: 'Album name' }) as HTMLInputElement).checked).toBe(false);
    expect(screen.queryByRole('button', { name: 'Use All displays setting' })).toBeNull();
    fireEvent.click(screen.getByRole('checkbox', { name: 'Album name' }));
    expect(onChange).toHaveBeenCalledTimes(2);
    expect(onChange).toHaveBeenLastCalledWith({ photoShowAlbum: true });
  });

  it('falls back to All displays when the selected display is removed', async () => {
    const onChange = vi.fn();
    const s = settings({ photoCaptionByMonitor: { B: { time: false, album: true, exif: false } } });
    const { rerender } = render(<CaptionControls settings={s} monitors={two} onChange={onChange} />);
    await act(async () => { fireEvent.click(screen.getByRole('combobox', { name: 'Caption display' })); });
    await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Right' })); });
    expect((screen.getByRole('checkbox', { name: 'Time and date' }) as HTMLInputElement).checked).toBe(false);
    // Right is unplugged: the scope falls back to All displays (the defaults),
    // without emitting any change.
    rerender(<CaptionControls settings={s} monitors={[two[0], monitor('C', 'Third')]} onChange={onChange} />);
    expect(screen.getByRole('combobox', { name: 'Caption display' }).textContent).toContain('All displays');
    expect((screen.getByRole('checkbox', { name: 'Time and date' }) as HTMLInputElement).checked).toBe(true);
    expect((screen.getByRole('checkbox', { name: 'Album name' }) as HTMLInputElement).checked).toBe(false);
    expect(screen.getByText('Every display shows the same caption. Pick a display to change only that one.')).toBeTruthy();
    expect(onChange).not.toHaveBeenCalled();
    // Toggling a caption now writes the DEFAULT (All displays) scope — the
    // removed display's stale per-monitor override must not be revived.
    fireEvent.click(screen.getByRole('checkbox', { name: 'Album name' }));
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(onChange).toHaveBeenCalledWith({ photoShowAlbum: true });
    expect(onChange.mock.calls.some(([patch]) => 'photoCaptionByMonitor' in (patch as object))).toBe(false);
  });

  it('shows which displays have their own caption and can reset one', async () => {
    const onChange = vi.fn();
    const s = settings({ photoCaptionByMonitor: { B: { time: false, album: true, exif: false } } });
    render(<CaptionControls settings={s} monitors={two} onChange={onChange} />);
    expect(screen.getByText('Right has its own caption.')).toBeTruthy();
    await act(async () => { fireEvent.click(screen.getByRole('combobox', { name: 'Caption display' })); });
    await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Right' })); });
    // Own-caption scope text (round-20 #96): with Right selected AND owning
    // an override, the subtitle is the own-caption sentence (distinct from
    // the All-scope "Right has its own caption." summary above).
    expect(screen.getByText('This display has its own caption.')).toBeTruthy();
    expect((screen.getByRole('checkbox', { name: 'Time and date' }) as HTMLInputElement).checked).toBe(false);
    expect((screen.getByRole('checkbox', { name: 'Album name' }) as HTMLInputElement).checked).toBe(true);
    fireEvent.click(screen.getByRole('button', { name: 'Use All displays setting' }));
    expect(onChange).toHaveBeenCalledWith({ photoCaptionByMonitor: {} });
  });

  it('round-29 #11: Use All displays with a REAL landing onChange — single display: landed patch unmounts the button, focus rescued to the heading', async () => {
    // Settings-backed harness: onChange applies the patch to state, so
    // the follow-default patch clears A's override in the SAME commit as
    // the click — the button unmounts under focus (the real landing the
    // vi.fn()-onChange legs above never drive: there the button stays
    // mounted, so the rescue effect's stranded-<body> branch is dead).
    const Harness = () => {
      const [s, setS] = useState(() => settings({ photoCaptionByMonitor: { A: { time: false, album: true, exif: true } } }));
      return (
        <>
          <h2 tabIndex={-1}>Caption heading</h2>
          <CaptionControls settings={s} monitors={[two[0]]} onChange={(patch) => setS((prev) => ({ ...prev, ...patch }))} />
        </>
      );
    };
    render(<Harness />);
    const button = screen.getByRole('button', { name: 'Use All displays setting' });
    await act(async () => { button.focus(); });
    expect(document.activeElement).toBe(button);
    await act(async () => { fireEvent.click(button); });
    // Landed: override gone (defaults show), button unmounted…
    expect(screen.queryByRole('button', { name: 'Use All displays setting' })).toBeNull();
    expect((screen.getByRole('checkbox', { name: 'Time and date' }) as HTMLInputElement).checked).toBe(true);
    expect((screen.getByRole('checkbox', { name: 'Album name' }) as HTMLInputElement).checked).toBe(false);
    // …and focus rescued to the heading, never stranded on <body> (the
    // unmount dropped it there; only the rescue effect can land it).
    expect(document.activeElement).toBe(screen.getByRole('heading', { name: 'Caption heading' }));
    expect(document.activeElement).not.toBe(document.body);
  });

  it('round-29 #11 twin: Use All displays real landing in a scoped multi-display view — focus rescued to the next control when no heading exists', async () => {
    const Harness = () => {
      const [s, setS] = useState(() => settings({ photoCaptionByMonitor: { B: { time: false, album: true, exif: false } } }));
      return <CaptionControls settings={s} monitors={two} onChange={(patch) => setS((prev) => ({ ...prev, ...patch }))} />;
    };
    render(<Harness />);
    await act(async () => { fireEvent.click(screen.getByRole('combobox', { name: 'Caption display' })); });
    await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Right' })); });
    expect(screen.getByText('This display has its own caption.')).toBeTruthy();
    const button = screen.getByRole('button', { name: 'Use All displays setting' });
    await act(async () => { button.focus(); });
    expect(document.activeElement).toBe(button);
    await act(async () => { fireEvent.click(button); });
    // Landed: B's override cleared (scope now follows the defaults),
    // button unmounted, focus rescued to the next control (the first
    // enabled checkbox) instead of stranding on <body>.
    expect(screen.queryByRole('button', { name: 'Use All displays setting' })).toBeNull();
    expect(screen.getByText(/follows All displays/)).toBeTruthy();
    expect((screen.getByRole('checkbox', { name: 'Time and date' }) as HTMLInputElement).checked).toBe(true);
    expect(document.activeElement).toBe(screen.getByRole('checkbox', { name: 'Time and date' }));
    expect(document.activeElement).not.toBe(document.body);
  });

  it('plural overrides branch: two own captions read "have their own caption" in the All scope', async () => {
    // Grammar branch (PhotosApiView withOwn.length === 1 ? 'has its' :
    // 'have their'): with TWO displays owning overrides, the All-scope
    // summary must use the plural form and name BOTH displays.
    const s = settings({
      photoCaptionByMonitor: {
        B: { time: false, album: true, exif: false },
        C: { time: false, album: false, exif: true },
      },
    });
    render(<CaptionControls settings={s} monitors={[two[0], two[1], monitor('C', 'Third')]} onChange={vi.fn()} />);
    expect(screen.getByText('Right, Third have their own caption.')).toBeTruthy();
    expect(screen.queryByText(/has its own caption\./)).toBeNull();
  });

  it('round-32 #42: CaptionControls through the REAL PhotosApiView host — toggle/reset LAND in store+backend, backup gate blocks both', async () => {
    // The legs above drive CaptionControls with a vi.fn()/local-state
    // onChange: they cannot see the host wiring (PhotosApiView's
    // runPhotoAction → gated saveSettings → updateSettings) break. Here
    // the controls render inside the real view over the real store.
    const seed = settings({ photoCaptionByMonitor: { B: { time: false, album: true, exif: false } } });
    backendSettings = structuredClone(seed) as unknown as Record<string, unknown>;
    invokeMock.mockClear();
    useAppStore.setState({
      settings: structuredClone(seed),
      monitors: two,
      photoStatus: null,
      savedAlbums: [],
    });
    useFeedback.setState({ toasts: [], confirm: null });
    const settingsUpdates = () => invokeMock.mock.calls.filter(([cmd]) => cmd === 'settings_update').length;
    const backendSaved = async () => (await invokeMock('settings_get')) as {
      photoShowAlbum?: boolean; photoShowExif?: boolean;
      photoCaptionByMonitor?: Record<string, { time: boolean; album: boolean; exif: boolean }>;
    };
    try {
      render(<PhotosApiView />);
      const albumBox = () => screen.getByRole('checkbox', { name: 'Album name' }) as HTMLInputElement;
      const timeBox = () => screen.getByRole('checkbox', { name: 'Time and date' }) as HTMLInputElement;
      // All-displays scope defaults from the seed (time on, album off).
      expect(timeBox().checked).toBe(true);
      expect(albumBox().checked).toBe(false);

      // BACKUP GATE: a toggle attempt is refused (error toast, ZERO
      // settings_update invokes, store + checkbox unchanged).
      await act(async () => { setSettingsBusy({ backupAction: 'import' }); });
      const updatesBeforeGate = settingsUpdates();
      await act(async () => { fireEvent.click(albumBox()); });
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'error' && t.message.includes('A backup is being restored'))).toBe(true));
      expect(useAppStore.getState().settings!.photoShowAlbum).toBe(false);
      expect(albumBox().checked).toBe(false);
      expect(settingsUpdates()).toBe(updatesBeforeGate);

      // BACKUP GATE also blocks the per-display RESET: Right's override
      // survives, button stays, still zero writes.
      await act(async () => { fireEvent.click(screen.getByRole('combobox', { name: 'Caption display' })); });
      await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Right' })); });
      expect(timeBox().checked).toBe(false); // B's override drives the scope
      await act(async () => { useFeedback.setState({ toasts: [] }); });
      const resetBtn = screen.getByRole('button', { name: 'Use All displays setting' });
      await act(async () => { fireEvent.click(resetBtn); });
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'error' && t.message.includes('A backup is being restored'))).toBe(true));
      expect(useAppStore.getState().settings!.photoCaptionByMonitor).toEqual({ B: { time: false, album: true, exif: false } });
      expect(screen.getByRole('button', { name: 'Use All displays setting' })).toBeTruthy();
      expect(settingsUpdates()).toBe(updatesBeforeGate);

      // Gate lifted: a per-display TOGGLE lands in the store AND the
      // backend (settings_get), and the checkbox re-renders landed.
      await act(async () => { setSettingsBusy({ backupAction: null }); });
      await act(async () => { fireEvent.click(timeBox()); });
      await waitFor(() => expect(useAppStore.getState().settings!.photoCaptionByMonitor?.B.time).toBe(true));
      await waitFor(async () => expect((await backendSaved()).photoCaptionByMonitor?.B).toEqual({ time: true, album: true, exif: false }));
      expect(settingsUpdates()).toBeGreaterThan(updatesBeforeGate);
      expect(timeBox().checked).toBe(true);

      // The RESET now lands too: override cleared in store + backend,
      // button unmounts.
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Use All displays setting' })); });
      await waitFor(() => expect(useAppStore.getState().settings!.photoCaptionByMonitor).toEqual({}));
      await waitFor(async () => expect((await backendSaved()).photoCaptionByMonitor).toEqual({}));
      expect(screen.queryByRole('button', { name: 'Use All displays setting' })).toBeNull();

      // All-scope toggle through the host lands the DEFAULT patch.
      await act(async () => { fireEvent.click(screen.getByRole('combobox', { name: 'Caption display' })); });
      await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'All displays' })); });
      await act(async () => { fireEvent.click(albumBox()); });
      await waitFor(() => expect(useAppStore.getState().settings!.photoShowAlbum).toBe(true));
      await waitFor(async () => expect((await backendSaved()).photoShowAlbum).toBe(true));
      expect(albumBox().checked).toBe(true);
    } finally {
      await act(async () => { setSettingsBusy({ backupAction: null }); });
      useFeedback.setState({ toasts: [], confirm: null });
      useAppStore.setState(initialAppState, true);
      backendSettings = {};
      invokeMock.mockClear();
    }
  });
});

describe('round-41 #55: catalog drawer canonical saved check', () => {
  it('legacy saved slug "Nature" matches catalog slug "nature" — Saved (disabled, no add); an unsaved neighbor still offers Add album', async () => {
    const catalog = [
      { albumId: 'cat-nature', type: 'photo', title: 'Nature', description: '', category: 'Scenic', imageCount: 12, coverImageUrl: '', coverThumbnailUrl: '', coverBlurhash: '', slug: 'nature' },
      { albumId: 'cat-city', type: 'photo', title: 'City', description: '', category: 'Urban', imageCount: 7, coverImageUrl: '', coverThumbnailUrl: '', coverBlurhash: '', slug: 'city' },
    ];
    // Wrap (don't replace) the file mock: catalog fetch returns our
    // entries, everything else delegates to the original backend mock.
    const originalImpl = invokeMock.getMockImplementation();
    invokeMock.mockImplementation((async (cmd: string, args?: { settings?: Record<string, unknown> }) => {
      if (cmd === 'photo_fetch_public_catalog') return structuredClone(catalog);
      return originalImpl ? originalImpl(cmd, args) : null;
    }) as never);
    try {
      invokeMock.mockClear();
      useAppStore.setState({
        settings: settings(),
        monitors: two,
        photoStatus: null,
        // LEGACY row: capitalized slug as an old backend spellings stored it.
        savedAlbums: [{ albumSlug: 'Nature', displayName: 'Nature', albumUrl: '', isEnabled: true, addedAt: 0 } as never],
        publicCatalog: [],
      });
      render(<PhotosApiView />);
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Album catalog' })); });
      // Canonical match (both sides parseCanonicalAlbumSlug): catalog
      // "nature" is SAVED — disabled button reading Saved, `Saved
      // Nature` aria-label. An exact-string set would show Add album.
      const savedBtn = await screen.findByRole('button', { name: 'Saved Nature' });
      expect((savedBtn as HTMLButtonElement).disabled).toBe(true);
      expect(savedBtn.textContent).toBe('Saved');
      expect(screen.queryByRole('button', { name: 'Add album Nature' })).toBeNull();
      // No add attempted for the already-saved album (click on the
      // disabled Saved button, and the catalog open itself, add nothing).
      await act(async () => { fireEvent.click(savedBtn); });
      expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'photo_add_album')).toBe(false);
      // Contrast neighbor: unsaved slug still offers an enabled Add.
      const addCity = screen.getByRole('button', { name: 'Add album City' });
      expect((addCity as HTMLButtonElement).disabled).toBe(false);
      expect(addCity.textContent).toBe('Add album');
    } finally {
      if (originalImpl) invokeMock.mockImplementation(originalImpl);
      invokeMock.mockClear();
    }
  });
});

describe('round-42 #95 PhotosApi canonical merge / tombstone / featured-landed', () => {
  const natureRow = { albumSlug: 'Nature', displayName: 'Nature', albumUrl: '', isEnabled: true, addedAt: 0 } as never;
  const snapshotNature = { albumSlug: 'nature', displayName: 'Nature Snapshot', albumUrl: '', isEnabled: true, addedAt: 1 };
  const snapshotCity = { albumSlug: 'city', displayName: 'City', albumUrl: '', isEnabled: true, addedAt: 2 };
  const wrapImpl = (override: (cmd: string, args?: { settings?: Record<string, unknown> }) => unknown) => {
    const originalImpl = invokeMock.getMockImplementation();
    invokeMock.mockImplementation((async (cmd: string, args?: { settings?: Record<string, unknown> }) => {
      const hit = override(cmd, args);
      if (hit !== undefined) return hit;
      return originalImpl ? originalImpl(cmd, args) : null;
    }) as never);
    return originalImpl;
  };

  it('canonical merge: store legacy "Nature" + snapshot "nature" dedupe to ONE row (store wins), new snapshot slug still lands', async () => {
    const originalImpl = wrapImpl((cmd) => (cmd === 'photo_list_albums' ? structuredClone([snapshotNature, snapshotCity]) : undefined));
    try {
      invokeMock.mockClear();
      useAppStore.setState({
        settings: settings(), monitors: two, photoStatus: null,
        savedAlbums: [natureRow], publicCatalog: [],
      });
      render(<PhotosApiView />);
      // Merge canonicalizes both sides: snapshot 'nature' collides with
      // the store's legacy 'Nature' (have-set) and is skipped — exactly
      // one nature row (the STORE row, verbatim), plus city accepted.
      await waitFor(() => expect(useAppStore.getState().savedAlbums).toHaveLength(2));
      expect(useAppStore.getState().savedAlbums.map((a) => a.albumSlug)).toEqual(['Nature', 'city']);
      expect(useAppStore.getState().savedAlbums[0].displayName).toBe('Nature'); // store row, not snapshot
    } finally {
      if (originalImpl) invokeMock.mockImplementation(originalImpl);
      invokeMock.mockClear();
    }
  });

  it('remove-during-flight: a gated albums load started before the remove does not resurrect the removed album when it lands; the reload snapshot then lands clean', async () => {
    let releaseLoad!: (v: unknown) => void;
    const loadGate = new Promise<unknown>((resolve) => { releaseLoad = resolve; });
    let loadCalls = 0;
    const originalImpl = wrapImpl((cmd) => {
      if (cmd === 'photo_list_albums') {
        loadCalls += 1;
        // First load: gated (still in flight during the remove), snapshot
        // still contains nature. Reload: post-remove truth (city only).
        return loadCalls === 1 ? loadGate : structuredClone([snapshotCity]);
      }
      return undefined;
    });
    try {
      invokeMock.mockClear();
      useAppStore.setState({
        settings: settings(), monitors: two, photoStatus: null,
        savedAlbums: [natureRow], publicCatalog: [],
      });
      render(<><FeedbackHost /><PhotosApiView /></>);
      // Load #1 is in flight (gated). Remove Nature through the REAL view
      // flow (confirm → removeAlbum): tombstone + seq bump discard it.
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Remove Nature' })); });
      const dialog = await screen.findByRole('alertdialog');
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Remove album' })); });
      await waitFor(() => expect(useAppStore.getState().savedAlbums.some((a) => a.albumSlug.toLowerCase() === 'nature')).toBe(false));
      expect(dialog).toBeTruthy();
      // Now release the stale first snapshot: seq-discarded, no merge.
      await act(async () => { releaseLoad(structuredClone([snapshotNature, snapshotCity])); });
      await act(async () => {});
      expect(useAppStore.getState().savedAlbums.filter((a) => a.albumSlug.toLowerCase() === 'nature')).toEqual([]);
      // The settle reload (load #2, city only) lands cleanly.
      await waitFor(() => expect(useAppStore.getState().savedAlbums.map((a) => a.albumSlug)).toEqual(['city']));
      expect(loadCalls).toBeGreaterThanOrEqual(2);
    } finally {
      if (originalImpl) invokeMock.mockImplementation(originalImpl);
      invokeMock.mockClear();
    }
  });

  it('featured landed-wins: a status landing DURING the featured-only flight with a differing persisted value wins over the send (checkbox adopts landed, not next)', async () => {
    const baseStatus = {
      filterMode: 'albums', featuredOnly: false, featuredOnlyPersisted: false, featured_only_persisted: false,
      unusedQueue: [], favoritePhotos: [], currentPhotoByMonitor: {}, cachedBytes: 0, maxCacheBytes: 1,
      historyCount: 0, blacklistCount: 0, isRefilling: false, rateLimitRemaining: 100, offline: false, showingCachedOnly: false,
    };
    let releaseFilter!: () => void;
    const filterGate = new Promise<void>((resolve) => { releaseFilter = resolve; });
    let landedStatus: unknown = { ...baseStatus };
    const originalImpl = wrapImpl((cmd) => {
      if (cmd === 'photo_set_filter') return filterGate;
      if (cmd === 'photo_get_status') return landedStatus;
      if (cmd === 'photo_list_albums') return [];
      return undefined;
    });
    try {
      invokeMock.mockClear();
      useAppStore.setState({
        settings: settings(), monitors: two,
        photoStatus: structuredClone(baseStatus) as never,
        savedAlbums: [], publicCatalog: [],
      });
      render(<PhotosApiView />);
      const toggle = screen.getByRole('checkbox', { name: /Featured only/ }) as HTMLInputElement;
      await waitFor(() => expect(toggle.checked).toBe(false));
      // Flip ON (next=true); the write gates in flight.
      await act(async () => { fireEvent.click(toggle); });
      expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'photo_set_filter')).toBe(true);
      // Round-43 #95 strengthen: the SEND args are exact, and the
      // INTERMEDIATE checked state holds the send value (true) for the
      // whole flight — before AND after the mid-flight landing below.
      const filterCalls = invokeMock.mock.calls.filter(([cmd]) => cmd === 'photo_set_filter');
      expect(filterCalls).toHaveLength(1);
      expect(filterCalls[0][1]).toEqual({ mode: 'albums', featuredOnly: true });
      expect(toggle.checked).toBe(true);
      // A status lands DURING the flight carrying persisted=false (the
      // other surface's truth) — a different object from the send-time one.
      const landed = { ...baseStatus };
      landedStatus = landed;
      await act(async () => { useAppStore.setState({ photoStatus: landed as never }); });
      // Still gated: intermediate checked remains the SEND value — the
      // landed adoption happens only at settle, not at landing time.
      expect(toggle.checked).toBe(true);
      await act(async () => { releaseFilter(); });
      // Landed wins: the toggle settles back to the LANDED false instead
      // of remembering the send's true.
      await waitFor(() => expect((screen.getByRole('checkbox', { name: /Featured only/ }) as HTMLInputElement).checked).toBe(false));
    } finally {
      if (originalImpl) invokeMock.mockImplementation(originalImpl);
      invokeMock.mockClear();
    }
  });
});

describe('round-45 #95 albums Retry legs (PhotosApiView host)', () => {
  const retryAlbum = { albumSlug: 'retry-album-45', displayName: 'Retry Album45', albumUrl: '', isEnabled: true, coverThumbnailUrl: null, imageCount: 2, addedAt: 1 };
  const seedHost = () => {
    const seed = settings();
    backendSettings = structuredClone(seed) as unknown as Record<string, unknown>;
    useAppStore.setState({
      settings: structuredClone(seed),
      monitors: two,
      photoStatus: {
        filterMode: 'all', featuredOnly: false, unusedQueue: [], favoritePhotos: [], currentPhotoByMonitor: {},
        cachedBytes: 0, maxCacheBytes: 1, historyCount: 0, blacklistCount: 0, isRefilling: false,
        rateLimitRemaining: 100, offline: false, showingCachedOnly: false,
      } as never,
      savedAlbums: [],
    });
    useFeedback.setState({ toasts: [], confirm: null });
  };
  const retryButton = () => document.querySelector('[data-settle-key="saved-albums-retry"]') as HTMLButtonElement | null;

  it('albums REJECT leg: failed load shows the Retry banner (not stuck Loading…); healed retry merges the albums', async () => {
    seedHost();
    let albumsDown = true;
    invokeMock.mockImplementation((async (cmd: string, args?: { settings?: Record<string, unknown> }) => {
      if (cmd === 'settings_update') { backendSettings = { ...backendSettings, ...(args?.settings ?? {}) }; return null; }
      if (cmd === 'settings_get') return structuredClone(backendSettings);
      if (cmd === 'photo_list_albums') {
        if (albumsDown) throw new Error('albums backend down45');
        return [retryAlbum];
      }
      return null;
    }) as never);
    try {
      render(<PhotosApiView />);
      await waitFor(() => expect(screen.getByText(/Your saved albums could not be loaded\./)).toBeTruthy());
      expect(retryButton()).toBeTruthy();
      expect(screen.queryByText('Retry Album45')).toBeNull();
      albumsDown = false;
      await act(async () => { fireEvent.click(retryButton()!); });
      await waitFor(() => expect(screen.getByText('Retry Album45')).toBeTruthy());
      expect(screen.queryByText(/Your saved albums could not be loaded\./)).toBeNull();
      expect(useAppStore.getState().savedAlbums.some((a) => a.albumSlug === 'retry-album-45')).toBe(true);
    } finally {
      invokeMock.mockImplementation((async (cmd: string, args?: { settings?: Record<string, unknown> }) => {
        if (cmd === 'settings_update') { backendSettings = { ...backendSettings, ...(args?.settings ?? {}) }; return null; }
        if (cmd === 'settings_get') return structuredClone(backendSettings);
        if (cmd === 'photo_list_albums') return [];
        return null;
      }) as never);
    }
  });

  it('albums SYNC-THROW leg: a synchronous invoke throw (bridge down) normalizes into failed+Retry instead of stranding the load; healed retry merges', async () => {
    seedHost();
    let syncBoom = true;
    invokeMock.mockImplementation(((cmd: string, args?: { settings?: Record<string, unknown> }) => {
      if (cmd === 'photo_list_albums') {
        if (syncBoom) throw new Error('sync albums boom45');
        return Promise.resolve([retryAlbum]);
      }
      if (cmd === 'settings_update') { backendSettings = { ...backendSettings, ...(args?.settings ?? {}) }; return Promise.resolve(null); }
      if (cmd === 'settings_get') return Promise.resolve(structuredClone(backendSettings));
      return Promise.resolve(null);
    }) as never);
    try {
      render(<PhotosApiView />);
      // Promise-normalized at the effect: failed state + Retry, never an
      // escaped throw stranding 'unknown'/Loading… forever.
      await waitFor(() => expect(screen.getByText(/Your saved albums could not be loaded\./)).toBeTruthy());
      expect(retryButton()).toBeTruthy();
      syncBoom = false;
      await act(async () => { fireEvent.click(retryButton()!); });
      await waitFor(() => expect(screen.getByText('Retry Album45')).toBeTruthy());
      expect(screen.queryByText(/Your saved albums could not be loaded\./)).toBeNull();
      expect(useAppStore.getState().savedAlbums.some((a) => a.albumSlug === 'retry-album-45')).toBe(true);
    } finally {
      invokeMock.mockImplementation((async (cmd: string, args?: { settings?: Record<string, unknown> }) => {
        if (cmd === 'settings_update') { backendSettings = { ...backendSettings, ...(args?.settings ?? {}) }; return null; }
        if (cmd === 'settings_get') return structuredClone(backendSettings);
        if (cmd === 'photo_list_albums') return [];
        return null;
      }) as never);
    }
  });
});

describe('round-46 #95 PhotosApiView Next claim + null status', () => {
  const photoBefore = {
    id: 'photo-before46', albumSlug: 'bald-mountain-11-1', albumUrl: '',
    filePath: '/tmp/before46.jpg', width: 6000, height: 4000, bytes: 100,
    featured: false, isFavorite: false, downloadedAt: 0, lastShownAt: null,
  };
  const seedStatus = (currentId: string) => ({
    filterMode: 'all', featuredOnly: false, unusedQueue: [], favoritePhotos: [],
    currentPhotoByMonitor: { A: { ...photoBefore, id: currentId } },
    cachedBytes: 100, maxCacheBytes: 1, historyCount: 0, blacklistCount: 0, isRefilling: false,
    rateLimitRemaining: 100, offline: false, showingCachedOnly: false,
  }) as never;
  const seedHost = () => {
    const seed = settings();
    backendSettings = structuredClone(seed) as unknown as Record<string, unknown>;
    useAppStore.setState({
      settings: structuredClone(seed),
      monitors: two,
      selectedMonitorId: 'A',
      photoStatus: seedStatus('photo-before46'),
      savedAlbums: [],
    });
    useFeedback.setState({ toasts: [], confirm: null });
  };

  it('held-claim double-advance leg: a fast rotate ack does NOT release the shared claim — Next stays disabled and a second click does not re-advance until the drawn item identity changes', async () => {
    seedHost();
    const realRotate = useAppStore.getState().rotateNextPhoto;
    const rotateCalls: string[] = [];
    // Fast-acking rotate: resolves immediately but the drawn item does
    // not change (the landing is simulated separately below).
    const rotateStub = vi.fn(async (monitorId?: string) => { rotateCalls.push(monitorId ?? ''); });
    useAppStore.setState({ rotateNextPhoto: rotateStub });
    try {
      render(<PhotosApiView />);
      const nextBtn = () => screen.getByRole('button', { name: 'Next photo' }) as HTMLButtonElement;
      await waitFor(() => expect(nextBtn().disabled).toBe(false));
      await act(async () => { fireEvent.click(nextBtn()); });
      await waitFor(() => expect(rotateCalls).toEqual(['A']));
      // The ack settled (runPhotoAction done) but the claim is HELD until
      // the drawn identity changes: Next stays disabled on the claim
      // alone (photoActionPending is back to 0).
      await act(async () => {});
      expect(nextBtn().disabled).toBe(true);
      // Second click while held: the shared claim refuses — no double-advance.
      await act(async () => { fireEvent.click(nextBtn()); });
      await act(async () => {});
      expect(rotateCalls).toEqual(['A']);
      expect(nextBtn().disabled).toBe(true);
      // The landing: drawn item identity changes → subscription releases.
      await act(async () => { useAppStore.setState({ photoStatus: seedStatus('photo-after46') }); });
      await waitFor(() => expect(nextBtn().disabled).toBe(false));
      await act(async () => { fireEvent.click(nextBtn()); });
      expect(rotateCalls).toEqual(['A', 'A']);
    } finally {
      await act(async () => { useAppStore.setState({ rotateNextPhoto: realRotate }); });
    }
  });

  it('round-56 #95 blank/non-string active-id twin: a BLANK ("") then non-string (42) then whitespace ("   ") activeWallpaperId all normalize to ABSENT — the claim snapshot keys on the photo id, so swapping between blank spellings does NOT release the held claim; only a real photo identity change releases it', async () => {
    seedHost();
    const realRotate = useAppStore.getState().rotateNextPhoto;
    const rotateCalls: string[] = [];
    const rotateStub = vi.fn(async (monitorId?: string) => { rotateCalls.push(monitorId ?? ''); });
    useAppStore.setState({ rotateNextPhoto: rotateStub });
    const setActiveId = async (value: unknown) => {
      await act(async () => {
        useAppStore.setState({
          monitors: two.map((m) => (m.monitorId === 'A' ? { ...m, activeWallpaperId: value as never } : m)) as never,
        });
      });
    };
    try {
      await setActiveId('');
      render(<PhotosApiView />);
      const nextBtn = () => screen.getByRole('button', { name: 'Next photo' }) as HTMLButtonElement;
      await waitFor(() => expect(nextBtn().disabled).toBe(false));
      await act(async () => { fireEvent.click(nextBtn()); });
      await waitFor(() => expect(rotateCalls).toEqual(['A']));
      await act(async () => {});
      expect(nextBtn().disabled).toBe(true); // held on the photo-id snapshot
      // Blank-spelling swaps: identity unchanged (all normalize absent).
      await setActiveId(42 as never);
      await act(async () => {});
      expect(nextBtn().disabled).toBe(true);
      await act(async () => { fireEvent.click(nextBtn()); });
      expect(rotateCalls).toEqual(['A']); // still held: no double-advance
      await setActiveId('   ');
      await act(async () => {});
      expect(nextBtn().disabled).toBe(true);
      // A real identity change (the photo itself) releases.
      await act(async () => { useAppStore.setState({ photoStatus: seedStatus('photo-after56') }); });
      await waitFor(() => expect(nextBtn().disabled).toBe(false));
      await act(async () => { fireEvent.click(nextBtn()); });
      expect(rotateCalls).toEqual(['A', 'A']);
    } finally {
      await act(async () => { useAppStore.setState({ rotateNextPhoto: realRotate }); });
    }
  });

  it('null-status no-segment leg: while photoStatus is null no pool segment poses as selected (all aria-pressed false, all disabled); landing status presses exactly its segment', async () => {
    const seed = settings();
    backendSettings = structuredClone(seed) as unknown as Record<string, unknown>;
    useAppStore.setState({
      settings: structuredClone(seed),
      monitors: two,
      selectedMonitorId: 'A',
      photoStatus: null,
      savedAlbums: [],
    });
    useFeedback.setState({ toasts: [], confirm: null });
    render(<PhotosApiView />);
    const group = await screen.findByRole('group', { name: 'Photo source' });
    const segments = () => Array.from(group.querySelectorAll('button'));
    await waitFor(() => expect(segments()).toHaveLength(3));
    // Loading sentinel matches NO option: nothing poses as selected
    // (a fallback to 'all' here would fake a known filter mode), and
    // the control is disabled until the status lands.
    for (const btn of segments()) {
      expect(btn.getAttribute('aria-pressed')).toBe('false');
      expect((btn as HTMLButtonElement).disabled).toBe(true);
    }
    // The current-photo subtitle reads Loading… (not "No photo … yet"):
    // status-null renders the loading branch, pinning WHY no segment
    // can be known-selected yet.
    expect(Array.from(document.querySelectorAll('.view-subtitle')).some((el) => el.textContent === 'Loading…')).toBe(true);
    // Status lands (featured): exactly that segment presses, others
    // release, and the control enables.
    await act(async () => {
      const landedStatus = seedStatus('photo-before46') as unknown as Record<string, unknown>;
      useAppStore.setState({
        photoStatus: { ...landedStatus, filterMode: 'featured' } as never,
      });
    });
    await waitFor(() => {
      const byLabel = new Map(segments().map((b) => [b.textContent, b]));
      expect(byLabel.get('Featured photos only')?.getAttribute('aria-pressed')).toBe('true');
    });
    const byLabel = new Map(segments().map((b) => [b.textContent, b]));
    expect(byLabel.get('All public photos')?.getAttribute('aria-pressed')).toBe('false');
    expect(byLabel.get('Selected saved albums')?.getAttribute('aria-pressed')).toBe('false');
    expect((byLabel.get('All public photos') as HTMLButtonElement).disabled).toBe(false);
  });
});

describe('round-47 #95 real-host reset focus + cache-limit eviction gating', () => {
  const photoBefore = {
    id: 'photo-before47', albumSlug: 'bald-mountain-11-1', albumUrl: '',
    filePath: '/tmp/before47.jpg', width: 6000, height: 4000, bytes: 100,
    featured: false, isFavorite: false, downloadedAt: 0, lastShownAt: null,
  };
  const seedStatus47 = (extra: Record<string, unknown> = {}) => ({
    filterMode: 'all', featuredOnly: false, unusedQueue: [], favoritePhotos: [],
    currentPhotoByMonitor: { A: { ...photoBefore } },
    cachedBytes: 100, maxCacheBytes: 500 * 1024 * 1024, historyCount: 0, blacklistCount: 0, isRefilling: false,
    rateLimitRemaining: 100, offline: false, showingCachedOnly: false,
    ...extra,
  }) as never;
  const seedHost47 = (seedExtra: Record<string, unknown> = {}) => {
    const seed = settings(seedExtra as never);
    backendSettings = structuredClone(seed) as unknown as Record<string, unknown>;
    useAppStore.setState({
      settings: structuredClone(seed),
      monitors: two,
      selectedMonitorId: 'A',
      photoStatus: seedStatus47(),
      savedAlbums: [],
    });
    useFeedback.setState({ toasts: [], confirm: null, confirmQueue: [] });
  };

  it('real-host reset focus leg: through PhotosApiView, activating "Use All displays setting" lands the reset (store+backend) and focus settles on a live control — never stranded on <body>, never on the unmounted button', async () => {
    seedHost47({ photoCaptionByMonitor: { B: { time: false, album: true, exif: false } } });
    invokeMock.mockClear();
    render(<PhotosApiView />);
    // Scope to Right (B, which owns the override).
    await act(async () => { fireEvent.click(screen.getByRole('combobox', { name: 'Caption display' })); });
    await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Right' })); });
    const resetBtn = screen.getByRole('button', { name: 'Use All displays setting' });
    await act(async () => { resetBtn.focus(); });
    expect(document.activeElement).toBe(resetBtn); // precondition: button held focus
    await act(async () => { fireEvent.click(resetBtn); });
    // Landed through the REAL host save path: override cleared store-side…
    await waitFor(() => expect(useAppStore.getState().settings!.photoCaptionByMonitor).toEqual({}));
    await waitFor(async () => {
      const saved = (await invokeMock('settings_get')) as { photoCaptionByMonitor?: unknown };
      expect(saved.photoCaptionByMonitor).toEqual({});
    });
    expect(screen.queryByRole('button', { name: 'Use All displays setting' })).toBeNull(); // unmounted
    // Focus settles on the host view HEADING (the host settle machinery
    // rescues to h2[tabindex=-1] when the recorded element unmounted) —
    // never stranded on <body>, never on the unmounted button.
    await waitFor(() => expect(document.activeElement).not.toBe(document.body));
    expect(document.activeElement).not.toBe(resetBtn);
    expect(document.activeElement).toBe(screen.getByRole('heading', { name: 'Ian Truong Photography' }));
  });

  it('round-51 #95: inert settle-candidate leg — the Next-photo settle candidate is usable in the control phase (focus returns to it once the drawn identity lands and releases the claim), but when it is made INERT mid-flight the settle scan SKIPS it (focus() would no-op) and rescues to the view heading instead', async () => {
    seedHost47();
    const realRotate = useAppStore.getState().rotateNextPhoto;
    let releaseNext!: () => void;
    let nextGate = new Promise<void>((resolve) => { releaseNext = resolve; });
    const rotateStub = vi.fn(async () => { await nextGate; });
    useAppStore.setState({ rotateNextPhoto: rotateStub as never });
    const landPhoto = async (id: string) => {
      await act(async () => {
        useAppStore.setState({
          photoStatus: seedStatus47({ currentPhotoByMonitor: { A: { ...photoBefore, id } } }),
        });
      });
    };
    try {
      render(<PhotosApiView />);
      const nextBtn = () => screen.getByRole('button', { name: 'Next photo' }) as HTMLButtonElement;
      const heading = () => screen.getByRole('heading', { name: 'Ian Truong Photography' });
      await waitFor(() => expect(nextBtn().disabled).toBe(false));
      // Control phase: usable candidate regains focus at settle.
      await act(async () => { nextBtn().focus(); });
      await act(async () => { fireEvent.click(nextBtn()); });
      expect(nextBtn().disabled).toBe(true);
      // Replay the real-browser disable focus-drop (jsdom keeps focus on
      // a just-disabled button; temporarily un-disabling lets blur run).
      document.body.tabIndex = -1;
      await act(async () => {
        nextBtn().removeAttribute('disabled');
        nextBtn().blur();
        nextBtn().setAttribute('disabled', '');
      });
      expect(document.activeElement).toBe(document.body);
      await act(async () => { releaseNext(); });
      await landPhoto('photo-after51');
      await vi.waitFor(() => expect(nextBtn().disabled).toBe(false));
      await vi.waitFor(() => expect(document.activeElement).toBe(nextBtn()));
      // Inert phase: gate again, make the candidate inert mid-flight.
      nextGate = new Promise<void>((resolve) => { releaseNext = resolve; });
      await act(async () => { fireEvent.click(nextBtn()); });
      expect(nextBtn().disabled).toBe(true);
      // Replay the real-browser disable focus-drop (jsdom keeps focus on
      // a just-disabled button; temporarily un-disabling lets blur run).
      document.body.tabIndex = -1;
      await act(async () => {
        nextBtn().removeAttribute('disabled');
        nextBtn().blur();
        nextBtn().setAttribute('disabled', '');
      });
      expect(document.activeElement).toBe(document.body);
      (nextBtn() as unknown as { inert: boolean }).inert = true;
      await act(async () => { releaseNext(); });
      await landPhoto('photo-after51b');
      await vi.waitFor(() => expect(nextBtn().disabled).toBe(false));
      await vi.waitFor(() => expect(document.activeElement).toBe(heading()));
      expect(document.activeElement).not.toBe(nextBtn());
    } finally {
      try { releaseNext(); } catch { /* keep restoring */ }
      document.body.removeAttribute('tabindex');
      await act(async () => { useAppStore.setState({ rotateNextPhoto: realRotate }); });
    }
  });

  it('cache-limit eviction-write gating leg: a gated setCacheLimit holds the shared pending counter (slider + Next disabled, second drag refused); release lands once and re-enables', async () => {
    const MB = 1024 * 1024;
    seedHost47({ maxPhotoCacheBytes: 500 * MB });
    const realSetCacheLimit = useAppStore.getState().setCacheLimit;
    const calls: number[] = [];
    let releaseWrite!: () => void;
    const writeGate = new Promise<void>((resolve) => { releaseWrite = resolve; });
    const gatedSetCacheLimit = vi.fn(async (value: number) => { calls.push(value); await writeGate; });
    useAppStore.setState({ setCacheLimit: gatedSetCacheLimit as never });
    try {
      render(<PhotosApiView />);
      const slider = () => screen.getByRole('slider', { name: 'Storage limit' }) as HTMLInputElement;
      const nextBtn = () => screen.getByRole('button', { name: 'Next photo' }) as HTMLButtonElement;
      await waitFor(() => expect(slider().disabled).toBe(false));
      await act(async () => { fireEvent.change(slider(), { target: { value: String(600 * MB) } }); });
      // Debounce (400ms) elapses → the eviction write starts and PENDS.
      await vi.waitFor(() => expect(calls).toEqual([600 * MB]), { timeout: 3000 });
      await act(async () => {});
      // Shared pending counter held by the cache write (same counter as
      // every photo action): slider + Next both disabled mid-write.
      expect(slider().disabled).toBe(true);
      expect(nextBtn().disabled).toBe(true);
      // A second drag during the write is refused by the handler guard —
      // no second concurrent (uncounted) write starts.
      await act(async () => { fireEvent.change(slider(), { target: { value: String(700 * MB) } }); });
      await act(async () => {});
      expect(calls).toEqual([600 * MB]);
      // Release: the write lands once, draft clears, controls re-enable.
      await act(async () => { releaseWrite(); });
      await vi.waitFor(() => expect(slider().disabled).toBe(false));
      expect(nextBtn().disabled).toBe(false);
      expect(calls).toEqual([600 * MB]);
    } finally {
      await act(async () => { releaseWrite(); });
      await act(async () => { useAppStore.setState({ setCacheLimit: realSetCacheLimit }); });
    }
  });

  it('round-48 #95: cache-limit REJECT leg — a rejecting eviction write toasts the storage-limit error, releases the pending counter (slider+Next live again), and snaps the draft back to the current limit', async () => {
    const MB = 1024 * 1024;
    seedHost47({ maxPhotoCacheBytes: 500 * MB });
    const realSetCacheLimit = useAppStore.getState().setCacheLimit;
    const calls: number[] = [];
    const rejectingSetCacheLimit = vi.fn(async (value: number) => {
      calls.push(value);
      throw new Error('eviction exploded48');
    });
    useAppStore.setState({ setCacheLimit: rejectingSetCacheLimit as never });
    try {
      render(<PhotosApiView />);
      const slider = () => screen.getByRole('slider', { name: 'Storage limit' }) as HTMLInputElement;
      const nextBtn = () => screen.getByRole('button', { name: 'Next photo' }) as HTMLButtonElement;
      await waitFor(() => expect(slider().disabled).toBe(false));
      await act(async () => { fireEvent.change(slider(), { target: { value: String(600 * MB) } }); });
      await waitFor(() => expect(calls).toEqual([600 * MB]));
      // The rejection surfaces on the storage-limit channel…
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'error' && t.message.includes('Could not change the storage limit') && t.message.includes('eviction exploded48'))).toBe(true));
      // …the pending counter releases (finally decrement)…
      await waitFor(() => expect(slider().disabled).toBe(false));
      expect(nextBtn().disabled).toBe(false);
      // …and the draft this write sent clears, snapping the slider
      // back to the still-current 500 MB limit.
      await waitFor(() => expect(slider().value).toBe(String(500 * MB)));
      expect(calls).toEqual([600 * MB]); // exactly one attempt, no retry loop
    } finally {
      await act(async () => { useAppStore.setState({ setCacheLimit: realSetCacheLimit }); });
    }
  });

  it('round-48 #95: cache-limit DEBOUNCE-RESET leg — a second drag inside the 400ms window re-arms the timer: nothing writes at the first drag deadline, exactly one write (latest value) lands at the reset deadline', async () => {
    const MB = 1024 * 1024;
    seedHost47({ maxPhotoCacheBytes: 500 * MB });
    const realSetCacheLimit = useAppStore.getState().setCacheLimit;
    const calls: number[] = [];
    useAppStore.setState({ setCacheLimit: vi.fn(async (value: number) => { calls.push(value); }) as never });
    vi.useFakeTimers();
    try {
      render(<PhotosApiView />);
      const slider = () => screen.getByRole('slider', { name: 'Storage limit' }) as HTMLInputElement;
      await act(async () => { fireEvent.change(slider(), { target: { value: String(600 * MB) } }); });
      // 399ms after the first drag: still inside the debounce window.
      await act(async () => { await vi.advanceTimersByTimeAsync(399); });
      expect(calls).toEqual([]);
      // Second drag RESETS the timer (effect cleanup clears the
      // first); a non-reset mutant fires the 600 MB write 1ms later.
      await act(async () => { fireEvent.change(slider(), { target: { value: String(700 * MB) } }); });
      await act(async () => { await vi.advanceTimersByTimeAsync(399); });
      expect(calls).toEqual([]); // total 798ms from drag 1: still nothing
      await act(async () => { await vi.advanceTimersByTimeAsync(1); });
      expect(calls).toEqual([700 * MB]); // exactly one write, latest value
      await act(async () => { await vi.advanceTimersByTimeAsync(1000); });
      expect(calls).toEqual([700 * MB]); // and no second fire
    } finally {
      vi.useRealTimers();
      await act(async () => { useAppStore.setState({ setCacheLimit: realSetCacheLimit }); });
    }
  });

  it('round-48 #95: cache-limit UNMOUNT legs — a drag still inside its debounce window flushes on unmount (no toast); unmount while refilling discards it WITH the info toast and no write', async () => {
    const MB = 1024 * 1024;
    const realSetCacheLimit = useAppStore.getState().setCacheLimit;
    // Phase A — unmount flush: the pending drag lands immediately,
    // without waiting out the 400ms debounce.
    {
      seedHost47({ maxPhotoCacheBytes: 500 * MB });
      const calls: number[] = [];
      useAppStore.setState({ setCacheLimit: vi.fn(async (value: number) => { calls.push(value); }) as never });
      const view = render(<PhotosApiView />);
      const slider = () => screen.getByRole('slider', { name: 'Storage limit' }) as HTMLInputElement;
      await waitFor(() => expect(slider().disabled).toBe(false));
      await act(async () => { fireEvent.change(slider(), { target: { value: String(600 * MB) } }); });
      expect(calls).toEqual([]); // still inside the debounce window
      await act(async () => { view.unmount(); });
      expect(calls).toEqual([600 * MB]); // flushed by the unmount effect
      expect(useFeedback.getState().toasts.some((t) => t.message.includes('Could not change the storage limit'))).toBe(false);
      await act(async () => { useAppStore.setState({ setCacheLimit: realSetCacheLimit }); });
    }
    // Phase B — unmount DISCARD while refilling: no write lands and
    // the drag is explained instead of silently lost.
    {
      seedHost47({ maxPhotoCacheBytes: 500 * MB });
      const calls: number[] = [];
      useAppStore.setState({ setCacheLimit: vi.fn(async (value: number) => { calls.push(value); }) as never });
      const view = render(<PhotosApiView />);
      const slider = () => screen.getByRole('slider', { name: 'Storage limit' }) as HTMLInputElement;
      await waitFor(() => expect(slider().disabled).toBe(false));
      await act(async () => { fireEvent.change(slider(), { target: { value: String(600 * MB) } }); });
      // A refill starts during the debounce window, then unmount.
      await act(async () => {
        useAppStore.setState((s) => ({ photoStatus: s.photoStatus ? { ...s.photoStatus, isRefilling: true } : s.photoStatus }));
      });
      await act(async () => { view.unmount(); });
      expect(calls).toEqual([]); // discarded: the refill already captured its budget
      expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'info' && t.message.includes('Photos are downloading right now'))).toBe(true);
      await act(async () => { useAppStore.setState({ setCacheLimit: realSetCacheLimit }); });
    }
  });
});

describe('round-51 #96 photoAlbumTitle whitespace / non-string / throwing legs', () => {
  const photo = { albumSlug: 'cape-horn-11-7' } as never;
  const readable = 'cape horn 11 7';
  it('known titles: a padded real title returns VERBATIM; whitespace-only (space/tab/NEL) titles read as absent → readable slug; a FEFF-only title is NOT Rust-whitespace → returned verbatim (pins rustTrim, not JS trim)', () => {
    expect(photoAlbumTitle(photo, { 'cape-horn-11-7': '  Cape Horn  ' })).toBe('  Cape Horn  ');
    expect(photoAlbumTitle(photo, { 'cape-horn-11-7': 'Cape Horn' })).toBe('Cape Horn');
    expect(photoAlbumTitle(photo, { 'cape-horn-11-7': '   ' })).toBe(readable);
    expect(photoAlbumTitle(photo, { 'cape-horn-11-7': '\t\n ' })).toBe(readable);
    expect(photoAlbumTitle(photo, { 'cape-horn-11-7': '\u0085' })).toBe(readable); // NEL is Rust whitespace
    expect(photoAlbumTitle(photo, { 'cape-horn-11-7': '\uFEFF' })).toBe('\uFEFF'); // FEFF is not: verbatim
    expect(photoAlbumTitle(photo, { 'cape-horn-11-7': '\uFEFF \uFEFF' })).toBe('\uFEFF \uFEFF');
  });
  it('non-string / absent titles → readable slug; hasOwn guard keeps prototype names (“toString”) from phantom-matching while an OWN toString title wins', () => {
    for (const bad of [42, null, undefined, {}, [], true]) {
      expect(photoAlbumTitle(photo, { 'cape-horn-11-7': bad as never }), String(bad)).toBe(readable);
    }
    expect(photoAlbumTitle(photo, {})).toBe(readable);
    expect(photoAlbumTitle(photo, undefined)).toBe(readable);
    expect(photoAlbumTitle(photo)).toBe(readable);
    const toStringPhoto = { albumSlug: 'toString' } as never;
    expect(photoAlbumTitle(toStringPhoto, {})).toBe('toString');
    expect(photoAlbumTitle(toStringPhoto, { toString: 'Own Title96' })).toBe('Own Title96');
  });
  it('throwing legs: a throwing titles-entry getter degrades to the readable slug (never escapes); a throwing albumSlug getter propagates (direct callers guard it — TrayApp/PlaybackBar safeRead — the pure helper cannot invent a slug it cannot read)', () => {
    const titles: Record<string, unknown> = {};
    Object.defineProperty(titles, 'cape-horn-11-7', {
      configurable: true, enumerable: true,
      get() { throw new Error('album title getter exploded96'); },
    });
    expect(photoAlbumTitle(photo, titles as never)).toBe(readable);
    const hostilePhoto: Record<string, unknown> = {};
    Object.defineProperty(hostilePhoto, 'albumSlug', {
      configurable: true, enumerable: true,
      get() { throw new Error('albumSlug getter exploded96'); },
    });
    expect(() => photoAlbumTitle(hostilePhoto as never, {})).toThrow('albumSlug getter exploded96');
  });
});

describe('round-56 #95 CaptionControls hostile-settings legs', () => {
  const checked = (name: string | RegExp) => (screen.getByRole('checkbox', { name }) as HTMLInputElement).checked;
  it('throwing overrides-map getter: render never throws; the All-displays scope never reads the overrides map, so toggles show the DEFAULT parts (time from photoShowTime) and no own-caption pose appears', () => {
    const hostile = settings();
    Object.defineProperty(hostile, 'photoCaptionByMonitor', {
      configurable: true, enumerable: true,
      get() { throw new Error('caption overrides getter exploded56'); },
    });
    expect(() => render(<CaptionControls settings={hostile} monitors={two} onChange={vi.fn()} />)).not.toThrow();
    expect(checked('Time and date')).toBe(true); // settings() seeds photoShowTime: true
    expect(checked('Album name')).toBe(false);
    expect(checked(/^Camera settings/)).toBe(false);
    expect(screen.queryByRole('button', { name: 'Use All displays setting' })).toBeNull();
    cleanup();
  });

  it('non-boolean override parts never pose as checked: string/number/object parts read unchecked (literal true only)', () => {
    const s = settings({
      photoShowTime: true, photoShowAlbum: true, photoShowExif: true,
      photoCaptionByMonitor: { B: { time: 'yes', album: 1, exif: {} } as never },
    });
    render(<CaptionControls settings={s} monitors={[monitor('B', 'Right')]} onChange={vi.fn()} />);
    expect(checked('Time and date')).toBe(false);
    expect(checked('Album name')).toBe(false);
    expect(checked(/^Camera settings/)).toBe(false);
    // The override itself IS own (hasOwnCaption), so the reset affordance shows.
    expect(screen.getByRole('button', { name: 'Use All displays setting' })).toBeTruthy();
  });

  it('one throwing part degrades ONLY itself: time/exif literal values still land, the throwing album part reads unchecked', () => {
    const parts: Record<string, unknown> = { time: true, exif: true };
    Object.defineProperty(parts, 'album', {
      configurable: true, enumerable: true,
      get() { throw new Error('album part getter exploded56'); },
    });
    const s = settings({ photoCaptionByMonitor: { B: parts as never } });
    expect(() => render(<CaptionControls settings={s} monitors={[monitor('B', 'Right')]} onChange={vi.fn()} />)).not.toThrow();
    expect(checked('Time and date')).toBe(true);
    expect(checked('Album name')).toBe(false);
    expect(checked(/^Camera settings/)).toBe(true);
  });
});
