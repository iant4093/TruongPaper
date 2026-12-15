// @vitest-environment jsdom
// tests/round11.test.tsx — modal focus hook, Steam sign-in form, playlist export, preset errors.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import React, { useRef } from 'react';

const defaultInvoke = async (cmd: string, _args?: unknown): Promise<unknown> =>
  cmd === 'steam_login_credentials' ? new Promise(() => {}) : null;
const invokeMock = vi.fn(defaultInvoke);
const defaultSave = async (_opts: unknown): Promise<string | null> => '/tmp/playlists.json';
const saveMock = vi.fn(defaultSave);
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args),
  convertFileSrc: (p: string) => p,
}));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}), emit: vi.fn(async () => undefined) }));
vi.mock('@tauri-apps/plugin-dialog', () => ({ save: (opts: unknown) => saveMock(opts), open: vi.fn() }));

import { useModalFocus } from '../src/lib/useModalFocus';
import { SteamAuthModal } from '../src/components/SteamAuthModal';
import { PresetBar } from '../src/components/PresetBar';
import { PlaylistsView, parsePlaylistExport } from '../src/components/views/PlaylistsView';
import { useAppStore } from '../src/store/useAppStore';
import { CancelledError, useFeedback } from '../src/store/feedback';
import { getPlaylistsBusyState, setPlaylistsBusy } from '../src/components/playlistsBusy';

const initial = useAppStore.getState();

