// @vitest-environment jsdom
// tests/photoSchemeColor.test.tsx — Windows accent color while photos are on the main display.
import { afterEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { PhotoSchemeColorControls } from '../src/components/views/PhotosApiView';
import type { AppSettings } from '../src/types/ipc';

afterEach(cleanup);

const settings = (extra: Partial<AppSettings> = {}) =>
  ({ adjustWindowsColor: true, ...extra }) as AppSettings;
const pick = async (name: string) => {
  await act(async () => {
    fireEvent.click(screen.getByRole('combobox', { name: 'Windows color for photos' }));
  });
  await act(async () => {
    fireEvent.click(screen.getByRole('option', { name }));
  });
};

describe('PhotoSchemeColorControls', () => {
  it('leaves the color alone by default and can match each photo', async () => {
    const onChange = vi.fn();
    render(<PhotoSchemeColorControls settings={settings()} onChange={onChange} />);
    expect(
      screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent,
    ).toContain('Don’t change');
    expect(screen.queryByRole('button', { name: 'Color' })).toBeNull();
    await pick('Match each photo');
    expect(onChange).toHaveBeenCalledWith({ photoSchemeColor: 'auto' });
  });

  it('starts a custom color from the Windows blue and shows the picker', async () => {
    const onChange = vi.fn();
    const { rerender } = render(
      <PhotoSchemeColorControls settings={settings()} onChange={onChange} />,
    );
    await pick('Custom color');
    expect(onChange).toHaveBeenCalledWith({ photoSchemeColor: '#0078D4' });
    rerender(
      <PhotoSchemeColorControls
        settings={settings({ photoSchemeColor: '#1e90ff' })}
        onChange={onChange}
      />,
    );
    expect(
      screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent,
    ).toContain('Custom color');
    expect(screen.getByRole('button', { name: 'Color' })).toBeTruthy();
    await pick('Don’t change');
    expect(onChange).toHaveBeenLastCalledWith({ photoSchemeColor: '' });
  });

  it('says when Settings turned the Windows color off', () => {
    render(
      <PhotoSchemeColorControls
        settings={settings({ adjustWindowsColor: false })}
        onChange={vi.fn()}
      />,
    );
    expect(screen.getByText('Turned off in Settings › Windows color.')).toBeTruthy();
  });
});
