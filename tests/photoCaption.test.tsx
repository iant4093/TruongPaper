// @vitest-environment jsdom
// tests/photoCaption.test.tsx — photo caption on every display or per display (Photography).
import { afterEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { CaptionControls } from '../src/components/views/PhotosApiView';
import { ALL_DISPLAYS, captionFor, captionPatch, followDefaultCaptionPatch, hasOwnCaption } from '../src/lib/photoCaption';
import type { AppSettings, MonitorInfo } from '../src/types/ipc';

afterEach(cleanup);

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
});

describe('CaptionControls', () => {
  it('has no display picker with one display', () => {
    render(<CaptionControls settings={settings()} monitors={[two[0]]} onChange={vi.fn()} />);
    expect(screen.queryByRole('combobox', { name: 'Caption display' })).toBeNull();
    expect((screen.getByRole('checkbox', { name: 'Time and date' }) as HTMLInputElement).checked).toBe(true);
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
    fireEvent.click(screen.getByRole('checkbox', { name: 'Album name' }));
    expect(onChange).toHaveBeenCalledWith({
      photoCaptionByMonitor: { B: { time: true, album: true, exif: false } },
    });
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
    expect((screen.getByRole('checkbox', { name: 'Time and date' }) as HTMLInputElement).checked).toBe(false);
    expect((screen.getByRole('checkbox', { name: 'Album name' }) as HTMLInputElement).checked).toBe(true);
    fireEvent.click(screen.getByRole('button', { name: 'Use All displays setting' }));
    expect(onChange).toHaveBeenCalledWith({ photoCaptionByMonitor: {} });
  });
});