beforeEach(() => {
  // mockReset (not mockClear): a test's mockImplementation replacement must
  // not leak into later tests — reset removes it, then the default
  // implementation is restored explicitly.
  invokeMock.mockReset();
  invokeMock.mockImplementation(defaultInvoke);
  // Round-35: mockReset (not mockClear) for saveMock too — mockClear keeps
  // queued mockResolvedValueOnce/mockImplementationOnce entries, so a Once
  // impl armed by a failed/cancelled test would leak into the next one.
  // Reset drops them; the default implementation is restored explicitly
  // (mirrors the invokeMock pattern above).
  saveMock.mockReset();
  saveMock.mockImplementation(defaultSave);
  useAppStore.setState(initial, true);
  // Round-40 #41: confirm + confirmQueue reset too (mirrors the
  // improvements/views/libraryDownloads harness resets) — a queued
  // confirm left by a prior test would orphan-promote into the next.
  useFeedback.setState({ toasts: [], confirm: null, confirmQueue: [] });
  // Round-41 #34 hygiene: the module-level playlistsBusy registry is not
  // covered by either store reset — a seeded busy flag would disable
  // every PresetBar leg in the next test.
  setPlaylistsBusy({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false });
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
    // Round-32: a NON-EDGE Tab is not claimed by the hook (no wrap
    // needed, so no preventDefault — fireEvent returns true when the
    // default was NOT prevented): Tab from the first control and
    // Shift+Tab from the last must both pass through to the browser's
    // own tab order. A handler that preventDefaults every Tab would
    // still pass the wrap asserts below.
    expect(fireEvent.keyDown(document, { key: 'Tab' })).toBe(true);
    last.focus();
    expect(fireEvent.keyDown(document, { key: 'Tab', shiftKey: true })).toBe(true);
    // Edge wraps ARE claimed (preventDefault → fireEvent false).
    last.focus();
    expect(fireEvent.keyDown(document, { key: 'Tab' })).toBe(false);
    expect(document.activeElement).toBe(first);
    expect(fireEvent.keyDown(document, { key: 'Tab', shiftKey: true })).toBe(false);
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
    // Round-32: BOTH auth tabs are disabled mid-sign-in too — switching
    // tab mid-flight would strand the attempt's 2FA/QR state.
    expect((screen.getByRole('button', { name: 'Steam app (QR)' }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByRole('button', { name: 'Username and code' }) as HTMLButtonElement).disabled).toBe(true);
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

  it('round-38 slice94 #1: same-preset rollback (target===failingId) — clears to placeholder, nonce-REMOUNTS the Dropdown, refocuses the remounted trigger, and allows re-pick', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
        { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
      ] },
    });
    // Night's applies: 1st succeeds (becomes the last-applied target),
    // 2nd (the re-pick after clearing) FAILS, 3rd (re-pick after the
    // rollback remount) succeeds.
    const appliedIds: string[] = [];
    let nightCalls = 0;
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        appliedIds.push(presetId);
        if (presetId === 'p1') {
          nightCalls += 1;
          if (nightCalls === 2) throw new Error('gone again');
        }
      }
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    const choose = async (name: RegExp) => {
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name })); });
    };
    // Apply Night successfully: appliedId = p1 (the future rollback target).
    await choose(/Night/);
    await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
    expect(appliedIds).toEqual(['p1']);
    // Clear the selection back to the placeholder (appliedId stays p1),
    // then FOCUS the trigger before the failing re-pick — the rollback
    // refocus keys off the trigger having held focus.
    await choose(/Choose a preset/);
    await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
    const triggerBefore = combo() as HTMLElement;
    await act(async () => { triggerBefore.focus(); });
    expect(document.activeElement).toBe(triggerBefore);
    // Re-pick Night: this apply FAILS with target (p1) === failingId (p1).
    await choose(/Night/);
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
    expect(useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message))
      .toEqual(['Could not apply the preset: gone again']);
    // target===failing rollback: selection CLEARED to the placeholder
    // (not left on Night — an unchanged controlled value would suppress
    // the re-pick), the Dropdown REMOUNTED under its new nonce key
    // (a fresh trigger DOM node), and focus handed to that remounted
    // trigger instead of stranding on <body>.
    await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
    expect(combo().textContent).not.toContain('Preset: Night');
    const triggerAfter = combo() as HTMLElement;
    expect(triggerAfter).not.toBe(triggerBefore);
    await waitFor(() => expect(document.activeElement).toBe(triggerAfter));
    expect(appliedIds).toEqual(['p1', 'p1']);
    // The remount left the same preset RE-PICKABLE: picking Night again
    // fires a fresh apply (3rd, succeeds) instead of being suppressed.
    await choose(/Night/);
    await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
    expect(appliedIds).toEqual(['p1', 'p1', 'p1']);
  });

  it('round-39 #18a: same-preset rollback QUEUED-PICK operand isolated — queued Day pick fails target===failing; refocus keys ONLY off presetQueuedPickRef (trigger record cleared by an away focus+blur)', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
        { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
      ] },
    });
    const appliedIds: string[] = [];
    let dayCalls = 0;
    let releaseNight!: () => void;
    const nightGate = new Promise<void>((resolve) => { releaseNight = resolve; });
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        appliedIds.push(presetId);
        if (presetId === 'p2') {
          dayCalls += 1;
          if (dayCalls === 2) throw new Error('day gone again');
        }
        if (presetId === 'p1') { await nightGate; throw new Error('night gone queued-leg'); }
      }
      return null;
    });
    const awayBtn = document.createElement('button');
    awayBtn.textContent = 'away39a';
    document.body.appendChild(awayBtn);
    try {
      render(<PresetBar wallpaperId="workshop:1" />);
      const combo = () => screen.getByRole('combobox', { name: 'Preset' });
      const choose = async (name: RegExp) => {
        fireEvent.click(combo());
        await act(async () => { fireEvent.click(await screen.findByRole('option', { name })); });
      };
      // Day applies successfully: appliedId = p2 (the future rollback target).
      await choose(/Day/);
      await waitFor(() => expect(combo().textContent).toContain('Preset: Day'));
      expect(appliedIds).toEqual(['p2']);
      // Night starts and stays gated in flight…
      await choose(/Night/);
      await waitFor(() => expect(appliedIds).toEqual(['p2', 'p1']));
      // …and Day is QUEUED behind it (applyPending > 0 at choice →
      // presetQueuedPickRef set). Day's task has not invoked yet.
      await choose(/Day/);
      await waitFor(() => expect(combo().textContent).toContain('Preset: Day'));
      expect(appliedIds).toEqual(['p2', 'p1']);
      const triggerBefore = combo() as HTMLElement;
      // OPERAND ISOLATION: move focus AWAY (clears presetTriggerFocusedRef
      // via the outside-focusin handler) and blur to <body> (activeNow is
      // no longer the trigger). The queued-pick record is the ONLY
      // remaining triggerFocused operand at rollback time.
      await act(async () => { awayBtn.focus(); });
      expect(document.activeElement).toBe(awayBtn);
      await act(async () => { awayBtn.blur(); });
      expect(document.activeElement).toBe(document.body);
      // Night's gated apply now FAILS — superseded by the queued Day
      // pick, so it stays silent (no toast, no rollback, appliedId
      // untouched). The queued Day apply then runs and FAILS with
      // target (p2) === failing (p2): same-preset rollback.
      releaseNight();
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
      expect(useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message))
        .toEqual(['Could not apply the preset: day gone again']);
      expect(appliedIds).toEqual(['p2', 'p1', 'p2']);
      await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
      const triggerAfter = combo() as HTMLElement;
      expect(triggerAfter).not.toBe(triggerBefore);
      // Refocused ONLY via the queued-pick operand (settle path wanted
      // was cleared by the away focus; activeNow was <body>, not the
      // trigger): deleting `|| presetQueuedPickRef` strands focus on
      // <body> and fails here.
      await waitFor(() => expect(document.activeElement).toBe(triggerAfter));
    } finally {
      awayBtn.remove();
    }
  });

  it('round-39 #18b: same-preset rollback TRIGGER-FOCUSED operand isolated — record survives a blur-to-body during the disabled window, settle refocus blocked by away tracking', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
        { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
      ] },
    });
    const appliedIds: string[] = [];
    let nightCalls = 0;
    let releaseFail!: () => void;
    const failGate = new Promise<void>((resolve) => { releaseFail = resolve; });
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        appliedIds.push(presetId);
        if (presetId === 'p1') {
          nightCalls += 1;
          if (nightCalls === 2) { await failGate; throw new Error('gone again isolated'); }
        }
      }
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    const choose = async (name: RegExp) => {
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name })); });
    };
    await choose(/Night/);
    await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
    await choose(/Choose a preset/);
    await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
    // Re-pick Night: choose() refocuses the trigger (the
    // presetTriggerFocusedRef record sets) and the 2nd apply gates.
    // This pick was NOT queued (applyPending was 0 at choice), so
    // presetQueuedPickRef stays false — the trigger record is the only
    // would-be operand besides activeNow.
    await choose(/Night/);
    await waitFor(() => expect(appliedIds).toEqual(['p1', 'p1']));
    const triggerBefore = combo() as HTMLElement;
    // Isolate: blur the trigger to <body> DURING the disabled window
    // (the wrap's blur-capture early-returns while disabling, so the
    // record survives) — activeNow is <body>, not the trigger, at
    // rollback. A pointerdown away arms presetAwayRef, blocking the
    // GENERIC settle refocus so only the rollback nonce effect (keyed
    // off the trigger-focused record) can refocus.
    await act(async () => { triggerBefore.blur(); });
    expect(document.activeElement).toBe(document.body);
    fireEvent.pointerDown(document.body);
    releaseFail();
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
    expect(useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message))
      .toEqual(['Could not apply the preset: gone again isolated']);
    await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
    const triggerAfter = combo() as HTMLElement;
    expect(triggerAfter).not.toBe(triggerBefore);
    // Deleting `presetTriggerFocusedRef.current ||` from the rollback
    // operand strands focus on <body> (settle path away-blocked,
    // activeNow was body) and fails here.
    await waitFor(() => expect(document.activeElement).toBe(triggerAfter));
  });

  it('round-39 #18c: same-preset rollback MOVED-AWAY negative — focus explicitly moved away during the flight: rollback remounts/clears but must NOT steal focus back', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
        { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
      ] },
    });
    const appliedIds: string[] = [];
    let nightCalls = 0;
    let releaseFail!: () => void;
    const failGate = new Promise<void>((resolve) => { releaseFail = resolve; });
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        appliedIds.push(presetId);
        if (presetId === 'p1') {
          nightCalls += 1;
          if (nightCalls === 2) { await failGate; throw new Error('gone moved away'); }
        }
      }
      return null;
    });
    const awayBtn = document.createElement('button');
    awayBtn.textContent = 'away39c';
    document.body.appendChild(awayBtn);
    try {
      render(<PresetBar wallpaperId="workshop:1" />);
      const combo = () => screen.getByRole('combobox', { name: 'Preset' });
      const choose = async (name: RegExp) => {
        fireEvent.click(combo());
        await act(async () => { fireEvent.click(await screen.findByRole('option', { name })); });
      };
      await choose(/Night/);
      await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
      await choose(/Choose a preset/);
      await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
      // Re-pick Night (gated failing 2nd apply): NOT queued (pending 0
      // at choice), choose() refocuses the trigger — then focus is
      // EXPLICITLY MOVED AWAY outside the bar (clears the trigger
      // record) and blurred to <body>. No operand remains true.
      await choose(/Night/);
      await waitFor(() => expect(appliedIds).toEqual(['p1', 'p1']));
      const triggerBefore = combo() as HTMLElement;
      await act(async () => { awayBtn.focus(); });
      expect(document.activeElement).toBe(awayBtn);
      await act(async () => { awayBtn.blur(); });
      expect(document.activeElement).toBe(document.body);
      releaseFail();
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
      expect(useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message))
        .toEqual(['Could not apply the preset: gone moved away']);
      // Same-preset rollback DID clear + remount…
      await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
      const triggerAfter = combo() as HTMLElement;
      expect(triggerAfter).not.toBe(triggerBefore);
      await act(async () => {});
      // …but must NOT steal focus: it stays on <body> where the user
      // left it. An always-refocus rollback mutant lands on the new
      // trigger and fails here.
      expect(document.activeElement).toBe(document.body);
      expect(document.activeElement).not.toBe(triggerAfter);
    } finally {
      awayBtn.remove();
    }
  });

  it('round-39 #19: SUPERSEDED apply FAILS silently — no toast, no rollback over the newer selection; the newer pick then applies', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'pA', wallpaperId: 'workshop:1', name: 'Alpha', properties: {}, adjustments: {} } as never,
        { presetId: 'pB', wallpaperId: 'workshop:1', name: 'Bravo', properties: {}, adjustments: {} } as never,
      ] },
    });
    let releaseA!: () => void;
    const gateA = new Promise<void>((resolve) => { releaseA = resolve; });
    const applied: string[] = [];
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        applied.push(presetId);
        if (presetId === 'pA') { await gateA; throw new Error('alpha gone superseded'); }
      }
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    const choose = async (name: RegExp) => {
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name })); });
    };
    await choose(/Alpha/);
    await waitFor(() => expect(applied).toEqual(['pA']));
    // Bravo supersedes Alpha while Alpha's apply is still gated.
    await choose(/Bravo/);
    await waitFor(() => expect(combo().textContent).toContain('Preset: Bravo'));
    expect(applied).toEqual(['pA']); // Bravo queued, not yet invoked
    // Alpha now FAILS — but it is superseded (seq moved): its catch must
    // return silently. A missing seq guard would toast 'alpha gone' AND
    // roll the selection back over Bravo.
    releaseA();
    await waitFor(() => expect(applied).toEqual(['pA', 'pB']));
    await act(async () => {});
    expect(useFeedback.getState().toasts.filter((t) => t.tone === 'error')).toEqual([]);
    // The newer selection stands (no rollback to Alpha/placeholder) and
    // Bravo's apply landed as the current preset.
    expect(combo().textContent).toContain('Preset: Bravo');
    expect(combo().textContent).not.toContain('Alpha');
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
    // Round-32: while A's apply is in flight the save controls are
    // disabled (controlsDisabled includes the pending apply) — the
    // settle re-enable asserts at the end are only meaningful against
    // this mid-flight baseline.
    expect((screen.getByLabelText('Preset name') as HTMLInputElement).disabled).toBe(true);
    // Round-38 slice94 #3: the SAVE button is disabled mid-apply WITH A
    // NAME FILLED — its disabled logic is `!rustTrim(name) ||
    // controlsDisabled`, so only the filled-name state distinguishes the
    // controlsDisabled operand: an invalid-name-only mutant (dropping
    // `|| controlsDisabled`) passes the empty-name mid-flight pins above
    // but would ENABLE Save here.
    fireEvent.change(screen.getByLabelText('Preset name'), { target: { value: 'MidFlight94' } });
    expect((screen.getByLabelText('Preset name') as HTMLInputElement).value).toBe('MidFlight94');
    expect((screen.getByRole('button', { name: 'Save preset' }) as HTMLButtonElement).disabled).toBe(true);
    // Round-35: the preset COMBO itself stays ENABLED mid-apply (A gated)
    // — selecting B/C to queue behind A is the whole point of the chain
    // below; a combo gated on applyPending would deadlock the queue (the
    // settle asserts at the end cannot see that: it re-enables by then).
    expect((combo() as HTMLButtonElement).disabled).toBe(false);
    await choose(/Bravo/);
    // Round-34: BETWEEN the chooses the combo shows Bravo as the current
    // selection (selected-not-applied: A's apply is still gated, so Bravo
    // has not reached the backend yet) — without this pin a combo stuck
    // on Alpha until the final rollback would pass the settled asserts.
    await waitFor(() => expect(combo().textContent).toContain('Preset: Bravo'));
    expect(applied).toEqual(['pA']);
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
    // Round-32: once the chain SETTLES (C failed + rolled back), the
    // controls re-enable — a leaked applyPending/saving claim would
    // leave the name input (and the preset combo) disabled forever.
    await waitFor(() => expect((screen.getByLabelText('Preset name') as HTMLInputElement).disabled).toBe(false));
    expect((combo() as HTMLButtonElement).disabled).toBe(false);
    // Slice94 #3 settle twin: with the name STILL filled, Save re-enables
    // on settle — proving the mid-flight disable above was the pending
    // apply gate, not the filled name.
    expect((screen.getByRole('button', { name: 'Save preset' }) as HTMLButtonElement).disabled).toBe(false);
  });

  it('round-41 #29: PresetBar onSave submit — untouched name clears, Saved message shows, selection/applied update to the new preset; CancelledError stays silent (name kept, no message)', async () => {
    useAppStore.setState({ presetsByWallpaper: { 'workshop:1': [] } });
    const savedPreset = { presetId: 'p-new41', wallpaperId: 'workshop:1', name: 'Settle41 Preset', properties: {}, adjustments: {} };
    let failCancelled = false;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'wallpaper_save_preset') {
        if (failCancelled) throw new CancelledError();
        return savedPreset;
      }
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const nameInput = () => screen.getByLabelText('Preset name') as HTMLInputElement;
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    // Leg 1 — successful submit: drive the REAL form submit (untouched
    // during the flight), not just the disabled logic.
    fireEvent.change(nameInput(), { target: { value: 'Settle41 Preset' } });
    await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'wallpaper_save_preset')).toEqual([
      ['wallpaper_save_preset', { wallpaperId: 'workshop:1', presetName: 'Settle41 Preset' }],
    ]);
    // Untouched-name clear: the field the user did not edit mid-flight
    // is cleared on success (a kept name would re-submit a duplicate).
    await waitFor(() => expect(nameInput().value).toBe(''));
    // Saved message (status tone, exact text from the RETURNED preset).
    await waitFor(() => expect(screen.getByRole('status').textContent).toBe('Saved "Settle41 Preset"'));
    // Selection/applied update: the combo now shows the NEW preset as
    // the current selection (setSelected(preset.presetId) + appliedIdRef
    // were updated on the success path).
    await waitFor(() => expect(combo().textContent).toContain('Preset: Settle41 Preset'));
    // Leg 2 — CancelledError (declined trust prompt): SILENT. No inline
    // message (the previous Saved text is cleared), no alert, and the
    // typed name is KEPT (the clear runs only on the success path).
    failCancelled = true;
    fireEvent.change(nameInput(), { target: { value: 'Cancelled41' } });
    await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
    await waitFor(() => expect((screen.getByRole('button', { name: 'Save preset' }) as HTMLButtonElement).disabled).toBe(false));
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'wallpaper_save_preset')).toHaveLength(2);
    expect(nameInput().value).toBe('Cancelled41');
    expect(screen.queryByText('Saved "Settle41 Preset"')).toBeNull();
    expect(screen.queryByText(/Cancelled/)).toBeNull();
    expect(screen.queryByRole('alert')).toBeNull();
  });

  it('round-41 #34: playlistsBusy seeded — sharedBusy disables combo+controls, and the busy-by-others onApply guard refuses the pick (no apply invoke)', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
      ] },
    });
    const appliedIds: string[] = [];
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') appliedIds.push((args as { presetId: string }).presetId);
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' }) as HTMLButtonElement;
    const nameInput = () => screen.getByLabelText('Preset name') as HTMLInputElement;
    try {
      // Baseline unbusy: combo + name enabled, Save enabled with a name.
      fireEvent.change(nameInput(), { target: { value: 'Busy41' } });
      expect(combo().disabled).toBe(false);
      expect(nameInput().disabled).toBe(false);
      expect((screen.getByRole('button', { name: 'Save preset' }) as HTMLButtonElement).disabled).toBe(false);
      // Open the menu, THEN seed the shared busy registry (a playlist
      // import in flight elsewhere): sharedBusy must disable the combo
      // and every control even though THIS bar holds no claim.
      fireEvent.click(combo());
      const nightOption = await screen.findByRole('option', { name: /Night/ });
      await act(async () => { setPlaylistsBusy({ importingPlaylists: true }); });
      expect(combo().disabled).toBe(true);
      expect(nameInput().disabled).toBe(true);
      expect((screen.getByRole('button', { name: 'Save preset' }) as HTMLButtonElement).disabled).toBe(true);
      // Round-43 #34 detached-option pin: seeding busy DISABLED the
      // combo, and the Dropdown closes its menu on disable — so the
      // captured option is now DETACHED (the old click below drove a
      // dead node and could not catch a removed onApply guard). The
      // live-option guard leg is the post-chain test further down.
      expect(screen.queryByRole('option', { name: /Night/ })).toBeNull();
      expect(document.contains(nightOption)).toBe(false);
      // Busy-by-OTHERS onApply guard: the pick must be refused BEFORE
      // any apply invoke or selection change (own claims = 0 here).
      await act(async () => { fireEvent.click(nightOption); });
      await act(async () => {});
      expect(appliedIds).toEqual([]);
      expect(combo().textContent).toContain('Choose a preset');
    } finally {
      await act(async () => { setPlaylistsBusy({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false }); });
    }
    // Released: the same pick now applies.
    expect(combo().disabled).toBe(false);
    fireEvent.click(combo());
    await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Night/ })); });
    await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
    expect(appliedIds).toEqual(['p1']);
  });

  it('round-41 #35: preset list replaced post-mount — selected/applied deleted clears the selection and the rollback target stays valid (no phantom rollback)', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
        { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
      ] },
    });
    const appliedIds: string[] = [];
    let failDay = false;
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        appliedIds.push(presetId);
        if (presetId === 'p2' && failDay) throw new Error('day gone reconciliation41');
      }
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    const choose = async (name: RegExp) => {
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name })); });
    };
    // Night applies: selected AND appliedId both = p1.
    await choose(/Night/);
    await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
    expect(appliedIds).toEqual(['p1']);
    // Wholesale replacement (e.g. a backup restore) DELETES Night from
    // the list: the reconciliation effect must clear the phantom
    // selection (and the applied rollback target) instead of leaving a
    // Dropdown value whose apply always fails.
    await act(async () => {
      useAppStore.setState({
        presetsByWallpaper: { 'workshop:1': [
          { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
        ] },
      });
    });
    await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
    expect(combo().textContent).not.toContain('Night');
    // Rollback target valid: Day's failing apply rolls back to the
    // CLEARED target (placeholder) — never to the deleted Night id.
    failDay = true;
    await choose(/Day/);
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
    expect(useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message))
      .toEqual(['Could not apply the preset: day gone reconciliation41']);
    await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
    expect(combo().textContent).not.toContain('Night');
    expect(appliedIds).toEqual(['p1', 'p2']);
  });

  it('round-41 #36: generic settle refocus — focus dropped to <body> during the disabled window is restored to the name control (primary) and to the name fallback when the save control stays disabled', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
      ] },
    });
    let releaseSave!: (preset: unknown) => void;
    const saveGate = new Promise<unknown>((resolve) => { releaseSave = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'wallpaper_save_preset') return saveGate;
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const nameInput = () => screen.getByLabelText('Preset name') as HTMLInputElement;
    // jsdom focus-drop manipulation (probe-verified in uiFeatures #11):
    // blur() on a DISABLED control is a no-op, so strand focus on
    // <body> via a transient IN-BAR button (inside the bar → no
    // away-tracking fires, the focused-control record survives) —
    // focus it, blur it to <body>, remove it.
    const strandFocusToBodyInsideBar = () => {
      const bar = document.querySelector('.preset-bar')!;
      const temp = document.createElement('button');
      temp.type = 'button';
      temp.textContent = 'tmp36';
      bar.appendChild(temp);
      temp.focus();
      temp.blur();
      temp.remove();
    };
    // Leg A — NAME primary: focus the name input, a shared-busy cycle
    // disables the controls, focus drops to <body> during the window,
    // and the generic settle effect hands focus back to the NAME input.
    await act(async () => { nameInput().focus(); });
    expect(document.activeElement).toBe(nameInput());
    await act(async () => { setPlaylistsBusy({ savingDraft: true }); });
    expect(nameInput().disabled).toBe(true);
    await act(async () => { strandFocusToBodyInsideBar(); });
    expect(document.activeElement).toBe(document.body); // stranded pre-settle
    await act(async () => { setPlaylistsBusy({ savingDraft: false }); });
    await waitFor(() => expect(document.activeElement).toBe(nameInput()));
    // Leg B — SAVE fallback: focus the SAVE button, submit (save flight
    // disables controls), blur to <body> mid-flight, settle — the name
    // clears on success so Save stays disabled, and focus falls back
    // to the NAME input instead of stranding on <body>.
    fireEvent.change(nameInput(), { target: { value: 'SettleRefocus41' } });
    const saveBtn = () => screen.getByRole('button', { name: 'Save preset' }) as HTMLButtonElement;
    await act(async () => { saveBtn().focus(); });
    expect(document.activeElement).toBe(saveBtn());
    await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
    expect(saveBtn().disabled).toBe(true);
    await act(async () => { strandFocusToBodyInsideBar(); });
    expect(document.activeElement).toBe(document.body);
    await act(async () => {
      releaseSave({ presetId: 'p-settle41', wallpaperId: 'workshop:1', name: 'SettleRefocus41', properties: {}, adjustments: {} });
    });
    await waitFor(() => expect(screen.getByRole('status').textContent).toBe('Saved "SettleRefocus41"'));
    expect(saveBtn().disabled).toBe(true); // name cleared → Save disabled
    await waitFor(() => expect(document.activeElement).toBe(nameInput()));
  });

  it('round-42 #94: onSave GENERIC failure — alert message shows the backend error, typed name kept, selection/applied untouched, retry succeeds', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
      ] },
    });
    let failSave = true;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'wallpaper_save_preset') {
        if (failSave) throw new Error('preset disk exploded42');
        return { presetId: 'p-new42', wallpaperId: 'workshop:1', name: 'Generic42 Preset', properties: {}, adjustments: {} };
      }
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const nameInput = () => screen.getByLabelText('Preset name') as HTMLInputElement;
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    // Apply Night first so selected/applied are observable non-empty state
    // the failed save must not disturb.
    fireEvent.click(combo());
    await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Night/ })); });
    await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
    fireEvent.change(nameInput(), { target: { value: 'Generic42 Preset' } });
    await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
    // Generic (non-Cancelled) failure: the INLINE alert (role=alert, not a
    // toast) carries the backend error verbatim...
    await waitFor(() => expect(screen.getByRole('alert').textContent).toBe('preset disk exploded42'));
    // ...the typed name is KEPT for a retry (clear runs only on success)...
    expect(nameInput().value).toBe('Generic42 Preset');
    // ...selection/applied are untouched (still Night, no phantom preset).
    expect(combo().textContent).toContain('Preset: Night');
    expect(screen.queryByRole('status')).toBeNull();
    expect(useFeedback.getState().toasts).toEqual([]);
    // Controls released after the failure.
    await waitFor(() => expect((screen.getByRole('button', { name: 'Save preset' }) as HTMLButtonElement).disabled).toBe(false));
    // Retry with the backend healed: Saved status, name clears, selection
    // advances to the new preset.
    failSave = false;
    await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
    await waitFor(() => expect(screen.getByRole('status').textContent).toBe('Saved "Generic42 Preset"'));
    await waitFor(() => expect(nameInput().value).toBe(''));
    await waitFor(() => expect(combo().textContent).toContain('Preset: Generic42 Preset'));
  });

  it('round-42 #94: post-chain busyByOthers recheck (queued APPLY) — importingPlaylists seeded while B queues behind gated A: B bails silently, no second apply invoke, selection rolls back to A', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
        { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
      ] },
    });
    const appliedIds: string[] = [];
    let releaseA!: () => void;
    const gateA = new Promise<void>((resolve) => { releaseA = resolve; });
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        appliedIds.push(presetId);
        if (presetId === 'p1') await gateA;
      }
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    try {
      // Pick Night (gated in flight), then QUEUE Day behind it.
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Night/ })); });
      await waitFor(() => expect(appliedIds).toEqual(['p1']));
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Day/ })); });
      expect(combo().textContent).toContain('Preset: Day'); // queued selection
      // A playlist import starts while Day sits in the chain.
      await act(async () => { setPlaylistsBusy({ importingPlaylists: true }); });
      await act(async () => { releaseA(); });
      // Night lands (applied), then Day's post-chain recheck sees the
      // import busy-by-others and BAILS: no Day apply invoke, selection
      // rolled back to Night (the last applied), and no error toast
      // (the bail is silent, not a failure).
      await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
      await act(async () => {});
      expect(appliedIds).toEqual(['p1']);
      expect(useFeedback.getState().toasts).toEqual([]);
    } finally {
      await act(async () => { setPlaylistsBusy({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false }); });
    }
  });

  it('round-42 #94: post-chain busyByOthers recheck (queued SAVE) — importingPlaylists seeded while the save waits behind a gated apply: save refused inline, no save invoke, name kept', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
      ] },
    });
    let releaseA!: () => void;
    const gateA = new Promise<void>((resolve) => { releaseA = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'wallpaper_apply_preset') await gateA;
      if (cmd === 'wallpaper_save_preset') return { presetId: 'p-save42', wallpaperId: 'workshop:1', name: 'Queued42', properties: {}, adjustments: {} };
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    const nameInput = () => screen.getByLabelText('Preset name') as HTMLInputElement;
    try {
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Night/ })); });
      // Submit the save while Night's apply is gated: onSave claims, then
      // awaits the apply chain before invoking save_preset.
      fireEvent.change(nameInput(), { target: { value: 'Queued42' } });
      await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
      expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'wallpaper_save_preset')).toBe(false);
      // A playlist import starts while the save sits in the chain.
      await act(async () => { setPlaylistsBusy({ importingPlaylists: true }); });
      await act(async () => { releaseA(); });
      // Post-chain recheck: busy-by-others → inline refusal, NO save invoke.
      await waitFor(() => expect(screen.getByRole('alert').textContent)
        .toBe('Saving, importing or deleting is in progress — try again in a moment.'));
      expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'wallpaper_save_preset')).toBe(false);
      expect(nameInput().value).toBe('Queued42'); // kept for a retry
      expect(combo().textContent).toContain('Preset: Night'); // Night applied
    } finally {
      await act(async () => { setPlaylistsBusy({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false }); });
    }
  });

  it('round-42 #94: onSave touched-NAME mid-flight — user edits the name while the save is gated: success does NOT clear the touched name (Saved still shows)', async () => {
    useAppStore.setState({ presetsByWallpaper: { 'workshop:1': [] } });
    let releaseSave!: (preset: unknown) => void;
    const saveGate = new Promise<unknown>((resolve) => { releaseSave = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'wallpaper_save_preset') return saveGate;
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const nameInput = () => screen.getByLabelText('Preset name') as HTMLInputElement;
    fireEvent.change(nameInput(), { target: { value: 'Original42' } });
    await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'wallpaper_save_preset')).toHaveLength(1);
    // Touch the name mid-flight (the input is disabled while saving, but
    // the change handler still records the user's edit).
    fireEvent.change(nameInput(), { target: { value: 'Touched42' } });
    await act(async () => {
      releaseSave({ presetId: 'p-touch42', wallpaperId: 'workshop:1', name: 'Original42', properties: {}, adjustments: {} });
    });
    await waitFor(() => expect(screen.getByRole('status').textContent).toBe('Saved "Original42"'));
    // Untouched-name clear must NOT fire: the touched text survives.
    expect(nameInput().value).toBe('Touched42');
  });

  it('round-42 #94: onSave touched-SELECTION mid-flight — selected preset deleted (reconciliation clears) while the save is gated: completion does not overwrite the cleared selection with the new preset', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
        { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
      ] },
    });
    let releaseSave!: (preset: unknown) => void;
    const saveGate = new Promise<unknown>((resolve) => { releaseSave = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'wallpaper_save_preset') return saveGate;
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    const nameInput = () => screen.getByLabelText('Preset name') as HTMLInputElement;
    try {
      // Night applies first (selectedAtStart for the save will be p1).
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Night/ })); });
      await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
      fireEvent.change(nameInput(), { target: { value: 'MidFlight42' } });
      await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'wallpaper_save_preset')).toHaveLength(1);
      // Touch the SELECTION mid-flight: the preset list is wholesale
      // replaced without Night, so reconciliation clears the selection
      // (the Dropdown itself is disabled while saving, so a menu pick is
      // not the reachable touch path — the clear is).
      await act(async () => {
        useAppStore.setState({
          presetsByWallpaper: { 'workshop:1': [
            { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
          ] },
        });
      });
      await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
      // Release the save: completion must NOT overwrite the touched
      // (cleared) selection with the freshly saved preset.
      await act(async () => {
        releaseSave({ presetId: 'p-midflight42', wallpaperId: 'workshop:1', name: 'MidFlight42', properties: {}, adjustments: {} });
      });
      await waitFor(() => expect(screen.getByRole('status').textContent).toBe('Saved "MidFlight42"'));
      await act(async () => {});
      expect(combo().textContent).toContain('Choose a preset');
      expect(combo().textContent).not.toContain('Preset: MidFlight42');
    } finally {
      await act(async () => { releaseSave({ presetId: 'p-midflight42', wallpaperId: 'workshop:1', name: 'MidFlight42', properties: {}, adjustments: {} }); });
    }
  });

  it('round-42 #94: per-token two-bar preset-busy isolation — bar1 gated claim disables+refuses bar2 (no invoke), bar1 combo stays enabled (own claim), release re-enables bar2', async () => {
    useAppStore.setState({
      presetsByWallpaper: {
        'workshop:1': [
          { presetId: 'a1', wallpaperId: 'workshop:1', name: 'AlphaNight', properties: {}, adjustments: {} } as never,
        ],
        'workshop:2': [
          { presetId: 'b1', wallpaperId: 'workshop:2', name: 'BetaDay', properties: {}, adjustments: {} } as never,
        ],
      },
    });
    const appliedIds: string[] = [];
    let releaseA!: () => void;
    const gateA = new Promise<void>((resolve) => { releaseA = resolve; });
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        appliedIds.push(presetId);
        if (presetId === 'a1') await gateA;
      }
      return null;
    });
    render(<>
      <PresetBar wallpaperId="workshop:1" />
      <PresetBar wallpaperId="workshop:2" />
    </>);
    const combos = () => screen.getAllByRole('combobox', { name: 'Preset' }) as HTMLButtonElement[];
    try {
      // Bar1 picks AlphaNight: gated apply claims token1.
      fireEvent.click(combos()[0]);
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /AlphaNight/ })); });
      await waitFor(() => expect(appliedIds).toEqual(['a1']));
      // Token isolation: bar1's OWN claim does not disable its combo
      // (sharedBusy excludes own claims) — a queued pick stays possible.
      expect(combos()[0].disabled).toBe(false);
      // Bar2 (own claims = 0) sees busy-by-others: combo disabled, and a
      // pick attempt is refused BEFORE any apply invoke/selection change.
      expect(combos()[1].disabled).toBe(true);
      const betaOption = combos()[1] as unknown as HTMLElement;
      await act(async () => { fireEvent.click(betaOption); });
      // Menu may open via the stale DOM; drive its option if present, but
      // the guard must refuse either way (no b1 invoke, bar2 unselected).
      const betaMenuOption = screen.queryByRole('option', { name: /BetaDay/ });
      if (betaMenuOption) await act(async () => { fireEvent.click(betaMenuOption); });
      await act(async () => {});
      expect(appliedIds).toEqual(['a1']);
      expect(combos()[1].textContent).toContain('Choose a preset');
    } finally {
      await act(async () => { releaseA(); });
    }
    // Bar1 settles → last claim released → bar2 re-enables and can apply.
    await waitFor(() => expect(combos()[1].disabled).toBe(false));
    fireEvent.click(combos()[1]);
    await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /BetaDay/ })); });
    await waitFor(() => expect(combos()[1].textContent).toContain('Preset: BetaDay'));
    expect(appliedIds).toEqual(['a1', 'b1']);
  });

  it('round-43 #34: LIVE-option queued pick — menu asserted open and the live Day option clicked behind gated Night; busy seeded mid-chain bails at the post-chain recheck (removing the guard fails here)', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
        { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
      ] },
    });
    const appliedIds: string[] = [];
    let releaseA!: () => void;
    const gateA = new Promise<void>((resolve) => { releaseA = resolve; });
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        appliedIds.push(presetId);
        if (presetId === 'p1') await gateA;
      }
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' }) as HTMLButtonElement;
    try {
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Night/ })); });
      await waitFor(() => expect(appliedIds).toEqual(['p1']));
      // Reopen for the queued pick: ASSERT the menu is open and the
      // option about to be clicked is the LIVE one (connected, in the
      // open listbox) — not a captured stale element.
      fireEvent.click(combo());
      const dayOption = await screen.findByRole('option', { name: /Day/ });
      expect(screen.getByRole('listbox', { name: 'Preset' })).toBeTruthy();
      expect(combo().getAttribute('aria-expanded')).toBe('true');
      expect(document.contains(dayOption)).toBe(true);
      await act(async () => { fireEvent.click(dayOption); });
      expect(combo().textContent).toContain('Preset: Day'); // queued selection
      // Busy-by-others lands while Day sits in the chain.
      await act(async () => { setPlaylistsBusy({ importingPlaylists: true }); });
      await act(async () => { releaseA(); });
      // Post-chain recheck bails: no Day invoke, rollback to Night,
      // silent. (Deleting the busyByOthers recheck would apply Day
      // here and fail every assert below.)
      await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
      await act(async () => {});
      expect(appliedIds).toEqual(['p1']);
      expect(useFeedback.getState().toasts).toEqual([]);
    } finally {
      await act(async () => { releaseA(); });
      await act(async () => { setPlaylistsBusy({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false }); });
    }
  });

  it('round-43 #94: deletingPlaylist seed — post-chain busyByOthers recheck bails on the deletingPlaylist disjunct (queued Day never invokes)', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
        { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
      ] },
    });
    const appliedIds: string[] = [];
    let releaseA!: () => void;
    const gateA = new Promise<void>((resolve) => { releaseA = resolve; });
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        appliedIds.push(presetId);
        if (presetId === 'p1') await gateA;
      }
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    try {
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Night/ })); });
      await waitFor(() => expect(appliedIds).toEqual(['p1']));
      fireEvent.click(combo());
      const dayOption = await screen.findByRole('option', { name: /Day/ });
      expect(document.contains(dayOption)).toBe(true); // live option
      await act(async () => { fireEvent.click(dayOption); });
      expect(combo().textContent).toContain('Preset: Day');
      // The DELETE disjunct alone (no import hold): the post-chain
      // recheck must bail exactly like the importingPlaylists leg.
      await act(async () => { setPlaylistsBusy({ deletingPlaylist: true }); });
      await act(async () => { releaseA(); });
      await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
      await act(async () => {});
      expect(appliedIds).toEqual(['p1']);
      expect(useFeedback.getState().toasts).toEqual([]);
    } finally {
      await act(async () => { releaseA(); });
      await act(async () => { setPlaylistsBusy({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false }); });
    }
  });

  it('round-43 #94: presetAwayRef settle-focus AWAY leg — an outside pointerdown during the disabled window cancels the reclaim; the next cycle reclaims again', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
      ] },
    });
    invokeMock.mockImplementation(async () => null);
    render(<PresetBar wallpaperId="workshop:1" />);
    const nameInput = () => screen.getByLabelText('Preset name') as HTMLInputElement;
    const strandFocusToBodyInsideBar = () => {
      const bar = document.querySelector('.preset-bar')!;
      const temp = document.createElement('button');
      temp.type = 'button';
      temp.textContent = 'tmp43';
      bar.appendChild(temp);
      temp.focus();
      temp.blur();
      temp.remove();
    };
    try {
      // Cycle 1 (AWAY): focus the name, open the disabled window, move
      // focus outside the bar (pointerdown), strand on <body>, settle.
      await act(async () => { nameInput().focus(); });
      expect(document.activeElement).toBe(nameInput());
      await act(async () => { setPlaylistsBusy({ savingDraft: true }); });
      expect(nameInput().disabled).toBe(true);
      await act(async () => { fireEvent.pointerDown(document.body); });
      strandFocusToBodyInsideBar();
      expect(document.activeElement).toBe(document.body);
      await act(async () => { setPlaylistsBusy({ savingDraft: false }); });
      await act(async () => {});
      // Away recorded: the settle must NOT reclaim focus to the name.
      expect(document.activeElement).toBe(document.body);
      expect(document.activeElement).not.toBe(nameInput());
      // Cycle 2 (no away): the stale away record resets at cycle start,
      // so the same settle DOES reclaim to the name control.
      await act(async () => { nameInput().focus(); });
      await act(async () => { setPlaylistsBusy({ savingDraft: true }); });
      strandFocusToBodyInsideBar();
      expect(document.activeElement).toBe(document.body);
      await act(async () => { setPlaylistsBusy({ savingDraft: false }); });
      await waitFor(() => expect(document.activeElement).toBe(nameInput()));
    } finally {
      await act(async () => { setPlaylistsBusy({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false }); });
    }
  });

  it('round-45 #94: settle-away WHEEL/TOUCHMOVE/SCROLL legs — each outside gesture during the disabled window cancels the reclaim; a no-gesture cycle reclaims again', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
      ] },
    });
    invokeMock.mockImplementation(async () => null);
    render(<PresetBar wallpaperId="workshop:1" />);
    const nameInput = () => screen.getByLabelText('Preset name') as HTMLInputElement;
    const strandFocusToBodyInsideBar = () => {
      const bar = document.querySelector('.preset-bar')!;
      const temp = document.createElement('button');
      temp.type = 'button';
      temp.textContent = 'tmp45';
      bar.appendChild(temp);
      temp.focus();
      temp.blur();
      temp.remove();
    };
    const awayEvents: Array<{ label: string; fire: () => void }> = [
      { label: 'wheel', fire: () => { fireEvent.wheel(document.body); } },
      { label: 'touchmove', fire: () => { fireEvent.touchMove(document.body); } },
      { label: 'scroll', fire: () => { fireEvent.scroll(document.body); } },
    ];
    try {
      for (const { label, fire } of awayEvents) {
        await act(async () => { nameInput().focus(); });
        expect(document.activeElement, label).toBe(nameInput());
        await act(async () => { setPlaylistsBusy({ savingDraft: true }); });
        expect(nameInput().disabled, label).toBe(true);
        await act(async () => { fire(); });
        strandFocusToBodyInsideBar();
        expect(document.activeElement, label).toBe(document.body);
        await act(async () => { setPlaylistsBusy({ savingDraft: false }); });
        await act(async () => {});
        // Away by THIS gesture type: no reclaim (a mutant registering
        // only pointerdown away-tracking would reclaim here).
        expect(document.activeElement, `${label}: no reclaim`).toBe(document.body);
        expect(document.activeElement, `${label}: not name`).not.toBe(nameInput());
      }
      // Control cycle (no away gesture): the stale away record resets
      // at cycle start, so the settle DOES reclaim to the name control.
      await act(async () => { nameInput().focus(); });
      await act(async () => { setPlaylistsBusy({ savingDraft: true }); });
      strandFocusToBodyInsideBar();
      expect(document.activeElement).toBe(document.body);
      await act(async () => { setPlaylistsBusy({ savingDraft: false }); });
      await waitFor(() => expect(document.activeElement).toBe(nameInput()));
    } finally {
      await act(async () => { setPlaylistsBusy({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false }); });
    }
  });

  it('round-45 #94: onSave ENTRY-GUARD submit leg — savingDraft held by others refuses the form submit silently (no invoke, no message, name kept); clearing releases the save', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
      ] },
    });
    const savedNames: string[] = [];
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_save_preset') {
        const name = (args as { presetName: string }).presetName;
        savedNames.push(name);
        return { presetId: 'p-guard45', wallpaperId: 'workshop:1', name, properties: {}, adjustments: {} };
      }
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const nameInput = () => screen.getByLabelText('Preset name') as HTMLInputElement;
    fireEvent.change(nameInput(), { target: { value: 'GuardSave45' } });
    try {
      // savingDraft held by OTHERS (ownPresetClaims === 0): the submit
      // entry guard refuses BEFORE any claim/save — a mutant checking
      // only the post-chain recheck would invoke savePreset here.
      await act(async () => { setPlaylistsBusy({ savingDraft: true }); });
      await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
      await act(async () => {});
      expect(savedNames).toEqual([]);
      expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'wallpaper_save_preset')).toBe(false);
      expect(screen.queryByRole('alert')).toBeNull();
      expect(screen.queryByRole('status')).toBeNull();
      expect(nameInput().value).toBe('GuardSave45');
      // Released: the same submit now saves and confirms.
      await act(async () => { setPlaylistsBusy({ savingDraft: false }); });
      await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
      await waitFor(() => expect(screen.getByRole('status').textContent).toBe('Saved "GuardSave45"'));
      expect(savedNames).toEqual(['GuardSave45']);
    } finally {
      await act(async () => { setPlaylistsBusy({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false }); });
    }
  });

  it('round-44 #94: busy-by-others CHOICE-TIME guard — savingDraft ALONE (seeded same-tick before the pick) refuses synchronously: selection unchanged, no claim, no apply; clearing it, the next pick selects SYNCHRONOUSLY at choice time', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
      ] },
    });
    const appliedIds: string[] = [];
    let releaseApply!: () => void;
    const applyGate = new Promise<void>((resolve) => { releaseApply = resolve; });
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        appliedIds.push((args as { presetId: string }).presetId);
        await applyGate;
      }
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    try {
      expect(getPlaylistsBusyState()).toEqual({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false });
      fireEvent.click(combo());
      const nightOption = await screen.findByRole('option', { name: /Night/ });
      // Distinguishing seed: ONLY savingDraft (no import/delete hold,
      // no other bar's claim). The choice-time guard keys off
      // isAnyPlaylistsBusy() here — a mutant checking only the
      // import/delete flags at choice time would select + apply.
      await act(async () => {
        setPlaylistsBusy({ savingDraft: true });
        fireEvent.click(nightOption);
      });
      // SYNCHRONOUS selection assert: the refusal happens before
      // setSelected — the trigger still shows the placeholder, the
      // apply never fired, and no claim was registered (busy state is
      // exactly the external seed).
      expect(combo().textContent).toContain('Choose a preset');
      expect(combo().textContent).not.toContain('Preset: Night');
      expect(appliedIds).toEqual([]);
      expect(getPlaylistsBusyState()).toEqual({ savingDraft: true, importingPlaylists: false, deletingPlaylist: false });
      // Clear the external hold and pick again: the selection lands
      // SYNCHRONOUSLY at choice time (visible while the apply is
      // still gated in flight), and our own claim holds savingDraft.
      await act(async () => { setPlaylistsBusy({ savingDraft: false }); });
      fireEvent.click(combo());
      const nightOption2 = await screen.findByRole('option', { name: /Night/ });
      await act(async () => { fireEvent.click(nightOption2); });
      expect(combo().textContent, 'selection set synchronously at choice').toContain('Preset: Night');
      await waitFor(() => expect(appliedIds).toEqual(['p1']));
      expect(getPlaylistsBusyState().savingDraft).toBe(true); // own claim held
      await act(async () => { releaseApply(); });
      await act(async () => {});
      expect(getPlaylistsBusyState()).toEqual({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false });
    } finally {
      releaseApply();
      await act(async () => { setPlaylistsBusy({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false }); });
    }
  });

  it('round-44 #94: PresetBar LIVE-LIST guard — the picked preset is DELETED from the live list during its gated apply: success must NOT record it as the rollback target (a later failure rolls back to placeholder, not the deleted id)', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
        { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
      ] },
    });
    const appliedIds: string[] = [];
    let releaseDay!: () => void;
    const dayGate = new Promise<void>((resolve) => { releaseDay = resolve; });
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        appliedIds.push(presetId);
        if (presetId === 'p2') await dayGate;
        if (presetId === 'p1') throw new Error('night gone live-list44');
      }
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    try {
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Day/ })); });
      await waitFor(() => expect(appliedIds).toEqual(['p2']));
      // Delete Day from the LIVE list while its apply is in flight.
      await act(async () => {
        useAppStore.setState({
          presetsByWallpaper: { 'workshop:1': [
            { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
          ] },
        });
      });
      await act(async () => { releaseDay(); });
      await act(async () => {});
      // Success landed, but the live-list guard must NOT have recorded
      // p2 as appliedIdRef. Observable via the next failure: picking
      // Night (fails) rolls back to '' (placeholder). A broken guard
      // would roll back to the deleted p2 — a phantom Dropdown value
      // showing blank instead of the placeholder.
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Night/ })); });
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'error' && t.message.includes('night gone live-list44'))).toBe(true));
      await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
      expect(combo().textContent).not.toContain('Preset: Day');
      expect(appliedIds).toEqual(['p2', 'p1']);
    } finally {
      releaseDay();
    }
  });

  it('round-44 #94: queued-pick SUCCESS-CLEARING focus leg — a queued pick that SUCCEEDS clears its queued origin at settle, so a later unrelated same-preset rollback (focus moved away) must NOT steal focus to the remounted trigger', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
        { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
      ] },
    });
    const appliedIds: string[] = [];
    let dayCalls = 0;
    let releaseNight!: () => void;
    const nightGate = new Promise<void>((resolve) => { releaseNight = resolve; });
    let releaseDayFail!: () => void;
    const dayFailGate = new Promise<void>((resolve) => { releaseDayFail = resolve; });
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        appliedIds.push(presetId);
        if (presetId === 'p1') await nightGate; // succeeds once released
        if (presetId === 'p2') {
          dayCalls += 1;
          if (dayCalls === 2) { await dayFailGate; throw new Error('day gone success-clear44'); }
        }
      }
      return null;
    });
    const awayBtn = document.createElement('button');
    awayBtn.textContent = 'away44';
    document.body.appendChild(awayBtn);
    try {
      render(<PresetBar wallpaperId="workshop:1" />);
      const combo = () => screen.getByRole('combobox', { name: 'Preset' });
      const choose = async (name: RegExp) => {
        fireEvent.click(combo());
        await act(async () => { fireEvent.click(await screen.findByRole('option', { name })); });
      };
      // Night starts and stays gated in flight; Day is QUEUED behind
      // it (applyPending > 0 at choice → queued-pick origin recorded).
      await choose(/Night/);
      await waitFor(() => expect(appliedIds).toEqual(['p1']));
      await choose(/Day/);
      await waitFor(() => expect(combo().textContent).toContain('Preset: Day'));
      expect(appliedIds).toEqual(['p1']); // Day task not yet invoked
      // Release: Night succeeds, then the queued Day apply runs and
      // SUCCEEDS — its settle must CLEAR the queued-pick origin
      // (clearQueuedPickFor(seq) in the finally).
      await act(async () => { releaseNight(); });
      await waitFor(() => expect(appliedIds).toEqual(['p1', 'p2']));
      await waitFor(() => expect(combo().textContent).toContain('Preset: Day'));
      await act(async () => {});
      // Clear, then re-pick Day (NOT queued — nothing in flight; the
      // clear exists because the Dropdown suppresses a same-value
      // re-pick of the still-selected Day): this apply FAILS (gated)
      // with target (p2) === failing (p2) → same-preset rollback
      // remount. Move focus AWAY during the flight (clears the trigger
      // record; activeNow ends on <body>), so the ONLY possible
      // refocus operand left is a STALE queued-pick flag.
      await choose(/Choose a preset/);
      await choose(/Day/);
      await waitFor(() => expect(appliedIds).toEqual(['p1', 'p2', 'p2']));
      await act(async () => { awayBtn.focus(); });
      expect(document.activeElement).toBe(awayBtn);
      await act(async () => { awayBtn.blur(); });
      expect(document.activeElement).toBe(document.body);
      await act(async () => { releaseDayFail(); });
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'error' && t.message.includes('day gone success-clear44'))).toBe(true));
      await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
      // The rollback remounted the Dropdown (selection cleared) but
      // must NOT have stolen focus back to the remounted trigger:
      // the queued origin was cleared by the earlier SUCCESS settle.
      // A stale flag would refocus the new trigger here.
      await act(async () => {});
      expect(document.activeElement).toBe(document.body);
      expect(document.activeElement).not.toBe(combo());
    } finally {
      releaseNight();
      releaseDayFail();
      awayBtn.remove();
    }
  });

  it('round-46 #94: CLEAR-WHILE-QUEUED — picking "Choose a preset" during a gated apply seq-supersedes it: the late failure stays silent (no rollback over the clear), and a queued pick behind a gated success is seq-skipped', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
        { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
      ] },
    });
    const appliedIds: string[] = [];
    let releaseDay!: () => void;
    let dayGate: Promise<void> | null = null;
    let releaseNight!: () => void;
    let nightGate: Promise<void> | null = null;
    let dayFails = false;
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        appliedIds.push(presetId);
        if (presetId === 'p2' && dayGate) await dayGate;
        if (presetId === 'p1' && nightGate) await nightGate;
        if (presetId === 'p2' && dayFails) throw new Error('day gone clear46');
      }
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    const choose = async (name: RegExp) => {
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name })); });
    };
    const settleIdle = async () => {
      await vi.waitFor(() => expect(getPlaylistsBusyState().savingDraft).toBe(false));
      await act(async () => {});
    };
    // Night applies cleanly first: p1 is the rollback target.
    await choose(/Night/);
    await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
    expect(appliedIds).toEqual(['p1']);
    // Phase A — CLEAR during a gated in-flight apply that then FAILS.
    dayGate = new Promise<void>((resolve) => { releaseDay = resolve; });
    dayFails = true;
    await choose(/Day/);
    await waitFor(() => expect(appliedIds).toEqual(['p1', 'p2']));
    // The Dropdown stays ENABLED during an own apply flight (only
    // `saving || sharedBusy` disable it) — that is what makes the clear
    // pick reachable while queued.
    expect((combo() as HTMLButtonElement).disabled).toBe(false);
    await choose(/Choose a preset/);
    await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
    releaseDay();
    await settleIdle();
    // The clear bumped the apply seq, so Day's late rejection is
    // seq-superseded: silent (no toast) and NO rollback over the clear
    // (selection stays placeholder — not Night, not Day).
    expect(useFeedback.getState().toasts.filter((t) => t.tone === 'error')).toEqual([]);
    expect(combo().textContent).toContain('Choose a preset');
    expect(appliedIds).toEqual(['p1', 'p2']);
    // Phase B — CLEAR while Day is QUEUED behind a gated Night that
    // SUCCEEDS: Day is seq-skipped (never invoked), selection stays
    // cleared, and Night's success still records p1 as rollback target.
    dayGate = null;
    nightGate = new Promise<void>((resolve) => { releaseNight = resolve; });
    await choose(/Night/);
    await waitFor(() => expect(appliedIds).toEqual(['p1', 'p2', 'p1']));
    await choose(/Day/); // queued behind gated Night — not yet invoked
    expect(appliedIds).toEqual(['p1', 'p2', 'p1']);
    await choose(/Choose a preset/);
    await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
    await act(async () => { releaseNight(); });
    nightGate = null;
    await settleIdle();
    expect(appliedIds).toEqual(['p1', 'p2', 'p1']); // queued Day never invoked
    expect(useFeedback.getState().toasts.filter((t) => t.tone === 'error')).toEqual([]);
    expect(combo().textContent).toContain('Choose a preset');
    // Rollback target proof: aNow-failing Day pick rolls back to Night
    // (the gated success recorded p1 despite the intervening clear).
    await choose(/Day/);
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
    await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
    expect(appliedIds).toEqual(['p1', 'p2', 'p1', 'p2']);
  });

  it('round-46 #94: settle-away KEYBOARD legs — outside Arrow/Page/Home/Space keys during the disabled window cancel the reclaim; a non-listed key and an inside-bar listed key do not', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
      ] },
    });
    invokeMock.mockImplementation(async () => null);
    render(<PresetBar wallpaperId="workshop:1" />);
    const nameInput = () => screen.getByLabelText('Preset name') as HTMLInputElement;
    const bar = () => document.querySelector('.preset-bar')!;
    const strandFocusToBodyInsideBar = () => {
      const temp = document.createElement('button');
      temp.type = 'button';
      temp.textContent = 'tmp46';
      bar().appendChild(temp);
      temp.focus();
      temp.blur();
      temp.remove();
    };
    const runCycle = async (label: string, fire: () => void, shouldReclaim: boolean) => {
      await act(async () => { nameInput().focus(); });
      expect(document.activeElement, label).toBe(nameInput());
      await act(async () => { setPlaylistsBusy({ savingDraft: true }); });
      expect(nameInput().disabled, label).toBe(true);
      await act(async () => { fire(); });
      strandFocusToBodyInsideBar();
      expect(document.activeElement, label).toBe(document.body);
      await act(async () => { setPlaylistsBusy({ savingDraft: false }); });
      await act(async () => {});
      if (shouldReclaim) {
        await waitFor(() => expect(document.activeElement).toBe(nameInput()), undefined);
        expect(document.activeElement, `${label}: reclaimed`).toBe(nameInput());
      } else {
        expect(document.activeElement, `${label}: no reclaim`).toBe(document.body);
        expect(document.activeElement, `${label}: not name`).not.toBe(nameInput());
      }
    };
    try {
      for (const key of ['ArrowDown', 'ArrowUp', 'PageDown', 'PageUp', 'Home', 'End', ' ']) {
        await runCycle(key === ' ' ? 'Space' : key, () => { fireEvent.keyDown(document.body, { key }); }, false);
      }
      // Negative controls: an UNLISTED outside key does not cancel, and a
      // LISTED key inside the bar does not cancel either — the away
      // record needs BOTH the listed key AND an outside target.
      await runCycle('unlisted-a', () => { fireEvent.keyDown(document.body, { key: 'a' }); }, true);
      await runCycle('inside-ArrowDown', () => { fireEvent.keyDown(bar(), { key: 'ArrowDown' }); }, true);
    } finally {
      await act(async () => { setPlaylistsBusy({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false }); });
    }
  });

  it('round-46 #94: Dropdown SAVING disjunct pin — the preset combo is disabled by `saving` alone during a gated save (own claim: sharedBusy is false)', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
      ] },
    });
    let releaseSave!: (preset: unknown) => void;
    const saveGate = new Promise<unknown>((resolve) => { releaseSave = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'wallpaper_save_preset') return saveGate;
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' }) as HTMLButtonElement;
    const nameInput = () => screen.getByLabelText('Preset name') as HTMLInputElement;
    try {
      expect(combo().disabled).toBe(false);
      fireEvent.change(nameInput(), { target: { value: 'SavingDisjunct46' } });
      await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
      await waitFor(() => expect(invokeMock.mock.calls.some(([c]) => c === 'wallpaper_save_preset')).toBe(true));
      // Mid-save: the bar's OWN claim holds savingDraft, so sharedBusy
      // (own-claims-aware) is false — only the `saving` disjunct of
      // `disabled={saving || sharedBusy}` can disable the combo here.
      // Deleting `saving ||` would leave it enabled and fail this pin.
      expect(getPlaylistsBusyState().savingDraft).toBe(true);
      expect(combo().disabled).toBe(true);
      expect(nameInput().disabled).toBe(true);
      await act(async () => {
        releaseSave({ presetId: 'p-saving46', wallpaperId: 'workshop:1', name: 'SavingDisjunct46', properties: {}, adjustments: {} });
      });
      await waitFor(() => expect(screen.getByRole('status').textContent).toBe('Saved "SavingDisjunct46"'));
      await vi.waitFor(() => expect(combo().disabled).toBe(false));
    } finally {
      await act(async () => {
        releaseSave({ presetId: 'p-saving46', wallpaperId: 'workshop:1', name: 'SavingDisjunct46', properties: {}, adjustments: {} });
      });
    }
  });

  it('round-47 #94: settle-away TAB legs — Tab-OUT (key + focusin to an outside element) cancels the reclaim via the focusin path; Tab keydown from INSIDE a non-tabbable bar element does not (reclaim survives)', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
      ] },
    });
    invokeMock.mockImplementation(async () => null);
    render(<PresetBar wallpaperId="workshop:1" />);
    // An outside focusable element for the Tab-out leg.
    const outsideBtn = document.createElement('button');
    outsideBtn.type = 'button';
    outsideBtn.textContent = 'outside47';
    document.body.appendChild(outsideBtn);
    const nameInput = () => screen.getByLabelText('Preset name') as HTMLInputElement;
    const bar = () => document.querySelector('.preset-bar')!;
    const strandFocusToBodyInsideBar = () => {
      const temp = document.createElement('button');
      temp.type = 'button';
      temp.textContent = 'tmp47';
      bar().appendChild(temp);
      temp.focus();
      temp.blur();
      temp.remove();
    };
    const runCycle = async (label: string, fire: () => void, shouldReclaim: boolean) => {
      await act(async () => { nameInput().focus(); });
      expect(document.activeElement, label).toBe(nameInput());
      await act(async () => { setPlaylistsBusy({ savingDraft: true }); });
      expect(nameInput().disabled, label).toBe(true);
      await act(async () => { fire(); });
      strandFocusToBodyInsideBar();
      expect(document.activeElement, label).toBe(document.body);
      await act(async () => { setPlaylistsBusy({ savingDraft: false }); });
      await act(async () => {});
      if (shouldReclaim) {
        await waitFor(() => expect(document.activeElement).toBe(nameInput()), undefined);
        expect(document.activeElement, `${label}: reclaimed`).toBe(nameInput());
      } else {
        expect(document.activeElement, `${label}: no reclaim`).toBe(document.body);
        expect(document.activeElement, `${label}: not name`).not.toBe(nameInput());
      }
    };
    try {
      // Tab OUT: the keydown itself is NOT in the away-key list — the
      // cancel comes from the focusin it causes to the OUTSIDE element
      // (onFocusIn clears the wanted control). Both halves simulated,
      // exactly as a real Tab traversal delivers them.
      await runCycle('tab-out', () => {
        fireEvent.keyDown(outsideBtn, { key: 'Tab' });
        fireEvent.focusIn(outsideBtn);
      }, false);
      // Tab keydown from INSIDE the bar on a NON-TABBABLE element (the
      // bar div itself): no away-key match (inside), no outside focusin
      // — the reclaim must survive. (A focusin-inside would also not
      // cancel; the non-tabbable target pins that the keydown target's
      // containment, not its tabbability, decides.)
      await runCycle('tab-inside-nontab', () => {
        fireEvent.keyDown(bar(), { key: 'Tab' });
      }, true);
      // Negative twin: a bare outside Tab KEYDOWN with no focusin does
      // NOT cancel (Tab is not an away key) — pinning the exact split.
      await runCycle('tab-out-keyonly', () => {
        fireEvent.keyDown(outsideBtn, { key: 'Tab' });
      }, true);
    } finally {
      outsideBtn.remove();
      await act(async () => { setPlaylistsBusy({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false }); });
    }
  });

  it('round-47 #94: PresetBar selectedRef-vs-seq TWIN — wholesale list replacement deletes the selected preset mid-flight WITHOUT a seq bump; the late failure stays silent (selectedRef guard, not seq) over the reconciled clear', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
        { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
      ] },
    });
    const appliedIds: string[] = [];
    let releaseDay!: () => void;
    let dayGate: Promise<void> | null = null;
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        appliedIds.push(presetId);
        if (presetId === 'p2' && dayGate) await dayGate;
        if (presetId === 'p2') throw new Error('day gone twin47');
      }
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    const choose = async (name: RegExp) => {
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name })); });
    };
    const settleIdle = async () => {
      await vi.waitFor(() => expect(getPlaylistsBusyState().savingDraft).toBe(false));
      await act(async () => {});
    };
    // Night applies cleanly: p1 is the rollback target.
    await choose(/Night/);
    await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
    expect(appliedIds).toEqual(['p1']);
    // Day gated in flight; NO explicit clear pick (seq NOT bumped) —
    // instead the preset LIST is wholesale-replaced without p2, so the
    // reconcile effect clears selectedRef to '' mid-flight.
    dayGate = new Promise<void>((resolve) => { releaseDay = resolve; });
    await choose(/Day/);
    await waitFor(() => expect(appliedIds).toEqual(['p1', 'p2']));
    await act(async () => {
      useAppStore.setState({
        presetsByWallpaper: { 'workshop:1': [
          { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
        ] },
      });
    });
    await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
    releaseDay();
    dayGate = null;
    await settleIdle();
    // The apply seq never moved (no clear pick) — silence comes ONLY
    // from the catch's selectedRef guard ('' !== 'p2'): no error toast,
    // NO rollback over the reconciled clear (selection stays
    // placeholder, never restored to Night). A mutant dropping the
    // selectedRef check would toast + roll back to p1 here.
    expect(useFeedback.getState().toasts.filter((t) => t.tone === 'error')).toEqual([]);
    expect(combo().textContent).toContain('Choose a preset');
    expect(appliedIds).toEqual(['p1', 'p2']);
    // Control: with p2 restored to the list and selection intact, the
    // SAME failure toasts and rolls back to Night (p1) — the twin's
    // silence above was the guard, not a swallowed failure path.
    await act(async () => {
      useAppStore.setState({
        presetsByWallpaper: { 'workshop:1': [
          { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
          { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
        ] },
      });
    });
    await choose(/Day/);
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
    await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
    expect(appliedIds).toEqual(['p1', 'p2', 'p2']);
  });

  it('round-47 #94: CLEAR-WHILE-GATED-SUCCESS variant — clear during a gated apply that then SUCCEEDS: selection stays cleared (success never re-selects), no toast', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
        { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
      ] },
    });
    const appliedIds: string[] = [];
    let releaseDay!: () => void;
    let dayGate: Promise<void> | null = null;
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        appliedIds.push(presetId);
        if (presetId === 'p2' && dayGate) await dayGate;
      }
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    const choose = async (name: RegExp) => {
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name })); });
    };
    await choose(/Night/);
    await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
    dayGate = new Promise<void>((resolve) => { releaseDay = resolve; });
    await choose(/Day/);
    await waitFor(() => expect(appliedIds).toEqual(['p1', 'p2']));
    await choose(/Choose a preset/);
    await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
    await act(async () => { releaseDay(); });
    dayGate = null;
    await vi.waitFor(() => expect(getPlaylistsBusyState().savingDraft).toBe(false));
    await act(async () => {});
    // Gated success landed backend-side, but the clear (seq bump) owns
    // the selection: placeholder stands, no toast either way.
    expect(useFeedback.getState().toasts.filter((t) => t.tone === 'error')).toEqual([]);
    expect(combo().textContent).toContain('Choose a preset');
    expect(appliedIds).toEqual(['p1', 'p2']);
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
    // Round-39 #23: EXACT playlist contents pin — full rows (id/name/mode/
    // interval + verbatim items), not just the id: a mode/interval/items
    // mutation in the export file builder would pass the id-only match.
    expect(exported.playlists).toEqual([
      {
        playlistId: 'pl1', name: 'Mix', mode: 'mixed', intervalSeconds: 60,
        items: [{ kind: 'photo_api_draw' }, { kind: 'workshop', wallpaperId: 'workshop:1' }],
      },
    ]);
    expect(exported.version).toBe(1);
    expect(exported.presets).toEqual([referenced]);
    expect(exported.albumSlugs).toEqual(['cape-horn-11-7', 'bald-mountain-11-1']);
    // Round-31 #32: the success TOAST is asserted too — the invokes above
    // passing with the toast deleted (or error-toned) would otherwise pass.
    await waitFor(() => expect(useFeedback.getState().toasts).toEqual(
      expect.arrayContaining([expect.objectContaining({ tone: 'success', message: 'Playlists saved to a file' })]),
    ));
  });

  it('round-47 #94: export preset UNION isolating legs — field-only match exports, key-only match exports, same object dedupes, non-array list preserved as one entry (valid exports; invalid matching refuses naming it)', async () => {
    const withRef = {
      ...playlist,
      items: [{ kind: 'workshop', wallpaperId: 'workshop:1' }],
    };
    const runExport = async () => {
      invokeMock.mockClear();
      saveMock.mockClear();
      render(<PlaylistsView />);
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
      cleanup();
    };
    const exportedPresetsOf = () => {
      const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'playlist_export');
      if (!call) return null;
      return JSON.parse((call[1] as { contents: string }).contents).presets;
    };
    const baseState = (presetsByWallpaper: Record<string, unknown>) => ({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [withRef as never],
      presetsByWallpaper,
      savedAlbums: [
        { albumSlug: 'cape-horn-11-7', displayName: 'Cape Horn', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
      ],
    } as never);
    // Leg 1 — FIELD-ONLY match: filed under an UNREFERENCED map key, but
    // the preset's own wallpaperId field references workshop:1. A
    // key-only matcher drops it; the union exports it.
    {
      const fieldOnly = { presetId: 'field-only47', wallpaperId: 'workshop:1', name: 'FieldOnly47', properties: {}, adjustments: {} };
      useAppStore.setState(baseState({ 'workshop:unreferenced47': [fieldOnly as never] }));
      await runExport();
      expect(exportedPresetsOf()).toEqual([fieldOnly]);
    }
    // Leg 2 — KEY-ONLY match: filed under the REFERENCED key, but its
    // field names a DIFFERENT (unreferenced) wallpaper. A field-only
    // matcher drops it; the union exports it.
    {
      const keyOnly = { presetId: 'key-only47', wallpaperId: 'workshop:2', name: 'KeyOnly47', properties: {}, adjustments: {} };
      useAppStore.setState(baseState({ 'workshop:1': [keyOnly as never] }));
      await runExport();
      expect(exportedPresetsOf()).toEqual([keyOnly]);
    }
    // Leg 3 — DEDUPE: the SAME preset object reachable under two
    // matching keys (key match under workshop:1, field match under an
    // unreferenced key) exports ONCE.
    {
      const shared = { presetId: 'shared47', wallpaperId: 'workshop:1', name: 'Shared47', properties: {}, adjustments: {} };
      useAppStore.setState(baseState({ 'workshop:1': [shared as never], 'workshop:other47': [shared as never] }));
      await runExport();
      expect(exportedPresetsOf()).toEqual([shared]);
    }
    // Leg 4 — NON-ARRAY list, valid preset: a single preset object (not
    // wrapped in an array) under an unreferenced key, field-matching —
    // preserved as one entry and exported (not silently dropped).
    {
      const bare = { presetId: 'bare47', wallpaperId: 'workshop:1', name: 'Bare47', properties: { rain: 1 }, adjustments: {} };
      useAppStore.setState(baseState({ 'workshop:unreferenced47': bare as never }));
      await runExport();
      expect(exportedPresetsOf()).toEqual([bare]);
    }
    // Leg 5 — NON-ARRAY list, INVALID matching preset (no presetId):
    // preserved as one entry so validity REFUSES naming it, instead of
    // silently dropping the corrupt row behind a success toast.
    {
      const invalidBare = { wallpaperId: 'workshop:1', name: 'InvalidBare47', properties: {}, adjustments: {} };
      useAppStore.setState(baseState({ 'workshop:unreferenced47': invalidBare as never }));
      invokeMock.mockClear();
      saveMock.mockClear();
      useFeedback.setState({ toasts: [] });
      render(<PlaylistsView />);
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
      const messages = useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message);
      expect(messages.some((m) => m.includes('InvalidBare47'))).toBe(true);
      expect(saveMock).not.toHaveBeenCalled();
      expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export')).toBe(false);
      cleanup();
    }
  });

  it('round-38 slice94 #4a: export REFUSES a non-canonical album slug (typeof string is not enough) — no dialog, no backend write, named error toast', async () => {
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [playlist as never],
      presetsByWallpaper: {},
      // 'Bad Slug!' is a non-empty STRING whose canonical parse is null
      // (space + '!' fail /^[a-z0-9-]+$/) — a typeof-only export check
      // would write it and toast success over a file re-import drops.
      savedAlbums: [
        { albumSlug: 'Bad Slug!', displayName: 'Bad Album94', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
      ],
    });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
    const errorMessages = useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message);
    expect(errorMessages).toHaveLength(1);
    expect(errorMessages[0]).toContain('Could not save the playlists');
    expect(errorMessages[0]).toContain('Album entry #1');
    expect(errorMessages[0]).toContain('Bad Album94');
    expect(errorMessages[0]).toContain('is invalid');
    // Refused BEFORE the save dialog and before any backend export.
    expect(saveMock).not.toHaveBeenCalled();
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export')).toBe(false);
    // The exporting flag never engaged (validation throws before it), so
    // the button is live for a corrected retry.
    expect((screen.getByRole('button', { name: /Save playlists to a file/ }) as HTMLButtonElement).disabled).toBe(false);
  });

  it('round-39 #20: export invalid-slug NUMBERING counts entries (first invalid is #2, not #1/#3) and the label falls back to the raw slug when there is no displayName', async () => {
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [playlist as never],
      presetsByWallpaper: {},
      savedAlbums: [
        // Entry #1 is VALID — the refusal must name #2. A mutant numbering
        // from 0, or naming the LAST invalid entry, fails these pins.
        { albumSlug: 'cape-horn-11-7', displayName: 'Cape Horn', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
        // Entry #2 (first invalid): NO displayName (empty string) → the
        // label falls back to the rust-trimmed RAW slug.
        { albumSlug: '  Bad Slug39!  ', displayName: '   ', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
        // Entry #3 (also invalid, never reached — the map throws at #2).
        { albumSlug: 'Also Bad!', displayName: 'Third Bad39', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
      ],
    });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
    const errorMessages = useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message);
    expect(errorMessages).toHaveLength(1);
    expect(errorMessages[0]).toContain('Album entry #2');
    expect(errorMessages[0]).toContain('“Bad Slug39!”'); // slug fallback label (trimmed)
    expect(errorMessages[0]).not.toContain('#3');
    expect(errorMessages[0]).not.toContain('Third Bad39');
    expect(errorMessages[0]).toContain('is invalid');
    expect(saveMock).not.toHaveBeenCalled();
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export')).toBe(false);
  });

  it('round-39 #20: export canonical-slug ACCEPTANCE twins — padded, UPPERCASE, and full-URL slug spellings all pass validity and export verbatim', async () => {
    const paddedUpper = '  CAPE-HORN-11-7  ';
    const urlSpelling = 'https://iantruongphotography.com/album/Bald-Mountain-11-1/';
    const plain = 'seattle-street-night';
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [playlist as never],
      presetsByWallpaper: {},
      savedAlbums: [
        { albumSlug: paddedUpper, displayName: 'Padded Upper', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
        { albumSlug: urlSpelling, displayName: 'Url Spelling', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
        { albumSlug: plain, displayName: 'Plain', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
      ],
    });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    expect(saveMock).toHaveBeenCalledTimes(1);
    const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'playlist_export');
    expect(call).toBeTruthy();
    const exported = JSON.parse((call![1] as { contents: string }).contents);
    // Canonical PARSE accepts all three spellings (padded/uppercase/URL);
    // the exported slug list carries the RAW stored spellings verbatim.
    expect(exported.albumSlugs).toEqual([paddedUpper, urlSpelling, plain]);
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'success' && t.message === 'Playlists saved to a file')).toBe(true));
    expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(false);
  });

  it('round-38 slice94 #4b: export preset matching TRIMS the workshop id — padded playlist item wallpaperId matches the exact presets key', async () => {
    const referenced = { presetId: 'keep-trim1', wallpaperId: 'workshop:1', name: 'Night', properties: { rain: 1 }, adjustments: {} };
    const unreferenced = { presetId: 'drop-trim1', wallpaperId: 'workshop:2', name: 'Other', properties: {}, adjustments: {} };
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      // Item id PADDED: the referenced set is built with rustTrim, so this
      // still references workshop:1's presets (an exact-match mutant on
      // the item side would export zero presets here).
      playlists: [{ ...playlist, items: [{ kind: 'photo_api_draw' }, { kind: 'workshop', wallpaperId: '  workshop:1  ' }] } as never],
      presetsByWallpaper: { 'workshop:1': [referenced as never], 'workshop:2': [unreferenced as never] },
      savedAlbums: [
        { albumSlug: 'cape-horn-11-7', displayName: 'Cape Horn', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
      ],
    });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    expect(saveMock).toHaveBeenCalledTimes(1);
    const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'playlist_export');
    expect(call).toBeTruthy();
    const exported = JSON.parse((call![1] as { contents: string }).contents);
    expect(exported.presets).toEqual([referenced]);
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'success' && t.message === 'Playlists saved to a file')).toBe(true));
  });

  it('round-38 slice94 #4c: export preset matching TRIMS the workshop id — padded presetsByWallpaper KEY matches the exact item id', async () => {
    const referenced = { presetId: 'keep-trim2', wallpaperId: 'workshop:1', name: 'Night', properties: { rain: 1 }, adjustments: {} };
    const unreferenced = { presetId: 'drop-trim2', wallpaperId: 'workshop:2', name: 'Other', properties: {}, adjustments: {} };
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [{ ...playlist, items: [{ kind: 'photo_api_draw' }, { kind: 'workshop', wallpaperId: 'workshop:1' }] } as never],
      // Key PADDED: the export loop trims each presetsByWallpaper key
      // before the referenced-set lookup (a key-side exact-match mutant
      // would export zero presets here).
      presetsByWallpaper: { '  workshop:1  ': [referenced as never], 'workshop:2': [unreferenced as never] },
      savedAlbums: [
        { albumSlug: 'cape-horn-11-7', displayName: 'Cape Horn', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
      ],
    });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    expect(saveMock).toHaveBeenCalledTimes(1);
    const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'playlist_export');
    expect(call).toBeTruthy();
    const exported = JSON.parse((call![1] as { contents: string }).contents);
    expect(exported.presets).toEqual([referenced]);
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'success' && t.message === 'Playlists saved to a file')).toBe(true));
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
    // Round-32: a cancel is SILENT — ZERO toasts of any tone (once the
    // handler settles and the button re-enables, no success/error/info
    // toast may have been pushed for the cancelled dialog).
    await waitFor(() => expect((screen.getByRole('button', { name: /Save playlists to a file/ }) as HTMLButtonElement).disabled).toBe(false));
    expect(useFeedback.getState().toasts).toEqual([]);
    // Round-31 #31: the exporting flag is RELEASED after a cancel — an
    // immediate re-click runs a fresh export to success (a leaked flag
    // would leave the button disabled / the handler early-returning).
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    expect(saveMock).toHaveBeenCalledTimes(2);
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'playlist_export')).toHaveLength(1);
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
      t.tone === 'success' && t.message === 'Playlists saved to a file')).toBe(true));
  });

  it('round-32: export mid-flight — button disabled + aria-busy while the save dialog is open, second click is a no-op', async () => {
    useAppStore.setState({ playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true, playlists: [playlist as never] });
    // Gate the save dialog: the export stays mid-flight (dialog open)
    // until released — the state the button/disabled pins must observe.
    let releaseSave!: (path: string) => void;
    saveMock.mockImplementationOnce(() => new Promise<string>((resolve) => { releaseSave = resolve; }));
    render(<PlaylistsView />);
    const exportBtn = () => screen.getByRole('button', { name: /Save playlists to a file/ }) as HTMLButtonElement;
    await act(async () => { fireEvent.click(exportBtn()); });
    await waitFor(() => expect(saveMock).toHaveBeenCalledTimes(1));
    // Mid-flight (dialog gated): disabled AND aria-busy — a dropped
    // disabled/aria-busy binding passes every settled-state assert.
    await waitFor(() => expect(exportBtn().disabled).toBe(true));
    expect(exportBtn().getAttribute('aria-busy')).toBe('true');
    // Second click while mid-flight: no-op — no second dialog, no export.
    await act(async () => { fireEvent.click(exportBtn()); });
    expect(saveMock).toHaveBeenCalledTimes(1);
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export')).toBe(false);
    // Release the dialog: the single export lands, success toast fires,
    // and the button re-enables with aria-busy cleared.
    await act(async () => { releaseSave('/tmp/playlists.json'); });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
      t.tone === 'success' && t.message === 'Playlists saved to a file')).toBe(true));
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'playlist_export')).toHaveLength(1);
    await waitFor(() => expect(exportBtn().disabled).toBe(false));
    expect(exportBtn().getAttribute('aria-busy')).toBe('false');
  });

  it('round-41 #30: export load-gate — each loaded flag false refuses the export (button disabled once rendered, handler error toast on the same-tick stale-closure click, no dialog, no backend write)', async () => {
    render(<PlaylistsView />);
    const btn = () => screen.getByRole('button', { name: /Save playlists to a file/ }) as HTMLButtonElement;
    const ALL_READY = { playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true, loadFailed: false };
    const flagLegs: Array<{ label: string; flags: Record<string, boolean> }> = [
      { label: 'playlistsLoaded', flags: { ...ALL_READY, playlistsLoaded: false } },
      { label: 'savedAlbumsLoaded', flags: { ...ALL_READY, savedAlbumsLoaded: false } },
      { label: 'presetsLoaded', flags: { ...ALL_READY, presetsLoaded: false } },
      { label: 'loadFailed veto', flags: { ...ALL_READY, loadFailed: true } },
    ];
    for (const { label, flags } of flagLegs) {
      invokeMock.mockClear();
      saveMock.mockClear();
      // Render ENABLED first (every flag ready)...
      await act(async () => {
        useFeedback.setState({ toasts: [] });
        useAppStore.setState({
          playlists: [playlist as never],
          presetsByWallpaper: {},
          savedAlbums: [],
          ...ALL_READY,
        } as never);
      });
      expect(btn().disabled, label).toBe(false);
      // ...then flip ONE flag false and click in the SAME act/batch:
      // the rendered closure + enabled DOM still show the ready state,
      // so only the handler's LIVE gate (live store read +
      // exportImportReadyNow) can refuse — exactly the stale-closure
      // window the gate exists for. (Clicking a button RENDERED disabled
      // is suppressed by React/jsdom even via native dispatch —
      // probe-verified — so the same-tick drive is the reachable path.)
      await act(async () => {
        useAppStore.setState(flags as never);
        fireEvent.click(btn());
      });
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'error' && t.message.includes('have not loaded yet')), label).toBe(true));
      expect(saveMock, label).not.toHaveBeenCalled();
      expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export'), label).toBe(false);
      // Once the flip renders, the button is disabled (the reachable
      // refusal for a real user click).
      expect(btn().disabled, label).toBe(true);
    }
    // Control: every flag true re-enables the button (the refusals above
    // were the gate, not a permanently dead button).
    await act(async () => {
      useAppStore.setState({ ...ALL_READY } as never);
    });
    expect(btn().disabled).toBe(false);
  });

  it('round-41 #31: export refusal categories — over caps (presets, playlist items), invalid playlist, invalid preset, duplicate playlist id, duplicate preset name (each: named error toast, no dialog, no backend write)', async () => {
    render(<PlaylistsView />);
    const btn = () => screen.getByRole('button', { name: /Save playlists to a file/ }) as HTMLButtonElement;
    const withWorkshopItem = { ...playlist, items: [{ kind: 'photo_api_draw' }, { kind: 'workshop', wallpaperId: 'workshop:1' }] };
    const legs: Array<{ label: string; state: Record<string, unknown>; toastFragment: string }> = [
      {
        label: 'over preset cap',
        state: {
          playlists: [withWorkshopItem as never],
          presetsByWallpaper: { 'workshop:1': Array.from({ length: 1001 }, (_, i) => ({ presetId: `keep-${i}`, wallpaperId: 'workshop:1', name: `Preset ${i}`, properties: {}, adjustments: {} })) as never },
          savedAlbums: [],
        },
        toastFragment: 'Too many presets to export (1001, limit 1000)',
      },
      {
        label: 'over playlist-item cap',
        state: {
          playlists: [{ ...playlist, items: Array.from({ length: 1001 }, () => ({ kind: 'photo_api_draw' })) } as never],
          presetsByWallpaper: {},
          savedAlbums: [],
        },
        toastFragment: 'has too many items to export (1001, limit 1000)',
      },
      {
        label: 'invalid playlist (empty name)',
        state: {
          playlists: [{ ...playlist, playlistId: 'bad-pl41', name: '' } as never],
          presetsByWallpaper: {},
          savedAlbums: [],
        },
        toastFragment: '“bad-pl41”',
      },
      {
        label: 'invalid preset (empty name)',
        state: {
          playlists: [withWorkshopItem as never],
          presetsByWallpaper: { 'workshop:1': [{ presetId: 'bad-preset41', wallpaperId: 'workshop:1', name: '', properties: {}, adjustments: {} } as never] },
          savedAlbums: [],
        },
        toastFragment: '“bad-preset41”',
      },
      {
        label: 'duplicate playlist id',
        state: {
          playlists: [
            { ...playlist, playlistId: 'dup-pl41', name: 'First41' } as never,
            { ...playlist, playlistId: 'dup-pl41', name: 'Second41' } as never,
          ],
          presetsByWallpaper: {},
          savedAlbums: [],
        },
        toastFragment: 'Duplicate playlist ids',
      },
      {
        label: 'duplicate preset name',
        state: {
          playlists: [withWorkshopItem as never],
          presetsByWallpaper: { 'workshop:1': [
            { presetId: 'twin-a41', wallpaperId: 'workshop:1', name: 'Twin41', properties: {}, adjustments: {} } as never,
            { presetId: 'twin-b41', wallpaperId: 'workshop:1', name: 'Twin41', properties: {}, adjustments: {} } as never,
          ] },
          savedAlbums: [],
        },
        toastFragment: 'Duplicate preset names',
      },
    ];
    for (const { label, state, toastFragment } of legs) {
      invokeMock.mockClear();
      saveMock.mockClear();
      await act(async () => {
        useFeedback.setState({ toasts: [] });
        useAppStore.setState({
          playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true, loadFailed: false,
          ...state,
        } as never);
      });
      await act(async () => { fireEvent.click(btn()); });
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'error' && t.message.includes('Could not save the playlists') && t.message.includes(toastFragment)), label).toBe(true));
      // Every category refuses BEFORE the save dialog and the backend.
      expect(saveMock, label).not.toHaveBeenCalled();
      expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export'), label).toBe(false);
      // The exporting flag never engaged: the button is live for a retry.
      expect(btn().disabled, label).toBe(false);
    }
    // Category-wording differentiators (one category must not borrow
    // another's toast): the invalid legs name their entry kind.
    await act(async () => {
      useFeedback.setState({ toasts: [] });
      useAppStore.setState(legs[2].state as never);
    });
    await act(async () => { fireEvent.click(btn()); });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.message.includes('is invalid'))).toBe(true));
    expect(useFeedback.getState().toasts.map((t) => t.message).join(' ')).toContain('1 playlist could not be saved');
  });

  it('round-41 #32: playlist_export rejects — error toast surfaces, exporting flag releases, retry succeeds', async () => {
    useAppStore.setState({ playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true, playlists: [playlist as never] });
    invokeMock.mockImplementationOnce(async (cmd: string) => {
      if (cmd === 'playlist_export') throw new Error('export backend exploded41');
      return null;
    });
    render(<PlaylistsView />);
    const btn = () => screen.getByRole('button', { name: /Save playlists to a file/ }) as HTMLButtonElement;
    await act(async () => { fireEvent.click(btn()); });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
      t.tone === 'error' && t.message.includes('Could not save the playlists') && t.message.includes('export backend exploded41'))).toBe(true));
    expect(saveMock).toHaveBeenCalledTimes(1);
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'playlist_export')).toHaveLength(1);
    // Flag released in finally: button re-enabled, aria-busy cleared.
    await waitFor(() => expect(btn().disabled).toBe(false));
    expect(btn().getAttribute('aria-busy')).toBe('false');
    // Retry succeeds end-to-end (fresh dialog + export + success toast).
    await act(async () => { fireEvent.click(btn()); });
    expect(saveMock).toHaveBeenCalledTimes(2);
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'playlist_export')).toHaveLength(2);
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
      t.tone === 'success' && t.message === 'Playlists saved to a file')).toBe(true));
    await waitFor(() => expect(btn().disabled).toBe(false));
  });

  it('round-42 #94: export remaining cap guards — playlist count, album count, per-preset props, aggregate props, >5MB (each refused before dialog/write)', async () => {
    render(<PlaylistsView />);
    const btn = () => screen.getByRole('button', { name: /Save playlists to a file/ }) as HTMLButtonElement;
    const withWorkshopItem = { ...playlist, items: [{ kind: 'photo_api_draw' }, { kind: 'workshop', wallpaperId: 'workshop:1' }] };
    const propsOf = (n: number) => Object.fromEntries(Array.from({ length: n }, (_, i) => [`k${i}`, 1]));
    const legs: Array<{ label: string; state: Record<string, unknown>; toastFragment: string }> = [
      {
        label: 'over playlist-count cap',
        state: {
          playlists: Array.from({ length: 1001 }, (_, i) => ({ ...playlist, playlistId: `pl-cap-${i}`, name: `Mix ${i}` })) as never,
          presetsByWallpaper: {},
          savedAlbums: [],
        },
        toastFragment: 'Too many playlists to export (1001, limit 1000)',
      },
      {
        label: 'over album-count cap',
        state: {
          playlists: [playlist as never],
          presetsByWallpaper: {},
          savedAlbums: Array.from({ length: 1001 }, (_, i) => ({ albumSlug: `album-${i}`, displayName: `Album ${i}`, albumUrl: '', isEnabled: true, addedAt: 0 })) as never,
        },
        toastFragment: 'Too many albums to export (1001, limit 1000)',
      },
      {
        label: 'over per-preset property cap',
        state: {
          playlists: [withWorkshopItem as never],
          presetsByWallpaper: { 'workshop:1': [{ presetId: 'props-1', wallpaperId: 'workshop:1', name: 'ManyProps42', properties: propsOf(1001), adjustments: {} }] as never },
          savedAlbums: [],
        },
        toastFragment: 'Preset “ManyProps42” has too many properties to export (1001, limit 1000)',
      },
      {
        label: 'over aggregate property cap',
        state: {
          playlists: [withWorkshopItem as never],
          // 101 presets × 1000 props each = 101000 > 100000 aggregate,
          // while every preset stays under the per-preset cap.
          presetsByWallpaper: { 'workshop:1': Array.from({ length: 101 }, (_, i) => ({ presetId: `agg-${i}`, wallpaperId: 'workshop:1', name: `Agg ${i}`, properties: propsOf(1000), adjustments: {} })) as never },
          savedAlbums: [],
        },
        toastFragment: 'too many properties in total to export (101000, limit 100000)',
      },
      {
        label: 'over 5MB serialized size',
        state: {
          playlists: [withWorkshopItem as never],
          // 60 presets × 1000 valid props (100-char string values, within
          // every entry cap) serialize to >5MB — the size cap is the only
          // guard that can refuse this shape.
          presetsByWallpaper: { 'workshop:1': Array.from({ length: 60 }, (_, i) => ({
            presetId: `big-${i}`, wallpaperId: 'workshop:1', name: `Big ${i}`,
            properties: Object.fromEntries(Array.from({ length: 1000 }, (_, k) => [`k${k}`, 'x'.repeat(100)])),
            adjustments: {},
          })) as never },
          savedAlbums: [],
        },
        toastFragment: 'too large to save',
      },
    ];
    for (const { label, state, toastFragment } of legs) {
      invokeMock.mockClear();
      saveMock.mockClear();
      await act(async () => {
        useFeedback.setState({ toasts: [] });
        useAppStore.setState({
          playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true, loadFailed: false,
          ...state,
        } as never);
      });
      await act(async () => { fireEvent.click(btn()); });
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'error' && t.message.includes('Could not save the playlists') && t.message.includes(toastFragment)), label).toBe(true));
      expect(saveMock, label).not.toHaveBeenCalled();
      expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export'), label).toBe(false);
      expect(btn().disabled, label).toBe(false);
    }
  });

  it('round-42 #94: export duplicate twins — padded playlist id refuses, padded preset name (same wallpaper) refuses, same preset name on DIFFERENT wallpapers exports', async () => {
    render(<PlaylistsView />);
    const btn = () => screen.getByRole('button', { name: /Save playlists to a file/ }) as HTMLButtonElement;
    const withBothItems = {
      ...playlist,
      items: [
        { kind: 'photo_api_draw' },
        { kind: 'workshop', wallpaperId: 'workshop:1' },
        { kind: 'workshop', wallpaperId: 'workshop:2' },
      ],
    };
    const runLeg = async (state: Record<string, unknown>) => {
      invokeMock.mockClear();
      saveMock.mockClear();
      await act(async () => {
        useFeedback.setState({ toasts: [] });
        useAppStore.setState({
          playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true, loadFailed: false,
          ...state,
        } as never);
      });
      await act(async () => { fireEvent.click(btn()); });
    };
    // Twin A — padded duplicate playlist id: trimming collides the two
    // spellings, so the export refuses (the exact-spelling dup is #31).
    await runLeg({
      playlists: [
        { ...playlist, playlistId: 'pl-dup42', name: 'First42' } as never,
        { ...playlist, playlistId: '  pl-dup42  ', name: 'Second42' } as never,
      ],
      presetsByWallpaper: {},
      savedAlbums: [],
    });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
      t.tone === 'error' && t.message.includes('Duplicate playlist ids'))).toBe(true));
    expect(saveMock).not.toHaveBeenCalled();
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export')).toBe(false);
    // Twin B — padded duplicate preset name on the SAME wallpaper.
    await runLeg({
      playlists: [withBothItems as never],
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'twin-a42', wallpaperId: 'workshop:1', name: 'Twin42', properties: {}, adjustments: {} } as never,
        { presetId: 'twin-b42', wallpaperId: 'workshop:1', name: '  Twin42  ', properties: {}, adjustments: {} } as never,
      ] },
      savedAlbums: [],
    });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
      t.tone === 'error' && t.message.includes('Duplicate preset names'))).toBe(true));
    expect(saveMock).not.toHaveBeenCalled();
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export')).toBe(false);
    // Twin C — same trimmed preset name on DIFFERENT wallpapers is NOT a
    // duplicate (the dedupe key is wallpaper + name): exports with both.
    await runLeg({
      playlists: [withBothItems as never],
      presetsByWallpaper: {
        'workshop:1': [{ presetId: 'same-a42', wallpaperId: 'workshop:1', name: 'Twin42', properties: {}, adjustments: {} } as never],
        'workshop:2': [{ presetId: 'same-b42', wallpaperId: 'workshop:2', name: 'Twin42', properties: {}, adjustments: {} } as never],
      },
      savedAlbums: [],
    });
    expect(saveMock).toHaveBeenCalledTimes(1);
    const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'playlist_export');
    expect(call).toBeTruthy();
    const exported = JSON.parse((call![1] as { contents: string }).contents);
    expect(exported.presets.map((p: { presetId: string }) => p.presetId).sort()).toEqual(['same-a42', 'same-b42']);
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
      t.tone === 'success' && t.message === 'Playlists saved to a file')).toBe(true));
    expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(false);
  });

  it('round-42 #94: export busy veto + per-slice loadFailed veto — shared playlist-busy refuses silently (same-tick), albumsLoadFailed/presetsLoadFailed refuse via the load gate', async () => {
    render(<PlaylistsView />);
    const btn = () => screen.getByRole('button', { name: /Save playlists to a file/ }) as HTMLButtonElement;
    const READY = { playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true, loadFailed: false, albumsLoadFailed: false, presetsLoadFailed: false };
    const seedReady = async (extra: Record<string, unknown> = {}) => {
      invokeMock.mockClear();
      saveMock.mockClear();
      await act(async () => {
        useFeedback.setState({ toasts: [] });
        useAppStore.setState({
          ...READY,
          playlists: [playlist as never],
          presetsByWallpaper: {},
          savedAlbums: [],
          ...extra,
        } as never);
      });
    };
    try {
      // Busy leg: render enabled, seed the shared registry, click in the
      // SAME tick — the handler's live anyPlaylistsBusy() recheck refuses
      // SILENTLY (no toast, no dialog, no write); once rendered the
      // button is disabled too.
      await seedReady();
      expect(btn().disabled).toBe(false);
      await act(async () => {
        setPlaylistsBusy({ importingPlaylists: true });
        fireEvent.click(btn());
      });
      await act(async () => {});
      expect(useFeedback.getState().toasts).toEqual([]);
      expect(saveMock).not.toHaveBeenCalled();
      expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export')).toBe(false);
      expect(btn().disabled).toBe(true);
      await act(async () => { setPlaylistsBusy({ importingPlaylists: false }); });
      expect(btn().disabled).toBe(false);
      await act(async () => {});
      // Per-slice loadFailed vetoes (loaded flag stays true — a failed
      // slice refresh over a stale snapshot must still refuse): albums…
      // Same-tick flip+click (rendered enabled, veto lands with the
      // click) — the live gate is the only refusal path, as in #30.
      await seedReady();
      await act(async () => {
        useAppStore.setState({ albumsLoadFailed: true } as never);
        fireEvent.click(btn());
      });
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'error' && t.message.includes('have not loaded yet'))).toBe(true));
      expect(saveMock).not.toHaveBeenCalled();
      expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export')).toBe(false);
      // …and presets.
      await seedReady();
      await act(async () => {
        useAppStore.setState({ presetsLoadFailed: true } as never);
        fireEvent.click(btn());
      });
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'error' && t.message.includes('have not loaded yet'))).toBe(true));
      expect(saveMock).not.toHaveBeenCalled();
      expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export')).toBe(false);
      // Control: clearing the vetoes re-enables and exports.
      await seedReady({ albumsLoadFailed: false, presetsLoadFailed: false });
      expect(btn().disabled).toBe(false);
      await act(async () => { fireEvent.click(btn()); });
      expect(saveMock).toHaveBeenCalledTimes(1);
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'success' && t.message === 'Playlists saved to a file')).toBe(true));
    } finally {
      await act(async () => { setPlaylistsBusy({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false }); });
    }
  });

  it('round-44 #94: export trimmed-collision refusal — preset property keys colliding after Rust trim refuse beside the other refusals (NEL collides, FEFF does not)', async () => {
    render(<PlaylistsView />);
    const btn = () => screen.getByRole('button', { name: /Save playlists to a file/ }) as HTMLButtonElement;
    const withWorkshopItem = { ...playlist, items: [{ kind: 'photo_api_draw' }, { kind: 'workshop', wallpaperId: 'workshop:1' }] };
    const runLeg = async (properties: Record<string, unknown>) => {
      invokeMock.mockClear();
      saveMock.mockClear();
      await act(async () => {
        useFeedback.setState({ toasts: [] });
        useAppStore.setState({
          playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
          loadFailed: false, albumsLoadFailed: false, presetsLoadFailed: false,
          playlists: [withWorkshopItem as never],
          presetsByWallpaper: { 'workshop:1': [{ presetId: 'collide-44', wallpaperId: 'workshop:1', name: 'Collide44', properties, adjustments: {} } as never] },
          savedAlbums: [],
        } as never);
      });
      await act(async () => { fireEvent.click(btn()); });
    };
    // 'rain' + ' rain ' collide after trimming: the restore would
    // collapse them last-wins, so the export refuses up front.
    await runLeg({ rain: 1, ' rain ': 2 });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
      t.tone === 'error' && t.message.includes('collide after trimming') && t.message.includes('“rain”') && t.message.includes('Collide44'))).toBe(true));
    expect(saveMock).not.toHaveBeenCalled();
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export')).toBe(false);
    expect(btn().disabled).toBe(false); // live for a retry after fixing
    // NEL-padded twin: U+0085 IS Rust whitespace — collides too (a JS
    // trim mirror keeps NEL and would export the lossy file).
    await runLeg({ rain: 1, '\u0085rain': 2 });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
      t.tone === 'error' && t.message.includes('collide after trimming'))).toBe(true));
    expect(saveMock).not.toHaveBeenCalled();
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export')).toBe(false);
    // FEFF twin: U+FEFF is NOT Rust whitespace — '\ufeffrain' stays a
    // DISTINCT key on restore, so the export proceeds with both.
    await runLeg({ rain: 1, '\ufeffrain': 2 });
    expect(saveMock).toHaveBeenCalledTimes(1);
    const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'playlist_export');
    expect(call).toBeTruthy();
    const exported = JSON.parse((call![1] as { contents: string }).contents);
    expect(Object.keys(exported.presets[0].properties).sort()).toEqual(['rain', '\ufeffrain']);
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
      t.tone === 'success' && t.message === 'Playlists saved to a file')).toBe(true));
  });

  it('round-44 #94: same-tick data-slice swap export — slices replaced between render and click (same batch) export the LIVE B slices, not the rendered A snapshot', async () => {
    const playlistA = { ...playlist, playlistId: 'pl-a44', name: 'Alpha44', items: [{ kind: 'photo_api_draw' }, { kind: 'workshop', wallpaperId: 'workshop:1' }] };
    const playlistB = { ...playlist, playlistId: 'pl-b44', name: 'Bravo44', items: [{ kind: 'photo_api_draw' }, { kind: 'workshop', wallpaperId: 'workshop:1' }] };
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      loadFailed: false, albumsLoadFailed: false, presetsLoadFailed: false,
      playlists: [playlistA as never],
      presetsByWallpaper: { 'workshop:1': [{ presetId: 'preset-a44', wallpaperId: 'workshop:1', name: 'PresetA44', properties: { rain: 1 }, adjustments: {} } as never] },
      savedAlbums: [{ albumSlug: 'album-a44', displayName: 'Album A44', albumUrl: '', isEnabled: true, addedAt: 0 } as never],
    });
    render(<PlaylistsView />);
    const btn = screen.getByRole('button', { name: /Save playlists to a file/ }) as HTMLButtonElement;
    expect(btn.disabled).toBe(false);
    // A render → setState B → click, all in ONE batch: the handler's
    // live getState() reads must see B. A render-closure snapshot
    // would export A behind the success toast.
    await act(async () => {
      useAppStore.setState({
        playlists: [playlistB as never],
        presetsByWallpaper: { 'workshop:1': [{ presetId: 'preset-b44', wallpaperId: 'workshop:1', name: 'PresetB44', properties: { rain: 2 }, adjustments: {} } as never] },
        savedAlbums: [{ albumSlug: 'album-b44', displayName: 'Album B44', albumUrl: '', isEnabled: true, addedAt: 1 } as never],
      } as never);
      fireEvent.click(btn);
    });
    expect(saveMock).toHaveBeenCalledTimes(1);
    const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'playlist_export');
    expect(call).toBeTruthy();
    const exported = JSON.parse((call![1] as { contents: string }).contents);
    expect(exported.playlists.map((p: { playlistId: string }) => p.playlistId)).toEqual(['pl-b44']);
    expect(exported.playlists[0].name).toBe('Bravo44');
    expect(exported.presets.map((p: { presetId: string }) => p.presetId)).toEqual(['preset-b44']);
    expect(exported.albumSlugs).toEqual(['album-b44']);
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
      t.tone === 'success' && t.message === 'Playlists saved to a file')).toBe(true));
  });

  it('round-42 #94: invalid preset on an UNREFERENCED wallpaper does NOT block export (excluded before validity; referenced set exports clean)', async () => {
    const referenced = { presetId: 'keep-42', wallpaperId: 'workshop:1', name: 'Night42', properties: { rain: 1 }, adjustments: {} };
    const invalidUnreferenced = { presetId: 'bad-unref42', wallpaperId: 'workshop:2', name: '', properties: {}, adjustments: {} };
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [{ ...playlist, items: [{ kind: 'photo_api_draw' }, { kind: 'workshop', wallpaperId: 'workshop:1' }] } as never],
      presetsByWallpaper: {
        'workshop:1': [referenced as never],
        'workshop:2': [invalidUnreferenced as never],
      },
      savedAlbums: [],
    });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    // Negative leg: validity is checked over the REFERENCED export set
    // only — the invalid workshop:2 preset never enters it, so the
    // export proceeds and the file carries just the referenced preset.
    expect(saveMock).toHaveBeenCalledTimes(1);
    const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'playlist_export');
    expect(call).toBeTruthy();
    const exported = JSON.parse((call![1] as { contents: string }).contents);
    expect(exported.presets).toEqual([referenced]);
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
      t.tone === 'success' && t.message === 'Playlists saved to a file')).toBe(true));
    expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(false);
  });

  it('round-43 #94: export trimmed-collision dup — padded and bare spellings of one slug canonicalize together and refuse (named, no dialog, no write)', async () => {
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [playlist as never],
      presetsByWallpaper: {},
      savedAlbums: [
        { albumSlug: '  cape-horn-11-7  ', displayName: 'Padded Cape', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
        { albumSlug: 'cape-horn-11-7', displayName: 'Bare Cape', albumUrl: '', isEnabled: true, addedAt: 1 } as never,
      ],
    });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
    const messages = useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message);
    expect(messages).toHaveLength(1);
    expect(messages[0]).toContain('Duplicate album slug “cape-horn-11-7”');
    expect(messages[0]).toContain('album entry #2 “Bare Cape”');
    expect(saveMock).not.toHaveBeenCalled();
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export')).toBe(false);
  });

  it('round-43 #94: export canonical-slug dup — bare and URL/case spellings of one slug refuse as duplicates', async () => {
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [playlist as never],
      presetsByWallpaper: {},
      savedAlbums: [
        { albumSlug: 'cape-horn-11-7', displayName: 'Bare Cape', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
        { albumSlug: 'https://iantruongphotography.com/album/Cape-Horn-11-7/', displayName: 'URL Cape', albumUrl: '', isEnabled: true, addedAt: 1 } as never,
      ],
    });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
    const messages = useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message);
    expect(messages).toHaveLength(1);
    expect(messages[0]).toContain('Duplicate album slug “cape-horn-11-7”');
    expect(messages[0]).toContain('album entry #2 “URL Cape”');
    expect(messages[0]).toContain('would be deduped');
    expect(saveMock).not.toHaveBeenCalled();
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export')).toBe(false);
    expect((screen.getByRole('button', { name: /Save playlists to a file/ }) as HTMLButtonElement).disabled).toBe(false);
  });

  it('round-43 #94: deletingPlaylist seed vetoes export silently (same-tick), then releases', async () => {
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [playlist as never], presetsByWallpaper: {}, savedAlbums: [],
    });
    render(<PlaylistsView />);
    const btn = () => screen.getByRole('button', { name: /Save playlists to a file/ }) as HTMLButtonElement;
    expect(btn().disabled).toBe(false);
    try {
      // Same-tick seed + click: the handler's live anyPlaylistsBusy()
      // recheck (deletingPlaylist disjunct) refuses SILENTLY.
      await act(async () => {
        setPlaylistsBusy({ deletingPlaylist: true });
        fireEvent.click(btn());
      });
      await act(async () => {});
      expect(useFeedback.getState().toasts).toEqual([]);
      expect(saveMock).not.toHaveBeenCalled();
      expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export')).toBe(false);
      expect(btn().disabled).toBe(true); // rendered gate agrees once flushed
    } finally {
      await act(async () => { setPlaylistsBusy({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false }); });
    }
    expect(btn().disabled).toBe(false);
  });

  it('round-43 #94: export shared-registry CLAIM during flight — importingPlaylists held while the dialog is gated, released on settle', async () => {
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [playlist as never], presetsByWallpaper: {}, savedAlbums: [],
    });
    let releaseSave!: (path: string) => void;
    saveMock.mockImplementationOnce(() => new Promise<string>((resolve) => { releaseSave = resolve; }));
    render(<PlaylistsView />);
    expect(getPlaylistsBusyState()).toEqual({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    await waitFor(() => expect(saveMock).toHaveBeenCalledTimes(1));
    // Mid-flight (dialog gated): the export holds the SHARED registry
    // claim, so preset saves/other surfaces see busy-by-others.
    expect(getPlaylistsBusyState()).toEqual({ savingDraft: false, importingPlaylists: true, deletingPlaylist: false });
    await act(async () => { releaseSave('/tmp/playlists.json'); });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'success' && t.message === 'Playlists saved to a file')).toBe(true));
    // Released on settle — including the claim this export made itself.
    expect(getPlaylistsBusyState()).toEqual({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false });
  });

  it('round-45 #94: dup-export TAIL leg — 7 distinct duplicate playlist ids show the first 5 labels + "+2 more" tail, pronoun them', async () => {
    const dups = Array.from({ length: 7 }, (_, i) => ([
      { playlistId: `dup-tail-${i + 1}`, name: `Tail${i + 1}`, mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] } as never,
      { playlistId: `dup-tail-${i + 1}`, name: `Tail${i + 1}`, mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] } as never,
    ])).flat();
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: dups, presetsByWallpaper: {}, savedAlbums: [],
    });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
    const messages = useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message);
    expect(messages).toHaveLength(1);
    expect(messages[0]).toContain('Duplicate playlist ids');
    expect(messages[0]).toContain('“Tail1” (dup-tail-1)');
    expect(messages[0]).toContain('“Tail5” (dup-tail-5)');
    expect(messages[0]).not.toContain('“Tail6”');
    expect(messages[0]).toContain('+2 more');
    expect(messages[0]).toContain('Remove or rename them first');
    expect(saveMock).not.toHaveBeenCalled();
  });

  it('round-45 #94: dup-export pronoun/tail OCCURRENCE legs — 3 same-id playlists: ONE deduped label, NO tail, pronoun them (2 occurrences); exactly-2 twin: pronoun it', async () => {
    const triple = { playlistId: 'dup-same-45', name: 'Same45', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] } as never;
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [triple, triple, triple], presetsByWallpaper: {}, savedAlbums: [],
    });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
    let messages = useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message);
    expect(messages).toHaveLength(1);
    // One deduped label, no "+N more" tail over raw occurrences…
    expect(messages[0]).toContain('“Same45” (dup-same-45)');
    expect(messages[0]).not.toContain('more');
    // …but TWO duplicate occurrences, so the pronoun is THEM (a
    // labels-length-counting mutant reads 'it' here).
    expect(messages[0]).toContain('Remove or rename them first');
    expect(saveMock).not.toHaveBeenCalled();
    cleanup();
    useFeedback.setState({ toasts: [], confirm: null, confirmQueue: [] });
    // Singular twin: exactly one duplicate occurrence -> 'it'.
    saveMock.mockClear();
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [triple, triple], presetsByWallpaper: {}, savedAlbums: [],
    });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
    messages = useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message);
    expect(messages).toHaveLength(1);
    expect(messages[0]).toContain('Remove or rename it first');
    expect(messages[0]).not.toContain('more');
    expect(saveMock).not.toHaveBeenCalled();
  });

  it('round-45 #94: dup-export preset pronoun/tail twin — 3 same-name presets (one wallpaper): one label, no tail, "Rename them first"', async () => {
    const dupPreset = (id: string) => ({ presetId: id, wallpaperId: 'workshop:1', name: 'DupPreset45', properties: {}, adjustments: {} } as never);
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [{ playlistId: 'pl-dup45', name: 'Ref45', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'workshop', wallpaperId: 'workshop:1' }] } as never],
      presetsByWallpaper: { 'workshop:1': [dupPreset('pd1'), dupPreset('pd2'), dupPreset('pd3')] },
      savedAlbums: [],
    });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
    const messages = useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message);
    expect(messages).toHaveLength(1);
    expect(messages[0]).toContain('Duplicate preset names');
    expect(messages[0]).toContain('“DupPreset45”');
    expect(messages[0]).not.toContain('more');
    expect(messages[0]).toContain('Rename them first');
    expect(saveMock).not.toHaveBeenCalled();
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export')).toBe(false);
  });

  it('round-46 #94: save-DIALOG rejection — dialog throws: error toast surfaces, exporting flag + shared claim release, no backend write, retry succeeds', async () => {
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [playlist as never], presetsByWallpaper: {}, savedAlbums: [],
    });
    // Gate the dialog so the in-flight exporting state is observable,
    // then REJECT it (a throwing save dialog, not a cancel-null).
    let rejectSave!: (err: Error) => void;
    const saveGate = new Promise<string>((_resolve, reject) => { rejectSave = reject; });
    saveMock.mockImplementationOnce(() => saveGate);
    render(<PlaylistsView />);
    const exportBtn = () => screen.getByRole('button', { name: /Save playlists to a file/ }) as HTMLButtonElement;
    await act(async () => { fireEvent.click(exportBtn()); });
    await waitFor(() => expect(saveMock).toHaveBeenCalledTimes(1));
    // Mid-flight: exporting flag held (button disabled + aria-busy) and
    // the shared importingPlaylists claim registered.
    expect(exportBtn().disabled).toBe(true);
    expect(exportBtn().getAttribute('aria-busy')).toBe('true');
    expect(getPlaylistsBusyState()).toEqual({ savingDraft: false, importingPlaylists: true, deletingPlaylist: false });
    await act(async () => { rejectSave(new Error('dialog exploded46')); });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
    expect(useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message))
      .toEqual(['Could not save the playlists: dialog exploded46']);
    // Finally releases BOTH flags — a stuck exporting flag would keep
    // the button disabled forever, a stuck claim would wedge every
    // other playlist surface.
    await vi.waitFor(() => expect(exportBtn().disabled).toBe(false));
    expect(exportBtn().getAttribute('aria-busy')).not.toBe('true');
    expect(getPlaylistsBusyState()).toEqual({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false });
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export')).toBe(false);
    // Retry with a healthy dialog exports cleanly.
    await act(async () => { fireEvent.click(exportBtn()); });
    await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'success' && t.message === 'Playlists saved to a file')).toBe(true));
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'playlist_export')).toHaveLength(1);
    expect(getPlaylistsBusyState()).toEqual({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false });
  });
});

