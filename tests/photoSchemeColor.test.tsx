// @vitest-environment jsdom
// tests/photoSchemeColor.test.tsx — Windows accent color while photos are on the main display.
import { afterEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';

// Round-32 #44: stateful settings backend so a pick/apply through the
// real PhotosApiView host can prove PERSISTENCE (settings_update merges,
// settings_get reads back) — the null mock would publish null settings
// over the store on the updateSettings verification read.
let backendSettings: Record<string, unknown> = {};
// Round-35: the mock's trim must be the RUST trim set (Unicode
// Pattern_White_Space, src/lib/format.ts rustTrim), not JS trim() — the
// sets differ on U+0085 (NEL: Rust trims, JS does not) and U+FEFF (JS
// trims, Rust does not), so a JS-trimmed mock canonicalized
// '\uFEFFauto' to 'auto' and '\u0085#1e90ff' to '' where the backend
// stores '' and '#1e90ff' respectively.
const mockRustTrim = (s: string): string =>
  s.replace(/^[\t\n\v\f\r \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+/, '')
    .replace(/[\t\n\v\f\r \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+$/, '');
const invokeMock = vi.fn(async (cmd: string, args?: { settings?: Record<string, unknown> }) => {
  if (cmd === 'settings_update') {
    const patch = { ...(args?.settings ?? {}) };
    // Round-34: canonicalize like the backend (mockTauri sanitize —
    // PhotoSchemeColor::parse().to_setting()): trim, case-folded 'auto',
    // bare/# 6-digit hex → lowercase #rrggbb, anything else ''. The
    // verbatim mock stored the picker's UPPERCASE hex, so the host
    // persistence asserts below could not tell wire value from the
    // backend's canonical stored value.
    if (typeof patch.photoSchemeColor === 'string') {
      const raw = mockRustTrim(patch.photoSchemeColor);
      if (/^auto$/i.test(raw)) {
        patch.photoSchemeColor = 'auto';
      } else {
        const hex = raw.startsWith('#') ? raw.slice(1) : raw;
        patch.photoSchemeColor = /^[0-9a-fA-F]{6}$/.test(hex) ? `#${hex.toLowerCase()}` : '';
      }
    }
    backendSettings = { ...backendSettings, ...patch };
    return null;
  }
  if (cmd === 'settings_get') return structuredClone(backendSettings);
  return cmd === 'photo_list_albums' ? [] : null;
});
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args as never),
  convertFileSrc: (p: string) => p,
}));

import { PhotoSchemeColorControls, PhotosApiView } from '../src/components/views/PhotosApiView';
import { normalizeHex } from '../src/components/ColorPicker';
import { isWindowsPlatform } from '../src/components/WindowControls';
import { useAppStore } from '../src/store/useAppStore';
import { useFeedback } from '../src/store/feedback';
import { getSettingsBusyState, setSettingsBusy } from '../src/components/settingsBusy';
import type { AppSettings } from '../src/types/ipc';

const initialAppState = useAppStore.getState();
const initialBusyState = getSettingsBusyState();

// Round-41 #59: full harness reset mirroring photoCaption.test.tsx
// (round-40 #41) — store + feedback (incl. confirmQueue) + settingsBusy
// + localStorage + this file's mock backend, so a seeded setting,
// queued confirm, busy flag, or storage leak from one test cannot
// strand the next.
afterEach(() => {
  cleanup();
  localStorage.clear();
  useFeedback.setState({ toasts: [], confirm: null, confirmQueue: [] });
  useAppStore.setState(initialAppState, true);
  setSettingsBusy({ ...initialBusyState });
  backendSettings = {};
  invokeMock.mockClear();
});

const settings = (extra: Partial<AppSettings> = {}) => ({ adjustWindowsColor: true, ...extra }) as AppSettings;
const pick = async (name: string) => {
  await act(async () => { fireEvent.click(screen.getByRole('combobox', { name: 'Windows color for photos' })); });
  await act(async () => { fireEvent.click(screen.getByRole('option', { name })); });
};

