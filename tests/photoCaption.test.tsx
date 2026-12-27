// @vitest-environment jsdom
// tests/photoCaption.test.tsx — photo caption on every display or per display (Photography).
import { afterEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { CaptionControls } from '../src/components/views/PhotosApiView';
import {
  ALL_DISPLAYS,
  captionFor,
  captionPatch,
  followDefaultCaptionPatch,
  hasOwnCaption,
} from '../src/lib/photoCaption';
import type { AppSettings, MonitorInfo } from '../src/types/ipc';

afterEach(cleanup);

const monitor = (monitorId: string, name: string): MonitorInfo => ({
  monitorId,
  name,
  width: 1920,
  height: 1080,
  scaleFactor: 1,
  refreshRateHz: 60,
  isPrimary: monitorId === 'A',
  isPortrait: false,
  userPaused: false,
  activeSource: { kind: 'photo_api' },
  activeWallpaperId: null,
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

  it('a change for one display copies the default and leaves the others alone', () => {
    const s = settings({ photoCaptionByMonitor: { B: { time: false, album: true, exif: false } } });
    expect(captionPatch(s, 'A', 'exif', true)).toEqual({
      photoCaptionByMonitor: {
        A: { time: true, album: false, exif: true },
        B: { time: false, album: true, exif: false },
      },
    });
    expect(captionPatch(s, ALL_DISPLAYS, 'album', true)).toEqual({ photoShowAlbum: true });
    expect(followDefaultCaptionPatch(s, 'B')).toEqual({ photoCaptionByMonitor: {} });
  });
});

describe('CaptionControls', () => {
  it('has no display picker with one display', () => {
    render(<CaptionControls settings={settings()} monitors={[two[0]]} onChange={vi.fn()} />);
    expect(screen.queryByRole('combobox', { name: 'Caption display' })).toBeNull();
    expect(
      (screen.getByRole('checkbox', { name: 'Time and date' }) as HTMLInputElement).checked,
    ).toBe(true);
  });

  it('can edit or clear a surviving override when only that display is connected', () => {
    const onChange = vi.fn();
    const s = settings({ photoCaptionByMonitor: { B: { time: false, album: true, exif: false } } });
    const { rerender } = render(
      <CaptionControls settings={s} monitors={[two[1]]} onChange={onChange} />,
    );
    expect(
      (screen.getByRole('checkbox', { name: 'Time and date' }) as HTMLInputElement).checked,
    ).toBe(false);
    fireEvent.click(screen.getByRole('checkbox', { name: /Camera settings/ }));
    expect(onChange).toHaveBeenCalledWith({
      photoCaptionByMonitor: { B: { time: false, album: true, exif: true } },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Use All displays setting' }));
    expect(onChange).toHaveBeenLastCalledWith({ photoCaptionByMonitor: {} });
    rerender(<CaptionControls settings={settings()} monitors={[two[1]]} onChange={onChange} />);
    expect(screen.queryByRole('combobox', { name: 'Caption display' })).toBeNull();
    fireEvent.click(screen.getByRole('checkbox', { name: 'Time and date' }));
    expect(onChange).toHaveBeenLastCalledWith({ photoShowTime: false });
  });

  it('turns a part on for one display only', async () => {
    const onChange = vi.fn();
    render(<CaptionControls settings={settings()} monitors={two} onChange={onChange} />);
    await act(async () => {
      fireEvent.click(screen.getByRole('combobox', { name: 'Caption display' }));
    });
    await act(async () => {
      fireEvent.click(screen.getByRole('option', { name: 'Right' }));
    });
    expect(screen.getByText(/follows All displays/)).toBeTruthy();
    fireEvent.click(screen.getByRole('checkbox', { name: 'Album name' }));
    expect(onChange).toHaveBeenCalledWith({
      photoCaptionByMonitor: { B: { time: true, album: true, exif: false } },
    });
  });

  it('shows which displays have their own caption and can reset one', async () => {
    const onChange = vi.fn();
    const s = settings({ photoCaptionByMonitor: { B: { time: false, album: true, exif: false } } });
    render(<CaptionControls settings={s} monitors={two} onChange={onChange} />);
    expect(screen.getByText('Right has its own caption.')).toBeTruthy();
    await act(async () => {
      fireEvent.click(screen.getByRole('combobox', { name: 'Caption display' }));
    });
    await act(async () => {
      fireEvent.click(screen.getByRole('option', { name: 'Right' }));
    });
    expect(
      (screen.getByRole('checkbox', { name: 'Time and date' }) as HTMLInputElement).checked,
    ).toBe(false);
    expect((screen.getByRole('checkbox', { name: 'Album name' }) as HTMLInputElement).checked).toBe(
      true,
    );
    fireEvent.click(screen.getByRole('button', { name: 'Use All displays setting' }));
    expect(onChange).toHaveBeenCalledWith({ photoCaptionByMonitor: {} });
  });
});
