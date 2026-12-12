// @vitest-environment jsdom
// tests/round11.test.tsx — modal focus hook, Steam sign-in form, playlist export, preset errors.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import React, { useRef } from 'react';

const defaultInvoke = async (cmd: string, _args?: unknown): Promise<unknown> =>
  cmd === 'steam_login_credentials' ? new Promise(() => {}) : null;
const invokeMock = vi.fn(defaultInvoke);
const saveMock = vi.fn(async (_opts: unknown): Promise<string | null> => '/tmp/playlists.json');
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args),
  convertFileSrc: (p: string) => p,
}));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}), emit: vi.fn(async () => undefined) }));
vi.mock('@tauri-apps/plugin-dialog', () => ({ save: (opts: unknown) => saveMock(opts), open: vi.fn() }));

import { useModalFocus } from '../src/lib/useModalFocus';
import { SteamAuthModal } from '../src/components/SteamAuthModal';
import { PresetBar } from '../src/components/PresetBar';
import { PlaylistsView } from '../src/components/views/PlaylistsView';
import { useAppStore } from '../src/store/useAppStore';
import { useFeedback } from '../src/store/feedback';

const initial = useAppStore.getState();

beforeEach(() => {
  // mockReset (not mockClear): a test's mockImplementation replacement must
  // not leak into later tests — reset removes it, then the default
  // implementation is restored explicitly.
  invokeMock.mockReset();
  invokeMock.mockImplementation(defaultInvoke);
  saveMock.mockClear();
  useAppStore.setState(initial, true);
  useFeedback.setState({ toasts: [] });
});
afterEach(() => cleanup());

const Harness: React.FC<{ onClose: () => void }> = ({ onClose }) => {
  const ref = useRef<HTMLDivElement>(null);
  useModalFocus(true, ref, onClose);
  return (
    <div>
      <button type="button">outside</button>
      <div ref={ref} role="dialog">
        <button type="button">first</button>
        <button type="button">last</button>
      </div>
    </div>
  );
};

describe('useModalFocus', () => {
  it('focuses the first control, wraps Tab, closes on Escape', () => {
    const onClose = vi.fn();
    render(<Harness onClose={onClose} />);
    const first = screen.getByText('first');
    const last = screen.getByText('last');
    expect(document.activeElement).toBe(first);
    last.focus();
    fireEvent.keyDown(document, { key: 'Tab' });
    expect(document.activeElement).toBe(first);
    fireEvent.keyDown(document, { key: 'Tab', shiftKey: true });
    expect(document.activeElement).toBe(last);
    fireEvent.keyDown(document, { key: 'Escape' });
    expect(onClose).toHaveBeenCalledTimes(1);
  });
});

describe('Steam sign-in form', () => {
  const openPasswordTab = async () => {
    await act(async () => { useAppStore.setState({ authModalOpen: true }); render(<SteamAuthModal />); });
    fireEvent.click(screen.getByRole('button', { name: 'Username and code' }));
  };

  it('labels its fields and clears the password after submit', async () => {
    await openPasswordTab();
    const user = screen.getByLabelText('Steam username') as HTMLInputElement;
    const pass = screen.getByLabelText('Steam password') as HTMLInputElement;
    expect(user.autocomplete).toBe('username');
    expect(pass.autocomplete).toBe('current-password');
    fireEvent.change(user, { target: { value: 'ian' } });
    fireEvent.change(pass, { target: { value: 'secret' } });
    await act(async () => { fireEvent.submit(pass.closest('form')!); });
    expect(invokeMock).toHaveBeenCalledWith('steam_login_credentials', { username: 'ian', password: 'secret' });
    expect(pass.value).toBe('');
  });

  it('disables the form and shows progress while signing in', async () => {
    await openPasswordTab();
    const user = screen.getByLabelText('Steam username') as HTMLInputElement;
    const pass = screen.getByLabelText('Steam password') as HTMLInputElement;
    fireEvent.change(user, { target: { value: 'ian' } });
    fireEvent.change(pass, { target: { value: 'secret' } });
    // Drive the real submit: steam_login_credentials stays pending (the mock
    // never resolves it), so the store is left in its signing-in state with
    // no state injected by the test.
    await act(async () => { fireEvent.submit(pass.closest('form')!); });
    expect(invokeMock).toHaveBeenCalledWith('steam_login_credentials', { username: 'ian', password: 'secret' });
    expect(useAppStore.getState().steamSigningIn).toBe(true);
    expect(user.disabled).toBe(true);
    // The password field is disabled too while signing in (not just username).
    expect(pass.disabled).toBe(true);
    const button = screen.getByRole('button', { name: 'Signing in…' }) as HTMLButtonElement;
    expect(button.disabled).toBe(true);
  });

  it('forgets typed values when the window closes', async () => {
    await openPasswordTab();
    fireEvent.change(screen.getByLabelText('Steam username'), { target: { value: 'ian' } });
    fireEvent.change(screen.getByLabelText('Steam password'), { target: { value: 'secret' } });
    expect((screen.getByLabelText('Steam password') as HTMLInputElement).value).toBe('secret');
    await act(async () => { useAppStore.setState({ authModalOpen: false }); });
    await act(async () => { useAppStore.setState({ authModalOpen: true }); });
    fireEvent.click(screen.getByRole('button', { name: 'Username and code' }));
    // BOTH fields are forgotten on close — username and password alike.
    expect((screen.getByLabelText('Steam username') as HTMLInputElement).value).toBe('');
    expect((screen.getByLabelText('Steam password') as HTMLInputElement).value).toBe('');
  });
});

