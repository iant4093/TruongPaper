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
import { PlaylistsView } from '../src/components/views/PlaylistsView';
import { useAppStore } from '../src/store/useAppStore';
import { CancelledError, useFeedback } from '../src/store/feedback';
import { setPlaylistsBusy } from '../src/components/playlistsBusy';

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
});