describe('round-48 #94 round11 legs', () => {
  const presetP1 = { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never;

  it('settle-away KEYBOARD legs (ArrowLeft/ArrowRight/Spacebar): outside listed keys during the disabled window cancel the reclaim; an unlisted outside key does not', async () => {
    useAppStore.setState({ presetsByWallpaper: { 'workshop:1': [presetP1] } });
    invokeMock.mockImplementation(async () => null);
    render(<PresetBar wallpaperId="workshop:1" />);
    const nameInput = () => screen.getByLabelText('Preset name') as HTMLInputElement;
    const strandFocusToBodyInsideBar = () => {
      const bar = document.querySelector('.preset-bar')!;
      const temp = document.createElement('button');
      temp.type = 'button';
      temp.textContent = 'tmp48';
      bar.appendChild(temp);
      temp.focus();
      temp.blur();
      temp.remove();
    };
    const runCycle = async (label: string, fire: () => void, shouldReclaim: boolean) => {
      await act(async () => { nameInput().focus(); });
      expect(document.activeElement, label).toBe(nameInput());
      await act(async () => { setPlaylistsBusy({ savingDraft: true }); });
      expect(nameInput().disabled, label).toBe(true);
      await act(async () => { fire(); });
      strandFocusToBodyInsideBar();
      expect(document.activeElement, label).toBe(document.body);
      await act(async () => { setPlaylistsBusy({ savingDraft: false }); });
      await act(async () => {});
      if (shouldReclaim) {
        await waitFor(() => expect(document.activeElement).toBe(nameInput()), undefined);
        expect(document.activeElement, `${label}: reclaimed`).toBe(nameInput());
      } else {
        expect(document.activeElement, `${label}: no reclaim`).toBe(document.body);
        expect(document.activeElement, `${label}: not name`).not.toBe(nameInput());
      }
    };
    try {
      // The keys the round-46 leg did not enumerate: horizontal
      // arrows and the legacy Spacebar key name are in the prod
      // away-key list exactly like ArrowUp/Down/Page/Home/End/' '.
      for (const key of ['ArrowLeft', 'ArrowRight', 'Spacebar']) {
        await runCycle(key, () => { fireEvent.keyDown(document.body, { key }); }, false);
      }
      // Negative control: an unlisted outside key does not cancel.
      await runCycle('unlisted-x48', () => { fireEvent.keyDown(document.body, { key: 'x' }); }, true);
    } finally {
      await act(async () => { setPlaylistsBusy({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false }); });
    }
  });

  it('settle preset-PRIMARY leg — focus held by the preset TRIGGER is handed back to the trigger on settle (not the name fallback)', async () => {
    useAppStore.setState({ presetsByWallpaper: { 'workshop:1': [presetP1] } });
    invokeMock.mockImplementation(async () => null);
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' }) as HTMLButtonElement;
    const nameInput = () => screen.getByLabelText('Preset name') as HTMLInputElement;
    try {
      await act(async () => { combo().focus(); });
      expect(document.activeElement).toBe(combo());
      await act(async () => { setPlaylistsBusy({ savingDraft: true }); });
      expect(combo().disabled).toBe(true);
      // Replay the real-browser focus drop (jsdom keeps focus on
      // the now-disabled trigger, and blur() on a disabled element
      // is a no-op there — temporarily un-disable to blur, exactly
      // like the gpuPicker settle leg): blur to <body> with no away
      // gesture, so only the settle reclaim can restore it.
      await act(async () => {
        combo().removeAttribute('disabled');
        combo().blur();
        combo().setAttribute('disabled', '');
      });
      expect(document.activeElement).toBe(document.body);
      await act(async () => { setPlaylistsBusy({ savingDraft: false }); });
      await waitFor(() => expect(document.activeElement).toBe(combo()));
      expect(document.activeElement).not.toBe(nameInput());
    } finally {
      await act(async () => { setPlaylistsBusy({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false }); });
    }
  });

  it('PresetBar onSave live-list isolating leg — a saved preset DELETED from the live list during its gated save is neither selected nor recorded as the rollback target (success msg still shown); the still-live twin selects + records', async () => {
    const savedPreset = { presetId: 'p-saved48', wallpaperId: 'workshop:1', name: 'Saved48', properties: {}, adjustments: {} } as never;
    const appliedIds: string[] = [];
    let releaseSave!: () => void;
    const saveGate = new Promise<void>((resolve) => { releaseSave = resolve; });
    const gatedSave = vi.fn(async () => { await saveGate; return savedPreset; });
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [presetP1] },
      savePreset: gatedSave as never,
    });
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        appliedIds.push(presetId);
        if (presetId === 'p1') throw new Error('night gone onSave48');
        return null;
      }
      return null;
    });
    const view = render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    const nameInput = () => screen.getByLabelText('Preset name') as HTMLInputElement;
    try {
      fireEvent.change(nameInput(), { target: { value: 'Saved48' } });
      await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
      await waitFor(() => expect(gatedSave).toHaveBeenCalledTimes(1));
      // Wholesale replacement during the flight: the saved preset
      // is NOT in the live list when the save resolves.
      await act(async () => {
        useAppStore.setState({ presetsByWallpaper: { 'workshop:1': [presetP1] } });
      });
      await act(async () => { releaseSave(); });
      await act(async () => {});
      // Success is still reported…
      await waitFor(() => expect(screen.getByText('Saved "Saved48"')).toBeTruthy());
      // …but the selection was NOT set to the deleted preset…
      expect(combo().textContent).toContain('Choose a preset');
      expect(combo().textContent).not.toContain('Preset: Saved48');
      // …and it was not recorded as the applied rollback target:
      // the next failure (Night) rolls back to the placeholder,
      // not to the phantom saved id.
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Night/ })); });
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'error' && t.message.includes('night gone onSave48'))).toBe(true));
      await waitFor(() => expect(combo().textContent).toContain('Choose a preset'));
      expect(combo().textContent).not.toContain('Preset: Saved48');
      expect(appliedIds).toEqual(['p1']);
    } finally {
      releaseSave();
      view.unmount();
    }
    // Still-live twin: the saved preset IS in the live list at
    // success and the selection was untouched — it gets selected
    // (and recorded: a later Night failure rolls back TO it).
    {
      let releaseSave2!: () => void;
      const saveGate2 = new Promise<void>((resolve) => { releaseSave2 = resolve; });
      const saved2 = { presetId: 'p-saved48b', wallpaperId: 'workshop:1', name: 'Saved48B', properties: {}, adjustments: {} } as never;
      const gatedSave2 = vi.fn(async () => { await saveGate2; return saved2; });
      appliedIds.length = 0;
      useAppStore.setState({
        presetsByWallpaper: { 'workshop:1': [presetP1] },
        savePreset: gatedSave2 as never,
      });
      const view2 = render(<PresetBar wallpaperId="workshop:1" />);
      try {
        fireEvent.change(nameInput(), { target: { value: 'Saved48B' } });
        await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
        await waitFor(() => expect(gatedSave2).toHaveBeenCalledTimes(1));
        await act(async () => {
          useAppStore.setState({ presetsByWallpaper: { 'workshop:1': [presetP1, saved2] } });
        });
        await act(async () => { releaseSave2(); });
        await waitFor(() => expect(combo().textContent).toContain('Preset: Saved48B'));
        // Recorded as applied target: a failing Night pick rolls
        // back TO Saved48B, not to the placeholder.
        fireEvent.click(combo());
        await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Night/ })); });
        await waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
          t.tone === 'error' && t.message.includes('night gone onSave48'))).toBe(true));
        await waitFor(() => expect(combo().textContent).toContain('Preset: Saved48B'));
        expect(appliedIds).toEqual(['p1']);
      } finally {
        releaseSave2();
        view2.unmount();
      }
    }
  });

  it('PresetBar malformed seeds leg — null/primitive/wrong-typed/empty-id/throwing entries are skipped (only the valid preset is offered and applies); a null/non-object map and a non-array list degrade to the placeholder', async () => {
    const throwingEntry: Record<string, unknown> = { name: 'Throwing48' };
    Object.defineProperty(throwingEntry, 'presetId', {
      configurable: true, enumerable: true,
      get() { throw new Error('presetId getter exploded48'); },
    });
    const good = { presetId: 'good48', wallpaperId: 'workshop:1', name: 'Good48', properties: {}, adjustments: {} } as never;
    useAppStore.setState({
      presetsByWallpaper: {
        'workshop:1': [
          null, 42, 'string-entry',
          { presetId: 42, name: 'Numeric Id48' },
          { presetId: '', name: 'Empty Id48' },
          { presetId: 'noname48' },
          { presetId: 'badname48', name: 42 },
          throwingEntry,
          good,
        ] as never,
      },
    });
    invokeMock.mockImplementation(async () => null);
    const view = render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    try {
      fireEvent.click(combo());
      const options = screen.getAllByRole('option').map((o) => o.textContent);
      expect(options).toEqual(['Choose a preset', 'Preset: Good48']);
      await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Preset: Good48' })); });
      await waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'wallpaper_apply_preset')).toBe(true));
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'wallpaper_apply_preset')).toEqual([
        ['wallpaper_apply_preset', { wallpaperId: 'workshop:1', presetId: 'good48' }],
      ]);
    } finally {
      view.unmount();
    }
    // Whole-map / whole-list malformed seeds degrade to placeholder.
    for (const seed of [null, 'not-a-map', [presetP1]] as const) {
      useAppStore.setState({ presetsByWallpaper: seed as never });
      const v = render(<PresetBar wallpaperId="workshop:1" />);
      try {
        fireEvent.click(screen.getByRole('combobox', { name: 'Preset' }));
        expect(screen.getAllByRole('option').map((o) => o.textContent)).toEqual(['Choose a preset']);
      } finally {
        v.unmount();
      }
    }
    useAppStore.setState({ presetsByWallpaper: { 'workshop:1': { 0: good } as never } });
    const v2 = render(<PresetBar wallpaperId="workshop:1" />);
    try {
      fireEvent.click(screen.getByRole('combobox', { name: 'Preset' }));
      expect(screen.getAllByRole('option').map((o) => o.textContent)).toEqual(['Choose a preset']);
    } finally {
      v2.unmount();
    }
  });

  it('export shape-guard legs — non-array playlists / non-object presets map / non-array albums each refuse BEFORE dialog+write with the section-named error', async () => {
    const playlist = { playlistId: 'pl1', name: 'Mix', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] };
    const variants: Array<{ label: string; seed: Record<string, unknown>; needle: string }> = [
      {
        label: 'playlists non-array',
        seed: { playlists: { bogus: 'shape48' } },
        needle: 'The playlists list itself is invalid',
      },
      {
        label: 'presets map is an array',
        seed: { presetsByWallpaper: [] },
        needle: 'The presets list is invalid',
      },
      {
        label: 'presets map is null',
        seed: { presetsByWallpaper: null },
        needle: 'The presets list is invalid',
      },
      {
        label: 'albums non-array',
        seed: { savedAlbums: { bogus: 'shape48' } },
        needle: 'The albums list is invalid',
      },
    ];
    for (const { label, seed, needle } of variants) {
      cleanup();
      saveMock.mockClear();
      invokeMock.mockClear();
      useAppStore.setState({
        playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
        playlists: [playlist as never],
        presetsByWallpaper: {},
        savedAlbums: [],
        ...seed,
      } as never);
      useFeedback.setState({ toasts: [], confirm: null, confirmQueue: [] });
      render(<PlaylistsView />);
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
      await waitFor(() => expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(true));
      const messages = useFeedback.getState().toasts.filter((t) => t.tone === 'error').map((t) => t.message);
      expect(messages, label).toHaveLength(1);
      expect(messages[0], label).toContain('Could not save the playlists');
      expect(messages[0], label).toContain(needle);
      // Refused BEFORE the dialog and any backend write; button live.
      expect(saveMock, label).not.toHaveBeenCalled();
      expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export'), label).toBe(false);
      expect((screen.getByRole('button', { name: /Save playlists to a file/ }) as HTMLButtonElement).disabled, label).toBe(false);
    }
  });
});