describe('PresetBar', () => {
  it('shows the exact failure message and rolls the selection back to the last applied preset', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
        { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
      ] },
    });
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset' && (args as { presetId: string }).presetId === 'p2') throw new Error('gone');
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    // Apply Night successfully first, so it becomes the rollback target.
    fireEvent.click(combo());
    await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Night/ })); });
    await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
    // Now Day fails: exact error toast text, and the selection rolls back
    // to Night (the last preset that actually applied), not to Day or empty.
    fireEvent.click(combo());
    await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Day/ })); });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
    expect(useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message))
      .toEqual(['Could not apply the preset: gone']);
    await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
    expect(combo().textContent).not.toContain('Day');
  });

  it('A→B→C queue: B is selected-not-applied (seq-skipped), C fails → rollback to A (last actually applied)', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'pA', wallpaperId: 'workshop:1', name: 'Alpha', properties: {}, adjustments: {} } as never,
        { presetId: 'pB', wallpaperId: 'workshop:1', name: 'Bravo', properties: {}, adjustments: {} } as never,
        { presetId: 'pC', wallpaperId: 'workshop:1', name: 'Charlie', properties: {}, adjustments: {} } as never,
      ] },
    });
    // A's apply stays gated (in flight); B and C queue behind it in the
    // component's serialized chain. C's apply will fail once it runs.
    let releaseA!: () => void;
    const gateA = new Promise<void>((resolve) => { releaseA = resolve; });
    const applied: string[] = [];
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        applied.push(presetId);
        if (presetId === 'pA') await gateA;
        if (presetId === 'pC') throw new Error('charlie gone');
      }
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    const choose = async (name: RegExp) => {
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name })); });
    };
    // Select A (apply starts, gated), then B, then C — all before A settles,
    // so B and C are queued behind A's task in the chain.
    await choose(/Alpha/);
    await waitFor(() => expect(applied).toEqual(['pA']));
    await choose(/Bravo/);
    await choose(/Charlie/);
    // Let the chain drain: A completes (last actually applied = A), B's task
    // sees its seq superseded by C and is SKIPPED without applying, then C
    // runs and fails.
    releaseA();
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
    expect(useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message))
      .toEqual(['Could not apply the preset: charlie gone']);
    // B was never sent to the backend (selected-not-applied), and the failed
    // C rolls the selection back to A — the last preset that actually
    // applied — not to B (the previous selection) and not to empty.
    expect(applied).toEqual(['pA', 'pC']);
    await waitFor(() => expect(combo().textContent).toContain('Preset: Alpha'));
    expect(combo().textContent).not.toContain('Bravo');
    expect(combo().textContent).not.toContain('Charlie');
  });
});

describe('Playlist export', () => {
  const playlist = { playlistId: 'pl1', name: 'Mix', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] };

  it('writes through the save dialog and a backend command', async () => {
    // A workshop item makes workshop:1 (but not workshop:2) referenced, so the
    // export must include only workshop:1's presets, plus every saved album slug.
    const withRef = {
      ...playlist,
      items: [{ kind: 'photo_api_draw' }, { kind: 'workshop', wallpaperId: 'workshop:1' }],
    };
    const referenced = { presetId: 'keep-1', wallpaperId: 'workshop:1', name: 'Night', properties: { rain: 1 }, adjustments: {} };
    const unreferenced = { presetId: 'drop-1', wallpaperId: 'workshop:2', name: 'Other', properties: {}, adjustments: {} };
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [withRef as never],
      presetsByWallpaper: { 'workshop:1': [referenced as never], 'workshop:2': [unreferenced as never] },
      savedAlbums: [
        { albumSlug: 'cape-horn-11-7', displayName: 'Cape Horn', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
        { albumSlug: 'bald-mountain-11-1', displayName: 'Bald Mountain', albumUrl: '', isEnabled: false, addedAt: 0 } as never,
      ],
    });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    // Exactly one dialog and exactly one backend export for the success path.
    expect(saveMock).toHaveBeenCalledTimes(1);
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'playlist_export')).toHaveLength(1);
    const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'playlist_export');
    expect(call).toBeTruthy();
    const args = call![1] as { path: string; contents: string };
    expect(args.path).toBe('/tmp/playlists.json');
    const exported = JSON.parse(args.contents);
    expect(exported).toMatchObject({ format: 'truongpaper-playlists', playlists: [{ playlistId: 'pl1' }] });
    expect(exported.presets).toEqual([referenced]);
    expect(exported.albumSlugs).toEqual(['cape-horn-11-7', 'bald-mountain-11-1']);
    // Round-31 #32: the success TOAST is asserted too — the invokes above
    // passing with the toast deleted (or error-toned) would otherwise pass.
    await waitFor(() => expect(useFeedback.getState().toasts).toEqual(
      expect.arrayContaining([expect.objectContaining({ tone: 'success', message: 'Playlists saved to a file' })]),
    ));
  });

  it('does nothing when the dialog is cancelled', async () => {
    saveMock.mockResolvedValueOnce(null);
    useAppStore.setState({ playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true, playlists: [playlist as never] });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    // The save dialog was invoked (there is a non-empty playlist to export)…
    expect(saveMock).toHaveBeenCalledTimes(1);
    // …but cancelling it writes nothing through the backend.
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export')).toBe(false);
    // Round-31 #31: the exporting flag is RELEASED after a cancel — an
    // immediate re-click runs a fresh export to success (a leaked flag
    // would leave the button disabled / the handler early-returning).
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    expect(saveMock).toHaveBeenCalledTimes(2);
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'playlist_export')).toHaveLength(1);
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
      t.tone === 'success' && t.message === 'Playlists saved to a file')).toBe(true));
  });
});