describe('PhotoSchemeColorControls', () => {
  it('the isWindowsPlatform gate in PhotosApiView hides the controls off-Windows', async () => {
    // The controls component itself is platform-blind; the GATE is its
    // call site (`isWindowsPlatform() && <PhotoSchemeColorControls/>` in
    // PhotosApiView). Pin the full view on both platform stubs: Windows
    // shows the combobox, non-Windows (macOS/Linux) shows nothing — no
    // combobox, no "Windows color" caption at all.
    const originalPlatform = navigator.platform;
    const stubPlatform = (value: string) => {
      Object.defineProperty(navigator, 'platform', { value, configurable: true });
    };
    const initial = useAppStore.getState();
    useAppStore.setState({ settings: settings(), monitors: [], photoStatus: null, savedAlbums: [] });
    try {
      stubPlatform('Win32');
      expect(isWindowsPlatform()).toBe(true);
      const first = render(<PhotosApiView />);
      expect(screen.getByRole('combobox', { name: 'Windows color for photos' })).toBeTruthy();
      first.unmount();
      cleanup();
      for (const platform of ['MacIntel', 'Linux x86_64']) {
        stubPlatform(platform);
        expect(isWindowsPlatform(), platform).toBe(false);
        const view = render(<PhotosApiView />);
        expect(screen.queryByRole('combobox', { name: 'Windows color for photos' })).toBeNull();
        expect(screen.queryByText('Windows color')).toBeNull();
        // POSITIVE CONTROL: the surrounding PhotosApiView section DID
        // render on non-Windows (the Photo fit picker in the same section
        // as the gated controls is present) — so the missing combobox is
        // the platform gate removing ONE control, not the whole view
        // failing to render under this seed.
        expect(screen.getByRole('combobox', { name: 'Photo fit' }), platform).toBeTruthy();
        view.unmount();
        cleanup();
      }
    } finally {
      stubPlatform(originalPlatform);
      useAppStore.setState(initial, true);
    }
  });

  it('round-32 #44: pick/apply through the REAL PhotosApiView host PERSISTS to store+backend (mode pick, custom pick, picker apply)', async () => {
    // The legs below drive PhotoSchemeColorControls with a vi.fn()
    // onChange — they cannot see the host gate/wiring (isWindowsPlatform
    // call site → runPhotoAction → gated saveSettings → updateSettings)
    // break. Here the pick happens in the full view on a Windows stub.
    const originalPlatform = navigator.platform;
    const stubPlatform = (value: string) => {
      Object.defineProperty(navigator, 'platform', { value, configurable: true });
    };
    const initial = useAppStore.getState();
    const seed = settings({ photoSchemeColor: '' });
    backendSettings = structuredClone(seed) as unknown as Record<string, unknown>;
    invokeMock.mockClear();
    useAppStore.setState({ settings: structuredClone(seed), monitors: [], photoStatus: null, savedAlbums: [] });
    const backendScheme = async () => ((await invokeMock('settings_get')) as { photoSchemeColor?: string }).photoSchemeColor;
    try {
      stubPlatform('Win32');
      expect(isWindowsPlatform()).toBe(true);
      render(<PhotosApiView />);
      expect(screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent).toContain('Don’t change');
      // Mode pick through the host: lands in the store AND the backend.
      await pick('Match each photo');
      await waitFor(() => expect(useAppStore.getState().settings!.photoSchemeColor).toBe('auto'));
      await waitFor(async () => expect(await backendScheme()).toBe('auto'));
      expect(screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent).toContain('Match each photo');
      // Custom pick through the host: starts at the Windows blue, persisted.
      // Round-34: the BACKEND canonicalizes to lowercase — the wire patch
      // is '#0078D4' (asserted in `patches` below) but the persisted
      // backend + published store values are '#0078d4'.
      await pick('Custom color');
      await waitFor(() => expect(useAppStore.getState().settings!.photoSchemeColor).toBe('#0078d4'));
      await waitFor(async () => expect(await backendScheme()).toBe('#0078d4'));
      expect(screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent).toContain('Custom color');
      // Picker APPLY through the host: the applied hex persists too.
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Color(:|$)/ })); });
      fireEvent.change(screen.getByRole('textbox', { name: 'Hex' }), { target: { value: '#12ab34' } });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Apply' })); });
      await waitFor(() => expect(useAppStore.getState().settings!.photoSchemeColor).toBe('#12ab34'));
      await waitFor(async () => expect(await backendScheme()).toBe('#12ab34'));
      // Proof the writes went through settings_update with these patches
      // (the WIRE values stay uppercase — canonicalization is backend-side,
      // proven by the lowercase persisted asserts above).
      const patches = invokeMock.mock.calls
        .filter(([cmd]) => cmd === 'settings_update')
        .map(([, args]) => (args as { settings?: { photoSchemeColor?: string } }).settings?.photoSchemeColor);
      expect(patches).toEqual(expect.arrayContaining(['auto', '#0078D4', '#12AB34']));
    } finally {
      stubPlatform(originalPlatform);
      useAppStore.setState(initial, true);
      backendSettings = {};
      invokeMock.mockClear();
    }
  });

  it('round-35: mock trim = rustTrim parity — FEFF-padded auto stores Don’t-change, NEL-padded hex stores the custom color', async () => {
    // The backend-settings mock above canonicalizes settings_update like
    // PhotoSchemeColor::parse: driven directly here through the same
    // invokeMock seam the host test uses, each padded wire value must land
    // EXACTLY as the Rust-trim backend would store it. A JS-trimmed mock
    // inverts both legs (FEFF trimmed → 'auto'; NEL kept → parse fails '').
    backendSettings = {};
    const stored = async (wire: string) => {
      await invokeMock('settings_update', { settings: { photoSchemeColor: wire } });
      return ((await invokeMock('settings_get')) as { photoSchemeColor?: string }).photoSchemeColor;
    };
    try {
      // U+FEFF is NOT Rust whitespace: '\uFEFFauto' is neither 'auto' nor
      // hex after a Rust trim ⇒ stored Don’t-change ('').
      await expect(stored('\uFEFFauto')).resolves.toBe('');
      await expect(stored('\uFEFF#1e90ff')).resolves.toBe('');
      await expect(stored('#1e90ff\uFEFF')).resolves.toBe('');
      // U+0085 NEL IS Rust whitespace: padded hex trims and stores custom.
      await expect(stored('\u0085#1E90FF')).resolves.toBe('#1e90ff');
      await expect(stored('#1e90ff\u0085')).resolves.toBe('#1e90ff');
      await expect(stored('\u0085auto\u0085')).resolves.toBe('auto');
    } finally {
      backendSettings = {};
      invokeMock.mockClear();
    }
  });

  it('leaves the color alone by default and can match each photo', async () => {
    const onChange = vi.fn();
    render(<PhotoSchemeColorControls settings={settings()} onChange={onChange} />);
    expect(screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent).toContain('Don’t change');
    expect(screen.queryByRole('button', { name: /^Color(:|$)/ })).toBeNull();
    await pick('Match each photo');
    expect(onChange).toHaveBeenCalledWith({ photoSchemeColor: 'auto' });
  });

  it('shows the stored auto and malformed values as their modes', async () => {
    const onChange = vi.fn();
    const { rerender } = render(<PhotoSchemeColorControls settings={settings({ photoSchemeColor: 'auto' })} onChange={onChange} />);
    expect(screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent).toContain('Match each photo');
    expect(screen.queryByRole('button', { name: /^Color(:|$)/ })).toBeNull();
    rerender(<PhotoSchemeColorControls settings={settings({ photoSchemeColor: '#not-a-color' })} onChange={onChange} />);
    expect(screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent).toContain('Don’t change');
    expect(screen.queryByRole('button', { name: /^Color(:|$)/ })).toBeNull();
    // Picking Custom from a malformed stored value starts at the Windows blue.
    await pick('Custom color');
    expect(onChange).toHaveBeenCalledWith({ photoSchemeColor: '#0078D4' });
    rerender(<PhotoSchemeColorControls settings={settings({ photoSchemeColor: '' })} onChange={onChange} />);
    expect(screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent).toContain('Don’t change');
  });

  it("stored ' AUTO ' (padded/upper) is the auto mode, and '#abc' follows the backend parse", async () => {
    // Backend PhotoSchemeColor::parse trims and case-folds 'auto', and only
    // accepts 6-digit hex: ' AUTO ' is Auto; '#abc' (3-digit) is NOT a stored
    // fixed color (Unchanged). The controls must mirror that parse — a
    // frontend-only 3-digit expansion or exact-match 'auto' check diverges.
    const onChange = vi.fn();
    const { rerender } = render(<PhotoSchemeColorControls settings={settings({ photoSchemeColor: ' AUTO ' })} onChange={onChange} />);
    expect(screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent).toContain('Match each photo');
    expect(screen.queryByRole('button', { name: /^Color(:|$)/ })).toBeNull();
    rerender(<PhotoSchemeColorControls settings={settings({ photoSchemeColor: 'Auto' })} onChange={onChange} />);
    expect(screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent).toContain('Match each photo');
    rerender(<PhotoSchemeColorControls settings={settings({ photoSchemeColor: '#abc' })} onChange={onChange} />);
    expect(screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent).toContain('Don’t change');
    expect(screen.queryByRole('button', { name: /^Color(:|$)/ })).toBeNull();
    // Guard pin: picking Custom FROM the 3-digit stored value starts at
    // the Windows blue — '#abc' is not a stored custom color to expand
    // ('#AABBCC') or to seed the picker with.
    onChange.mockClear();
    await pick('Custom color');
    expect(onChange).toHaveBeenCalledWith({ photoSchemeColor: '#0078D4' });
    expect(onChange).not.toHaveBeenCalledWith({ photoSchemeColor: '#AABBCC' });
    // Stored 5/7/8-digit hex (round-20 #96): only EXACTLY 6 digits is a
    // stored custom color ('#12345678' is NOT an stored RGBA shorthand
    // here) — every other length reads Unchanged, with or without '#'.
    for (const stored of ['#12345', '12345', '#1234567', '1234567', '#12345678', '12345678']) {
      rerender(<PhotoSchemeColorControls settings={settings({ photoSchemeColor: stored })} onChange={onChange} />);
      expect(screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent, stored).toContain('Don’t change');
      expect(screen.queryByRole('button', { name: /^Color(:|$)/ }), stored).toBeNull();
    }
    // A padded 6-digit hex is a custom color (trimmed), shown normalized.
    rerender(<PhotoSchemeColorControls settings={settings({ photoSchemeColor: ' #1e90ff ' })} onChange={onChange} />);
    expect(screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent).toContain('Custom color');
    expect(screen.getByRole('button', { name: /^Color(:|$)/ }).textContent).toContain('#1E90FF');
    // A BARE 6-digit hex (no '#') is also a stored custom color: the backend
    // parse strips an optional '#', and the controls mirror it — shown
    // normalized with the '#', swatch showing the same RGB.
    rerender(<PhotoSchemeColorControls settings={settings({ photoSchemeColor: '1e90ff' })} onChange={onChange} />);
    expect(screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent).toContain('Custom color');
    expect(screen.getByRole('button', { name: /^Color(:|$)/ }).textContent).toContain('#1E90FF');
    expect((screen.getByRole('button', { name: /^Color(:|$)/ }).querySelector('.color-picker-swatch') as HTMLElement).style.backgroundColor).toBe('rgb(30, 144, 255)');
    // UPPERCASE bare hex: the backend parse accepts 6-digit hex in any case
    // (with optional '#'), so '1E90FF' is the same stored custom color,
    // shown normalized '#1E90FF' with the same swatch RGB.
    rerender(<PhotoSchemeColorControls settings={settings({ photoSchemeColor: '1E90FF' })} onChange={onChange} />);
    expect(screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent).toContain('Custom color');
    expect(screen.getByRole('button', { name: /^Color(:|$)/ }).textContent).toContain('#1E90FF');
    expect((screen.getByRole('button', { name: /^Color(:|$)/ }).querySelector('.color-picker-swatch') as HTMLElement).style.backgroundColor).toBe('rgb(30, 144, 255)');
    // UPPERCASE stored '#'-hex likewise (the picker-trigger normalization
    // uppercases, so '#FF00AA' displays as itself, same custom mode).
    rerender(<PhotoSchemeColorControls settings={settings({ photoSchemeColor: '#FF00AA' })} onChange={onChange} />);
    expect(screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent).toContain('Custom color');
    expect(screen.getByRole('button', { name: /^Color(:|$)/ }).textContent).toContain('#FF00AA');
    expect((screen.getByRole('button', { name: /^Color(:|$)/ }).querySelector('.color-picker-swatch') as HTMLElement).style.backgroundColor).toBe('rgb(255, 0, 170)');
  });

  it('starts a custom color from the Windows blue and shows the picker', async () => {
    const onChange = vi.fn();
    const { rerender } = render(<PhotoSchemeColorControls settings={settings()} onChange={onChange} />);
    await pick('Custom color');
    expect(onChange).toHaveBeenCalledWith({ photoSchemeColor: '#0078D4' });
    rerender(<PhotoSchemeColorControls settings={settings({ photoSchemeColor: '#1e90ff' })} onChange={onChange} />);
    expect(screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent).toContain('Custom color');
    // The stored custom color is the picker's initial value (normalized).
    expect(screen.getByRole('button', { name: /^Color(:|$)/ }).textContent).toContain('#1E90FF');
    // The trigger swatch shows the stored #1e90ff before anything overwrites it.
    expect((screen.getByRole('button', { name: /^Color(:|$)/ }).querySelector('.color-picker-swatch') as HTMLElement).style.backgroundColor).toBe('rgb(30, 144, 255)');
    // Applying a color in the picker sends that hex (normalized) as the custom color.
    onChange.mockClear();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Color(:|$)/ })); });
    expect((screen.getByRole('textbox', { name: 'Hex' }) as HTMLInputElement).value).toBe('#1E90FF');
    fireEvent.change(screen.getByRole('textbox', { name: 'Hex' }), { target: { value: '#12ab34' } });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Apply' })); });
    expect(onChange.mock.calls).toEqual([[{ photoSchemeColor: '#12AB34' }]]);
    await pick('Don’t change');
    expect(onChange).toHaveBeenLastCalledWith({ photoSchemeColor: '' });
  });

  it('rust-trim scheme parsing: NEL-padded hex is the stored custom color; FEFF-padded "auto" is Don\'t-change (normalizeHex unit + UI)', () => {
    // Desired behavior (round-22 production fix): normalizeHex must
    // trim with the RUST trim set (str::trim via rustTrim), not JS
    // trim(). The sets differ on U+0085 (NEL: Rust yes, JS no) and
    // U+FEFF (JS yes, Rust no) — the backend parse uses Rust trim, so
    // a JS-trimmed normalizeHex diverges on exactly these paddings.
    // Unit legs pin normalizeHex itself:
    expect(normalizeHex('\u0085#1e90ff')).toBe('#1E90FF'); // NEL padding trimmed (Rust)
    expect(normalizeHex('#1e90ff\u0085')).toBe('#1E90FF');
    expect(normalizeHex('\uFEFF#1e90ff')).toBeNull(); // FEFF NOT trimmed (Rust) → not hex
    expect(normalizeHex('#1e90ff\uFEFF')).toBeNull();
    // UI legs through the controls:
    const onChange = vi.fn();
    const { rerender } = render(<PhotoSchemeColorControls settings={settings({ photoSchemeColor: '\u0085#1e90ff' })} onChange={onChange} />);
    // \u0085#hex picks the CUSTOM stored color — and the picker value is
    // THE stored color (#1E90FF), not the #0078D4 fallback a null
    // normalizeHex would seed.
    expect(screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent).toContain('Custom color');
    expect(screen.getByRole('button', { name: /^Color(:|$)/ }).textContent).toContain('#1E90FF');
    expect((screen.getByRole('button', { name: /^Color(:|$)/ }).querySelector('.color-picker-swatch') as HTMLElement).style.backgroundColor).toBe('rgb(30, 144, 255)');
    // \uFEFFauto: FEFF is not Rust trim, so this is NOT 'auto' — it
    // reads as Don't-change, with no color picker.
    rerender(<PhotoSchemeColorControls settings={settings({ photoSchemeColor: '\uFEFFauto' })} onChange={onChange} />);
    expect(screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent).toContain('Don’t change');
    expect(screen.queryByRole('button', { name: /^Color(:|$)/ })).toBeNull();
  });

  it('settings=null renders a disabled Loading placeholder (never poses as "Don’t change")', () => {
    const onChange = vi.fn();
    render(<PhotoSchemeColorControls settings={null} onChange={onChange} />);
    const combo = screen.getByRole('combobox', { name: 'Windows color for photos' }) as HTMLButtonElement;
    expect(combo.textContent).toContain('Loading settings…');
    expect(combo.textContent).not.toContain('Don’t change');
    expect(combo.disabled).toBe(true);
    expect(document.querySelector('.view-subtitle')?.textContent).toBe('Loading settings…');
    // Inert pre-load: activation emits nothing.
    fireEvent.click(combo);
    expect(onChange).not.toHaveBeenCalled();
    expect(screen.queryByRole('option')).toBeNull();
  });

  it('says when Settings turned the Windows color off — and the stored auto/custom mode + picker still show ENABLED', () => {
    // Round-23 #96: the turned-off note changes only the subtitle. A
    // stored 'auto' still reads as Match-each-photo and a stored custom
    // hex still reads Custom with its Color picker present — and
    // neither the combobox nor the picker is disabled by the turned-off
    // state (the stored choice must not be masked as Don't-change).
    const onChange = vi.fn();
    const { rerender } = render(<PhotoSchemeColorControls settings={settings({ adjustWindowsColor: false, photoSchemeColor: 'auto' })} onChange={onChange} />);
    expect(screen.getByText('Turned off in Settings › Windows color.')).toBeTruthy();
    const autoCombo = screen.getByRole('combobox', { name: 'Windows color for photos' }) as HTMLButtonElement;
    expect(autoCombo.textContent).toContain('Match each photo');
    expect(autoCombo.disabled).toBe(false);
    expect(screen.queryByRole('button', { name: /^Color(:|$)/ })).toBeNull();
    rerender(<PhotoSchemeColorControls settings={settings({ adjustWindowsColor: false, photoSchemeColor: '#1e90ff' })} onChange={onChange} />);
    expect(screen.getByText('Turned off in Settings › Windows color.')).toBeTruthy();
    const customCombo = screen.getByRole('combobox', { name: 'Windows color for photos' }) as HTMLButtonElement;
    expect(customCombo.textContent).toContain('Custom color');
    expect(customCombo.disabled).toBe(false);
    const picker = screen.getByRole('button', { name: /^Color(:|$)/ }) as HTMLButtonElement;
    expect(picker.textContent).toContain('#1E90FF');
    expect(picker.disabled).toBe(false);
  });

  it('turned-off PICK change: an option pick while adjustWindowsColor is off still emits onChange (mode retained, flag untouched)', async () => {
    // Round-24 #96: the turned-off state must not eat the change. Picking
    // a new mode while off emits ONLY the photoSchemeColor patch — the
    // adjustWindowsColor flag itself is NOT flipped on by the pick (the
    // stored mode is retained/recorded for when the user re-enables).
    const onChange = vi.fn();
    const { rerender } = render(<PhotoSchemeColorControls settings={settings({ adjustWindowsColor: false, photoSchemeColor: '#1e90ff' })} onChange={onChange} />);
    expect(screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent).toContain('Custom color');
    await pick('Match each photo');
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(onChange).toHaveBeenCalledWith({ photoSchemeColor: 'auto' });
    // And the reverse direction while still off: Don't-change from 'auto'.
    onChange.mockClear();
    rerender(<PhotoSchemeColorControls settings={settings({ adjustWindowsColor: false, photoSchemeColor: 'auto' })} onChange={onChange} />);
    expect(screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent).toContain('Match each photo');
    await pick('Don’t change');
    expect(onChange).toHaveBeenCalledWith({ photoSchemeColor: '' });
  });

  it('round-55 #95: NON-STRING stored photoSchemeColor (number/object/array/boolean/null) reads as unset Don\'t-change without throwing; picking Custom from it starts at the Windows blue', async () => {
    const onChange = vi.fn();
    for (const bad of [42, { hex: '#1e90ff' }, ['#1e90ff'], true, null] as never[]) {
      const view = render(<PhotoSchemeColorControls settings={settings({ photoSchemeColor: bad })} onChange={onChange} />);
      expect(screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent, JSON.stringify(bad)).toContain('Don’t change');
      expect(screen.queryByRole('button', { name: /^Color(:|$)/ }), JSON.stringify(bad)).toBeNull();
      view.unmount();
      cleanup();
    }
    const view = render(<PhotoSchemeColorControls settings={settings({ photoSchemeColor: 42 } as never)} onChange={onChange} />);
    await pick('Custom color');
    expect(onChange).toHaveBeenCalledWith({ photoSchemeColor: '#0078D4' });
    view.unmount();
  });

  it('round-55 #95: THROWING photoSchemeColor and adjustWindowsColor getters degrade to unset/not-off instead of throwing the controls render', () => {
    const onChange = vi.fn();
    const hostileScheme = { adjustWindowsColor: true } as Record<string, unknown>;
    Object.defineProperty(hostileScheme, 'photoSchemeColor', {
      configurable: true, enumerable: true,
      get() { throw new Error('photoSchemeColor getter exploded55'); },
    });
    expect(() => render(<PhotoSchemeColorControls settings={hostileScheme as never} onChange={onChange} />)).not.toThrow();
    expect(screen.getByRole('combobox', { name: 'Windows color for photos' }).textContent).toContain('Don’t change');
    expect(screen.queryByRole('button', { name: /^Color(:|$)/ })).toBeNull();
    cleanup();
    // Throwing adjustWindowsColor getter: reads as NOT turned off —
    // no turned-off note, controls enabled (never poses as off).
    const hostileFlag = { photoSchemeColor: 'auto' } as Record<string, unknown>;
    Object.defineProperty(hostileFlag, 'adjustWindowsColor', {
      configurable: true, enumerable: true,
      get() { throw new Error('adjustWindowsColor getter exploded55'); },
    });
    expect(() => render(<PhotoSchemeColorControls settings={hostileFlag as never} onChange={onChange} />)).not.toThrow();
    expect(screen.queryByText('Turned off in Settings › Windows color.')).toBeNull();
    const combo = screen.getByRole('combobox', { name: 'Windows color for photos' }) as HTMLButtonElement;
    expect(combo.textContent).toContain('Match each photo');
    expect(combo.disabled).toBe(false);
  });
});