describe('round-49 #94 round11 legs', () => {
  it('malformed savePreset RESULT legs (foreign store double): null/42/string/array/{}/non-string or blank id or name/throwing getters all keep the typed name + show the invalid-preset alert + leave selection untouched; per-read-varying id is single-read; good retry then lands', async () => {
    const night = { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} };
    useAppStore.setState({ presetsByWallpaper: { 'workshop:1': [night as never] } });
    const goodPreset = { presetId: 'p-new49', wallpaperId: 'workshop:1', name: 'Malformed49', properties: {}, adjustments: {} };
    let nextResult: unknown = null;
    const saveStub = vi.fn(async () => nextResult);
    useAppStore.setState({ savePreset: saveStub as never });
    render(<PresetBar wallpaperId="workshop:1" />);
    const nameInput = () => screen.getByLabelText('Preset name') as HTMLInputElement;
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    // Apply Night first so the rollback/selection baseline is non-trivial.
    fireEvent.click(combo());
    await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Night/ })); });
    await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
    const throwingField = (field: string) => {
      const rec: Record<string, unknown> = { presetId: 'p-throw49', wallpaperId: 'workshop:1', name: 'Throw49' };
      Object.defineProperty(rec, field, {
        configurable: true, enumerable: true,
        get() { throw new Error(`${field} getter exploded49`); },
      });
      return rec;
    };
    let varyReads = 0;
    const varyingId: Record<string, unknown> = { wallpaperId: 'workshop:1', name: 'Vary49' };
    Object.defineProperty(varyingId, 'presetId', {
      configurable: true, enumerable: true,
      get() {
        varyReads += 1;
        return varyReads === 1 ? 'p-new49' : 'p-evil49';
      },
    });
    const malformedResults: Array<{ label: string; result: unknown }> = [
      { label: 'null', result: null },
      { label: 'undefined', result: undefined },
      { label: 'number', result: 42 },
      { label: 'string', result: 'a-preset' },
      { label: 'array', result: ['p-x', 'X49'] },
      { label: 'empty object', result: {} },
      { label: 'numeric presetId', result: { presetId: 123, wallpaperId: 'workshop:1', name: 'X49' } },
      { label: 'blank presetId', result: { presetId: '   ', wallpaperId: 'workshop:1', name: 'X49' } },
      { label: 'numeric name', result: { presetId: 'p-x', wallpaperId: 'workshop:1', name: 42 } },
      { label: 'missing name', result: { presetId: 'p-x', wallpaperId: 'workshop:1' } },
      { label: 'throwing presetId getter', result: throwingField('presetId') },
      { label: 'throwing name getter', result: throwingField('name') },
    ];
    for (const { label, result } of malformedResults) {
      nextResult = result;
      saveStub.mockClear();
      fireEvent.change(nameInput(), { target: { value: 'Malformed49' } });
      await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
      await waitFor(() => expect(screen.getByRole('alert').textContent, label)
        .toBe('The returned preset was invalid, so the save was not trusted. Your preset name was kept — try again.'));
      expect(saveStub, label).toHaveBeenCalledTimes(1);
      expect(saveStub, label).toHaveBeenCalledWith('workshop:1', 'Malformed49');
      expect(nameInput().value, label).toBe('Malformed49'); // typed name KEPT for retry
      expect(combo().textContent, label).toContain('Preset: Night'); // selection untouched
      expect(screen.queryByRole('status'), label).toBeNull();
      // Save released: button live again for the next attempt.
      expect((screen.getByRole('button', { name: 'Save preset' }) as HTMLButtonElement).disabled, label).toBe(false);
    }
    // Per-read-varying presetId: read ONCE at the guard (first value
    // wins) — a second read would smuggle 'p-evil49' into the applied
    // target/selection. Both ids are LIVE (distinct names), so the
    // combo label discriminates which captured id was used.
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        night,
        { presetId: 'p-new49', wallpaperId: 'workshop:1', name: 'Captured49', properties: {}, adjustments: {} },
        { presetId: 'p-evil49', wallpaperId: 'workshop:1', name: 'Evil49', properties: {}, adjustments: {} },
      ] as never },
    });
    nextResult = varyingId;
    varyReads = 0;
    saveStub.mockClear();
    await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
    await waitFor(() => expect(screen.getByRole('status').textContent).toBe('Saved "Vary49"'));
    expect(varyReads).toBe(1);
    expect(combo().textContent).toContain('Preset: Captured49');
    expect(combo().textContent).not.toContain('Evil49');
    expect(nameInput().value).toBe('');
    // Good retry control: a well-formed result lands normally.
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [night, goodPreset] as never },
    });
    nextResult = goodPreset;
    saveStub.mockClear();
    fireEvent.change(nameInput(), { target: { value: 'Malformed49' } });
    await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
    await waitFor(() => expect(screen.getByRole('status').textContent).toBe('Saved "Malformed49"'));
    expect(saveStub).toHaveBeenCalledTimes(1);
    expect(combo().textContent).toContain('Preset: Malformed49');
    expect(nameInput().value).toBe('');
  });

  it('seq-form export leg: a seq-form playlist entry (seq items included) exports as canonical MAP form with its referenced preset included (never dropped, never refused)', async () => {
    const referenced = { presetId: 'keep-seq49', wallpaperId: 'workshop:1', name: 'SeqNight49', properties: { rain: 1 }, adjustments: {} };
    const unreferenced = { presetId: 'drop-seq49', wallpaperId: 'workshop:2', name: 'Other49', properties: {}, adjustments: {} };
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      // Serde seq form as a foreign store entry might carry it:
      // [id, name, mode, interval, items(seq), transition(seq)].
      playlists: [[
        'pl-seq49', ' Seq49 ', 'mixed', 120,
        [['workshop', ' workshop:1 '], ['photo_api_draw']],
        ['crossfade', 1.5],
      ] as never],
      presetsByWallpaper: { 'workshop:1': [referenced as never], 'workshop:2': [unreferenced as never] },
      savedAlbums: [
        { albumSlug: 'cape-horn-11-7', displayName: 'Cape Horn', albumUrl: '', isEnabled: true, addedAt: 0 } as never,
      ],
    });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    expect(saveMock).toHaveBeenCalledTimes(1);
    const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'playlist_export');
    expect(call).toBeTruthy();
    const exported = JSON.parse((call![1] as { contents: string }).contents);
    // Canonical map-form file: trimmed id/name, map items, map transition.
    expect(exported.playlists).toEqual([{
      playlistId: 'pl-seq49', name: 'Seq49', mode: 'mixed', intervalSeconds: 120,
      items: [{ kind: 'workshop', wallpaperId: 'workshop:1' }, { kind: 'photo_api_draw' }],
      transition: { type: 'crossfade', durationSeconds: 1.5 },
    }]);
    // The seq item's workshop id references workshop:1's preset (a raw
    // `.kind` read would miss it and silently drop the preset).
    expect(exported.presets).toEqual([referenced]);
    expect(exported.albumSlugs).toEqual(['cape-horn-11-7']);
    await waitFor(() => expect(useFeedback.getState().toasts).toEqual(
      expect.arrayContaining([expect.objectContaining({ tone: 'success', message: 'Playlists saved to a file' })]),
    ));
  });

  it('PresetBar busy-bail LIST-REPLACEMENT twin: queued Day pick behind gated Night; the list is wholesale-replaced deleting Day AND busy seeded — bail does not resurrect the deleted selection (stays placeholder, no Day invoke, no toast), then a fresh Night pick applies', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
        { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
      ] },
    });
    const appliedIds: string[] = [];
    let releaseA!: () => void;
    const gateA = new Promise<void>((resolve) => { releaseA = resolve; });
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') {
        const presetId = (args as { presetId: string }).presetId;
        appliedIds.push(presetId);
        if (presetId === 'p1') await gateA;
      }
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    try {
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Night/ })); });
      await waitFor(() => expect(appliedIds).toEqual(['p1']));
      fireEvent.click(combo());
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Day/ })); });
      expect(combo().textContent).toContain('Preset: Day'); // queued selection
      // Wholesale replacement deletes Day (reconcile clears the
      // selection) while Day sits in the chain, THEN busy is seeded.
      await act(async () => {
        useAppStore.setState({
          presetsByWallpaper: { 'workshop:1': [
            { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} } as never,
          ] },
        });
      });
      expect(combo().textContent).toContain('Choose a preset'); // reconciled clear
      await act(async () => { setPlaylistsBusy({ importingPlaylists: true }); });
      await act(async () => { releaseA(); });
      await act(async () => {});
      await act(async () => {});
      // Day's post-chain turn: busy bail, but selectedRef no longer
      // equals Day (reconcile cleared it) so NO rollbackSelection —
      // the selection stays at the placeholder (NOT rolled back to
      // Night as in the non-replacement twin), no Day invoke, no toast.
      expect(appliedIds).toEqual(['p1']);
      expect(combo().textContent).toContain('Choose a preset');
      expect(combo().textContent).not.toContain('Day');
      expect(useFeedback.getState().toasts).toEqual([]);
    } finally {
      await act(async () => { setPlaylistsBusy({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false }); });
    }
    // Released: a fresh Night pick applies clean.
    fireEvent.click(combo());
    await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Night/ })); });
    await waitFor(() => expect(combo().textContent).toContain('Preset: Night'));
    expect(appliedIds).toEqual(['p1', 'p1']);
  });

  it('onSave double-submit (flushed): a second form submit while the first save is gated is refused by the saving guard — exactly one save invoke; after settle a fresh submit saves again', async () => {
    useAppStore.setState({ presetsByWallpaper: { 'workshop:1': [] } });
    let releaseSave!: (preset: unknown) => void;
    const saveGate = new Promise<unknown>((resolve) => { releaseSave = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'wallpaper_save_preset') return saveGate;
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const nameInput = () => screen.getByLabelText('Preset name') as HTMLInputElement;
    fireEvent.change(nameInput(), { target: { value: 'Double49' } });
    await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
    await waitFor(() => expect((screen.getByRole('button', { name: 'Save preset' }) as HTMLButtonElement).disabled).toBe(true));
    await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
    await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'wallpaper_save_preset')).toHaveLength(1);
    await act(async () => {
      releaseSave({ presetId: 'p-double49', wallpaperId: 'workshop:1', name: 'Double49', properties: {}, adjustments: {} });
    });
    await waitFor(() => expect(screen.getByRole('status').textContent).toBe('Saved "Double49"'));
    expect(nameInput().value).toBe('');
    // Fresh submit after settle saves again (no wedged saving flag).
    fireEvent.change(nameInput(), { target: { value: 'Double49' } });
    await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
    await waitFor(() => expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'wallpaper_save_preset')).toHaveLength(2));
  });

  it('onSave double-submit SAME-TICK: two submits dispatched in one task (before any re-render) still produce exactly one save invoke (the claim is registered synchronously at the first submit)', async () => {
    useAppStore.setState({ presetsByWallpaper: { 'workshop:1': [] } });
    let releaseSave!: (preset: unknown) => void;
    const saveGate = new Promise<unknown>((resolve) => { releaseSave = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'wallpaper_save_preset') return saveGate;
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const nameInput = () => screen.getByLabelText('Preset name') as HTMLInputElement;
    fireEvent.change(nameInput(), { target: { value: 'SameTick49' } });
    const form = nameInput().closest('form')!;
    // Both submits in ONE act/task: the second handler runs before the
    // first submit's `saving` state re-render — only a synchronous
    // guard (the busy claim registered at submit entry) can refuse it.
    await act(async () => {
      fireEvent.submit(form);
      fireEvent.submit(form);
    });
    await act(async () => {});
    try {
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'wallpaper_save_preset')).toHaveLength(1);
    } finally {
      // Always release the gate (even when the count assert fails) so
      // this bar's busy claim cannot strand into later tests.
      await act(async () => {
        releaseSave({ presetId: 'p-sametick49', wallpaperId: 'workshop:1', name: 'SameTick49', properties: {}, adjustments: {} });
      });
      await act(async () => {});
    }
    await waitFor(() => expect(screen.getByRole('status').textContent).toBe('Saved "SameTick49"'));
  });

  it('settle save-PRIMARY refocus: focus held by the SAVE button through a gated save (name touched mid-flight so Save stays enabled at settle) — settle hands focus back to the SAVE button itself, not the name fallback', async () => {
    useAppStore.setState({ presetsByWallpaper: { 'workshop:1': [] } });
    let releaseSave!: (preset: unknown) => void;
    const saveGate = new Promise<unknown>((resolve) => { releaseSave = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'wallpaper_save_preset') return saveGate;
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const nameInput = () => screen.getByLabelText('Preset name') as HTMLInputElement;
    const saveBtn = () => screen.getByRole('button', { name: 'Save preset' }) as HTMLButtonElement;
    const strandFocusToBodyInsideBar = () => {
      const bar = document.querySelector('.preset-bar')!;
      const temp = document.createElement('button');
      temp.type = 'button';
      temp.textContent = 'tmp49';
      bar.appendChild(temp);
      temp.focus();
      temp.blur();
      temp.remove();
    };
    fireEvent.change(nameInput(), { target: { value: 'Primary49' } });
    await act(async () => { saveBtn().focus(); });
    expect(document.activeElement).toBe(saveBtn());
    await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
    expect(saveBtn().disabled).toBe(true); // disabled mid-save (focus would drop in a real browser)
    // Touch the name mid-flight (the input is disabled, but a queued
    // edit landing here means the name is NOT cleared at settle, so
    // the Save button is ENABLED again when the settle refocus runs).
    await act(async () => { fireEvent.change(nameInput(), { target: { value: 'Primary49 touched' } }); });
    await act(async () => { strandFocusToBodyInsideBar(); });
    expect(document.activeElement).toBe(document.body);
    await act(async () => {
      releaseSave({ presetId: 'p-primary49', wallpaperId: 'workshop:1', name: 'Primary49', properties: {}, adjustments: {} });
    });
    await waitFor(() => expect(screen.getByRole('status').textContent).toBe('Saved "Primary49"'));
    expect(saveBtn().disabled).toBe(false); // touched name kept => Save enabled at settle
    await waitFor(() => expect(document.activeElement).toBe(saveBtn()));
    expect(document.activeElement).not.toBe(nameInput());
  });
});

describe('round-50 #94 export canonical numeric equivalence + sparse holes', () => {
  const validAlbum = { albumSlug: 'cape-horn-11-7', displayName: 'Cape Horn', albumUrl: '', isEnabled: true, addedAt: 0 };
  const seedExport = (playlists: unknown, presetsByWallpaper: Record<string, unknown>, savedAlbums: unknown = [validAlbum]) => {
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: playlists as never,
      presetsByWallpaper: presetsByWallpaper as never,
      savedAlbums: savedAlbums as never,
    });
  };
  const runExport = async () => {
    invokeMock.mockClear();
    saveMock.mockClear();
    useFeedback.setState({ toasts: [] });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    cleanup();
    const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'playlist_export');
    return call ? JSON.parse((call[1] as { contents: string }).contents) : null;
  };
  const playlistWith = (itemId: string) => ({
    playlistId: 'pl-canon94', name: 'Canon94', mode: 'mixed', intervalSeconds: 60,
    items: [{ kind: 'workshop', wallpaperId: itemId }],
  });
  const preset = (presetId: string, wallpaperId: string) => ({
    presetId, wallpaperId, name: `P-${presetId}`, properties: {}, adjustments: {},
  });

  it('canonical numeric equivalence (workshop:001 ≡ 001 ≡ workshop:1): preset SELECTION matches across key/field/item spellings in both directions, non-equivalent ids excluded, and the exported item keeps its trimmed original spelling', async () => {
    // Phase A — item workshop:001 references the preset filed under the
    // canonical key workshop:1 (field also canonical).
    seedExport([playlistWith('workshop:001')], { 'workshop:1': [preset('pa94', 'workshop:1')], 'workshop:2': [preset('px94', 'workshop:2')] });
    const a = await runExport();
    expect(a.presets.map((p: { presetId: string }) => p.presetId)).toEqual(['pa94']);
    expect(a.playlists[0].items).toEqual([{ kind: 'workshop', wallpaperId: 'workshop:001' }]);
    // Phase B — bare item 001 references a preset whose FIELD is 001
    // under an unrelated map key (field-canon union path).
    seedExport([playlistWith('001')], { 'workshop:unrelated94': [preset('pb94', '001')] });
    const b = await runExport();
    expect(b.presets.map((p: { presetId: string }) => p.presetId)).toEqual(['pb94']);
    // Phase C — canonical item references a preset filed under the
    // zero-padded KEY 0001 whose field names a different wallpaper
    // (key-canon union path).
    seedExport([playlistWith('workshop:1')], { '0001': [preset('pc94', 'workshop:999')] });
    const c = await runExport();
    expect(c.presets.map((p: { presetId: string }) => p.presetId)).toEqual(['pc94']);
    // Phase D — no equivalent spelling anywhere: nothing exported.
    seedExport([playlistWith('workshop:001')], { 'workshop:2': [preset('pd94', 'workshop:2')] });
    const d = await runExport();
    expect(d.presets).toEqual([]);
  });

  it('sparse-hole export legs: a hole in playlists / in a referenced presets list / in savedAlbums each REFUSES the export (no dialog, no playlist_export invoke) naming the hole by its 1-based index — holes never vanish behind a lossy success file', async () => {
    // Playlists hole at index 1.
    const holeyPlaylists: unknown[] = [playlistWith('workshop:1')];
    holeyPlaylists.length = 2;
    seedExport(holeyPlaylists, {});
    const a = await runExport();
    expect(a).toBeNull();
    expect(saveMock).not.toHaveBeenCalled();
    expect(useFeedback.getState().toasts.some((t) => t.tone === 'error' && t.message.includes('could not be saved to a file that can be loaded back') && t.message.includes('#2'))).toBe(true);
    // Referenced presets-list hole at index 1 (key matches workshop:1).
    const holeyPresets: unknown[] = [preset('ph94', 'workshop:1')];
    holeyPresets.length = 2;
    seedExport([playlistWith('workshop:1')], { 'workshop:1': holeyPresets });
    const b = await runExport();
    expect(b).toBeNull();
    expect(saveMock).not.toHaveBeenCalled();
    // Round-51 #94: EXACT label + message for the presets hole (index 1
    // in the exported presets list → "#2", singular preset wording).
    expect(useFeedback.getState().toasts.some((t) => t.tone === 'error'
      && t.message === 'Could not save the playlists: 1 preset could not be saved to a file that can be loaded back (“#2”): it is invalid. Fix or remove it first.')).toBe(true);
    // Saved-albums hole at index 1.
    const holeyAlbums: unknown[] = [validAlbum];
    holeyAlbums.length = 2;
    seedExport([playlistWith('workshop:1')], {}, holeyAlbums);
    const c = await runExport();
    expect(c).toBeNull();
    expect(saveMock).not.toHaveBeenCalled();
    expect(useFeedback.getState().toasts.some((t) => t.message.includes('Album entry #2') && t.message.includes('invalid'))).toBe(true);
  });

  it('round-56 #94 export dup-presetId refusal legs: two SELECTED presets sharing a presetId under DIFFERENT names (the same-name refusal cannot see them) refuse the export up front (no dialog, no playlist_export) naming the second preset + trimmed id; the padded-id twin (whitespace-differing ids, same trimmed id) refuses identically; a different-id control exports both', async () => {
    const named = (presetId: string, name: string) => ({
      presetId, wallpaperId: 'workshop:1', name, properties: {}, adjustments: {},
    });
    // Exact dup id, different names.
    seedExport([playlistWith('workshop:1')], {
      'workshop:1': [named('pdup56', 'First56'), named('pdup56', 'Second56')],
    });
    const a = await runExport();
    expect(a).toBeNull();
    expect(saveMock).not.toHaveBeenCalled();
    expect(useFeedback.getState().toasts.some((t) => t.tone === 'error'
      && t.message === 'Could not save the playlists: Duplicate preset ids could not be saved to a file that can be loaded back (“Second56” (pdup56)): presets with the same id would be deduped on load, losing one. Remove or rename it first.')).toBe(true);
    // Padded twin: ' pdup56 ' vs 'pdup56' — trimmed-id duplicate, same refusal.
    seedExport([playlistWith('workshop:1')], {
      'workshop:1': [named(' pdup56 ', 'First56'), named('pdup56', 'Second56')],
    });
    const b = await runExport();
    expect(b).toBeNull();
    expect(saveMock).not.toHaveBeenCalled();
    expect(useFeedback.getState().toasts.some((t) => t.tone === 'error'
      && t.message === 'Could not save the playlists: Duplicate preset ids could not be saved to a file that can be loaded back (“Second56” (pdup56)): presets with the same id would be deduped on load, losing one. Remove or rename it first.')).toBe(true);
    // Control: distinct ids + distinct names export both presets.
    seedExport([playlistWith('workshop:1')], {
      'workshop:1': [named('pdup56a', 'First56'), named('pdup56b', 'Second56')],
    });
    const c = await runExport();
    expect(c.presets.map((p: { presetId: string }) => p.presetId)).toEqual(['pdup56a', 'pdup56b']);
  });

  it('PresetBar whitespace OPTION leg: a padded presetId is a verbatim option value (apply receives it EXACTLY as padded) with a verbatim padded label; whitespace-only id/name presets are skipped as options', async () => {
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [
        { presetId: ' p-pad94 ', wallpaperId: 'workshop:1', name: ' Padded94 ', properties: {}, adjustments: {} } as never,
        { presetId: 'p2', wallpaperId: 'workshop:1', name: 'Day', properties: {}, adjustments: {} } as never,
        { presetId: '   ', wallpaperId: 'workshop:1', name: 'BlankId94', properties: {}, adjustments: {} } as never,
        { presetId: 'p9', wallpaperId: 'workshop:1', name: '   ', properties: {}, adjustments: {} } as never,
      ] },
    });
    const appliedIds: string[] = [];
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') appliedIds.push((args as { presetId: string }).presetId);
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    await act(async () => { fireEvent.click(combo()); });
    const options = await screen.findAllByRole('option');
    expect(options.map((o) => o.textContent)).toEqual([
      expect.stringContaining('Choose a preset'),
      'Preset:  Padded94 ',
      'Preset: Day',
    ]);
    expect(screen.queryByRole('option', { name: /BlankId94/ })).toBeNull();
    await act(async () => { fireEvent.click(options[1]); });
    await waitFor(() => expect(appliedIds).toEqual([' p-pad94 ']));
    await waitFor(() => expect(combo().textContent).toContain('Preset:  Padded94 '));
  });

  it('PresetBar whitespace SAVE leg: a padded typed name submits the TRIMMED presetName; a padded returned preset (id + name, trim-nonblank) is accepted with verbatim Saved message + verbatim selection', async () => {
    useAppStore.setState({ presetsByWallpaper: { 'workshop:1': [] } });
    const savedPreset = { presetId: ' p-new94 ', wallpaperId: 'workshop:1', name: ' Padded94Preset ', properties: {}, adjustments: {} };
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'wallpaper_save_preset') return savedPreset;
      return null;
    });
    render(<PresetBar wallpaperId="workshop:1" />);
    const nameInput = () => screen.getByLabelText('Preset name') as HTMLInputElement;
    const combo = () => screen.getByRole('combobox', { name: 'Preset' });
    fireEvent.change(nameInput(), { target: { value: '  Padded94Preset  ' } });
    await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'wallpaper_save_preset')).toEqual([
      ['wallpaper_save_preset', { wallpaperId: 'workshop:1', presetName: 'Padded94Preset' }],
    ]);
    await waitFor(() => expect(screen.getByRole('status').textContent).toBe('Saved " Padded94Preset "'));
    await waitFor(() => expect(nameInput().value).toBe(''));
    await waitFor(() => expect(combo().textContent).toContain('Preset:  Padded94Preset '));
  });

  it('SteamAuth signing-in x corrupt/draw-failure PRIORITY (round11 seeds): while steamSigningIn stands, a corrupt (all-light) matrix AND a draw failure each outrank the Generating state — retry button shown, no canvas, no Generating text; the no-matrix signing-in control keeps Generating', async () => {
    // Control: signing in, NO matrix at all — the legit generating window.
    await act(async () => {
      useAppStore.setState({ authModalOpen: true, steamSigningIn: true, qrMatrix: null as never });
      render(<SteamAuthModal />);
    });
    expect(screen.getByText('Generating Steam QR session...')).toBeTruthy();
    expect(document.querySelector('canvas')).toBeNull();
    expect(screen.queryByRole('button', { name: /Show QR code|New QR code/ })).toBeNull();
    cleanup();
    // Corrupt matrix while signing in: retry outranks generating.
    await act(async () => {
      useAppStore.setState({ authModalOpen: true, steamSigningIn: true, qrMatrix: [[false, false], [false, false]] as never });
      render(<SteamAuthModal />);
    });
    expect(document.querySelector('canvas')).toBeNull();
    expect(screen.queryByText('Generating Steam QR session...')).toBeNull();
    expect(screen.getByRole('button', { name: /Show QR code|New QR code/ })).toBeTruthy();
    cleanup();
    // Draw failure (null 2d context) on a usable matrix while signing in:
    // same priority — retry, not Generating, not a blank canvas.
    const ctxSpy = vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockImplementation(() => null as never);
    try {
      await act(async () => {
        useAppStore.setState({ authModalOpen: true, steamSigningIn: true, qrMatrix: [[true, false], [false, true]] as never });
        render(<SteamAuthModal />);
      });
      expect(document.querySelector('canvas')).toBeNull();
      expect(screen.queryByText('Generating Steam QR session...')).toBeNull();
      expect(screen.queryByText('QR code ready')).toBeNull();
      expect(screen.getByRole('button', { name: /Show QR code|New QR code/ })).toBeTruthy();
    } finally {
      ctxSpy.mockRestore();
      cleanup();
    }
  });
});

describe('round-51 #94 export/import canonical spelling + PresetBar blank-name same-id + sparse hole label', () => {
  const validAlbum51 = { albumSlug: 'cape-horn-11-7', displayName: 'Cape Horn', albumUrl: '', isEnabled: true, addedAt: 0 };
  const seedExport51 = (playlists: unknown, presetsByWallpaper: Record<string, unknown>) => {
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: playlists as never,
      presetsByWallpaper: presetsByWallpaper as never,
      savedAlbums: [validAlbum51] as never,
    });
  };
  const runExport51 = async () => {
    invokeMock.mockClear();
    saveMock.mockClear();
    useFeedback.setState({ toasts: [] });
    render(<PlaylistsView />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    cleanup();
    const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'playlist_export');
    return call ? JSON.parse((call[1] as { contents: string }).contents) : null;
  };
  const playlistWith51 = (itemId: string) => ({
    playlistId: 'pl-spell94', name: 'Spell94', mode: 'mixed', intervalSeconds: 60,
    items: [{ kind: 'workshop', wallpaperId: itemId }],
  });
  const preset51 = (presetId: string, wallpaperId: string, name = `P-${presetId}`) => ({
    presetId, wallpaperId, name, properties: {}, adjustments: {},
  });

  it('export preset wallpaperId SPELLING asserts: every exported preset field is rewritten to the canonical workshop:<digits> value (bare/padded/space-after-colon/upper-prefix), while non-numeric ids keep their trimmed spelling; presetId/name pass through verbatim', async () => {
    const phases: Array<{ field: string; item: string; expected: string }> = [
      { field: '001', item: 'workshop:1', expected: 'workshop:1' },
      { field: 'workshop: 001 ', item: '001', expected: 'workshop:1' },
      { field: 'WORKSHOP:001', item: 'workshop:001', expected: 'workshop:1' },
      { field: ' 0042 ', item: 'workshop:42', expected: 'workshop:42' },
      { field: ' local:keep-94 ', item: 'local:keep-94', expected: 'local:keep-94' },
      // Round-52 prod: non-numeric ids mirror canonicalWallpaperIdKey —
      // the workshop: prefix is stripped (workshop:abc → abc).
      { field: 'workshop:abc', item: 'workshop:abc', expected: 'abc' },
    ];
    for (const [i, phase] of phases.entries()) {
      const pid = `pspell94-${i}`;
      seedExport51([playlistWith51(phase.item)], { 'workshop:unrelated94': [preset51(pid, phase.field, `Name ${pid}`)] });
      const out = await runExport51();
      expect(out, `phase ${phase.field}`).not.toBeNull();
      expect(out.presets, `phase ${phase.field}`).toHaveLength(1);
      expect(out.presets[0].wallpaperId, `phase ${phase.field}`).toBe(phase.expected);
      expect(out.presets[0].presetId).toBe(pid);
      expect(out.presets[0].name).toBe(`Name ${pid}`);
    }
  });

  it('import-parse canonicalization legs: parsePlaylistExport rewrites playlist workshop items AND preset wallpaperIds to canonical workshop:<digits> (bare, padded, space-after-colon, upper-prefix), trims preset id/name, and keeps non-numeric trimmed spellings + photo items untouched', () => {
    const file = {
      format: 'truongpaper-playlists', version: 1, exportedAt: 0,
      playlists: [{
        playlistId: ' pl-in94 ', name: ' Import94 ', mode: 'mixed', intervalSeconds: 60,
        items: [
          { kind: 'workshop', wallpaperId: '001' },
          { kind: 'workshop', wallpaperId: 'workshop: 002' },
          { kind: 'workshop', wallpaperId: 'WORKSHOP:003' },
          { kind: 'workshop', wallpaperId: ' 004 ' },
          { kind: 'workshop', wallpaperId: ' local:keep-94 ' },
          { kind: 'photo_api_draw' },
        ],
      }],
      presets: [
        { presetId: ' pin94-a ', wallpaperId: '005', name: ' A94 ', properties: {}, adjustments: {} },
        { presetId: 'pin94-b', wallpaperId: 'workshop: 006 ', name: 'B94', properties: {}, adjustments: {} },
        { presetId: 'pin94-c', wallpaperId: ' local:keep-94 ', name: 'C94', properties: {}, adjustments: {} },
      ],
      albumSlugs: [],
    };
    const parsed = parsePlaylistExport(JSON.stringify(file));
    expect(parsed.playlists).toHaveLength(1);
    expect(parsed.playlists[0].playlistId).toBe('pl-in94');
    expect(parsed.playlists[0].name).toBe('Import94');
    expect(parsed.playlists[0].items).toEqual([
      { kind: 'workshop', wallpaperId: 'workshop:1' },
      { kind: 'workshop', wallpaperId: 'workshop:2' },
      { kind: 'workshop', wallpaperId: 'workshop:3' },
      { kind: 'workshop', wallpaperId: 'workshop:4' },
      { kind: 'workshop', wallpaperId: 'local:keep-94' },
      { kind: 'photo_api_draw' },
    ]);
    expect(parsed.presets.map((p) => [p.presetId, p.wallpaperId, p.name])).toEqual([
      ['pin94-a', 'workshop:5', 'A94'],
      ['pin94-b', 'workshop:6', 'B94'],
      ['pin94-c', 'local:keep-94', 'C94'],
    ]);
    expect(parsed.droppedPlaylists).toBe(0);
    expect(parsed.droppedPresets).toBe(0);
  });

  it('sparse presets hole at index 2 names "#3" exactly (index-based label, not a hardcoded #2)', async () => {
    const holeyPresets: unknown[] = [preset51('ph94a', 'workshop:1'), preset51('ph94b', 'workshop:1')];
    holeyPresets.length = 3;
    seedExport51([playlistWith51('workshop:1')], { 'workshop:1': holeyPresets });
    const out = await runExport51();
    expect(out).toBeNull();
    expect(saveMock).not.toHaveBeenCalled();
    expect(useFeedback.getState().toasts.some((t) => t.tone === 'error'
      && t.message === 'Could not save the playlists: 1 preset could not be saved to a file that can be loaded back (“#3”): it is invalid. Fix or remove it first.')).toBe(true);
  });

  it('PresetBar blank-name SAME-ID legs: [blank-name, valid] and [valid, blank-name] duplicates of one presetId yield exactly ONE option (the valid name) in both orders and apply fires once with that id; blanking the selected preset\'s name wholesale clears the selection back to the placeholder', async () => {
    const appliedIds: string[] = [];
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_apply_preset') appliedIds.push((args as { presetId: string }).presetId);
      return null;
    });
    const renderBar = (list: unknown[]) => {
      useAppStore.setState({ presetsByWallpaper: { 'workshop:1': list } as never });
      return render(<PresetBar wallpaperId="workshop:1" />);
    };
    const optionLabels = async () => {
      await act(async () => { fireEvent.click(screen.getByRole('combobox', { name: 'Preset' })); });
      return screen.getAllByRole('option').map((o) => o.textContent);
    };
    // Order 1: blank-name duplicate FIRST, valid second.
    const a = renderBar([
      { presetId: 'dup94', wallpaperId: 'workshop:1', name: '   ', properties: {}, adjustments: {} } as never,
      { presetId: 'dup94', wallpaperId: 'workshop:1', name: 'Real94', properties: {}, adjustments: {} } as never,
    ]);
    expect(await optionLabels()).toEqual([expect.stringContaining('Choose a preset'), 'Preset: Real94']);
    await act(async () => { fireEvent.click(screen.getAllByRole('option')[1]); });
    await waitFor(() => expect(appliedIds).toEqual(['dup94']));
    expect(screen.getByRole('combobox', { name: 'Preset' }).textContent).toContain('Preset: Real94');
    a.unmount();
    appliedIds.length = 0;
    // Order 2: valid FIRST, blank-name duplicate second.
    const b = renderBar([
      { presetId: 'dup94', wallpaperId: 'workshop:1', name: 'Real94', properties: {}, adjustments: {} } as never,
      { presetId: 'dup94', wallpaperId: 'workshop:1', name: '   ', properties: {}, adjustments: {} } as never,
    ]);
    expect(await optionLabels()).toEqual([expect.stringContaining('Choose a preset'), 'Preset: Real94']);
    await act(async () => { fireEvent.click(screen.getAllByRole('option')[1]); });
    await waitFor(() => expect(appliedIds).toEqual(['dup94']));
    // Wholesale blanking: same id, name blanked — selection must clear.
    await act(async () => {
      useAppStore.setState({
        presetsByWallpaper: {
          'workshop:1': [
            { presetId: 'dup94', wallpaperId: 'workshop:1', name: '   ', properties: {}, adjustments: {} },
          ],
        } as never,
      });
    });
    await waitFor(() => expect(screen.getByRole('combobox', { name: 'Preset' }).textContent).toContain('Choose a preset'));
    expect(screen.getByRole('combobox', { name: 'Preset' }).textContent).not.toContain('Real94');
    b.unmount();
  });
});

describe('round-52 #94 legs', () => {
  it('PresetBar hostile errorMessage: a save rejection whose message getter THROWS (and whose toString throws) degrades to the exact generic alert — no escape, name kept, save released', async () => {
    const night = { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} };
    useAppStore.setState({ presetsByWallpaper: { 'workshop:1': [night as never] } });
    const hostile = new Error('placeholder52');
    Object.defineProperty(hostile, 'message', {
      configurable: true, enumerable: true,
      get() { throw new Error('message getter exploded52'); },
    });
    Object.defineProperty(hostile, 'toString', {
      configurable: true, writable: true,
      value: () => { throw new Error('toString exploded52'); },
    });
    const saveStub = vi.fn(async () => { throw hostile; });
    useAppStore.setState({ savePreset: saveStub as never });
    render(<PresetBar wallpaperId="workshop:1" />);
    const nameInput = () => screen.getByLabelText('Preset name') as HTMLInputElement;
    fireEvent.change(nameInput(), { target: { value: 'Hostile52' } });
    await act(async () => { fireEvent.submit(nameInput().closest('form')!); });
    await waitFor(() => expect(screen.getByRole('alert').textContent).toBe('Could not save the preset.'));
    expect(saveStub).toHaveBeenCalledTimes(1);
    expect(nameInput().value).toBe('Hostile52'); // typed name kept for retry
    expect((screen.getByRole('button', { name: 'Save preset' }) as HTMLButtonElement).disabled).toBe(false); // released
    expect(screen.queryByRole('status')).toBeNull();
  });

  it('parsePlaylistExport CLAMP legs: interval 0 preserved / sub-10 floored to 10 / over-max capped at 86400; transition duration clamped to 0.3..3.0 with legacy+unknown types canonicalized; fractional/negative intervals drop the playlist', () => {
    const mk = (over: Record<string, unknown>) => ({
      format: 'truongpaper-playlists', version: 1, exportedAt: 0,
      playlists: [{
        playlistId: 'pl-clamp52', name: 'Clamp52', mode: 'mixed', intervalSeconds: 60,
        items: [{ kind: 'photo_api_draw' }],
        ...over,
      }],
      presets: [], albumSlugs: [],
    });
    const parseOne = (over: Record<string, unknown>) => parsePlaylistExport(JSON.stringify(mk(over))).playlists[0];
    expect(parseOne({ intervalSeconds: 0 }).intervalSeconds).toBe(0); // never preserved
    expect(parseOne({ intervalSeconds: 5 }).intervalSeconds).toBe(10);
    expect(parseOne({ intervalSeconds: 9 }).intervalSeconds).toBe(10);
    expect(parseOne({ intervalSeconds: 10 }).intervalSeconds).toBe(10);
    expect(parseOne({ intervalSeconds: 86400 }).intervalSeconds).toBe(86400);
    expect(parseOne({ intervalSeconds: 999999 }).intervalSeconds).toBe(86400);
    expect(parseOne({ transition: { type: 'crossfade', durationSeconds: 0.1 } }).transition)
      .toEqual({ type: 'crossfade', durationSeconds: 0.3 });
    expect(parseOne({ transition: { type: 'blur_dissolve', durationSeconds: 99 } }).transition)
      .toEqual({ type: 'blur_dissolve', durationSeconds: 3 });
    expect(parseOne({ transition: { type: 'smooth_crossfade', durationSeconds: 1.5 } }).transition)
      .toEqual({ type: 'crossfade', durationSeconds: 1.5 }); // legacy alias
    expect(parseOne({ transition: { type: 'liquid_glass_morph', durationSeconds: 1 } }).transition)
      .toEqual({ type: 'liquid_glass', durationSeconds: 1 }); // legacy alias
    expect(parseOne({ transition: { type: 'bogus_type52', durationSeconds: 1 } }).transition)
      .toEqual({ type: 'liquid_glass', durationSeconds: 1 }); // unknown -> default
    expect(parseOne({}).intervalSeconds).toBe(60); // in-range untouched
    // Invalid intervals DROP the playlist (dropped count discloses):
    for (const bad of [1.5, -5]) {
      const parsed = parsePlaylistExport(JSON.stringify(mk({ intervalSeconds: bad })));
      expect(parsed.playlists, `interval ${bad}`).toEqual([]);
      expect(parsed.droppedPlaylists, `interval ${bad}`).toBe(1);
    }
  });

  it('canonical ALL-ZERO leg: "000" (and workshop:/upper/space spellings) canonicalize to exactly workshop:0 in both playlist items and preset wallpaperIds', () => {
    const file = {
      format: 'truongpaper-playlists', version: 1, exportedAt: 0,
      playlists: [{
        playlistId: 'pl-zero52', name: 'Zero52', mode: 'mixed', intervalSeconds: 60,
        items: [
          { kind: 'workshop', wallpaperId: '000' },
          { kind: 'workshop', wallpaperId: 'workshop:000' },
          { kind: 'workshop', wallpaperId: 'WORKSHOP: 000' },
          { kind: 'workshop', wallpaperId: '0' },
        ],
      }],
      presets: [
        { presetId: 'pz52', wallpaperId: '000', name: 'ZeroPreset52', properties: {}, adjustments: {} },
      ],
      albumSlugs: [],
    };
    const parsed = parsePlaylistExport(JSON.stringify(file));
    expect(parsed.playlists[0].items).toEqual([
      { kind: 'workshop', wallpaperId: 'workshop:0' },
      { kind: 'workshop', wallpaperId: 'workshop:0' },
      { kind: 'workshop', wallpaperId: 'workshop:0' },
      { kind: 'workshop', wallpaperId: 'workshop:0' },
    ]);
    expect(parsed.presets[0].wallpaperId).toBe('workshop:0');
  });

  it('export snapshot PER-READ-VARYING legs: presetsByWallpaper/savedAlbums getters returning DIFFERENT maps per read — the export snapshots each ONCE at click (first-read pair lands in the file; later spellings never consulted)', async () => {
    const playlist = {
      playlistId: 'pl-snap52', name: 'Snap52', mode: 'mixed', intervalSeconds: 60,
      items: [{ kind: 'workshop', wallpaperId: 'workshop:1' }],
    };
    const presetA = { presetId: 'snap-a52', wallpaperId: 'workshop:1', name: 'SnapA52', properties: {}, adjustments: {} };
    const presetB = { presetId: 'snap-b52', wallpaperId: 'workshop:1', name: 'SnapB52', properties: {}, adjustments: {} };
    const albumA = { albumSlug: 'snap-album-a52', displayName: 'Snap Album A52', albumUrl: '', isEnabled: true, addedAt: 0 };
    const albumInvalidB = { albumSlug: '   ', displayName: 'Snap Album B52 Invalid', albumUrl: '', isEnabled: true, addedAt: 0 };
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [playlist] as never,
      presetsByWallpaper: { 'workshop:1': [presetA] } as never,
      savedAlbums: [albumA] as never,
    });
    render(<PlaylistsView />);
    // Install per-read-varying getters on the LIVE state object. Read #1
    // returns the A pair; every later read returns the B pair (a B album
    // is INVALID — an export consulting it would refuse).
    const state = useAppStore.getState() as unknown as Record<string, unknown>;
    let presetReads = 0;
    let albumReads = 0;
    Object.defineProperty(state, 'presetsByWallpaper', {
      configurable: true, enumerable: true,
      get() { presetReads += 1; return presetReads === 1 ? { 'workshop:1': [presetA] } : { 'workshop:1': [presetB] }; },
    });
    Object.defineProperty(state, 'savedAlbums', {
      configurable: true, enumerable: true,
      get() { albumReads += 1; return albumReads === 1 ? [albumA] : [albumInvalidB]; },
    });
    invokeMock.mockClear();
    saveMock.mockClear();
    useFeedback.setState({ toasts: [] });
    try {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
      const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'playlist_export');
      expect(call, 'export must succeed from the first-read snapshot').toBeTruthy();
      const contents = JSON.parse((call![1] as { contents: string }).contents) as {
        presets: Array<{ presetId: string }>; albumSlugs: string[];
      };
      expect(contents.presets.map((p) => p.presetId)).toEqual(['snap-a52']);
      expect(contents.albumSlugs).toEqual(['snap-album-a52']);
      expect(presetReads).toBe(1); // snapshotted exactly once at click
      expect(albumReads).toBe(1);
      expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(false);
    } finally {
      // Restore plain data fields for later legs (getters removed).
      await act(async () => {
        useAppStore.setState({
          presetsByWallpaper: { 'workshop:1': [presetA] } as never,
          savedAlbums: [albumA] as never,
        });
      });
    }
  });

  it('round-53 #94: SEQ over-cap export refusal — a seq-form playlist with 1001 items (over the 1000 item cap) is REFUSED at export (error toast naming the count, no save dialog, no playlist_export invoke); the at-cap 1000-item seq twin exports cleanly', async () => {
    const seqWithItems = (count: number) => [[
      'pl-seqover94', 'SeqOver94', 'mixed', 120,
      Array.from({ length: count }, () => ['photo_api_draw']),
      ['crossfade', 1.5],
    ] as never];
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: seqWithItems(1001),
      presetsByWallpaper: {},
      savedAlbums: [],
    });
    render(<PlaylistsView />);
    invokeMock.mockClear();
    saveMock.mockClear();
    useFeedback.setState({ toasts: [] });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    expect(saveMock).not.toHaveBeenCalled();
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_export')).toBe(false);
    expect(useFeedback.getState().toasts.some((t) => t.tone === 'error' && t.message.includes('has too many items to export (1001, limit 1000)'))).toBe(true);
    // At-cap twin: exactly 1000 seq items export (canonical copy in the file).
    invokeMock.mockClear();
    saveMock.mockClear();
    useFeedback.setState({ toasts: [] });
    await act(async () => {
      useAppStore.setState({ playlists: seqWithItems(1000) });
    });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    expect(saveMock).toHaveBeenCalledTimes(1);
    const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'playlist_export');
    expect(call).toBeTruthy();
    const exported = JSON.parse((call![1] as { contents: string }).contents);
    expect(exported.playlists).toHaveLength(1);
    expect(exported.playlists[0].playlistId).toBe('pl-seqover94');
    expect(exported.playlists[0].items).toHaveLength(1000);
  });

  it('round-53 #94: parsePlaylistExport CAPS + TAXONOMY — over-cap sections throw their exact limit texts (1000-boundary passes); dropped/invalid/duplicate/over-budget counts are exact per taxonomy, and non-array sections count as one invalid entry each', () => {
    const validRow = (id: string) => ({
      playlistId: id, name: id, mode: 'mixed', intervalSeconds: 60,
      items: [{ kind: 'photo_api_draw' }],
    });
    const validPreset = (id: string, properties: Record<string, unknown> = {}) => ({
      presetId: id, wallpaperId: 'workshop:1', name: id, properties, adjustments: {},
    });
    const base = { format: 'truongpaper-playlists', version: 1, exportedAt: 0, presets: [] as unknown[], albumSlugs: [] as unknown[] };
    const parse = (over: Record<string, unknown>) => parsePlaylistExport(JSON.stringify({ ...base, ...over }));
    // Caps: 1001 in any section throws its exact text; exactly 1000 passes.
    expect(() => parse({ playlists: Array.from({ length: 1001 }, (_, i) => validRow(`pl-cap-${i}`)) }))
      .toThrow('Too many playlists in the file (limit 1000)');
    expect(parse({ playlists: Array.from({ length: 1000 }, (_, i) => validRow(`pl-cap-${i}`)) }).playlists).toHaveLength(1000);
    expect(() => parse({ playlists: [validRow('pl-x')], presets: Array.from({ length: 1001 }, (_, i) => validPreset(`p-cap-${i}`)) }))
      .toThrow('Too many presets in the file (limit 1000)');
    expect(() => parse({ playlists: [validRow('pl-x')], albumSlugs: Array.from({ length: 1001 }, (_, i) => `album-${i}`) }))
      .toThrow('Too many albums in the file (limit 1000)');
    // Taxonomy: invalid (canonicalize-null) vs duplicate/items-invalid (second pass).
    const taxonomy = parse({
      playlists: [
        validRow('pl-a94'),
        { ...validRow('pl-a94'), name: 'Dup94' }, // duplicate trimmed id -> duplicatePlaylists
        { ...validRow('pl-b94'), intervalSeconds: 1.5 }, // canonicalize null -> invalidPlaylists
        { playlistId: 'pl-c94', name: 'BadItem94', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'workshop', wallpaperId: 'workshop:' }] }, // canonicalize null (empty workshop id) -> invalidPlaylists
        { ...validRow('pl-d94'), items: [{ kind: 'workshop', wallpaperId: '2841928371' }] },
      ],
      presets: [
        validPreset('p-ok94', { rain: 1 }),
        { presetId: 'p-bad94' }, // invalid shape
        { ...validPreset('p-null94'), wallpaperId: 'workshop:' }, // canonical-null -> invalidPresets
      ],
      albumSlugs: ['Cape-Horn', 'cape-horn', ' CAPE-HORN ', 'other-album', 42, '   '],
    });
    expect(taxonomy.playlists.map((p) => p.playlistId)).toEqual(['pl-a94', 'pl-d94']);
    expect(taxonomy.playlists[1].items).toEqual([{ kind: 'workshop', wallpaperId: 'workshop:2841928371' }]);
    expect(taxonomy.invalidPlaylists).toBe(2); // bad interval + empty-workshop item (both canonicalize-null)
    expect(taxonomy.duplicatePlaylists).toBe(1); // the trimmed-id duplicate only
    expect(taxonomy.droppedPlaylists).toBe(3);
    expect(taxonomy.presets.map((p) => p.presetId)).toEqual(['p-ok94']);
    expect(taxonomy.invalidPresets).toBe(2);
    expect(taxonomy.droppedPresets).toBe(2);
    expect(taxonomy.overBudgetPresets).toBe(0);
    expect(taxonomy.albumSlugs).toEqual(['cape-horn', 'other-album']);
    expect(taxonomy.droppedAlbumSlugs).toBe(4);
    expect(taxonomy.invalidAlbumSlugs).toBe(0);
    // Non-array sections: exactly one invalid/dropped entry each.
    const nonArray = parse({ playlists: [validRow('pl-na94')], presets: 'nope', albumSlugs: 42 });
    expect(nonArray.presets).toEqual([]);
    expect(nonArray.invalidPresets).toBe(1);
    expect(nonArray.droppedPresets).toBe(1);
    expect(nonArray.albumSlugs).toEqual([]);
    expect(nonArray.invalidAlbumSlugs).toBe(1);
    expect(nonArray.droppedAlbumSlugs).toBe(1);
    // Aggregate budget: 101 valid presets x 1000 properties — the 101st is
    // over-budget (not invalid), admitted count 100.
    const bigProps = () => Object.fromEntries(Array.from({ length: 1000 }, (_, i) => [`k${i}`, i]));
    const overBudget = parse({
      playlists: [validRow('pl-ob94')],
      presets: Array.from({ length: 101 }, (_, i) => validPreset(`p-ob-${i}`, bigProps())),
    });
    expect(overBudget.presets).toHaveLength(100);
    expect(overBudget.overBudgetPresets).toBe(1);
    expect(overBudget.invalidPresets).toBe(0);
    expect(overBudget.droppedPresets).toBe(1);
  });

  it('round-53 #94: THROWING mode getter row — a playlist row whose mode getter THROWS still renders (guarded snapshot: mixed fallback label, name/items intact, no render throw); healing to photos_only flips the row label exactly', async () => {
    const hostileRow: Record<string, unknown> = {
      playlistId: 'pl-modeboom94', name: 'ModeBoom94', intervalSeconds: 60,
      items: [{ kind: 'photo_api_draw' }],
    };
    Object.defineProperty(hostileRow, 'mode', {
      configurable: true, enumerable: true,
      get() { throw new Error('mode getter exploded94'); },
    });
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [hostileRow] as never,
      presetsByWallpaper: {},
      savedAlbums: [],
    });
    render(<PlaylistsView />);
    const rowText = () => screen.getByText('ModeBoom94').closest('.playlist-row')?.textContent ?? '';
    expect(rowText()).toContain('Photos + wallpapers'); // mixed fallback, row survived
    expect(rowText()).toContain('1 item');
    // Heal: a plain photos_only row flips the label exactly.
    await act(async () => {
      useAppStore.setState({
        playlists: [{ playlistId: 'pl-modeboom94', name: 'ModeBoom94', mode: 'photos_only', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] }] as never,
      });
    });
    await waitFor(() => expect(rowText()).toContain('Photos · 1 item'));
    expect(rowText()).not.toContain('Photos + wallpapers');
  });

  it('round-54 #94: parse EMPTY export — all-empty sections (and absent presets/albumSlugs sections) parse to empty lists with ZERO taxonomy counts (an empty export is valid, never corrupt/invalid)', () => {
    const base = { format: 'truongpaper-playlists', version: 1, exportedAt: 0 };
    const empty = parsePlaylistExport(JSON.stringify({ ...base, playlists: [], presets: [], albumSlugs: [] }));
    expect(empty.playlists).toEqual([]);
    expect(empty.presets).toEqual([]);
    expect(empty.albumSlugs).toEqual([]);
    expect(empty.droppedPlaylists).toBe(0);
    expect(empty.droppedPresets).toBe(0);
    expect(empty.droppedAlbumSlugs).toBe(0);
    expect(empty.invalidPlaylists).toBe(0);
    expect(empty.invalidPresets).toBe(0);
    expect(empty.invalidAlbumSlugs).toBe(0);
    expect(empty.duplicatePlaylists).toBe(0);
    expect(empty.overBudgetPresets).toBe(0);
    // Absent optional sections are EMPTY, not corrupt (only a present
    // non-array section counts as one invalid entry).
    const absent = parsePlaylistExport(JSON.stringify({ ...base, playlists: [] }));
    expect(absent.presets).toEqual([]);
    expect(absent.albumSlugs).toEqual([]);
    expect(absent.invalidPresets).toBe(0);
    expect(absent.invalidAlbumSlugs).toBe(0);
    expect(absent.droppedPresets).toBe(0);
    expect(absent.droppedAlbumSlugs).toBe(0);
  });

  it('round-54 #94: parse EXACT-DUPLICATE presetId dedupe — the same presetId twice (exact clone, and a padded-id twin) keeps the FIRST preset only (trimmed-id dedupe, playlist parity); the duplicates count as dropped, never invalid; a different id with the same name still parses', () => {
    const validPreset = (id: string, name: string, properties: Record<string, unknown> = {}) => ({
      presetId: id, wallpaperId: 'workshop:1', name, properties, adjustments: {},
    });
    const parsed = parsePlaylistExport(JSON.stringify({
      format: 'truongpaper-playlists', version: 1, exportedAt: 0,
      playlists: [{ playlistId: 'pl-dup94', name: 'Dup94', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] }],
      presets: [
        validPreset('p-dup94', 'Night', { rain: 1 }),
        validPreset('p-dup94', 'Night', { rain: 1 }), // exact duplicate
        validPreset(' p-dup94 ', 'Night', { rain: 2 }), // padded-id duplicate (trimmed)
        validPreset('p-other94', 'Night', { rain: 3 }), // same NAME, different id: parses
      ],
      albumSlugs: [],
    }));
    expect(parsed.presets.map((p) => p.presetId)).toEqual(['p-dup94', 'p-other94']);
    expect(parsed.presets[0].properties).toEqual({ rain: 1 }); // FIRST occurrence wins
    expect(parsed.droppedPresets).toBe(2); // both duplicates dropped
    expect(parsed.invalidPresets).toBe(0); // duplicates are not invalid
    expect(parsed.overBudgetPresets).toBe(0);
  });

  it('round-54 #94: UI EMPTY export — with no playlists, presets or albums, Save still writes a valid empty export file (dialog + playlist_export invoke, empty sections, no error toast)', async () => {
    useAppStore.setState({
      playlistsLoaded: true, loaded: true, savedAlbumsLoaded: true, presetsLoaded: true,
      playlists: [],
      presetsByWallpaper: {},
      savedAlbums: [],
    });
    render(<PlaylistsView />);
    invokeMock.mockClear();
    saveMock.mockClear();
    useFeedback.setState({ toasts: [] });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Save playlists to a file/ })); });
    expect(saveMock).toHaveBeenCalledTimes(1);
    expect(useFeedback.getState().toasts.some((t) => t.tone === 'error')).toBe(false);
    const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'playlist_export');
    expect(call).toBeTruthy();
    const exported = JSON.parse((call![1] as { contents: string }).contents);
    expect(exported.playlists).toEqual([]);
    expect(exported.presets).toEqual([]);
    expect(exported.albumSlugs).toEqual([]);
  });

  it('round-55 #94: parse NULL-section taxonomy — present-but-null presets/albumSlugs sections count as ONE invalid/dropped entry each (corrupt, not empty), while a null playlists section throws the intended export error (never a TypeError)', () => {
    const base = { format: 'truongpaper-playlists', version: 1, exportedAt: 0 };
    const parsed = parsePlaylistExport(JSON.stringify({
      ...base,
      playlists: [{ playlistId: 'pl-null55', name: 'Null55', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] }],
      presets: null,
      albumSlugs: null,
    }));
    expect(parsed.playlists.map((p) => p.playlistId)).toEqual(['pl-null55']);
    expect(parsed.presets).toEqual([]);
    expect(parsed.albumSlugs).toEqual([]);
    expect(parsed.invalidPresets).toBe(1); // null section = one invalid entry
    expect(parsed.droppedPresets).toBe(1);
    expect(parsed.invalidAlbumSlugs).toBe(1);
    expect(parsed.droppedAlbumSlugs).toBe(1);
    expect(parsed.invalidPlaylists).toBe(0);
    expect(parsed.duplicatePlaylists).toBe(0);
    // Playlists null: the root guard rejects with the intended message.
    expect(() => parsePlaylistExport(JSON.stringify({ ...base, playlists: null })))
      .toThrow('Not a TruongPaper playlist export file');
  });

  it('round-55 #94: parse NEL/FEFF padding dedupe — NEL-padded (U+0085) playlist/preset ids Rust-trim and dedupe against the plain spelling (first wins), while FEFF-padded (U+FEFF) ids keep their padding and stay DISTINCT entries', () => {
    const nel = (s: string) => `\u0085${s}\u0085`;
    const feff = (s: string) => `\uFEFF${s}\uFEFF`;
    const playlist = (id: string, name: string) => ({ playlistId: id, name, mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] });
    const preset = (id: string, name: string) => ({ presetId: id, wallpaperId: 'workshop:1', name, properties: {}, adjustments: {} });
    const parsed = parsePlaylistExport(JSON.stringify({
      format: 'truongpaper-playlists', version: 1, exportedAt: 0,
      playlists: [
        playlist(nel('pl-nel55'), 'NelFirst55'),
        playlist('pl-nel55', 'PlainDup55'), // NEL duplicate of the first → dropped
        playlist(feff('pl-feff55'), 'Feff55'),
        playlist('pl-feff55', 'Plain55'), // FEFF twin stays distinct → kept
      ],
      presets: [
        preset(nel('p-nel55'), 'NelPreset55'),
        preset('p-nel55', 'DupPreset55'), // NEL duplicate → dropped
        preset(feff('p-feff55'), 'FeffPreset55'),
        preset('p-feff55', 'PlainPreset55'), // FEFF twin distinct → kept
      ],
      albumSlugs: [nel('slug-nel55'), 'slug-nel55', feff('slug-feff55'), 'slug-feff55'],
    }));
    expect(parsed.playlists.map((p) => [p.playlistId, p.name])).toEqual([
      ['pl-nel55', 'NelFirst55'],
      [feff('pl-feff55'), 'Feff55'],
      ['pl-feff55', 'Plain55'],
    ]);
    expect(parsed.duplicatePlaylists).toBe(1);
    expect(parsed.invalidPlaylists).toBe(0);
    expect(parsed.presets.map((p) => [p.presetId, p.name])).toEqual([
      ['p-nel55', 'NelPreset55'],
      [feff('p-feff55'), 'FeffPreset55'],
      ['p-feff55', 'PlainPreset55'],
    ]);
    expect(parsed.droppedPresets).toBe(1);
    expect(parsed.invalidPresets).toBe(0);
    // Slugs run through parseCanonicalAlbumSlug (round-55): the NEL-padded
    // spelling canonicalizes to the plain slug and dedupes; the FEFF-padded
    // spelling is canonical-NULL (FEFF is not Rust whitespace and not
    // slug-legal) and drops as a counted per-entry drop.
    expect(parsed.albumSlugs).toEqual(['slug-nel55', 'slug-feff55']);
    expect(parsed.droppedAlbumSlugs).toBe(2); // NEL duplicate + FEFF canonical-null
    expect(parsed.invalidAlbumSlugs).toBe(0);
  });

  it('round-55 #94: parse dedupe STAGE-ORDERING — canonicalize/validity runs BEFORE dedupe in every section: an invalid first occurrence (playlist with a canonicalize-rejected workshop: item; preset with a blank name) claims NO dedupe slot, so the valid same-id twin LANDS and the taxonomy counts the first as invalid, never duplicate', () => {
    const parsed = parsePlaylistExport(JSON.stringify({
      format: 'truongpaper-playlists', version: 1, exportedAt: 0,
      playlists: [
        // Canonicalize-invalid: 'workshop:' has an empty remainder → the
        // whole playlist reads null at the canonicalize stage.
        { playlistId: 'pl-stage55', name: 'BadItems55', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'workshop', wallpaperId: 'workshop:' }] },
        { playlistId: 'pl-stage55', name: 'ValidTwin55', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] },
      ],
      presets: [
        // Invalid first (blank name): filtered before the dedupe stage.
        { presetId: 'p-stage55', wallpaperId: 'workshop:1', name: '   ', properties: {}, adjustments: {} },
        { presetId: 'p-stage55', wallpaperId: 'workshop:1', name: 'ValidPreset55', properties: {}, adjustments: {} },
      ],
      albumSlugs: [],
    }));
    expect(parsed.playlists.map((p) => [p.playlistId, p.name])).toEqual([['pl-stage55', 'ValidTwin55']]);
    expect(parsed.invalidPlaylists).toBe(1); // the canonicalize-rejected first
    expect(parsed.duplicatePlaylists).toBe(0); // nothing reached dedupe twice
    expect(parsed.droppedPlaylists).toBe(1);
    // Preset twin: same stage order (validity → dedupe), valid twin lands.
    expect(parsed.presets.map((p) => [p.presetId, p.name])).toEqual([['p-stage55', 'ValidPreset55']]);
    expect(parsed.invalidPresets).toBe(1);
    expect(parsed.droppedPresets).toBe(1);
    expect(parsed.duplicatePresets).toBe(0);
  });

  it('round-55 #94: parse dedupe GLOBAL legs — presetId dedupe is global across wallpapers (same presetId for a different wallpaper still dedupes, first wins), while playlist/preset/album namespaces are independent (one shared spelling lands in every section)', () => {
    const parsed = parsePlaylistExport(JSON.stringify({
      format: 'truongpaper-playlists', version: 1, exportedAt: 0,
      playlists: [{ playlistId: 'shared55', name: 'Shared55', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] }],
      presets: [
        { presetId: 'p-global55', wallpaperId: 'workshop:1', name: 'First55', properties: { a: 1 }, adjustments: {} },
        { presetId: 'p-global55', wallpaperId: 'workshop:2', name: 'OtherWallpaper55', properties: { b: 2 }, adjustments: {} },
        { presetId: 'shared55', wallpaperId: 'workshop:1', name: 'SharedPreset55', properties: {}, adjustments: {} },
      ],
      // URL and bare spellings of one album dedupe AFTER normalization (global slug stage).
      albumSlugs: ['https://iantruongphotography.com/album/cape-horn-11-7', 'cape-horn-11-7', 'shared55'],
    }));
    expect(parsed.playlists.map((p) => p.playlistId)).toEqual(['shared55']);
    expect(parsed.presets.map((p) => [p.presetId, p.wallpaperId, p.name])).toEqual([
      ['p-global55', 'workshop:1', 'First55'],
      ['shared55', 'workshop:1', 'SharedPreset55'],
    ]);
    expect(parsed.droppedPresets).toBe(1); // the cross-wallpaper duplicate only
    expect(parsed.albumSlugs).toEqual(['cape-horn-11-7', 'shared55']);
    expect(parsed.droppedAlbumSlugs).toBe(1);
  });

  it('round-56 #94: duplicatePresets=2 assert — THREE presets sharing one presetId (different names/wallpapers) keep the FIRST only and count BOTH later copies as duplicates (duplicatePresets=2, droppedPresets=2, never invalid); a fourth distinct preset still lands', () => {
    const parsed = parsePlaylistExport(JSON.stringify({
      format: 'truongpaper-playlists', version: 1, exportedAt: 0,
      playlists: [{ playlistId: 'pl-dup2-56', name: 'Dup2-56', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] }],
      presets: [
        { presetId: 'p-dup2-56', wallpaperId: 'workshop:1', name: 'First56', properties: { a: 1 }, adjustments: {} },
        { presetId: 'p-dup2-56', wallpaperId: 'workshop:2', name: 'Second56', properties: { b: 2 }, adjustments: {} },
        { presetId: ' p-dup2-56 ', wallpaperId: 'workshop:1', name: 'Third56', properties: { c: 3 }, adjustments: {} },
        { presetId: 'p-ok-56', wallpaperId: 'workshop:1', name: 'Kept56', properties: {}, adjustments: {} },
      ],
      albumSlugs: [],
    }));
    expect(parsed.presets.map((p) => [p.presetId, p.name])).toEqual([
      ['p-dup2-56', 'First56'],
      ['p-ok-56', 'Kept56'],
    ]);
    expect(parsed.duplicatePresets).toBe(2);
    expect(parsed.droppedPresets).toBe(2);
    expect(parsed.invalidPresets).toBe(0);
  });
});
