// @vitest-environment jsdom
// tests/propertyInspectorComponent.test.tsx — dynamic project.json controls
import React from 'react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';

const invokeMock = vi.fn(async (_cmd: string, _args?: unknown): Promise<unknown> => null);
const defaultDialogOpen = async (_opts: unknown): Promise<string | null> => '/Users/ian/Pictures/logo.png';
const dialogOpenMock = vi.fn(defaultDialogOpen);
vi.mock('@tauri-apps/api/core', () => ({ invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args) }));
vi.mock('@tauri-apps/plugin-dialog', () => ({ open: (opts: unknown) => dialogOpenMock(opts) }));
// Round-46 #95: shell-opener spy for markdown-link click routing (the
// real plugin would IPC through the mocked core invoke; spying the
// module pins the routing decision itself).
const shellOpenMock = vi.fn(async (_href: string): Promise<void> => undefined);
vi.mock('@tauri-apps/plugin-shell', () => ({ open: (href: string) => shellOpenMock(href) }));

import {
  PropertyInspector,
  evaluatePropertyCondition,
  hexToWeColor,
  relativizeToInstallDir,
  weColorToHex,
} from '../src/components/PropertyInspector';
import { DetailsDrawer } from '../src/components/DetailsDrawer';
import { useAppStore } from '../src/store/useAppStore';
import { useFeedback } from '../src/store/feedback';
import type { ProjectJsonSchema, UniversalAdjustments } from '../src/types/ipc';

const adjustments: UniversalAdjustments = {
  volume: 0.5, muted: false, audioSensitivity: 1, playbackSpeed: 1, fitMode: 'fill', zoom: 1,
  offsetX: 0, offsetY: 0, brightness: 0, contrast: 1, saturation: 1, hueShift: 0,
};

const project: ProjectJsonSchema = {
  title: 'Neon Rain',
  type: 'scene',
  file: 'scene.json',
  general: {
    localization: { 'en-us': { ui_rain: 'Rain Speed', ui_clear: 'Clear', ui_storm: 'Storm' } },
    properties: {
      zgroup: { type: 'group', text: '<b>Weather</b>', order: 0 },
      enable_rain: { type: 'bool', text: 'Enable Rain', order: 1, value: true },
      rain_speed: { type: 'slider', text: 'ui_rain', order: 2, min: 0, max: 2, fraction: true, value: 1, condition: 'enable_rain.value == true' },
      mode: { type: 'combo', text: 'Mode', order: 3, value: 0, options: [{ label: 'ui_clear', value: 0 }, { label: 'ui_storm', value: 2 }] },
      color: { type: 'color', text: 'ui_browse_properties_scheme_color', order: 4, value: '1 0 0' },
      logo: { type: 'file', text: 'Logo', order: 5 },
      // `textinput` is the editable text type (WE `text` is a display-only
      // description): the caption assertions below exercise an editable
      // input's stored-null/empty/default handling, which is textinput's.
      caption: { type: 'textinput', text: 'Caption', order: 6, value: 'hi', condition: 'mode.value == 2' },
    },
  },
};

beforeEach(() => {
  invokeMock.mockClear();
  // Round-20 #97: the scenetexture/directory leg below mockReset()s the
  // dialog mock, deleting its default implementation — without restoring
  // it here, every LATER file-dialog test would get `undefined` instead
  // of the logo path. Reset + re-install the default before each test.
  dialogOpenMock.mockReset();
  dialogOpenMock.mockImplementation(defaultDialogOpen);
  shellOpenMock.mockClear();
  shellOpenMock.mockResolvedValue(undefined);
});
afterEach(cleanup);

function renderInspector(values: Record<string, string | number | boolean>, usedProject: ProjectJsonSchema = project, installDir?: string, active = true, onWriteError?: (error: unknown) => void, onDialogError?: (error: unknown) => void) {
  const onPropertyChange = vi.fn();
  const onAdjustmentChange = vi.fn();
  const element = (activeProp: boolean) => (
    <PropertyInspector
      wallpaperId="workshop:1"
      project={usedProject}
      installDir={installDir}
      values={values}
      adjustments={adjustments}
      onPropertyChange={onPropertyChange}
      onAdjustmentChange={onAdjustmentChange}
      onWriteError={onWriteError}
      onDialogError={onDialogError}
      active={activeProp}
    />
  );
  const { container, unmount, rerender } = render(element(active));
  // Re-render with a toggled `active` (drawer open/closed) keeping the
  // same spies — the usershortcut disarm pin drives the drawer through
  // this, exactly like DetailsDrawer's inert-but-mounted hosting.
  const rerenderActive = (activeProp: boolean) => rerender(element(activeProp));
  return { onPropertyChange, onAdjustmentChange, container, unmount, rerenderActive };
}

describe('<PropertyInspector />', () => {
  it('renders localized, ordered controls and hides properties whose condition is false', () => {
    renderInspector({ enable_rain: true, mode: 0 });
    expect(screen.getByText('Weather')).toBeTruthy(); // HTML stripped from group label
    expect(screen.getByText('Rain Speed')).toBeTruthy(); // localized slider label
    const mode = screen.getByRole('combobox', { name: 'Mode' });
    fireEvent.keyDown(mode, { key: 'ArrowDown' });
    expect(screen.getByRole('option', { name: 'Storm' })).toBeTruthy(); // localized combo option
    fireEvent.keyDown(mode, { key: 'Escape' });
    expect(screen.queryByRole('listbox')).toBeNull();
    expect(screen.queryByText('Caption')).toBeNull(); // mode != 2
    expect(screen.getByRole('button', { name: /^Scheme Color:/ })).toBeTruthy();
    expect(screen.getByText('#FF0000')).toBeTruthy();
  });

  it('falls back to the project.json defaults for values not stored yet', () => {
    renderInspector({});
    // Displayed values fall back to each property's project.json default.
    expect((screen.getByRole('checkbox', { name: 'Enable Rain' }) as HTMLInputElement).checked).toBe(true);
    expect(screen.getByRole('combobox', { name: 'Mode' }).textContent).toContain('Clear');
    expect(screen.getByText('#FF0000')).toBeTruthy();
    expect(screen.queryByText('Caption')).toBeNull();
    // The condition-gated slider shows from defaults alone: enable_rain's
    // project.json default is true, so with nothing stored the Rain Speed
    // slider appears at its own default of 1.
    expect(screen.getByText('Rain Speed')).toBeTruthy();
    expect(screen.getByText('1.00')).toBeTruthy();
  });

  it('shows defaults (and dependent visibility) for STORED-null values, not just missing ones', () => {
    // A stored null is distinct from absent in the backend row: the rendered
    // inspector must fall back to the project.json default for display AND
    // judge dependent visibility against that default (enable_rain null ->
    // default true -> Rain Speed visible; mode null -> default 0 -> Caption
    // hidden). Pinning only the evaluator would miss a render path that
    // treated null as the value itself.
    renderInspector({ enable_rain: null, mode: null, caption: null } as never);
    expect((screen.getByRole('checkbox', { name: 'Enable Rain' }) as HTMLInputElement).checked).toBe(true);
    expect(screen.getByText('Rain Speed')).toBeTruthy();
    expect(screen.getByText('1.00')).toBeTruthy();
    expect(screen.queryByText('Caption')).toBeNull();
  });

  it('implicit defaults (NO value in the definition): dependents are judged against the DISPLAYED implicit default per type', () => {
    // effectiveValues substitutes when prop.value is ABSENT: bool -> false,
    // slider -> min (0 when no finite min), text/textinput/combo -> ''.
    // A condition on such a gate must judge THAT displayed value — not
    // missing/undefined, and not a hardcoded 0/true.
    const implicitProject: ProjectJsonSchema = {
      title: 'Implicit Defaults',
      type: 'scene',
      file: 'scene.json',
      general: {
        properties: {
          gate_bool: { type: 'bool', text: 'Gate Bool', order: 0 },
          dep_bool_false: { type: 'textinput', text: 'Dep Bool False', order: 1, condition: 'gate_bool.value == false' },
          dep_bool_true: { type: 'textinput', text: 'Dep Bool True', order: 2, condition: 'gate_bool.value == true' },
          gate_slider: { type: 'slider', text: 'Gate Slider', order: 3, min: 5, max: 10 },
          dep_slider_min: { type: 'textinput', text: 'Dep Slider Min', order: 4, condition: 'gate_slider.value == 5' },
          dep_slider_zero: { type: 'textinput', text: 'Dep Slider Zero', order: 5, condition: 'gate_slider.value == 0' },
          gate_slider_nomin: { type: 'slider', text: 'Gate Slider Nomin', order: 6, max: 10 },
          dep_slidernomin_zero: { type: 'textinput', text: 'Dep SliderNomin Zero', order: 7, condition: 'gate_slider_nomin.value == 0' },
          gate_text: { type: 'textinput', text: 'Gate Text', order: 8 },
          dep_text_empty: { type: 'textinput', text: 'Dep Text Empty', order: 9, condition: "gate_text.value == ''" },
          dep_text_x: { type: 'textinput', text: 'Dep Text X', order: 10, condition: "gate_text.value == 'x'" },
          gate_combo: { type: 'combo', text: 'Gate Combo', order: 11, options: [{ label: 'Low', value: 'low' }, { label: 'High', value: 'high' }] },
          dep_combo_empty: { type: 'textinput', text: 'Dep Combo Empty', order: 12, condition: "gate_combo.value == ''" },
          dep_combo_low: { type: 'textinput', text: 'Dep Combo Low', order: 13, condition: "gate_combo.value == 'low'" },
        },
      },
    };
    const assertImplicit = (label: string) => {
      // bool gate: displayed unchecked; == false dependent shown, == true hidden.
      expect((screen.getByRole('checkbox', { name: 'Gate Bool' }) as HTMLInputElement).checked, label).toBe(false);
      expect(screen.getByRole('textbox', { name: 'Dep Bool False' }), label).toBeTruthy();
      expect(screen.queryByRole('textbox', { name: 'Dep Bool True' }), label).toBeNull();
      // slider gates: displayed at min (5) / at 0 with no finite min.
      // (The UniversalAdjustments section renders its own range inputs
      // first; the two gate sliders are the LAST two range inputs.)
      const ranges = [...document.querySelectorAll('input[type="range"]')].map((el) => (el as HTMLInputElement).value);
      expect(ranges.slice(-2), label).toEqual(['5', '0']);
      expect(screen.getByRole('textbox', { name: 'Dep Slider Min' }), label).toBeTruthy();
      expect(screen.queryByRole('textbox', { name: 'Dep Slider Zero' }), label).toBeNull();
      expect(screen.getByRole('textbox', { name: 'Dep SliderNomin Zero' }), label).toBeTruthy();
      // text gate: displayed empty; == '' dependent shown, == 'x' hidden.
      expect((screen.getByRole('textbox', { name: 'Gate Text' }) as HTMLInputElement).value, label).toBe('');
      expect(screen.getByRole('textbox', { name: 'Dep Text Empty' }), label).toBeTruthy();
      expect(screen.queryByRole('textbox', { name: 'Dep Text X' }), label).toBeNull();
      // combo gate: displayed placeholder (no option matches ''); == ''
      // dependent shown, == 'low' hidden.
      expect(screen.getByRole('combobox', { name: 'Gate Combo' }).textContent, label).toContain('Select…');
      expect(screen.getByRole('textbox', { name: 'Dep Combo Empty' }), label).toBeTruthy();
      expect(screen.queryByRole('textbox', { name: 'Dep Combo Low' }), label).toBeNull();
    };
    // Missing values: implicit defaults apply.
    renderInspector({}, implicitProject);
    assertImplicit('missing');
    cleanup();
    // Stored-null values: the SAME implicit defaults apply (null substitutes
    // then deletes only when no implicit form exists — these all have one).
    renderInspector({
      gate_bool: null, gate_slider: null, gate_slider_nomin: null, gate_text: null, gate_combo: null,
    } as never, implicitProject);
    assertImplicit('stored-null');
    cleanup();
    // Definition-null values (`"value": null` in project.json): NO explicit
    // default either — the same implicit form applies (never a literal null
    // substitute judged by dependents).
    const nullDefProject = {
      ...implicitProject,
      general: {
        ...implicitProject.general,
        properties: Object.fromEntries(
          Object.entries(implicitProject.general!.properties!).map(([k, p]) => [k, { ...p, value: null }]),
        ),
      },
    } as unknown as ProjectJsonSchema;
    renderInspector({}, nullDefProject);
    assertImplicit('definition-null');
  });

  it('renders combo and text DEFAULTS for stored-null values (null is not the empty/placeholder value)', () => {
    // Combo: a stored null must render the project default OPTION ('Clear',
    // value 0), not the dropdown placeholder an absent/empty value shows.
    renderInspector({ enable_rain: true, mode: null } as never);
    const combo = screen.getByRole('combobox', { name: 'Mode' });
    expect(combo.textContent).toContain('Clear');
    expect(combo.textContent).not.toContain('Select…');
    cleanup();
    // Text: with the dependent condition satisfied (mode 2), a stored-null
    // caption renders its project default 'hi', not an empty textbox.
    renderInspector({ enable_rain: true, mode: 2, caption: null } as never);
    expect((screen.getByRole('textbox', { name: 'Caption' }) as HTMLInputElement).value).toBe('hi');
    cleanup();
    // Contrast control (distinguishes null from a genuinely empty stored
    // value): an explicitly empty string DOES render empty.
    renderInspector({ enable_rain: true, mode: 2, caption: '' });
    expect((screen.getByRole('textbox', { name: 'Caption' }) as HTMLInputElement).value).toBe('');
  });

  it('usershortcut: renders assign button, captures the next key combo, and disarms when the drawer closes', async () => {
    const shortcutProject: ProjectJsonSchema = {
      title: 'Shortcuts',
      type: 'scene',
      file: 'scene.json',
      general: {
        properties: {
          toggle: { type: 'usershortcut', text: 'Toggle Effect', order: 0, value: 'ctrl+alt+t' },
          unassigned: { type: 'usershortcut', text: 'Unassigned Shortcut', order: 1 },
        },
      },
    };
    const { onPropertyChange, rerenderActive } = renderInspector({}, shortcutProject);
    // Rendered: an assigned value shows as the button label; an empty one
    // offers "Assign shortcut". Both carry the assign aria-label.
    const toggleButton = screen.getByRole('button', { name: /Assign shortcut for Toggle Effect/ });
    expect(toggleButton.textContent).toBe('ctrl+alt+t');
    expect(toggleButton.getAttribute('aria-pressed')).toBe('false');
    expect(screen.getByRole('button', { name: /Assign shortcut for Unassigned Shortcut/ }).textContent).toBe('Assign shortcut');
    // Assign: click arms capture (button flips to the press-a-key prompt),
    // the next non-modifier keydown writes "<modifiers>+<key>" lowercased.
    fireEvent.click(toggleButton);
    expect(toggleButton.textContent).toContain('Press a key… (Esc to cancel)');
    expect(toggleButton.getAttribute('aria-pressed')).toBe('true');
    // A bare modifier press alone does not assign (still capturing) — for
    // EVERY modifier key, not just Control.
    for (const mod of [
      { key: 'Control', ctrlKey: true },
      { key: 'Alt', altKey: true },
      { key: 'Meta', metaKey: true },
      { key: 'Shift', shiftKey: true },
      { key: 'AltGraph' },
      { key: 'CapsLock' },
      { key: 'Process' },
    ]) {
      fireEvent.keyDown(document, mod);
      expect(onPropertyChange, mod.key).not.toHaveBeenCalled();
      expect(toggleButton.textContent, mod.key).toContain('Press a key…');
    }
    // An IME-composing keydown must not assign either: composition input
    // (key 'k' while isComposing) is not a chosen shortcut yet.
    fireEvent.keyDown(document, { key: 'k', ctrlKey: true, isComposing: true });
    expect(onPropertyChange).not.toHaveBeenCalled();
    expect(toggleButton.textContent).toContain('Press a key…');
    // Dead-key compositions, unidentified keys, and the IME keyCode-229
    // signal are likewise not a chosen shortcut: none assigns, and the
    // capture STAYS armed for the real key choice that follows.
    for (const dead of [
      { key: 'Dead', ctrlKey: true },
      { key: 'Unidentified', ctrlKey: true },
      { key: 'k', ctrlKey: true, keyCode: 229 },
    ]) {
      fireEvent.keyDown(document, dead);
      expect(onPropertyChange, JSON.stringify(dead)).not.toHaveBeenCalled();
      expect(toggleButton.textContent, JSON.stringify(dead)).toContain('Press a key…');
      expect(toggleButton.getAttribute('aria-pressed'), JSON.stringify(dead)).toBe('true');
    }
    // Space is a real assignable key, named 'space' (not a literal ' ').
    fireEvent.keyDown(document, { key: ' ', ctrlKey: true });
    expect(onPropertyChange).toHaveBeenCalledWith('toggle', 'ctrl+space');
    expect(invokeMock).toHaveBeenCalledWith('monitor_update_property', {
      wallpaperId: 'workshop:1', propKey: 'toggle', propValue: 'ctrl+space',
    });
    onPropertyChange.mockClear();
    invokeMock.mockClear();
    // Let the space write SETTLE: the shared WriteQueue runs one write at
    // a time, so the next assignment's flush queues behind the still
    // in-flight space write until its promise settles (microtask).
    await act(async () => {});
    fireEvent.click(toggleButton);
    expect(toggleButton.getAttribute('aria-pressed')).toBe('true');
    fireEvent.keyDown(document, { key: 'K', ctrlKey: true, shiftKey: true });
    expect(onPropertyChange).toHaveBeenCalledWith('toggle', 'ctrl+shift+k');
    expect(invokeMock).toHaveBeenCalledWith('monitor_update_property', {
      wallpaperId: 'workshop:1', propKey: 'toggle', propValue: 'ctrl+shift+k',
    });
    expect(toggleButton.getAttribute('aria-pressed')).toBe('false');
    onPropertyChange.mockClear();
    invokeMock.mockClear();
    await act(async () => {});
    // Alt/Meta COMPOSITIONS (the alone-modifier pins above only prove the
    // bare presses don't assign): each modifier joins the combo in
    // ctrl/alt/shift/meta order, and Space names 'space' under Alt too.
    for (const [event, expected] of [
      [{ key: 'k', altKey: true }, 'alt+k'],
      [{ key: 'k', metaKey: true }, 'meta+k'],
      [{ key: 'K', ctrlKey: true, altKey: true, shiftKey: true, metaKey: true }, 'ctrl+alt+shift+meta+k'],
      [{ key: ' ', altKey: true }, 'alt+space'],
    ] as const) {
      fireEvent.click(toggleButton);
      expect(toggleButton.getAttribute('aria-pressed')).toBe('true');
      fireEvent.keyDown(document, event);
      expect(onPropertyChange, expected).toHaveBeenCalledWith('toggle', expected);
      expect(invokeMock, expected).toHaveBeenCalledWith('monitor_update_property', {
        wallpaperId: 'workshop:1', propKey: 'toggle', propValue: expected,
      });
      expect(toggleButton.getAttribute('aria-pressed')).toBe('false');
      onPropertyChange.mockClear();
      invokeMock.mockClear();
      await act(async () => {});
    }
    // Escape cancels an armed capture without assigning.
    fireEvent.click(toggleButton);
    expect(toggleButton.getAttribute('aria-pressed')).toBe('true');
    fireEvent.keyDown(document, { key: 'Escape' });
    expect(toggleButton.getAttribute('aria-pressed')).toBe('false');
    expect(onPropertyChange).not.toHaveBeenCalled();
    // Closed-drawer disarm: arm again, then deactivate (drawer closed but
    // inspector still mounted). Capture must disarm at once — the button
    // drops back to its idle label — and a later keypress anywhere must
    // NOT assign (no global listener while inactive).
    fireEvent.click(toggleButton);
    expect(toggleButton.getAttribute('aria-pressed')).toBe('true');
    rerenderActive(false);
    expect(toggleButton.getAttribute('aria-pressed')).toBe('false');
    expect(toggleButton.textContent).not.toContain('Press a key…');
    fireEvent.keyDown(document, { key: 'x', ctrlKey: true });
    expect(onPropertyChange).not.toHaveBeenCalled();
    expect(invokeMock).not.toHaveBeenCalledWith('monitor_update_property', expect.objectContaining({ propKey: 'toggle' }));
    // Reopening (active again) does not resurrect the abandoned capture:
    // keys still assign nothing until the button is clicked again.
    rerenderActive(true);
    fireEvent.keyDown(document, { key: 'y', ctrlKey: true });
    expect(onPropertyChange).not.toHaveBeenCalled();
  });

  it('usershortcut capture disarms through the REAL DetailsDrawer close button (App-style slot harness)', () => {
    // The prop-toggle pin in the usershortcut test above drives `active`
    // synthetically. This leg goes through the actual close path: a
    // harness mirroring App's slot (inert-but-mounted while closed) whose
    // onClose is wired to the drawer's OWN close button, so disarming must
    // survive the real button → onClose → active=false transition.
    const shortcutProject: ProjectJsonSchema = {
      title: 'Shortcuts',
      type: 'scene',
      file: 'scene.json',
      general: {
        properties: {
          toggle: { type: 'usershortcut', text: 'Toggle Effect', order: 0, value: 'ctrl+alt+t' },
        },
      },
    };
    const initial = useAppStore.getState();
    useAppStore.setState({
      wallpapers: [{
        wallpaperId: 'workshop:1', title: 'Shortcuts', type: 'scene', bytes: 1,
        installDir: '/walls/scene1', projectJson: shortcutProject,
        userProperties: { toggle: 'ctrl+alt+t' }, adjustments, isFavorite: false, windowsOnly: false,
      } as never],
      selectedWallpaperId: 'workshop:1',
      selectedMonitorId: 'DISPLAY-1',
      monitors: [{ monitorId: 'DISPLAY-1', activeSource: { kind: 'workshop', wallpaperId: 'workshop:1' }, activeWallpaperId: 'workshop:1' }] as never,
      selectedPlaylistId: null,
    });
    try {
      const Harness = () => {
        const [show, setShow] = React.useState(true);
        const closeRef = React.useRef<HTMLButtonElement>(null);
        return (
          <div className="workspace-body">
            <div className="inspector-slot" inert={!show} aria-hidden={!show}>
              <DetailsDrawer active={show} closeRef={closeRef} onClose={() => setShow(false)} onNavigate={() => {}} />
            </div>
          </div>
        );
      };
      render(<Harness />);
      const toggleButton = screen.getByRole('button', { name: /Assign shortcut for Toggle Effect/ });
      fireEvent.click(toggleButton);
      expect(toggleButton.getAttribute('aria-pressed')).toBe('true');
      expect(toggleButton.textContent).toContain('Press a key…');
      // The REAL close button inside the drawer.
      fireEvent.click(screen.getByRole('button', { name: 'Close wallpaper details' }));
      // Still mounted (inert slot — hidden from role queries while closed,
      // hence hidden:true), but disarmed at once…
      expect(screen.getByRole('button', { name: /Assign shortcut for Toggle Effect/, hidden: true })).toBe(toggleButton);
      expect(toggleButton.getAttribute('aria-pressed')).toBe('false');
      expect(toggleButton.textContent).not.toContain('Press a key…');
      // …and a later keypress anywhere assigns nothing (no live listener).
      invokeMock.mockClear();
      fireEvent.keyDown(document, { key: 'x', ctrlKey: true });
      expect(invokeMock).not.toHaveBeenCalledWith('monitor_update_property', expect.objectContaining({ propKey: 'toggle' }));
    } finally {
      useAppStore.setState(initial, true);
    }
  });

  it('degrades a combo with non-array options instead of throwing (string / object / number forms)', () => {
    for (const options of ['not-an-array', { label: 'Storm', value: 2 }, 42] as never[]) {
      const badProject: ProjectJsonSchema = {
        ...project,
        general: {
          ...project.general,
          properties: {
            ...project.general!.properties,
            mode: { type: 'combo', text: 'Mode', order: 3, value: 0, options } as never,
          },
        },
      };
      expect(() => renderInspector({ enable_rain: true, mode: 0 }, badProject), String(options)).not.toThrow();
      const combo = screen.getByRole('combobox', { name: 'Mode' }) as HTMLButtonElement;
      // No usable options: the control renders inert (disabled placeholder),
      // and the rest of the inspector still rendered around it.
      expect(combo.disabled).toBe(true);
      expect(combo.textContent).toContain('Select…');
      expect(screen.getByText('Rain Speed')).toBeTruthy();
      cleanup();
    }
  });

  it('round-54 #95: combo LENGTH clamp — hostile options.length values are clamped/guarded: huge and Infinity lengths cap at 10000 reads (real options still render), a fractional length floors, and negative/NaN lengths read as NO options (disabled placeholder) instead of spinning or throwing', async () => {
    const realOptions = [
      { label: 'ui_clear', value: 0 },
      { label: 'ui_storm', value: 2 },
      { label: 'Extra54', value: 7 },
    ];
    const lyingLength = (reported: number) => new Proxy(realOptions, {
      get(target, prop, receiver) {
        if (prop === 'length') return reported;
        return Reflect.get(target, prop, receiver);
      },
    });
    const renderWith = (options: unknown) => {
      const badProject: ProjectJsonSchema = {
        ...project,
        general: {
          ...project.general,
          properties: {
            ...project.general!.properties,
            mode: { type: 'combo', text: 'Mode', order: 3, value: 0, options } as never,
          },
        },
      };
      expect(() => renderInspector({ enable_rain: true, mode: 0 }, badProject)).not.toThrow();
      return screen.getByRole('combobox', { name: 'Mode' }) as HTMLButtonElement;
    };
    const optionNames = async () => {
      await act(async () => { fireEvent.click(screen.getByRole('combobox', { name: 'Mode' })); });
      return screen.getAllByRole('option').map((o) => o.textContent);
    };
    try {
      // Huge length: clamped — render completes, the 3 real options show.
      let combo = renderWith(lyingLength(1_000_000_000));
      expect(combo.disabled).toBe(false);
      expect(await optionNames()).toEqual(['Clear', 'Storm', 'Extra54']);
      cleanup();
      // Infinity length: finite cap applies the same way.
      combo = renderWith(lyingLength(Number.POSITIVE_INFINITY));
      expect(await optionNames()).toEqual(['Clear', 'Storm', 'Extra54']);
      cleanup();
      // Fractional length floors: 2.9 → first 2 options only.
      combo = renderWith(lyingLength(2.9));
      expect(await optionNames()).toEqual(['Clear', 'Storm']);
      cleanup();
      // Negative length → no options (disabled placeholder, no throw).
      combo = renderWith(lyingLength(-5));
      expect(combo.disabled).toBe(true);
      expect(combo.textContent).toContain('Select…');
      cleanup();
      // NaN length → no options.
      combo = renderWith(lyingLength(Number.NaN));
      expect(combo.disabled).toBe(true);
      expect(combo.textContent).toContain('Select…');
    } finally {
      cleanup();
    }
  });

  it('round-55 #95: stored INVALID combo/file/directory/usershortcut values fall back to the DEFINITION default in BOTH control display and condition judgement (sanitizeStoredValue parity)', () => {
    const gatesProject: ProjectJsonSchema = {
      title: 'Invalid Stored Defaults',
      type: 'scene',
      file: 'scene.json',
      general: {
        properties: {
          gate_combo: { type: 'combo', text: 'Gate Combo', order: 0, value: 'low', options: [{ label: 'Low', value: 'low' }, { label: 'High', value: 'high' }] },
          dep_combo_low: { type: 'textinput', text: 'Dep Combo Low', order: 1, condition: "gate_combo.value == 'low'" },
          dep_combo_bogus: { type: 'textinput', text: 'Dep Combo Bogus', order: 2, condition: "gate_combo.value == 'bogus'" },
          gate_file: { type: 'file', text: 'Gate File', order: 3, value: '/def/file.png' },
          dep_file_def: { type: 'textinput', text: 'Dep File Def', order: 4, condition: "gate_file.value == '/def/file.png'" },
          dep_file_bogus: { type: 'textinput', text: 'Dep File Bogus', order: 5, condition: "gate_file.value == 'bogus'" },
          gate_tex: { type: 'scenetexture', text: 'Gate Texture', order: 6, value: 'tex/def.png' },
          dep_tex_def: { type: 'textinput', text: 'Dep Tex Def', order: 7, condition: "gate_tex.value == 'tex/def.png'" },
          gate_dir: { type: 'directory', text: 'Gate Directory', order: 8, value: '/def/dir' },
          dep_dir_def: { type: 'textinput', text: 'Dep Dir Def', order: 9, condition: "gate_dir.value == '/def/dir'" },
          gate_shortcut: { type: 'usershortcut', text: 'Gate Shortcut', order: 10, value: 'ctrl+alt+x' },
          dep_shortcut_def: { type: 'textinput', text: 'Dep Shortcut Def', order: 11, condition: "gate_shortcut.value == 'ctrl+alt+x'" },
          dep_shortcut_empty: { type: 'textinput', text: 'Dep Shortcut Empty', order: 12, condition: "gate_shortcut.value == ''" },
        },
      },
    };
    const assertDefaults = (label: string) => {
      // Combo display + condition both judge the definition default 'low'.
      expect(screen.getByRole('combobox', { name: 'Gate Combo' }).textContent, label).toContain('Low');
      expect(screen.getByRole('textbox', { name: 'Dep Combo Low' }), label).toBeTruthy();
      expect(screen.queryByRole('textbox', { name: 'Dep Combo Bogus' }), label).toBeNull();
      // File: basename of the definition default is displayed.
      const fileBtn = screen.getByRole('button', { name: /Choose file for Gate File/ });
      expect(fileBtn.textContent, label).toContain('file.png');
      expect(fileBtn.getAttribute('aria-label'), label).toContain('/def/file.png');
      expect(screen.getByRole('textbox', { name: 'Dep File Def' }), label).toBeTruthy();
      expect(screen.queryByRole('textbox', { name: 'Dep File Bogus' }), label).toBeNull();
      // Scenetexture: same file-family fallback.
      const texBtn = screen.getByRole('button', { name: /Choose file for Gate Texture/ });
      expect(texBtn.textContent, label).toContain('def.png');
      expect(screen.getByRole('textbox', { name: 'Dep Tex Def' }), label).toBeTruthy();
      // Directory: basename of the definition default.
      const dirBtn = screen.getByRole('button', { name: /Choose folder for Gate Directory/ });
      expect(dirBtn.textContent, label).toContain('dir');
      expect(screen.getByRole('textbox', { name: 'Dep Dir Def' }), label).toBeTruthy();
      // Usershortcut: definition default shown, emptiness does not leak.
      expect(screen.getByRole('button', { name: /Assign shortcut for Gate Shortcut/ }).textContent, label).toBe('ctrl+alt+x');
      expect(screen.getByRole('textbox', { name: 'Dep Shortcut Def' }), label).toBeTruthy();
      expect(screen.queryByRole('textbox', { name: 'Dep Shortcut Empty' }), label).toBeNull();
    };
    // Combo invalids: non-option string, non-scalar object, unmatched number.
    for (const bad of ['bogus', { weird: 1 }, 999] as never[]) {
      renderInspector({ gate_combo: bad } as never, gatesProject);
      assertDefaults(`combo=${JSON.stringify(bad)}`);
      cleanup();
    }
    // File invalid: non-scalar object falls back to the definition path.
    renderInspector({ gate_file: { weird: 1 } } as never, gatesProject);
    assertDefaults('file=object');
    cleanup();
    // Directory invalid: array falls back to the definition path.
    renderInspector({ gate_dir: [] } as never, gatesProject);
    assertDefaults('directory=array');
    cleanup();
    // Scenetexture invalid: null falls back to the definition path.
    renderInspector({ gate_tex: null } as never, gatesProject);
    assertDefaults('scenetexture=null');
    cleanup();
    // Usershortcut invalids: empty string and non-string scalar -> default.
    renderInspector({ gate_shortcut: '' }, gatesProject);
    assertDefaults("shortcut=''");
    cleanup();
    renderInspector({ gate_shortcut: 42 } as never, gatesProject);
    assertDefaults('shortcut=42');
    cleanup();
    // Valid stored values still win over the definition defaults (control).
    renderInspector({ gate_combo: 'high', gate_shortcut: 'alt+f4', gate_file: '/mine/x.png' }, gatesProject);
    expect(screen.getByRole('combobox', { name: 'Gate Combo' }).textContent).toContain('High');
    expect(screen.queryByRole('textbox', { name: 'Dep Combo Low' })).toBeNull();
    expect(screen.getByRole('button', { name: /Assign shortcut for Gate Shortcut/ }).textContent).toBe('alt+f4');
    expect(screen.queryByRole('textbox', { name: 'Dep Shortcut Def' })).toBeNull();
    expect(screen.getByRole('button', { name: /Choose file for Gate File/ }).textContent).toContain('x.png');
    expect(screen.queryByRole('textbox', { name: 'Dep File Def' })).toBeNull();
  });

  it('renders defaults for prototype-named properties (constructor/toString) and judges their dependents against them', () => {
    const protoProject: ProjectJsonSchema = {
      title: 'Proto',
      type: 'scene',
      file: 'scene.json',
      general: {
        properties: {
          constructor: { type: 'textinput' as const, text: 'Ctor Text', order: 0, value: 'ctor-default' },
          toString: { type: 'bool' as const, text: 'ToString Bool', order: 1, value: true },
          dependent: { type: 'text', text: 'Proto Dependent', order: 2, value: 'dep', condition: 'toString.value == true' },
        },
      },
    };
    renderInspector({}, protoProject);
    // Inherited members must not pose as stored values: both controls show
    // their project defaults (a plain-indexing render would show the
    // Object constructor function / a false checkbox instead).
    expect((screen.getByRole('textbox', { name: 'Ctor Text' }) as HTMLInputElement).value).toBe('ctor-default');
    expect((screen.getByRole('checkbox', { name: 'ToString Bool' }) as HTMLInputElement).checked).toBe(true);
    // The dependent's condition is judged against toString's DEFAULT (true).
    expect(screen.getByText('Proto Dependent')).toBeTruthy();
  });

  it('renders the project default for a "__proto__"-named property (own entry, not the prototype)', () => {
    // A property literally named __proto__: built via fromEntries so it is
    // an OWN enumerable entry (an object-literal __proto__ key would set
    // the prototype instead). With nothing stored, the control must render
    // its project default — a plain-indexing render would resolve
    // values['__proto__'] to Object.prototype and show garbage/empty.
    const protoProps = Object.fromEntries([
      ['__proto__', { type: 'textinput' as const, text: 'Proto Text', order: 0, value: 'proto-default' }],
      ['after', { type: 'textinput' as const, text: 'After Proto', order: 1, value: 'after-default' }],
    ]);
    const protoProject: ProjectJsonSchema = {
      title: 'Proto',
      type: 'scene',
      file: 'scene.json',
      general: { properties: protoProps },
    };
    renderInspector({}, protoProject);
    expect((screen.getByRole('textbox', { name: 'Proto Text' }) as HTMLInputElement).value).toBe('proto-default');
    // The following ordinary property still renders its own default.
    expect((screen.getByRole('textbox', { name: 'After Proto' }) as HTMLInputElement).value).toBe('after-default');
  });

  it('a dependent condition on a "__proto__"-named property judges against its DEFAULT (and a stored false hides it)', () => {
    // The __proto__ property above renders its own default; its DEPENDENTS
    // must judge their conditions against that same default. effectiveValues
    // substitutes defaults via `out[key] = value` — for '__proto__' that
    // assignment targets the prototype setter, not an own entry, so a
    // dependent on '__proto__.value == true' would wrongly read MISSING
    // (hidden) unless the own entry is created properly. Both directions
    // pinned: default true shows the ==true dependent (and hides ==false);
    // a stored own false flips both.
    const protoProps = Object.fromEntries([
      ['__proto__', { type: 'bool' as const, text: 'Proto Bool', order: 0, value: true }],
      ['proto_dep_on', { type: 'textinput' as const, text: 'Proto Dependent On', order: 1, value: 'on', condition: '__proto__.value == true' }],
      ['proto_dep_off', { type: 'textinput' as const, text: 'Proto Dependent Off', order: 2, value: 'off', condition: '__proto__.value == false' }],
    ]);
    const protoProject: ProjectJsonSchema = {
      title: 'Proto',
      type: 'scene',
      file: 'scene.json',
      general: { properties: protoProps },
    };
    // Nothing stored: the default (true) governs both dependents.
    renderInspector({}, protoProject);
    expect((screen.getByRole('checkbox', { name: 'Proto Bool' }) as HTMLInputElement).checked).toBe(true);
    expect(screen.getByText('Proto Dependent On')).toBeTruthy();
    expect(screen.queryByText('Proto Dependent Off')).toBeNull();
    cleanup();
    // Stored own false (fromEntries — an own entry, as a backend row would
    // deserialize): the checkbox unchecks and both dependents flip.
    renderInspector(Object.fromEntries([['__proto__', false]]), protoProject);
    expect((screen.getByRole('checkbox', { name: 'Proto Bool' }) as HTMLInputElement).checked).toBe(false);
    expect(screen.queryByText('Proto Dependent On')).toBeNull();
    expect(screen.getByText('Proto Dependent Off')).toBeTruthy();
  });

  it('hides the Weather group heading AND its members when the group condition is false (until the next group)', () => {
    const grouped: ProjectJsonSchema = {
      ...project,
      general: {
        ...project.general,
        properties: {
          ...project.general!.properties,
          zgroup: { type: 'group', text: '<b>Weather</b>', order: 0, condition: 'enable_rain.value == true' },
          look: { type: 'group', text: 'Look', order: 10 },
          after: { type: 'text', text: 'After Group', order: 11, value: 'a' },
        },
      },
    };
    renderInspector({ enable_rain: false, mode: 1 }, grouped);
    // Heading + members until the next group are hidden — including members
    // with no condition of their own (Mode). The one exception is the
    // control the group condition itself reads (Enable Rain): hiding it
    // would strand the section off with no way back on.
    expect(screen.queryByText('Weather')).toBeNull();
    expect(screen.queryByText('Rain Speed')).toBeNull();
    expect(screen.queryByRole('combobox', { name: 'Mode' })).toBeNull();
    expect(screen.getByText('Enable Rain')).toBeTruthy();
    // The next group resets visibility: its heading and member render again.
    expect(screen.getByText('Look')).toBeTruthy();
    expect(screen.getByText('After Group')).toBeTruthy();
    cleanup();
    renderInspector({ enable_rain: true, mode: 1 }, grouped);
    expect(screen.getByText('Weather')).toBeTruthy();
    expect(screen.getByText('Rain Speed')).toBeTruthy();
    expect(screen.getByText('Enable Rain')).toBeTruthy();
  });

  it('a groupend entry resets a hidden group without any following group heading (and renders nothing itself)', () => {
    // The pin above resets via the NEXT group. A `groupend` marker must do
    // the same reset on its own: members after it render again even though
    // no new heading opened, members before it stay hidden, and the marker
    // itself produces no element.
    const groupedEnd: ProjectJsonSchema = {
      title: 'GroupedEnd',
      type: 'scene',
      file: 'scene.json',
      general: {
        properties: {
          zgroup: { type: 'group', text: '<b>Weather</b>', order: 0, condition: 'enable_rain.value == true' },
          enable_rain: { type: 'bool', text: 'Enable Rain', order: 1, value: true },
          rain_speed: { type: 'slider', text: 'Rain Speed', order: 2, min: 0, max: 2, fraction: true, value: 1 },
          mode: { type: 'combo', text: 'Mode', order: 3, value: 0, options: [{ label: 'Clear', value: 0 }] },
          weather_end: { type: 'groupend', text: 'Weather End Marker', order: 4 },
          after_end: { type: 'textinput', text: 'After End', order: 5, value: 'a' },
          // A SECOND group after the groupend reset: its own false
          // condition must hide its heading/members again (the reset is
          // not a one-way latch), with its referenced control exempt.
          second_group: { type: 'group', text: 'Second Group', order: 6, condition: 'toggle2.value == true' },
          toggle2: { type: 'bool', text: 'Toggle Two', order: 7, value: false },
          secret2: { type: 'textinput', text: 'Secret Two', order: 8, value: 's' },
        },
      },
    };
    renderInspector({ enable_rain: false, mode: 0, toggle2: false }, groupedEnd);
    // Hidden group + members before the groupend…
    expect(screen.queryByText('Weather')).toBeNull();
    expect(screen.queryByText('Rain Speed')).toBeNull();
    expect(screen.queryByRole('combobox', { name: 'Mode' })).toBeNull();
    // …the referenced control stays reachable…
    expect(screen.getByText('Enable Rain')).toBeTruthy();
    // …the groupend marker renders nothing…
    expect(screen.queryByText('Weather End Marker')).toBeNull();
    // …and the property AFTER it renders again with no new group heading.
    expect(screen.getByRole('textbox', { name: 'After End' })).toBeTruthy();
    // The second group re-hides: heading + unreferenced member gone, its
    // referenced control (toggle2) exempt and reachable.
    expect(screen.queryByText('Second Group')).toBeNull();
    expect(screen.getByText('Toggle Two')).toBeTruthy();
    expect(screen.queryByText('Secret Two')).toBeNull();
  });

  it('group-condition refs are TOKEN-based: a name inside a string literal does NOT exempt its property, a compound reference does', () => {
    // (a) Literal mention: the group condition compares mode against the
    // STRING 'rain_speed'. rain_speed is a value token, not a prop
    // reference, so the hidden group must hide the Rain Speed property
    // too — a raw-string includes() exemption would wrongly keep it.
    const literalProject: ProjectJsonSchema = {
      title: 'LiteralRef',
      type: 'scene',
      file: 'scene.json',
      general: {
        properties: {
          g: { type: 'group', text: 'Literal Group', order: 0, condition: "mode.value == 'rain_speed'" },
          mode: { type: 'textinput', text: 'Mode', order: 1, value: 'hello' },
          rain_speed: { type: 'textinput', text: 'Rain Speed', order: 2, value: '1' },
          after: { type: 'text', text: 'After Literal', order: 3, value: 'a' },
        },
      },
    };
    renderInspector({ mode: 'hello' }, literalProject);
    expect(screen.queryByText('Literal Group')).toBeNull();
    // The REAL reference (mode) is exempt…
    expect(screen.getByRole('textbox', { name: 'Mode' })).toBeTruthy();
    // …the merely-mentioned one (rain_speed, inside the literal) is not.
    expect(screen.queryByRole('textbox', { name: 'Rain Speed' })).toBeNull();
    expect(screen.queryByText('After Literal')).toBeNull();
    cleanup();
    // (b) Compound reference: both sides of an `||` inside parens are real
    // prop tokens, so BOTH referenced controls stay visible in the hidden
    // group, while an unreferenced member hides.
    const compoundProject: ProjectJsonSchema = {
      title: 'CompoundRef',
      type: 'scene',
      file: 'scene.json',
      general: {
        properties: {
          g: { type: 'group', text: 'Compound Group', order: 0, condition: "(mode.value == 'xray' || enable_rain.value == true)" },
          mode: { type: 'textinput', text: 'Mode', order: 1, value: 'hello' },
          enable_rain: { type: 'bool', text: 'Enable Rain', order: 2, value: true },
          rain_speed: { type: 'textinput', text: 'Rain Speed', order: 3, value: '1' },
        },
      },
    };
    renderInspector({ mode: 'hello', enable_rain: false }, compoundProject);
    expect(screen.queryByText('Compound Group')).toBeNull();
    expect(screen.getByRole('textbox', { name: 'Mode' })).toBeTruthy();
    expect(screen.getByRole('checkbox', { name: 'Enable Rain' })).toBeTruthy();
    expect(screen.queryByRole('textbox', { name: 'Rain Speed' })).toBeNull();
    cleanup();
    // (c) DOUBLE-quoted literal mention: 'rain_speed' inside a
    // double-quoted string is still a value token, not a reference — the
    // hidden group hides rain_speed exactly like the single-quoted case
    // in (a), while the real mode reference stays exempt.
    const doubleQuotedProject: ProjectJsonSchema = {
      title: 'DoubleQuotedRef',
      type: 'scene',
      file: 'scene.json',
      general: {
        properties: {
          g: { type: 'group', text: 'Double Quoted Group', order: 0, condition: 'mode.value == "rain_speed"' },
          mode: { type: 'textinput', text: 'Mode', order: 1, value: 'hello' },
          rain_speed: { type: 'textinput', text: 'Rain Speed', order: 2, value: '1' },
        },
      },
    };
    renderInspector({ mode: 'hello' }, doubleQuotedProject);
    expect(screen.queryByText('Double Quoted Group')).toBeNull();
    expect(screen.getByRole('textbox', { name: 'Mode' })).toBeTruthy();
    expect(screen.queryByRole('textbox', { name: 'Rain Speed' })).toBeNull();
    cleanup();
    // (d) Member-arg token refs: a prop referenced as a string-method
    // ARGUMENT (`other.value` inside startsWith(...)) is a real prop
    // token, so BOTH the base prop and the argument prop stay visible in
    // the hidden group, while an unreferenced member hides. (Condition
    // is false here: 'hello' does not start with 'zzz'.)
    const memberArgProject: ProjectJsonSchema = {
      title: 'MemberArgRef',
      type: 'scene',
      file: 'scene.json',
      general: {
        properties: {
          g: { type: 'group', text: 'Member Arg Group', order: 0, condition: 'mode.value.startsWith(other.value)' },
          mode: { type: 'textinput', text: 'Mode', order: 1, value: 'hello' },
          other: { type: 'textinput', text: 'Other', order: 2, value: 'zzz' },
          rain_speed: { type: 'textinput', text: 'Rain Speed', order: 3, value: '1' },
        },
      },
    };
    renderInspector({ mode: 'hello', other: 'zzz' }, memberArgProject);
    expect(screen.queryByText('Member Arg Group')).toBeNull();
    expect(screen.getByRole('textbox', { name: 'Mode' })).toBeTruthy();
    expect(screen.getByRole('textbox', { name: 'Other' })).toBeTruthy();
    expect(screen.queryByRole('textbox', { name: 'Rain Speed' })).toBeNull();
  });

  it('renders dependent visibility from ternary and text-member conditions', () => {
    const depProject: ProjectJsonSchema = {
      title: 'Dep',
      type: 'scene',
      file: 'scene.json',
      general: {
        properties: {
          name: { type: 'text', text: 'Name', order: 0, value: 'xray' },
          dependent: {
            type: 'text', text: 'Dependent', order: 1, value: 'd',
            condition: "(name.value).startsWith('xr') ? name.value.length == 4 : false",
          },
        },
      },
    };
    renderInspector({ name: 'xray' }, depProject);
    expect(screen.getByText('Dependent')).toBeTruthy();
    cleanup();
    renderInspector({ name: 'zz' }, depProject);
    expect(screen.queryByText('Dependent')).toBeNull();
    cleanup();
    // Member true but the ternary consequent false (length 3): still hidden.
    renderInspector({ name: 'xra' }, depProject);
    expect(screen.queryByText('Dependent')).toBeNull();
  });

  it('fires bool, slider and text change handlers (slider/text writes flush deferred)', async () => {
    const { onPropertyChange } = renderInspector({ enable_rain: true, mode: 2, caption: 'hi' });
    // Bool checkbox: discrete control, written immediately.
    fireEvent.click(screen.getByRole('checkbox', { name: 'Enable Rain' }));
    expect(onPropertyChange).toHaveBeenCalledWith('enable_rain', false);
    expect(invokeMock).toHaveBeenCalledWith('monitor_update_property', {
      wallpaperId: 'workshop:1', propKey: 'enable_rain', propValue: false,
    });
    invokeMock.mockClear();
    onPropertyChange.mockClear();
    await act(async () => {}); // let the immediate bool write settle in the queue
    // Slider (rain_speed): local update now, backend write deferred to flush.
    const slider = screen.getByRole('slider', { name: 'Rain Speed' });
    fireEvent.change(slider, { target: { value: '1.5' } });
    expect(onPropertyChange).toHaveBeenCalledWith('rain_speed', 1.5);
    expect(invokeMock).not.toHaveBeenCalled();
    fireEvent.pointerUp(slider);
    expect(invokeMock).toHaveBeenCalledWith('monitor_update_property', {
      wallpaperId: 'workshop:1', propKey: 'rain_speed', propValue: 1.5,
    });
    await act(async () => {}); // let the slider write settle in the queue
    invokeMock.mockClear();
    onPropertyChange.mockClear();
    // Text (caption): local update now, backend write deferred until blur.
    const text = screen.getByRole('textbox', { name: 'Caption' });
    fireEvent.change(text, { target: { value: 'hello' } });
    expect(onPropertyChange).toHaveBeenCalledWith('caption', 'hello');
    expect(invokeMock).not.toHaveBeenCalled();
    fireEvent.blur(text);
    expect(invokeMock).toHaveBeenCalledWith('monitor_update_property', {
      wallpaperId: 'workshop:1', propKey: 'caption', propValue: 'hello',
    });
  });

  it('coalesced write failure dedupe: many ticks in one failed batch report onWriteError ONCE; a later distinct failure reports again', async () => {
    const writeError = new Error('backend write down');
    const onWriteError = vi.fn();
    try {
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'monitor_update_property') throw writeError;
        return null;
      });
      renderInspector({ enable_rain: true, mode: 0 }, project, undefined, true, onWriteError);
      const slider = screen.getByRole('slider', { name: 'Rain Speed' });
      // Three ticks coalesce into ONE pending write (last-write-wins) with
      // three waiters; flushing rejects all three with the SAME error.
      fireEvent.change(slider, { target: { value: '1.2' } });
      fireEvent.change(slider, { target: { value: '1.5' } });
      fireEvent.change(slider, { target: { value: '1.8' } });
      expect(invokeMock).not.toHaveBeenCalled();
      fireEvent.pointerUp(slider); // flush → the single coalesced write fails
      await vi.waitFor(() => expect(onWriteError).toHaveBeenCalledTimes(1));
      await act(async () => {});
      // Deduped: exactly one report (with the error), exactly one backend
      // write — per-tick reporting would fire three recoveries here.
      expect(onWriteError).toHaveBeenCalledTimes(1);
      expect(onWriteError).toHaveBeenCalledWith(writeError);
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'monitor_update_property')).toHaveLength(1);
      // The batch marker clears after the batch: a LATER distinct failure
      // (even reusing the same error object) reports again.
      fireEvent.change(slider, { target: { value: '0.5' } });
      fireEvent.pointerUp(slider);
      await vi.waitFor(() => expect(onWriteError).toHaveBeenCalledTimes(2));
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'monitor_update_property')).toHaveLength(2);
    } finally {
      invokeMock.mockImplementation(async (_cmd: string, _args?: unknown): Promise<unknown> => null);
    }
  });

  it('flushes a deferred slider write when the inspector unmounts', async () => {
    const { unmount } = renderInspector({ enable_rain: true, mode: 2, caption: 'hi' });
    const slider = screen.getByRole('slider', { name: 'Rain Speed' });
    fireEvent.change(slider, { target: { value: '1.75' } });
    // Deferred: no backend write until flush (pointer-up/blur/key-up/unmount).
    expect(invokeMock).not.toHaveBeenCalledWith('monitor_update_property', expect.objectContaining({ propKey: 'rain_speed' }));
    unmount();
    expect(invokeMock).toHaveBeenCalledWith('monitor_update_property', {
      wallpaperId: 'workshop:1', propKey: 'rain_speed', propValue: 1.75,
    });
  });

  it('renders bool encodings as checkbox state (0/false off, 1/true on)', async () => {
    const cases: Array<[string | number | boolean, boolean]> = [
      ['0', false], ['false', false], [0, false], [false, false],
      ['1', true], ['true', true], [1, true], [true, true],
      // Trimmed/case-folded forms normalize identically in the checkbox.
      [' True ', true], ['FALSE', false], [' 1 ', true], [' 0 ', false],
      // Numeric spellings of 0/1 agree with the evaluator's numeric path.
      ['1.00', true], ['01', true], ['0.0', false], ['', false], [' 1.00 ', true],
    ];
    for (const [value, checked] of cases) {
      renderInspector({ enable_rain: value });
      expect((screen.getByRole('checkbox', { name: 'Enable Rain' }) as HTMLInputElement).checked).toBe(checked);
      cleanup();
    }
  });

  it('orders controls by their order field, not by fixture insertion order', () => {
    const props = project.general!.properties!;
    // Same properties, same order values — inserted in reverse. If rendering
    // followed object insertion order, every label below would come out backwards.
    const shuffled: ProjectJsonSchema = {
      ...project,
      general: {
        ...project.general,
        properties: Object.fromEntries(Object.entries(props).reverse()),
      },
    };
    const { container } = renderInspector({ enable_rain: true, mode: 0 }, shuffled);
    const text = container.textContent ?? '';
    const labels = ['Weather', 'Enable Rain', 'Rain Speed', 'Mode', 'Scheme Color', 'Logo'];
    const positions = labels.map((label) => text.indexOf(label));
    for (const position of positions) expect(position).toBeGreaterThanOrEqual(0);
    expect(positions).toEqual([...positions].sort((a, b) => a - b));
  });

  it('places properties without an order field after the ordered ones, in insertion order', () => {
    const unorderedProject: ProjectJsonSchema = {
      title: 'Neon Rain',
      type: 'scene',
      file: 'scene.json',
      general: {
        properties: {
          unordered_a: { type: 'text', text: 'Alpha Unordered', value: 'a' },
          late: { type: 'text', text: 'Late Ordered', value: 'b', order: 5 },
          unordered_b: { type: 'text', text: 'Beta Unordered', value: 'c' },
          early: { type: 'text', text: 'Early Ordered', value: 'd', order: 1 },
        },
      },
    };
    const { container } = renderInspector({}, unorderedProject);
    const text = container.textContent ?? '';
    const pos = (label: string) => {
      const at = text.indexOf(label);
      expect(at, label).toBeGreaterThanOrEqual(0);
      return at;
    };
    // Ordered properties first (by order), then the unordered ones in
    // their original insertion order (stable sort at the 999 fallback).
    expect(pos('Early Ordered')).toBeLessThan(pos('Late Ordered'));
    expect(pos('Late Ordered')).toBeLessThan(pos('Alpha Unordered'));
    expect(pos('Alpha Unordered')).toBeLessThan(pos('Beta Unordered'));
  });

  it('sends the combo option numeric value when Storm is chosen', async () => {
    const { onPropertyChange } = renderInspector({ enable_rain: true, mode: 0 });
    const mode = screen.getByRole('combobox', { name: 'Mode' });
    fireEvent.keyDown(mode, { key: 'ArrowDown' });
    await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Storm' })); });
    // Numeric 2 (the option's value), not the dropdown's string form '2'.
    expect(onPropertyChange).toHaveBeenCalledWith('mode', 2);
    expect(typeof onPropertyChange.mock.calls.at(-1)![1]).toBe('number');
    expect(invokeMock).toHaveBeenCalledWith('monitor_update_property', {
      wallpaperId: 'workshop:1',
      propKey: 'mode',
      propValue: 2,
    });
  });

  it('hides dependent controls when the controlling bool is off', () => {
    renderInspector({ enable_rain: false, mode: 2 });
    expect(screen.queryByText('Rain Speed')).toBeNull();
    expect(screen.getByText('Caption')).toBeTruthy();
  });

  it('hides a control whose nested ||/&& condition values FALSE (grouping/precedence, not just a bare bool)', () => {
    // Condition: (enable_rain || mode==2) && mode==2. With rain ON but
    // mode 0 the group is (true || false) && false = false — the control
    // must HIDE even though its leading operand is true (a left-value or
    // fail-open evaluation would show it). The mode-2 leg shows it again
    // with rain OFF, proving visibility follows the nested value.
    const nestedProject: ProjectJsonSchema = {
      ...project,
      general: {
        ...project.general,
        properties: {
          ...project.general!.properties,
          nested_echo: { type: 'textinput', text: 'Nested Echo', order: 7, value: 'nested', condition: '(enable_rain.value || mode.value == 2) && mode.value == 2' },
        },
      },
    };
    const first = renderInspector({ enable_rain: true, mode: 0 }, nestedProject);
    expect(screen.queryByText('Nested Echo')).toBeNull();
    first.unmount();
    cleanup();
    renderInspector({ enable_rain: false, mode: 2 }, nestedProject);
    expect(screen.getByText('Nested Echo')).toBeTruthy();
    cleanup();
    renderInspector({ enable_rain: false, mode: 0 }, nestedProject);
    expect(screen.queryByText('Nested Echo')).toBeNull();
    cleanup();
    // Completing the truth table: rain ON + mode 2 is (true || true) &&
    // true = true — shown. (The legs above pin the two false rows; this
    // pins the remaining true row so visibility is proven to follow the
    // nested value in both directions.)
    renderInspector({ enable_rain: true, mode: 2 }, nestedProject);
    expect(screen.getByText('Nested Echo')).toBeTruthy();
  });

  it('applies a color from the in-app picker as one WE-encoded update', () => {
    const { onPropertyChange } = renderInspector({ enable_rain: true, mode: 0 });
    fireEvent.click(screen.getByRole('button', { name: /^Scheme Color:/ }));
    expect(screen.getByRole('slider', { name: 'Hue' })).toBeTruthy();
    fireEvent.change(screen.getByRole('textbox', { name: 'Hex' }), { target: { value: '#2673d9' } });
    expect(onPropertyChange).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: 'Apply' }));
    expect(onPropertyChange).toHaveBeenCalledWith('color', '0.14902 0.45098 0.85098');
    expect(invokeMock).toHaveBeenCalledTimes(1);
    expect(invokeMock).toHaveBeenCalledWith('monitor_update_property', {
      wallpaperId: 'workshop:1',
      propKey: 'color',
      propValue: '0.14902 0.45098 0.85098',
    });
  });

  it('sends the full adjustments object on volume change', () => {
    const { onAdjustmentChange } = renderInspector({ enable_rain: true });
    const volume = document.querySelectorAll('input[type="range"]')[0];
    fireEvent.change(volume, { target: { value: '0.8' } });
    expect(onAdjustmentChange).toHaveBeenCalledWith({ ...adjustments, volume: 0.8 });
    expect(invokeMock).not.toHaveBeenCalled(); // debounced until the drag settles
    fireEvent.pointerUp(volume);
    expect(invokeMock).toHaveBeenCalledWith('monitor_update_adjustments', {
      wallpaperId: 'workshop:1',
      adjustments: { ...adjustments, volume: 0.8 },
    });
  });

  it('opens the native file dialog for file properties', async () => {
    const { onPropertyChange } = renderInspector({ enable_rain: true });
    fireEvent.click(screen.getByText('Choose File...'));
    await vi.waitFor(() => expect(onPropertyChange).toHaveBeenCalledWith('logo', '/Users/ian/Pictures/logo.png'));
    // A missing fileType takes WE's default (image) filter now (never an
    // unfiltered dialog for a file property).
    expect(dialogOpenMock).toHaveBeenCalledWith({
      directory: false, multiple: false,
      filters: [{ name: 'Image', extensions: ['jpg', 'jpeg', 'jfif', 'png', 'bmp', 'gif', 'svg', 'webp'] }],
    });
  });

  it('unknown fileType falls back to the Image filter (never a bogus ".audio" extension); explicit video maps to the Video list', async () => {
    const fileProject = (fileType: string): ProjectJsonSchema => ({
      title: 'Neon Rain',
      type: 'scene',
      file: 'scene.json',
      general: {
        properties: {
          media: { type: 'file', text: 'Media', order: 0, fileType } as never,
        },
      },
    });
    // Unknown fileType ('audio'): WE's default image list, named Image.
    const unknown = renderInspector({}, fileProject('audio'));
    fireEvent.click(screen.getByText('Choose File...'));
    await vi.waitFor(() => expect(dialogOpenMock).toHaveBeenCalledWith({
      directory: false, multiple: false,
      filters: [{ name: 'Image', extensions: ['jpg', 'jpeg', 'jfif', 'png', 'bmp', 'gif', 'svg', 'webp'] }],
    }));
    expect(JSON.stringify(dialogOpenMock.mock.calls)).not.toContain('audio');
    unknown.unmount();
    cleanup();
    dialogOpenMock.mockClear();
    // Explicit video (padded/cased like real WE projects): Video list only.
    const video = renderInspector({}, fileProject(' Video '));
    fireEvent.click(screen.getByText('Choose File...'));
    await vi.waitFor(() => expect(dialogOpenMock).toHaveBeenCalledWith({
      directory: false, multiple: false,
      filters: [{ name: 'Video', extensions: ['webm', 'ogg', 'ogv'] }],
    }));
    video.unmount();
  });

  it("implicit '' defaults for usershortcut/file/scenetexture/directory gates judge their dependents", () => {
    // Twins of the bool/slider/text/combo implicit-default pin above for the
    // remaining gate types in effectiveValues' '' branch
    // (PropertyInspector.tsx:1113-1117): no value in the definition →
    // displayed '' → `== ''` dependents show, `== 'x'` dependents hide.
    const gatesProject: ProjectJsonSchema = {
      title: 'Implicit Gates',
      type: 'scene',
      file: 'scene.json',
      general: {
        properties: {
          gate_shortcut: { type: 'usershortcut', text: 'Gate Shortcut', order: 0 },
          dep_shortcut_empty: { type: 'textinput', text: 'Dep Shortcut Empty', order: 1, condition: "gate_shortcut.value == ''" },
          dep_shortcut_x: { type: 'textinput', text: 'Dep Shortcut X', order: 2, condition: "gate_shortcut.value == 'x'" },
          gate_file: { type: 'file', text: 'Gate File', order: 3 },
          dep_file_empty: { type: 'textinput', text: 'Dep File Empty', order: 4, condition: "gate_file.value == ''" },
          dep_file_x: { type: 'textinput', text: 'Dep File X', order: 5, condition: "gate_file.value == 'x'" },
          gate_tex: { type: 'scenetexture', text: 'Gate Texture', order: 6 },
          dep_tex_empty: { type: 'textinput', text: 'Dep Texture Empty', order: 7, condition: "gate_tex.value == ''" },
          dep_tex_x: { type: 'textinput', text: 'Dep Texture X', order: 8, condition: "gate_tex.value == 'x'" },
          gate_dir: { type: 'directory', text: 'Gate Directory', order: 9 },
          dep_dir_empty: { type: 'textinput', text: 'Dep Dir Empty', order: 10, condition: "gate_dir.value == ''" },
          dep_dir_x: { type: 'textinput', text: 'Dep Dir X', order: 11, condition: "gate_dir.value == 'x'" },
        },
      },
    };
    renderInspector({}, gatesProject);
    for (const shown of ['Dep Shortcut Empty', 'Dep File Empty', 'Dep Texture Empty', 'Dep Dir Empty']) {
      expect(screen.getByRole('textbox', { name: shown }), shown).toBeTruthy();
    }
    for (const hidden of ['Dep Shortcut X', 'Dep File X', 'Dep Texture X', 'Dep Dir X']) {
      expect(screen.queryByRole('textbox', { name: hidden }), hidden).toBeNull();
    }
    // The gates themselves render their controls with the empty display:
    // an unassigned shortcut button and file choosers with no file chosen.
    expect(screen.getByRole('button', { name: /Assign shortcut for Gate Shortcut/ })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Choose file for Gate File' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Choose file for Gate Texture' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Choose folder for Gate Directory' })).toBeTruthy();
  });

  it("Framing section: project.type 'Scene' / ' scene ' (case/trim) still count as scene; a non-scene type hides it", () => {
    for (const type of ['Scene', ' scene ', 'SCENE']) {
      const view = renderInspector({ enable_rain: true }, { ...project, type });
      expect(screen.getByText('Framing'), JSON.stringify(type)).toBeTruthy();
      expect(screen.getByRole('combobox', { name: 'Scene fit mode' }), JSON.stringify(type)).toBeTruthy();
      view.unmount();
      cleanup();
    }
    const video = renderInspector({ enable_rain: true }, { ...project, type: 'video' });
    expect(screen.queryByText('Framing')).toBeNull();
    expect(screen.queryByRole('combobox', { name: 'Scene fit mode' })).toBeNull();
    video.unmount();
  });

  it("implicit color default (NO value): dependents judge the DISPLAYED white fallback ('1 1 1'), not ''/missing", () => {
    // The color twin of the usershortcut/file/scenetexture/directory
    // implicit-gate leg: with no definition value, the picker displays
    // weColorToHex(undefined) === '#ffffff', so effectiveValues must
    // substitute that displayed fallback in WE format ('1 1 1') —
    // a condition on the gate judges white, never ''/undefined.
    const colorProject = {
      title: 'Implicit Color',
      type: 'scene',
      file: 'scene.json',
      general: {
        properties: {
          gate_color: { type: 'color', text: 'Gate Color', order: 0 },
          dep_color_white: { type: 'textinput', text: 'Dep Color White', order: 1, condition: "gate_color.value == '1 1 1'" },
          dep_color_empty: { type: 'textinput', text: 'Dep Color Empty', order: 2, condition: "gate_color.value == ''" },
        },
      },
    } as unknown as ProjectJsonSchema;
    renderInspector({}, colorProject);
    // The gate itself renders with the white fallback shown.
    expect(screen.getByText('#FFFFFF')).toBeTruthy();
    expect(screen.getByRole('textbox', { name: 'Dep Color White' })).toBeTruthy();
    expect(screen.queryByRole('textbox', { name: 'Dep Color Empty' })).toBeNull();
  });

  it('round-44 #95: stored-\'\' legs — a stored empty COLOR judges the displayed white fallback (\'1 1 1\', over the definition black) and a stored empty SLIDER judges clamped Number(\'\') === 0 (over the definition 8 and the min)', () => {
    // Stored '' (currentVal keeps ''): conditions must judge what the
    // CONTROLS display — color white '1 1 1', slider clamped-0 — not
    // '' itself and not the definition defaults.
    const colorProject = {
      title: 'Stored Empty Color', type: 'scene', file: 'scene.json',
      general: {
        properties: {
          gate_color: { type: 'color', text: 'Gate Color', order: 0, value: '0 0 0' },
          dep_white: { type: 'textinput', text: 'Dep Color White', order: 1, condition: "gate_color.value == '1 1 1'" },
          dep_black: { type: 'textinput', text: 'Dep Color Black', order: 2, condition: "gate_color.value == '0 0 0'" },
          dep_empty: { type: 'textinput', text: 'Dep Color Empty', order: 3, condition: "gate_color.value == ''" },
        },
      },
    } as unknown as ProjectJsonSchema;
    const colorView = renderInspector({ gate_color: '' }, colorProject);
    expect(screen.getByRole('textbox', { name: 'Dep Color White' }), 'stored-empty color judges white').toBeTruthy();
    expect(screen.queryByRole('textbox', { name: 'Dep Color Black' }), 'not the definition black').toBeNull();
    expect(screen.queryByRole('textbox', { name: 'Dep Color Empty' }), 'not the raw empty string').toBeNull();
    colorView.unmount();
    cleanup();

    const sliderProject = {
      title: 'Stored Empty Slider', type: 'scene', file: 'scene.json',
      general: {
        properties: {
          gate_slider: { type: 'slider', text: 'Gate Slider', order: 0, min: -10, max: 10, value: 8 },
          dep_zero: { type: 'textinput', text: 'Dep Slider Zero', order: 1, condition: 'gate_slider.value == 0' },
          dep_min: { type: 'textinput', text: 'Dep Slider Min', order: 2, condition: 'gate_slider.value == -10' },
          dep_def: { type: 'textinput', text: 'Dep Slider Def', order: 3, condition: 'gate_slider.value == 8' },
        },
      },
    } as unknown as ProjectJsonSchema;
    renderInspector({ gate_slider: '' }, sliderProject);
    expect(screen.getByRole('textbox', { name: 'Dep Slider Zero' }), 'stored-empty slider judges clamped 0').toBeTruthy();
    expect(screen.queryByRole('textbox', { name: 'Dep Slider Min' }), 'not the min').toBeNull();
    expect(screen.queryByRole('textbox', { name: 'Dep Slider Def' }), 'not the definition').toBeNull();
  });

  it('round-44 #95: definition-\'\' SLIDER leg — an explicit "value": \'\' definition judges clamped 0 (NOT the min), while a genuinely absent default still judges the min', () => {
    const defEmptyProject = {
      title: 'Definition Empty Slider', type: 'scene', file: 'scene.json',
      general: {
        properties: {
          gate_slider: { type: 'slider', text: 'Gate Slider', order: 0, min: -10, max: 10, value: '' },
          dep_zero: { type: 'textinput', text: 'Dep Slider Zero', order: 1, condition: 'gate_slider.value == 0' },
          dep_min: { type: 'textinput', text: 'Dep Slider Min', order: 2, condition: 'gate_slider.value == -10' },
        },
      },
    } as unknown as ProjectJsonSchema;
    const view = renderInspector({}, defEmptyProject);
    expect(screen.getByRole('textbox', { name: 'Dep Slider Zero' }), 'definition-empty slider judges clamped 0').toBeTruthy();
    expect(screen.queryByRole('textbox', { name: 'Dep Slider Min' }), 'not the min substitution').toBeNull();
    view.unmount();
    cleanup();

    // Control twin: NO definition value at all → the min substitution.
    const absentProject = {
      title: 'Absent Slider', type: 'scene', file: 'scene.json',
      general: {
        properties: {
          gate_slider: { type: 'slider', text: 'Gate Slider', order: 0, min: -10, max: 10 },
          dep_zero: { type: 'textinput', text: 'Dep Slider Zero', order: 1, condition: 'gate_slider.value == 0' },
          dep_min: { type: 'textinput', text: 'Dep Slider Min', order: 2, condition: 'gate_slider.value == -10' },
        },
      },
    } as unknown as ProjectJsonSchema;
    renderInspector({}, absentProject);
    expect(screen.getByRole('textbox', { name: 'Dep Slider Min' }), 'absent default judges the min').toBeTruthy();
    expect(screen.queryByRole('textbox', { name: 'Dep Slider Zero' })).toBeNull();
  });

  it('markdown mailto QUERY is rejected (no headers smuggled into a mail client), while a bare single-recipient mailto links', () => {
    // markdownLinkHref mailto arm: `mailto:[^@\s,;?%\/\\#]+@[^@\s,;?%\/\\#]+$`
    // — a query (?subject=…) makes the href null, so the label renders as
    // PLAIN text (no anchor). The bare form is a real anchor.
    const mailProject = {
      title: 'Mail Links', type: 'scene', file: 'scene.json',
      general: {
        properties: {
          with_query: { type: 'bool', text: '[Mail](mailto:a@b.com?subject=hi)', order: 0, value: true },
          bare: { type: 'bool', text: '[Plain](mailto:a@b.com)', order: 1, value: true },
        },
      },
    } as unknown as ProjectJsonSchema;
    const { container } = renderInspector({}, mailProject);
    const anchors = [...container.querySelectorAll('a')];
    expect(anchors.map((a) => a.getAttribute('href'))).toEqual(['mailto:a@b.com']);
    expect(screen.getByText('Mail')).toBeTruthy(); // rendered as plain label text
    expect(screen.getByText('Plain')).toBeTruthy();
  });

  it('markdown bounds: an oversized crafted label degrades to literal plain text (no strong/anchor elements, no hang)', () => {
    // renderMarkdownLite caps at 4096 chars: past the cap the raw text
    // renders literally — a 5000-char **…** span must NOT become <strong>
    // and a bracket flood must NOT become links (or rescan quadratically /
    // overflow the stack on crafted project.json).
    const crafted = {
      title: 'Crafted', type: 'scene', file: 'scene.json',
      general: {
        properties: {
          big_bold: { type: 'bool', text: `**${'x'.repeat(5000)}**`, order: 0, value: true },
          big_brackets: { type: 'bool', text: `${'['.repeat(6000)}label](https://example.com)`, order: 1, value: true },
        },
      },
    } as unknown as ProjectJsonSchema;
    const { container } = renderInspector({}, crafted);
    expect(container.querySelector('strong')).toBeNull();
    expect(container.querySelector('a')).toBeNull();
    const fieldText = [...container.querySelectorAll('.property-field')].map((el) => el.textContent ?? '');
    expect(fieldText.some((t) => t.startsWith('**xxx'))).toBe(true);
    expect(fieldText.some((t) => t.startsWith('[[['))).toBe(true);
  });

  it('markdown oversized LABELS (100k "<" and "["): render completes bounded-degraded and dependents still judge correctly', () => {
    // Round-23 #97 render-path twin of the unit timing legs: a 100k
    // '<' flood hits resolveLocalizedText's tag scan and a 100k '['
    // flood hits markdownPlainText's link scan (computed for EVERY
    // prop's plain label) — both unbounded pre-fix (seconds-to-hang).
    // DESIRED: the inspector renders (controls present), and a
    // dependent gated on a NORMAL sibling still shows/hides correctly.
    const floodProject = {
      title: 'Flood', type: 'scene', file: 'scene.json',
      general: {
        properties: {
          big_lt: { type: 'bool', text: '<'.repeat(100000), order: 0, value: true },
          big_bracket: { type: 'bool', text: '['.repeat(100000), order: 1, value: true },
          gate: { type: 'bool', text: 'Gate', order: 2, value: true },
          dep: { type: 'textinput', text: 'Dependent', order: 3, value: 'x', condition: 'gate.value == true' },
        },
      },
    } as unknown as ProjectJsonSchema;
    const { container } = renderInspector({ gate: true }, floodProject);
    // Both oversized controls rendered (checkboxes present in the DOM).
    expect(container.querySelectorAll('input[type="checkbox"]')).toHaveLength(3);
    // Dependent of the normal gate judges correctly despite the floods.
    expect(screen.getByRole('textbox', { name: 'Dependent' })).toBeTruthy();
    cleanup();
    const second = renderInspector({ gate: false }, floodProject);
    expect(screen.queryByRole('textbox', { name: 'Dependent' })).toBeNull();
    expect(second.container.querySelectorAll('input[type="checkbox"]')).toHaveLength(3);
  });

  it('markdown "[a](" flood label (80k): component renders bounded-degraded, no anchors from the flood, dependent judges correctly', async () => {
    // Round-24 #97 component twin of the unit '[a](' timing leg: the
    // crafted label floods BOTH the renderer (length-capped to literal
    // text) and markdownPlainText (aria label for every prop). The
    // inspector must still render its controls, produce no <a> from the
    // unterminated link fragments, and judge a dependent of a normal
    // gate correctly.
    const floodLabel = '[a]('.repeat(20000);
    const linkFloodProject = {
      title: 'LinkFlood', type: 'scene', file: 'scene.json',
      general: {
        properties: {
          big_link: { type: 'bool', text: floodLabel, order: 0, value: true },
          gate: { type: 'bool', text: 'Gate', order: 1, value: true },
          dep: { type: 'textinput', text: 'Dependent', order: 2, value: 'x', condition: 'gate.value == true' },
        },
      },
    } as unknown as ProjectJsonSchema;
    const { container } = renderInspector({ gate: true }, linkFloodProject);
    expect(container.querySelectorAll('input[type="checkbox"]')).toHaveLength(2);
    expect(container.querySelector('a')).toBeNull();
    expect(screen.getByRole('textbox', { name: 'Dependent' })).toBeTruthy();
    expect(container.textContent).toContain('[a]([a]([a](');
    cleanup();
    renderInspector({ gate: false }, linkFloodProject);
    expect(screen.queryByRole('textbox', { name: 'Dependent' })).toBeNull();
  });

  it('usershortcut held Space: repeats of the assigning press never re-arm; release is swallowed; a short tap still assigns', async () => {
    // Round-24 #97: holding Space through an assignment machine-guns
    // re-arm/overwrite without the held-key guard (assignKeyHeldRef +
    // the button's repeat/keyup handlers). Sequence: arm, Space assigns
    // 'space' and records the held key; held repeats dispatched on the
    // (focused) button are swallowed (preventDefault, no re-arm, no
    // second write); the release keyup is swallowed too (kills the
    // native keyup-click that would re-arm); capture stays disarmed.
    // A subsequent deliberate click + short tap assigns normally.
    const shortcutProject: ProjectJsonSchema = {
      title: 'Shortcuts', type: 'scene', file: 'scene.json',
      general: { properties: { toggle: { type: 'usershortcut', text: 'Toggle Effect', order: 0, value: 'ctrl+alt+t' } } },
    };
    const { onPropertyChange } = renderInspector({}, shortcutProject);
    const toggleButton = screen.getByRole('button', { name: /Assign shortcut for Toggle Effect/ }) as HTMLButtonElement;
    fireEvent.click(toggleButton);
    expect(toggleButton.getAttribute('aria-pressed')).toBe('true');
    toggleButton.focus();
    await act(async () => { fireEvent.keyDown(document, { key: ' ' }); });
    expect(onPropertyChange).toHaveBeenCalledTimes(1);
    expect(onPropertyChange).toHaveBeenCalledWith('toggle', 'space');
    expect(toggleButton.getAttribute('aria-pressed')).toBe('false');
    onPropertyChange.mockClear();
    await act(async () => {});
    // Held repeats on the focused button: swallowed, no re-arm, no write.
    for (let i = 0; i < 2; i += 1) {
      const held = new KeyboardEvent('keydown', { key: ' ', repeat: true, bubbles: true, cancelable: true });
      await act(async () => { toggleButton.dispatchEvent(held); });
      expect(held.defaultPrevented).toBe(true);
    }
    expect(onPropertyChange).not.toHaveBeenCalled();
    expect(toggleButton.getAttribute('aria-pressed')).toBe('false');
    // Release: keyup swallowed (no native re-arm click follows a
    // prevented keyup), capture remains disarmed.
    const heldUp = new KeyboardEvent('keyup', { key: ' ', bubbles: true, cancelable: true });
    await act(async () => { toggleButton.dispatchEvent(heldUp); });
    expect(heldUp.defaultPrevented).toBe(true);
    expect(toggleButton.getAttribute('aria-pressed')).toBe('false');
    expect(onPropertyChange).not.toHaveBeenCalled();
    // Short tap still works afterwards: click re-arms, a brief 'k' assigns.
    fireEvent.click(toggleButton);
    expect(toggleButton.getAttribute('aria-pressed')).toBe('true');
    await act(async () => { fireEvent.keyDown(document, { key: 'k' }); });
    expect(onPropertyChange).toHaveBeenCalledWith('toggle', 'k');
    expect(toggleButton.getAttribute('aria-pressed')).toBe('false');
  });

  it('usershortcut STALE held-ref: a missed keyup must not eat the NEXT deliberate Space tap on the button', async () => {
    // Round-24 #97 desired leg: assign via Space, then LOSE the keyup
    // (focus moves before release — dispatched elsewhere, never reaching
    // the button handler), leaving assignKeyHeldRef stale at ' '. A
    // later DELIBERATE Space tap on the focused button (fresh keydown +
    // keyup) must still activate it: the fresh press supersedes the
    // stale ref, so its keyup is NOT prevented and the native click can
    // arm capture. A stale ref that eats the tap strands keyboard users
    // unable to re-arm without a mouse click.
    const shortcutProject: ProjectJsonSchema = {
      title: 'Shortcuts', type: 'scene', file: 'scene.json',
      general: { properties: { toggle: { type: 'usershortcut', text: 'Toggle Effect', order: 0, value: 'ctrl+alt+t' } } },
    };
    const { onPropertyChange } = renderInspector({}, shortcutProject);
    const toggleButton = screen.getByRole('button', { name: /Assign shortcut for Toggle Effect/ }) as HTMLButtonElement;
    fireEvent.click(toggleButton);
    toggleButton.focus();
    await act(async () => { fireEvent.keyDown(document, { key: ' ' }); });
    expect(onPropertyChange).toHaveBeenCalledWith('toggle', 'space');
    expect(toggleButton.getAttribute('aria-pressed')).toBe('false');
    // Keyup lost: delivered to <body>, never through the button handler.
    await act(async () => { fireEvent.keyUp(document.body, { key: ' ' }); });
    onPropertyChange.mockClear();
    // Deliberate fresh tap on the focused button: fresh (non-repeat)
    // keydown, then keyup. The keyup must NOT be prevented by the stale
    // held ref, and the click it activates re-arms capture.
    toggleButton.focus();
    const freshDown = new KeyboardEvent('keydown', { key: ' ', repeat: false, bubbles: true, cancelable: true });
    await act(async () => { toggleButton.dispatchEvent(freshDown); });
    const freshUp = new KeyboardEvent('keyup', { key: ' ', bubbles: true, cancelable: true });
    await act(async () => { toggleButton.dispatchEvent(freshUp); });
    expect(freshUp.defaultPrevented).toBe(false);
    await act(async () => { fireEvent.click(toggleButton); });
    expect(toggleButton.getAttribute('aria-pressed')).toBe('true');
    await act(async () => { fireEvent.keyDown(document, { key: 'k' }); });
    expect(onPropertyChange).toHaveBeenCalledWith('toggle', 'k');
  });

  it('markdown escaped single star renders inside emphasis (renderer leg): *em \\* literal* shows an em containing the literal star', () => {
    const starProject = {
      title: 'Star', type: 'scene', file: 'scene.json',
      general: {
        properties: {
          em_prop: { type: 'bool', text: '*em \\* literal*', order: 0, value: true },
        },
      },
    } as unknown as ProjectJsonSchema;
    const { container } = renderInspector({}, starProject);
    expect(container.querySelector('em')?.textContent).toBe('em * literal');
  });

  it('plain-text literal */~ preserved in aria/combo: label "2*3", options "~5" and "a * b" keep their markers', () => {
    // DESIRED (views production fix): markdownPlainText must preserve
    // UNPAIRED */~ so accessible names match the literal label. The
    // combo's aria name is the plain label; option names are the plain
    // option labels — both mangled pre-fix ('23', '5', 'a b').
    const literalProject = {
      title: 'Literal', type: 'scene', file: 'scene.json',
      general: {
        properties: {
          formula: {
            type: 'combo', text: '2*3', order: 0, value: 1,
            options: [{ label: '~5', value: 1 }, { label: 'a * b', value: 2 }],
          },
        },
      },
    } as unknown as ProjectJsonSchema;
    renderInspector({}, literalProject);
    const combo = screen.getByRole('combobox', { name: '2*3' });
    fireEvent.keyDown(combo, { key: 'ArrowDown' });
    expect(screen.getByRole('option', { name: '~5' })).toBeTruthy();
    expect(screen.getByRole('option', { name: 'a * b' })).toBeTruthy();
  });

  it('a crafted prop own `key` field does NOT override the authoritative map key (read/write use the map key)', () => {
    // sortedProperties spreads the prop FIRST and assigns the map key
    // LAST ({...prop, key}): a project.json prop carrying its own bogus
    // `key` must not redirect reads/writes to that forged key.
    const forged = {
      title: 'Forged Key', type: 'scene', file: 'scene.json',
      general: {
        properties: {
          real_key: { type: 'bool', text: 'Real Prop', order: 0, value: true, key: 'evil_key' },
        },
      },
    } as unknown as ProjectJsonSchema;
    const { onPropertyChange } = renderInspector({ real_key: true, evil_key: false }, forged);
    const box = screen.getByRole('checkbox', { name: 'Real Prop' }) as HTMLInputElement;
    // Reads the MAP key's stored value (true), not the forged key's (false)…
    expect(box.checked).toBe(true);
    // …and writes go to the map key, never the forged one.
    fireEvent.click(box);
    expect(onPropertyChange).toHaveBeenCalledWith('real_key', false);
    expect(onPropertyChange).not.toHaveBeenCalledWith('evil_key', expect.anything());
  });

  it('image-type property renders prop.image (https) as an <img>; a non-loadable path renders the placeholder', () => {
    const imageProject = {
      title: 'Neon Rain',
      type: 'scene',
      file: 'scene.json',
      general: {
        properties: {
          cover: { type: 'image', text: 'Cover Art', order: 0, image: 'https://example.com/cover.png', value: '' },
          local: { type: 'image', text: 'Local Art', order: 1, image: 'textures/local.png', value: '' },
        },
      },
    } as unknown as ProjectJsonSchema;
    const { container } = renderInspector({}, imageProject);
    // prop.image (not the '' value) is the rendered source.
    const img = container.querySelector('img.property-image');
    expect(img).toBeTruthy();
    expect(img?.getAttribute('src')).toBe('https://example.com/cover.png');
    expect(img?.getAttribute('alt')).toBe('Cover Art');
    // An install-relative path cannot be fetched by the webview: placeholder
    // with the alt as its label, and no <img> carrying the relative path.
    expect(screen.getByRole('img', { name: 'Local Art' }).tagName).toBe('DIV');
    expect(container.querySelector('img[src="textures/local.png"]')).toBeNull();
  });

  it('relativizes scenetexture/directory picks inside installDir in the monitor_update_property write', async () => {
    const texProject: ProjectJsonSchema = {
      title: 'Neon Rain',
      type: 'scene',
      file: 'scene.json',
      general: {
        properties: {
          tex: { type: 'scenetexture', text: 'Rain Texture', order: 0 },
          dir: { type: 'directory', text: 'Assets Folder', order: 1 },
          logo: { type: 'file', text: 'Logo', order: 2 },
        },
      },
    };
    dialogOpenMock.mockReset();
    dialogOpenMock
      .mockResolvedValueOnce('/walls/scene1/textures/rain.png')
      .mockResolvedValueOnce('/walls/scene1/subfolder')
      .mockResolvedValueOnce('/elsewhere/outside.png')
      .mockResolvedValueOnce('/walls/scene1/logo.png');
    const { onPropertyChange } = renderInspector({}, texProject, '/walls/scene1');
    // scenetexture inside the install dir: stored relative, and written through.
    fireEvent.click(screen.getByRole('button', { name: 'Choose file for Rain Texture' }));
    await vi.waitFor(() => expect(onPropertyChange).toHaveBeenCalledWith('tex', 'textures/rain.png'));
    // Missing fileType -> WE's default image filter (see the file-dialog pin).
    expect(dialogOpenMock).toHaveBeenCalledWith({
      directory: false, multiple: false,
      filters: [{ name: 'Image', extensions: ['jpg', 'jpeg', 'jfif', 'png', 'bmp', 'gif', 'svg', 'webp'] }],
    });
    expect(invokeMock).toHaveBeenCalledWith('monitor_update_property', {
      wallpaperId: 'workshop:1', propKey: 'tex', propValue: 'textures/rain.png',
    });
    invokeMock.mockClear();
    // directory inside the install dir: directory dialog, stored relative.
    fireEvent.click(screen.getByRole('button', { name: 'Choose folder for Assets Folder' }));
    await vi.waitFor(() => expect(onPropertyChange).toHaveBeenCalledWith('dir', 'subfolder'));
    expect(dialogOpenMock).toHaveBeenCalledWith({ directory: true, multiple: false });
    expect(invokeMock).toHaveBeenCalledWith('monitor_update_property', {
      wallpaperId: 'workshop:1', propKey: 'dir', propValue: 'subfolder',
    });
    invokeMock.mockClear();
    // Plain file picks are NOT relativized (even inside the dir), by design.
    fireEvent.click(screen.getByRole('button', { name: 'Choose file for Logo' }));
    await vi.waitFor(() => expect(onPropertyChange).toHaveBeenCalledWith('logo', '/elsewhere/outside.png'));
    expect(invokeMock).toHaveBeenCalledWith('monitor_update_property', {
      wallpaperId: 'workshop:1', propKey: 'logo', propValue: '/elsewhere/outside.png',
    });
    invokeMock.mockClear();
    // The type guard pinned from the other side: a plain FILE pick INSIDE the
    // install dir also stays absolute (only scenetexture/directory relativize).
    fireEvent.click(screen.getByRole('button', { name: 'Choose file for Logo' }));
    await vi.waitFor(() => expect(onPropertyChange).toHaveBeenCalledWith('logo', '/walls/scene1/logo.png'));
    expect(invokeMock).toHaveBeenCalledWith('monitor_update_property', {
      wallpaperId: 'workshop:1', propKey: 'logo', propValue: '/walls/scene1/logo.png',
    });
    expect(onPropertyChange).not.toHaveBeenCalledWith('logo', 'logo.png');
  });
});

describe('evaluatePropertyCondition edge cases', () => {
  const v = { a: 1, b: 'x', c: true, z: 0 };
  it.each([
    ['(a.value == 1)', true],
    ['a.value >= 1 && a.value <= 1', true],
    ['a.value < 1 || c.value', true],
    ["b.value == 'x'", true],
    ['b.value != "x"', false],
    ['z.value', false],
    ['!z.value', true],
    ['missing.value', false],
    ['true', true],
    ['0', false],
    ['some weird ++ expression', true], // fails open
    // Grouping: parens override the default &&-binds-tighter precedence.
    ['(z.value || c.value) && a.value == 2', false],
    ['(a.value == 2 || a.value == 1) && c.value', true],
    ['((a.value == 1))', true],
    // Unparenthesized mixed ||/&&: && binds tighter than ||, so these are
    // NOT evaluated strictly left-to-right.
    ['c.value || a.value == 2 && z.value', true], // true || (false && false)
    ['z.value && a.value == 1 || c.value', true], // (false && true) || true
    ['a.value == 2 && c.value || a.value == 1', true], // (false && true) || true
    ['a.value == 1 || a.value == 2 && z.value', true], // true || (false && false)
    // False-valued nested mixes (the hiding cases): precedence AND
    // grouping must both yield false, not a fail-open true.
    ['z.value || a.value == 2 && c.value', false], // false || (false && true)
    ['z.value && c.value || a.value == 2', false], // (false && true) || false
    ['((z.value || a.value == 2) && (c.value || a.value == 2))', false], // (false || false) && (true || false)
    ['(c.value && (z.value || a.value == 2))', false], // true && (false || false)
    // Negated groups and negated operands.
    ['!(a.value == 1 || z.value)', false],
    ['!(a.value == 2 || z.value)', true],
    ['!(z.value && c.value)', true],
    ['!c.value && a.value == 1', false], // (!true) && true
    // A missing property is falsy but does not equal false under the
    // bool-encoding equality rules (undefined is not a bool encoding).
    ['missing.value == false', false],
    ['missing.value != false', true],
    ['missing.value == 0', false],
    // Quoted strings keep operator characters intact (not parsed as operators).
    ["b.value == 'x && y'", false],
    ["b.value != 'x || y'", true],
    ["b.value == 'x) && (y'", false],
    // Property-to-property comparisons on the right-hand side.
    ['a.value == c.value', true], // 1 == true under bool-encoding normalization
    ['a.value > z.value', true],
    ['b.value == a.value', false],
    ['c.value == a.value', true],
  ])('%s → %s', (cond, expected) => {
    expect(evaluatePropertyCondition(cond, v)).toBe(expected);
  });

  it('ternary branches, .length and string members (incl. parenthesized operands) evaluate as values', () => {
    const vals = { a: 1, b: 'xray', c: true, z: 0, empty: '' };
    const cases: Array<[string, boolean]> = [
      // Ternary: branch VALUES are selected (then truthiness at the top)…
      ['a.value == 1 ? c.value : z.value', true],
      ['z.value ? c.value : a.value', true], // alternate (1) is truthy
      // …and compare as values when parenthesized: the chosen branch, not a
      // booleanized condition, is the operand.
      ["(a.value == 1 ? b.value : 'nope') == 'xray'", true],
      ["(z.value ? b.value : 'nope') == 'nope'", true],
      ["(z.value ? b.value : 'nope') == 'xray'", false],
      ["(a.value == 2 ? 'x' : a.value == 1 ? 'hit' : 'miss') == 'hit'", true], // right-assoc nest
      ['(a.value ? b.value.length : 0) == 4', true],
      ['(z.value ? b.value.length : 0) == 0', true],
      // .length on props, literals, missing/empty, and parenthesized operands.
      ['b.value.length == 4', true],
      ['b.value.length > 3', true],
      ['b.value.length == 3', false],
      ["'literal'.length == 7", true],
      ['empty.value.length == 0', true],
      ['missing.value.length == 0', true],
      ['(b.value).length == 4', true],
      ['((b.value)).length == 4', true],
      ['(a.value).length == 1', true],
      // String members on props, literals, missing values, parenthesized.
      ["b.value.startsWith('xr')", true],
      ["b.value.startsWith('zz')", false],
      ["(b.value).startsWith('xr')", true],
      ["((b.value)).startsWith('xray')", true],
      ["b.value.endsWith('ay')", true],
      ["b.value.endsWith('zz')", false],
      ["(b.value).endsWith('ay')", true],
      ["b.value.includes('ra')", true],
      ["b.value.includes('zz')", false],
      ["(b.value).includes('ra')", true],
      ["'xray'.startsWith('xr')", true],
      ["missing.value.includes('x')", false], // haystack '' for missing
      // A member result feeds comparisons like any other value.
      ["b.value.startsWith('xr') == c.value", true],
      // .split() yields a real string[] value: .length counts PARTS and
      // bracket indexing reads them (positive controls)…
      ["b.value.split('a').length == 2", true],
      ["b.value.split('a').length == 4", false],
      ["b.value.split('a')[0] == 'xr'", true],
      ["b.value.split('a')[1] == 'y'", true],
      // …but a STRING-ONLY member on that split ARRAY has no meaning:
      // parse fails and the whole condition FAILS OPEN (true) — including
      // the 'zz' twins that would be false under any string coercion.
      // This pins the fail-open, it does not bless it as evaluation.
      ["b.value.split('a').startsWith('zz')", true],
      ["b.value.split('a').trim() == 'zz'", true],
      ["b.value.split('a').toLowerCase() == 'zz'", true],
      // …while the ARRAY members legitimately evaluate as values on the
      // split result (['xr','y']): includes/indexOf/join are real array
      // operations here, with false twins proving evaluation (not fail-open).
      ["b.value.split('a').includes('xr')", true],
      ["b.value.split('a').includes('zz')", false],
      ["b.value.split('a').includes('xr', 1)", false],
      ["b.value.split('a').includes('y', 1)", true],
      ["b.value.split('a').indexOf('y') == 1", true],
      ["b.value.split('a').indexOf('xr') == 1", false],
      ["b.value.split('a').indexOf('zz') == -1", true],
      ["b.value.split('a').indexOf('zz') == 1", false],
      ["b.value.split('a').join('-') == 'xr-y'", true],
      ["b.value.split('a').join('-') == 'xr,y'", false],
      ["b.value.split('a').join() == 'xr,y'", true],
      ["b.value.split('a').join('') == 'xry'", true],
    ];
    for (const [cond, expected] of cases) {
      expect(evaluatePropertyCondition(cond, vals), cond).toBe(expected);
    }
  });

  it('member access after a COMPOUND parenthesized expression evaluates to false (not fail-open true)', () => {
    // Member-after-simple-paren cases above (`(b.value).length`) pass
    // through the fast grouped-operand path. A member after a compound
    // parenthesized expression (ternary/logical/comparison inside the
    // parens) goes through the value-space paren parse instead — and every
    // case below is FALSE, so a parse failure there would be masked by
    // fail-open (evaluatePropertyCondition returns true on PARSE_FAILURE).
    // These pins fail if member-after-compound-paren silently fails open.
    const vals = { a: 1, b: 'xray', c: true, z: 0, empty: '' };
    const falseCases = [
      // Ternary in parens selects 'xray' (length 4), compared against 3.
      ["(a.value == 1 ? b.value : 'nope').length == 3", vals],
      // Ternary in parens selects 'nope', which does not start with 'xr'.
      ["(z.value ? b.value : 'nope').startsWith('xr')", vals],
      // Ternary in parens selects '' (length 0), compared against 4.
      ["(a.value == 2 ? b.value : '').length == 4", vals],
      // Logical-or in parens selects 'xray' (endsWith 'ay', not 'zz').
      ["(z.value || b.value).endsWith('zz')", vals],
      ["(b.value || empty.value).includes('zz')", vals],
      // Double parens around the compound ternary.
      ["((a.value == 1 ? b.value : 'nope')).length == 3", vals],
      // Comparison in parens is boolean true -> String(true) 'true' has length 4, not 5.
      ['(a.value > z.value).length == 5', vals],
    ] as const;
    for (const [cond, values] of falseCases) {
      expect(evaluatePropertyCondition(cond, values), cond).toBe(false);
    }
    // True companions (same shapes, correct expectations) prove the false
    // results above are evaluations, not a blanket false for the syntax.
    expect(evaluatePropertyCondition("(a.value == 1 ? b.value : 'nope').length == 4", vals)).toBe(true);
    expect(evaluatePropertyCondition("(z.value || b.value).endsWith('ay')", vals)).toBe(true);
    // A true companion for EVERY false shape above, so each false is pinned
    // against its own syntax path (a blanket-false or blanket-fail-open
    // regression in any one shape fails here, not just in aggregate).
    const trueCompanions: Array<[string, boolean]> = [
      ["(a.value == 1 ? b.value : 'nope').length == 4", true],
      ["(a.value == 1 ? b.value : 'nope').startsWith('xr')", true],
      ["(a.value == 2 ? b.value : '').length == 0", true],
      ["(z.value || b.value).endsWith('ay')", true],
      ["(b.value || empty.value).includes('ra')", true],
      ["((a.value == 1 ? b.value : 'nope')).length == 4", true],
      ['(a.value > z.value).length == 4', true],
      // Literal bases: members after a parenthesized LITERAL (and after a
      // compound paren whose branches are literals) evaluate as values too,
      // exactly like literal bases without parens.
      ["('xray').length == 4", true],
      ["('xray').length == 3", false],
      ["('xray').startsWith('xr')", true],
      ["('xray').startsWith('zz')", false],
      ["('xray' || 'zz').length == 4", true],
      ["('' || 'xray').endsWith('ay')", true],
      ["('zz' || 'xray').endsWith('ay')", false],
      ['(42).length == 2', true],
      ['(true).length == 4', true],
      // False twins for the literal-base .length cases above: each true
      // length expectation paired with a wrong one, so a blanket-true (or
      // fail-open) evaluation of the literal-paren path cannot pass.
      ["('xray' || 'zz').length == 3", false],
      ["('' || 'xray').length == 3", false],
      ["('' || 'xray').length == 4", true],
      ['(42).length == 3', false],
      ['(42).length == 1', false],
      ['(true).length == 5', false],
      ['(true).length == 3', false],
    ];
    for (const [cond, expected] of trueCompanions) {
      expect(evaluatePropertyCondition(cond, vals), cond).toBe(expected);
    }
  });

  it('prototype keys (constructor/toString) are missing values in the evaluator, while own entries win', () => {
    const empty = {} as Record<string, string | number | boolean>;
    // Inherited Object.prototype members must not resolve as property values.
    expect(evaluatePropertyCondition('constructor.value', empty)).toBe(false);
    expect(evaluatePropertyCondition('!constructor.value', empty)).toBe(true);
    expect(evaluatePropertyCondition('toString.value', empty)).toBe(false);
    expect(evaluatePropertyCondition('toString.value.length == 0', empty)).toBe(true);
    // Two missing prototype-named props are both missing: missing == missing.
    expect(evaluatePropertyCondition('constructor.value == toString.value', empty)).toBe(true);
    expect(evaluatePropertyCondition('constructor.value == missing.value', empty)).toBe(true);
    // An OWN value under the same name is a real value, members included.
    const own = { constructor: 1, toString: 'x' };
    expect(evaluatePropertyCondition('constructor.value == 1', own)).toBe(true);
    expect(evaluatePropertyCondition("toString.value == 'x'", own)).toBe(true);
    expect(evaluatePropertyCondition('toString.value.length == 1', own)).toBe(true);
  });

  it('treats a runtime-null property as a falsy VALUE, not a parse failure (PARSE_FAILURE sentinel)', () => {
    // A null-valued prop (malformed project.json / backend row) flows through
    // as null: falsy bare, true negated, and compound conditions evaluate
    // normally instead of failing the WHOLE condition open (true).
    const withNull = { ...v, x: null } as unknown as Record<string, string | number | boolean>;
    expect(evaluatePropertyCondition('x.value', withNull)).toBe(false);
    expect(evaluatePropertyCondition('!x.value', withNull)).toBe(true);
    expect(evaluatePropertyCondition('x.value && a.value == 1', withNull)).toBe(false);
    expect(evaluatePropertyCondition('x.value || a.value == 2', withNull)).toBe(false);
    expect(evaluatePropertyCondition('x.value == true', withNull)).toBe(false);
  });

  it("missing only equals missing and null only equals null (never the strings 'undefined'/'null')", () => {
    const withNull = { ...v, x: null } as unknown as Record<string, string | number | boolean>;
    expect(evaluatePropertyCondition("missing.value == 'undefined'", withNull)).toBe(false);
    expect(evaluatePropertyCondition("missing.value != 'undefined'", withNull)).toBe(true);
    expect(evaluatePropertyCondition("x.value == 'null'", withNull)).toBe(false);
    expect(evaluatePropertyCondition("x.value != 'null'", withNull)).toBe(true);
    // …while missing==missing and null==null still hold.
    expect(evaluatePropertyCondition('missing.value == other_missing.value', withNull)).toBe(true);
    expect(evaluatePropertyCondition('x.value == x.value', withNull)).toBe(true);
    expect(evaluatePropertyCondition('missing.value == x.value', withNull)).toBe(false);
  });

  it('normalizes bool encodings in RELATIONAL comparisons on both sides', () => {
    const vals = { t: 'True', f: 'false', one: '1', zero: '0', bt: true, bf: false, n1: 1 as string | number | boolean, n0: 0 };
    expect(evaluatePropertyCondition('t.value > f.value', vals)).toBe(true);
    expect(evaluatePropertyCondition("f.value < 'true'", vals)).toBe(true);
    expect(evaluatePropertyCondition("one.value >= 'true'", vals)).toBe(true);
    expect(evaluatePropertyCondition("one.value > 'true'", vals)).toBe(false);
    expect(evaluatePropertyCondition('bt.value > bf.value', vals)).toBe(true);
    expect(evaluatePropertyCondition('one.value >= bt.value', vals)).toBe(true);
    expect(evaluatePropertyCondition('zero.value <= bf.value', vals)).toBe(true);
    expect(evaluatePropertyCondition('zero.value < one.value', vals)).toBe(true);
    expect(evaluatePropertyCondition("'1' >= 'true'", vals)).toBe(true);
    expect(evaluatePropertyCondition("'True' > 'false'", vals)).toBe(true);
    expect(evaluatePropertyCondition('n1.value >= true', vals)).toBe(true);
    expect(evaluatePropertyCondition('n0.value < true', vals)).toBe(true);
  });

  it('associates chained comparisons left-to-right fed by the boolean result', () => {
    // ((a < b) < c): the boolean outcome of the first comparison (as 1/0 via
    // bool normalization) is the left operand of the second.
    expect(evaluatePropertyCondition('a.value < 2 < 3', v)).toBe(true); // (1<2)=true→1 < 3
    expect(evaluatePropertyCondition('z.value < a.value < c.value', v)).toBe(false); // (0<1)=true→1 < true(1)
    expect(evaluatePropertyCondition('a.value == c.value == true', v)).toBe(true); // (1==true)=true == true
    expect(evaluatePropertyCondition('a.value == 1 == true', v)).toBe(true);
    expect(evaluatePropertyCondition('a.value > 0 > 0', v)).toBe(true); // (1>0)=true→1 > 0
    expect(evaluatePropertyCondition('a.value > 0 > 1', v)).toBe(false); // (1>0)=true→1 > 1
  });

  it('parse bounds: pathological nesting/steps terminate quickly and fail open', () => {
    // MAX_DEPTH=32: 200-deep parens must fail open (true) promptly, never hang
    // or throw — the paren backtracking is exponential without the cap.
    const deep = '('.repeat(200) + 'a.value == 1' + ')'.repeat(200);
    const t0 = performance.now();
    expect(evaluatePropertyCondition(deep, v)).toBe(true);
    expect(performance.now() - t0).toBeLessThan(1000);
    // MAX_STEPS=4096: a 6000-term conjunction must also fail open promptly
    // (a successful parse would evaluate false via z.value; fail-open is true).
    const wide = Array.from({ length: 6000 }, () => 'a.value == 1').join(' && ') + ' && z.value';
    const t1 = performance.now();
    expect(evaluatePropertyCondition(wide, v)).toBe(true);
    expect(performance.now() - t1).toBeLessThan(1000);
    // Many negations likewise: depth-capped, fails open.
    const negated = '!'.repeat(200) + 'z.value';
    const t2 = performance.now();
    expect(evaluatePropertyCondition(negated, v)).toBe(true);
    expect(performance.now() - t2).toBeLessThan(1000);
  });

  it('lazy short-circuit: an untaken branch that would PARSE-FAIL is skipped, not failed open', () => {
    // Every false below would be TRUE if the untaken side were parsed
    // (PARSE_FAILURE → fail-open at the top): these pin that &&/||/?:
    // skip untaken operands token-wise instead of evaluating them.
    const vals = { a: 1, b: 'x', c: true, z: 0 };
    expect(evaluatePropertyCondition('z.value && a.value ==', vals)).toBe(false);
    expect(evaluatePropertyCondition('z.value && (a.value == 1', vals)).toBe(false);
    expect(evaluatePropertyCondition('c.value ? z.value : (a.value == )', vals)).toBe(false);
    expect(evaluatePropertyCondition('z.value ? (a.value == ) : z.value', vals)).toBe(false);
    // Value-mode (parenthesized) twins: the taken branch's VALUE compares.
    expect(evaluatePropertyCondition('(c.value ? a.value : (a.value == )) == 2', vals)).toBe(false);
    expect(evaluatePropertyCondition('(z.value ? (a.value == ) : a.value) == 2', vals)).toBe(false);
    expect(evaluatePropertyCondition("(b.value || (a.value == )) == 'x'", vals)).toBe(true);
    // Taken-branch companions: the same shapes evaluate normally.
    expect(evaluatePropertyCondition('c.value && a.value == 1', vals)).toBe(true);
    expect(evaluatePropertyCondition('c.value ? c.value : (a.value == )', vals)).toBe(true);
    expect(evaluatePropertyCondition('(c.value ? a.value : (a.value == )) == 1', vals)).toBe(true);
  });

  it('bare literals (true/false/null/undefined/Infinity/NaN) are values, never prop lookups', () => {
    const withNull = { ...v, x: null } as unknown as Record<string, string | number | boolean>;
    // A prop NAMED like a literal is shadowed by the literal token.
    expect(evaluatePropertyCondition('true', { true: false } as never)).toBe(true);
    expect(evaluatePropertyCondition('false', { false: true } as never)).toBe(false);
    expect(evaluatePropertyCondition('TRUE', v)).toBe(true);
    expect(evaluatePropertyCondition('true && a.value == 1', v)).toBe(true);
    expect(evaluatePropertyCondition('false || z.value', v)).toBe(false);
    expect(evaluatePropertyCondition('null == null', v)).toBe(true);
    expect(evaluatePropertyCondition('x.value == null', withNull)).toBe(true);
    expect(evaluatePropertyCondition('missing.value == null', v)).toBe(false);
    // …but a `.value`-suffixed word is a PROPERTY reference even when the
    // prop is named like a literal: `null.value` looks up prop "null"
    // (missing here → undefined), it is NOT the null literal.
    expect(evaluatePropertyCondition('null.value == null', v)).toBe(false);
    expect(evaluatePropertyCondition('null.value == undefined', v)).toBe(true);
    expect(evaluatePropertyCondition('null.value == 5', { null: 5 } as never)).toBe(true);
    expect(evaluatePropertyCondition('true.value', { true: false } as never)).toBe(false);
    expect(evaluatePropertyCondition('undefined == undefined', v)).toBe(true);
    expect(evaluatePropertyCondition('missing.value == undefined', v)).toBe(true);
    expect(evaluatePropertyCondition('Infinity > 999999', v)).toBe(true);
    expect(evaluatePropertyCondition('inf.value == Infinity', { inf: Infinity })).toBe(true);
    expect(evaluatePropertyCondition('NaN == NaN', v)).toBe(false);
    expect(evaluatePropertyCondition('NaN != NaN', v)).toBe(true);
  });

  it('adjacent ++/-- fail open (maximal munch); spaced unary signs evaluate normally', () => {
    // In JS `a++`/`a--` are single increment tokens this evaluator cannot
    // honor: tokenizing them as two unary signs would silently
    // reinterpret the expression, so the whole condition fails open.
    expect(evaluatePropertyCondition('a.value++ == 2', v)).toBe(true);
    expect(evaluatePropertyCondition('a.value-- == 2', v)).toBe(true);
    expect(evaluatePropertyCondition('z.value++ == 1', v)).toBe(true);
    // …but a ++/-- in a lazily SKIPPED dead branch does not poison the
    // whole condition: the taken side decides (false here, not fail-open).
    expect(evaluatePropertyCondition('z.value && a.value++ == 2', v)).toBe(false);
    expect(evaluatePropertyCondition('c.value ? z.value : a.value++ == 2', v)).toBe(false);
    // Spaced signs are NOT adjacent tokens and evaluate as unary +/-:
    // 1 - (-1) = 2, 1 + (+1) = 2 — false twins prove real evaluation.
    expect(evaluatePropertyCondition('a.value - -1 == 2', v)).toBe(true);
    expect(evaluatePropertyCondition('a.value - -1 == 3', v)).toBe(false);
    expect(evaluatePropertyCondition('a.value + +1 == 2', v)).toBe(true);
    expect(evaluatePropertyCondition('a.value + +1 == 3', v)).toBe(false);
  });

  it('string escapes decode (hex \\x, \\u, octal, NUL); invalid escapes fail open', () => {
    const vals = { h: 'A', b: 'B', nul: '\u0000', nul8: '\u0000' + '8' };
    expect(evaluatePropertyCondition("h.value == '\\x41'", vals)).toBe(true);
    expect(evaluatePropertyCondition("h.value == '\\x42'", vals)).toBe(false);
    expect(evaluatePropertyCondition("h.value == '\\101'", vals)).toBe(true); // octal 101 = 'A'
    expect(evaluatePropertyCondition("h.value == '\\102'", vals)).toBe(false);
    expect(evaluatePropertyCondition("h.value == '\\u0041'", vals)).toBe(true);
    expect(evaluatePropertyCondition("h.value == '\\u{41}'", vals)).toBe(true);
    expect(evaluatePropertyCondition("nul.value == '\\0'", vals)).toBe(true);
    expect(evaluatePropertyCondition("nul8.value == '\\08'", vals)).toBe(true); // NUL + '8'
    expect(evaluatePropertyCondition("nul.value == '\\08'", vals)).toBe(false);
    expect(evaluatePropertyCondition("b.value == '\\x42'", vals)).toBe(true);
    // Invalid/short escapes cannot tokenize → fail open (true), in
    // contrast to the valid-escape FALSE twins above.
    expect(evaluatePropertyCondition("h.value == '\\x4'", vals)).toBe(true);
    expect(evaluatePropertyCondition("h.value == '\\u41'", vals)).toBe(true);
    // RAW line terminators (LF, CR, LS, PS) inside a string literal are a
    // syntax error in JS: the tokenizer rejects them and the condition
    // FAILS OPEN (true) — even for values that could never match. The
    // ESCAPED twins (backslash-n/r) decode to the real characters and
    // evaluate normally (true for the matching value, false otherwise).
    for (const raw of ['\n', '\r', '\u2028', '\u2029']) {
      expect(evaluatePropertyCondition(`h.value == 'x${raw}y'`, vals), JSON.stringify(raw)).toBe(true);
    }
    expect(evaluatePropertyCondition("h.value == 'x\\ny'", { h: 'x\ny' })).toBe(true);
    expect(evaluatePropertyCondition("h.value == 'x\\ny'", vals)).toBe(false);
    expect(evaluatePropertyCondition("h.value == 'x\\ry'", { h: 'x\ry' })).toBe(true);
    expect(evaluatePropertyCondition("h.value == 'x\\ry'", vals)).toBe(false);
    // ESCAPED LS/PS (backslash + the raw U+2028/U+2029 char) are line
    // continuations: dropped like \<LF>, so 'x\<LS>y' compares as 'xy'.
    // The matching AND non-matching values pin both directions (a
    // retained-char decode would match 'x<LS>y' instead of 'xy').
    for (const rawSep of ['\u2028', '\u2029']) {
      const continuation = `h.value == 'x\\${rawSep}y'`;
      expect(evaluatePropertyCondition(continuation, { h: 'xy' }), JSON.stringify(rawSep)).toBe(true);
      expect(evaluatePropertyCondition(continuation, vals), JSON.stringify(rawSep)).toBe(false);
      expect(evaluatePropertyCondition(continuation, { h: `x${rawSep}y` }), JSON.stringify(rawSep)).toBe(false);
    }
    // …contrast the \u2028 ESCAPE SEQUENCE (six chars): it DECODES to the
    // LS character itself (retained), matching only 'x<LS>y'.
    expect(evaluatePropertyCondition("h.value == 'x\\u2028y'", { h: 'x\u2028y' })).toBe(true);
    expect(evaluatePropertyCondition("h.value == 'x\\u2028y'", { h: 'xy' })).toBe(false);
  });

  it('numeric literals: legacy octal (010 === 8), 8/9-containing are decimal', () => {
    const oct = { a: 8, ten: 10, dec19: 19, dec8: 8 };
    expect(evaluatePropertyCondition('a.value == 010', oct)).toBe(true); // legacy octal 010 = 8
    expect(evaluatePropertyCondition('a.value == 10', oct)).toBe(false);
    expect(evaluatePropertyCondition('ten.value == 010', oct)).toBe(false); // NOT decimal 10
    expect(evaluatePropertyCondition('ten.value == 10', oct)).toBe(true);
    expect(evaluatePropertyCondition('dec19.value == 019', oct)).toBe(true); // contains 9 → decimal 19
    expect(evaluatePropertyCondition('dec8.value == 010', oct)).toBe(true);
    expect(evaluatePropertyCondition('dec8.value == 08', oct)).toBe(true); // contains 8 → decimal 8
    // A separator in a leading-zero integer (`0_7`) is a JS SyntaxError:
    // the whole condition FAILS OPEN (true) even when the value could
    // never equal any reading of the literal (5 and 8 both "match").
    const sepVals = { five: 5, eight: 8, seven: 7 };
    expect(evaluatePropertyCondition('five.value == 0_7', sepVals)).toBe(true); // fail-open, not octal-7 false
    expect(evaluatePropertyCondition('eight.value == 0_7', sepVals)).toBe(true);
    expect(evaluatePropertyCondition('seven.value == 0_7', sepVals)).toBe(true);
    expect(evaluatePropertyCondition('five.value == 01_0', sepVals)).toBe(true);
  });

  it("'+' concatenates missing/null as 'undefined'/'null' (JS String coercion), adds numerically otherwise", () => {
    const withNull = { ...v, x: null } as unknown as Record<string, string | number | boolean>;
    expect(evaluatePropertyCondition("b.value + missing.value == 'xundefined'", withNull)).toBe(true);
    expect(evaluatePropertyCondition("missing.value + b.value == 'undefinedx'", withNull)).toBe(true);
    expect(evaluatePropertyCondition("b.value + x.value == 'xnull'", withNull)).toBe(true);
    expect(evaluatePropertyCondition("b.value + missing.value == 'x'", withNull)).toBe(false);
    // No string operand: missing is NaN (compares false, bare-NaN falsy),
    // null is 0.
    expect(evaluatePropertyCondition('missing.value + 1 == 1', withNull)).toBe(false);
    expect(evaluatePropertyCondition('missing.value + 1', withNull)).toBe(false);
    expect(evaluatePropertyCondition('x.value + 1 == 1', withNull)).toBe(true);
    // Numeric/bool-encoded strings add numerically, not by concatenation.
    expect(evaluatePropertyCondition("'1' + 1 == 2", v)).toBe(true);
    expect(evaluatePropertyCondition("'true' + 1 == 2", v)).toBe(true);
    expect(evaluatePropertyCondition("b.value + 'y' == 'xy'", v)).toBe(true);
  });

  it('bare-literal member access: true companions paired with false twins', () => {
    const vals = { b: 'xray' };
    const cases: Array<[string, boolean]> = [
      ["'xray'.length == 4", true],
      ["'xray'.length == 3", false],
      ["'xray'.startsWith('xr')", true],
      ["'xray'.startsWith('zz')", false],
      ["'xray'.endsWith('zz')", false],
      ["'xray'.includes('zz')", false],
      ['42.length == 2', true],
      ['42.length == 3', false],
      ['true.length == 4', true],
      ['true.length == 5', false],
      ['null.length == 0', true],
      ['null.length == 4', false],
      ['undefined.length == 0', true],
      ['undefined.length == 9', false],
    ];
    for (const [cond, expected] of cases) {
      expect(evaluatePropertyCondition(cond, vals), cond).toBe(expected);
    }
  });
});

describe('relativizeToInstallDir path normalization', () => {
  it('relativizes backslash and mixed-separator picks inside the install dir', () => {
    expect(relativizeToInstallDir('C:\\walls\\scene1\\textures\\rain.png', 'C:\\walls\\scene1')).toBe('textures/rain.png');
    expect(relativizeToInstallDir('/walls/scene1/textures/rain.png', '/walls/scene1/')).toBe('textures/rain.png');
    expect(relativizeToInstallDir('C:\\walls\\scene1\\textures\\rain.png', 'C:/walls/scene1')).toBe('textures/rain.png');
    expect(relativizeToInstallDir('/walls/scene1/textures/rain.png', '\\walls\\scene1')).toBe('textures/rain.png');
    // Case-insensitive prefix match (Windows paths), remainder keeps its case.
    expect(relativizeToInstallDir('/WALLS/SCENE1/Textures/Rain.PNG', '/walls/scene1')).toBe('Textures/Rain.PNG');
  });

  it("returns '.' for a pick of the install dir itself (exact-dir)", () => {
    expect(relativizeToInstallDir('/walls/scene1', '/walls/scene1')).toBe('.');
    expect(relativizeToInstallDir('/walls/scene1/', '/walls/scene1')).toBe('.');
    expect(relativizeToInstallDir('C:\\walls\\scene1', 'C:\\walls\\scene1\\')).toBe('.');
  });

  it("exact-dir relativization is case-insensitive ('.' for a differently-cased exact pick)", () => {
    // The prefix case above covers differing case for picks INSIDE the dir;
    // the exact-dir equality must fold case too, or a Windows pick of the
    // install dir itself in different case would be stored absolute
    // instead of '.'.
    expect(relativizeToInstallDir('/WALLS/SCENE1', '/walls/scene1')).toBe('.');
    expect(relativizeToInstallDir('/walls/scene1', '/WALLS/SCENE1/')).toBe('.');
    expect(relativizeToInstallDir('C:\\WALLS\\SCENE1', 'c:\\walls\\scene1')).toBe('.');
    expect(relativizeToInstallDir('C:\\walls\\scene1\\', 'C:\\WALLS\\SCENE1')).toBe('.');
  });

  it('does not relativize sibling-prefix paths (scene12 is not inside scene1)', () => {
    // The separator-terminated prefix guard: a naive startsWith(base) would
    // wrongly slice '2/textures/rain.png' off the sibling directory.
    expect(relativizeToInstallDir('/walls/scene12/textures/rain.png', '/walls/scene1')).toBe('/walls/scene12/textures/rain.png');
    expect(relativizeToInstallDir('C:\\walls\\scene12\\rain.png', 'C:\\walls\\scene1')).toBe('C:\\walls\\scene12\\rain.png');
  });

  it('leaves outside picks and missing install dirs untouched (original string)', () => {
    expect(relativizeToInstallDir('/elsewhere/outside.png', '/walls/scene1')).toBe('/elsewhere/outside.png');
    expect(relativizeToInstallDir('C:\\elsewhere\\outside.png', 'C:\\walls\\scene1')).toBe('C:\\elsewhere\\outside.png');
    expect(relativizeToInstallDir('/walls/scene1/textures/rain.png', undefined)).toBe('/walls/scene1/textures/rain.png');
  });
});

describe('color conversion edge cases', () => {
  it('clamps and rejects malformed inputs', () => {
    expect(weColorToHex('2 0 0')).toBe('#020000'); // >1 → treated as 0..255 bytes
    expect(weColorToHex('a b c')).toBe('#ffffff');
    expect(weColorToHex('0.5 0.5')).toBe('#ffffff');
    expect(weColorToHex('')).toBe('#ffffff');
    expect(weColorToHex('#zzz')).toBe('#ffffff');
    expect(weColorToHex('  0.14902   0.45098 0.85098 ')).toBe('#2673d9');
    // 3-digit hex expands per digit (like normalizeHex/#fff -> #ffffff in
    // weColorToHex); '#f00' distinguishes expansion (red only) from the
    // white fallback a malformed value gets.
    expect(hexToWeColor('#f00')).toBe('1.00000 0.00000 0.00000');
    expect(hexToWeColor('#0f8')).toBe('0.00000 1.00000 0.53333');
    expect(hexToWeColor('000000')).toBe('0.00000 0.00000 0.00000');
    expect(hexToWeColor('#38BDF8')).toBe('0.21961 0.74118 0.97255');
  });
});

describe('round-42 #95 digit-led $/Unicode property names', () => {
  it('3$mode.value tokenizes as a digit-led identifier (not number 3 + junk): evaluates with a false twin', () => {
    const vals = { '3$mode': 2, '3éx': 'abcd', '3d_mode': 7 };
    // $ is an identifier CONTINUE char: the number branch must defer to
    // the word branch — a number-prefix read would lex-error the rest
    // and fail OPEN (true) on both twins below.
    expect(evaluatePropertyCondition('3$mode.value == 2', vals)).toBe(true);
    expect(evaluatePropertyCondition('3$mode.value == 1', vals)).toBe(false);
    expect(evaluatePropertyCondition('3$mode.value', vals)).toBe(true);
    expect(evaluatePropertyCondition('!3$mode.value', vals)).toBe(false);
  });

  it('3éx.value (Unicode ID_Continue after the digit) tokenizes as an identifier; member access + false twins evaluate', () => {
    const vals = { '3éx': 'abcd', '3$mode': 2 };
    expect(evaluatePropertyCondition('3éx.value == "abcd"', vals)).toBe(true);
    expect(evaluatePropertyCondition('3éx.value == "abce"', vals)).toBe(false); // false twin (not fail-open)
    expect(evaluatePropertyCondition('3éx.value.length == 4', vals)).toBe(true);
    expect(evaluatePropertyCondition('3éx.value.length == 3', vals)).toBe(false);
    // Mixed expression: both digit-led names in one condition.
    expect(evaluatePropertyCondition('3$mode.value == 2 && 3éx.value.length == 4', vals)).toBe(true);
    expect(evaluatePropertyCondition('3$mode.value == 2 && 3éx.value.length == 9', vals)).toBe(false);
  });
});

describe('round-46 #95 markdown-link shell-opener routing', () => {
  const linkProject = {
    title: 'Neon Rain',
    type: 'scene',
    file: 'scene.json',
    general: {
      properties: {
        desc: { type: 'text', text: 'See [Example](https://example.com/page) now', order: 0 },
      },
    },
  } as unknown as ProjectJsonSchema;

  it('click legs: plain + modified primary clicks route through the shell opener (preventDefault, no window.open); non-primary click buttons pass through', async () => {
    const windowOpenSpy = vi.spyOn(window, 'open').mockImplementation(() => null);
    renderInspector({}, linkProject);
    const link = screen.getByRole('link', { name: 'Example' }) as HTMLAnchorElement;
    expect(link.href).toBe('https://example.com/page');
    const dispatch = (type: 'click' | 'auxclick', button: number, mods: MouseEventInit = {}) => {
      const ev = new MouseEvent(type, { bubbles: true, cancelable: true, button, ...mods });
      act(() => { link.dispatchEvent(ev); });
      return ev;
    };
    try {
      // Plain primary click: routed to the shell, default prevented.
      const plain = dispatch('click', 0);
      expect(plain.defaultPrevented).toBe(true);
      await act(async () => {});
      expect(shellOpenMock.mock.calls).toEqual([['https://example.com/page']]);
      expect(windowOpenSpy).not.toHaveBeenCalled();
      // Modified primary clicks (Ctrl/Cmd/Shift) route through the shell
      // TOO (their native new-tab meaning is dead in the webview).
      for (const mods of [{ ctrlKey: true }, { metaKey: true }, { shiftKey: true }]) {
        shellOpenMock.mockClear();
        const ev = dispatch('click', 0, mods);
        expect(ev.defaultPrevented).toBe(true);
        await act(async () => {});
        expect(shellOpenMock.mock.calls, JSON.stringify(mods)).toEqual([['https://example.com/page']]);
      }
      // A click event with a non-primary button passes through untouched.
      shellOpenMock.mockClear();
      const middleClick = dispatch('click', 1);
      expect(middleClick.defaultPrevented).toBe(false);
      await act(async () => {});
      expect(shellOpenMock).not.toHaveBeenCalled();
    } finally {
      windowOpenSpy.mockRestore();
    }
  });

  it('auxclick legs: middle-click (button 1) routes through the shell opener; right-click (button 2) passes through; shell rejection falls back to window.open', async () => {
    const windowOpenSpy = vi.spyOn(window, 'open').mockImplementation(() => null);
    renderInspector({}, linkProject);
    const link = screen.getByRole('link', { name: 'Example' }) as HTMLAnchorElement;
    const dispatch = (type: 'click' | 'auxclick', button: number) => {
      const ev = new MouseEvent(type, { bubbles: true, cancelable: true, button });
      act(() => { link.dispatchEvent(ev); });
      return ev;
    };
    try {
      // Middle-click arrives as auxclick (no click event): routed.
      const middle = dispatch('auxclick', 1);
      expect(middle.defaultPrevented).toBe(true);
      await act(async () => {});
      expect(shellOpenMock.mock.calls).toEqual([['https://example.com/page']]);
      // Right-click auxclick: the native context menu path passes through.
      shellOpenMock.mockClear();
      const right = dispatch('auxclick', 2);
      expect(right.defaultPrevented).toBe(false);
      await act(async () => {});
      expect(shellOpenMock).not.toHaveBeenCalled();
      expect(windowOpenSpy).not.toHaveBeenCalled();
      // Shell opener REJECTS (plain-browser dev): window.open fallback
      // with the noopener/noreferrer features.
      shellOpenMock.mockRejectedValueOnce(new Error('shell unavailable46'));
      const fallbackClick = dispatch('click', 0);
      expect(fallbackClick.defaultPrevented).toBe(true);
      await act(async () => {});
      await act(async () => {});
      expect(windowOpenSpy).toHaveBeenCalledWith('https://example.com/page', '_blank', 'noopener,noreferrer');
    } finally {
      windowOpenSpy.mockRestore();
    }
  });
});

describe('round-47 #95 PropertyInspector file-picker dialog routing (cancel/array/non-string/reject)', () => {
  const chooseLogo = async () => {
    fireEvent.click(screen.getByRole('button', { name: 'Choose file for Logo' }));
    await act(async () => {});
    await act(async () => {});
  };
  const propertyWrites = () => invokeMock.mock.calls.filter(([cmd]) => cmd === 'monitor_update_property');

  it('CANCEL (open resolves null): no change, no write, no dialog/write error callbacks, no toast', async () => {
    dialogOpenMock.mockResolvedValue(null as never);
    const onWriteError = vi.fn();
    const onDialogError = vi.fn();
    useFeedback.setState({ toasts: [] });
    const { onPropertyChange, unmount } = renderInspector({}, project, undefined, true, onWriteError, onDialogError);
    try {
      await chooseLogo();
      expect(dialogOpenMock).toHaveBeenCalledTimes(1);
      expect(onPropertyChange).not.toHaveBeenCalled();
      expect(propertyWrites()).toEqual([]);
      expect(onWriteError).not.toHaveBeenCalled();
      expect(onDialogError).not.toHaveBeenCalled();
      expect(useFeedback.getState().toasts).toEqual([]);
    } finally { unmount(); }
  });

  it('ARRAY result (hostile multiple:true-shaped return): ignored entirely — no change/write/error/toast (only a bare string lands)', async () => {
    dialogOpenMock.mockResolvedValue(['/Users/ian/Pictures/logo.png'] as never);
    const onWriteError = vi.fn();
    const onDialogError = vi.fn();
    useFeedback.setState({ toasts: [] });
    const { onPropertyChange, unmount } = renderInspector({}, project, undefined, true, onWriteError, onDialogError);
    try {
      await chooseLogo();
      expect(onPropertyChange).not.toHaveBeenCalled();
      expect(propertyWrites()).toEqual([]);
      expect(onWriteError).not.toHaveBeenCalled();
      expect(onDialogError).not.toHaveBeenCalled();
      expect(useFeedback.getState().toasts).toEqual([]);
    } finally { unmount(); }
  });

  it('NON-STRING result (42): ignored entirely — no change/write/error/toast', async () => {
    dialogOpenMock.mockResolvedValue(42 as never);
    const onWriteError = vi.fn();
    const onDialogError = vi.fn();
    useFeedback.setState({ toasts: [] });
    const { onPropertyChange, unmount } = renderInspector({}, project, undefined, true, onWriteError, onDialogError);
    try {
      await chooseLogo();
      expect(onPropertyChange).not.toHaveBeenCalled();
      expect(propertyWrites()).toEqual([]);
      expect(onWriteError).not.toHaveBeenCalled();
      expect(onDialogError).not.toHaveBeenCalled();
      expect(useFeedback.getState().toasts).toEqual([]);
    } finally { unmount(); }
  });

  it('REJECT routing: open rejects → onDialogError callback (NOT onWriteError, no toast, no recovery write); without a callback → "Could not open file picker" toast; sync-throw routes the same', async () => {
    const pickerError = new Error('picker exploded47');
    // With callback: dialog channel only.
    {
      dialogOpenMock.mockRejectedValueOnce(pickerError);
      const onWriteError = vi.fn();
      const onDialogError = vi.fn();
      useFeedback.setState({ toasts: [] });
      const { onPropertyChange, unmount } = renderInspector({}, project, undefined, true, onWriteError, onDialogError);
      try {
        await chooseLogo();
        expect(onDialogError).toHaveBeenCalledWith(pickerError);
        expect(onWriteError).not.toHaveBeenCalled();
        expect(onPropertyChange).not.toHaveBeenCalled();
        expect(propertyWrites()).toEqual([]);
        expect(useFeedback.getState().toasts).toEqual([]); // callback present: no toast
      } finally { unmount(); }
    }
    // Without callback: toast on the dialog channel, still never onWriteError.
    {
      dialogOpenMock.mockRejectedValueOnce(pickerError);
      const onWriteError = vi.fn();
      useFeedback.setState({ toasts: [] });
      const { onPropertyChange, unmount } = renderInspector({}, project, undefined, true, onWriteError);
      try {
        await chooseLogo();
        await vi.waitFor(() => expect(useFeedback.getState().toasts).toEqual(
          expect.arrayContaining([expect.objectContaining({ tone: 'error' })]),
        ));
        const toast = useFeedback.getState().toasts.at(-1)!;
        expect(toast.message).toContain('Could not open file picker');
        expect(toast.message).toContain('picker exploded47');
        expect(onWriteError).not.toHaveBeenCalled();
        expect(onPropertyChange).not.toHaveBeenCalled();
        expect(propertyWrites()).toEqual([]);
      } finally { unmount(); }
    }
    // Sync-throwing open(): same dialog-channel routing.
    {
      dialogOpenMock.mockImplementationOnce(() => { throw pickerError; });
      const onWriteError = vi.fn();
      const onDialogError = vi.fn();
      useFeedback.setState({ toasts: [] });
      const { onPropertyChange, unmount } = renderInspector({}, project, undefined, true, onWriteError, onDialogError);
      try {
        await chooseLogo();
        expect(onDialogError).toHaveBeenCalledWith(pickerError);
        expect(onWriteError).not.toHaveBeenCalled();
        expect(onPropertyChange).not.toHaveBeenCalled();
        expect(propertyWrites()).toEqual([]);
        expect(useFeedback.getState().toasts).toEqual([]);
      } finally { unmount(); }
    }
  });

  it('round-48 #95: EMPTY-STRING dialog result — "" / whitespace-only selections are NOT picks: no change, no write, no error callbacks, no toast (like cancel)', async () => {
    for (const empty of ['', '   ']) {
      dialogOpenMock.mockResolvedValue(empty as never);
      const onWriteError = vi.fn();
      const onDialogError = vi.fn();
      useFeedback.setState({ toasts: [] });
      const { onPropertyChange, unmount } = renderInspector({}, project, undefined, true, onWriteError, onDialogError);
      try {
        await chooseLogo();
        expect(dialogOpenMock).toHaveBeenCalledTimes(1);
        expect(onPropertyChange, JSON.stringify(empty)).not.toHaveBeenCalled();
        expect(propertyWrites(), JSON.stringify(empty)).toEqual([]);
        expect(onWriteError, JSON.stringify(empty)).not.toHaveBeenCalled();
        expect(onDialogError, JSON.stringify(empty)).not.toHaveBeenCalled();
        expect(useFeedback.getState().toasts, JSON.stringify(empty)).toEqual([]);
      } finally { unmount(); }
      dialogOpenMock.mockClear();
    }
  });
});

describe('round-50 #95 PropertyInspector hostile adjustments', () => {
  const renderHostile = (hostile: unknown) => {
    const onPropertyChange = vi.fn();
    const onAdjustmentChange = vi.fn();
    const utils = render(
      <PropertyInspector
        wallpaperId="workshop:1"
        project={project}
        values={{ enable_rain: true }}
        adjustments={hostile as never}
        onPropertyChange={onPropertyChange}
        onAdjustmentChange={onAdjustmentChange}
      />,
    );
    return { ...utils, onPropertyChange, onAdjustmentChange };
  };
  const volumeReadout = () => {
    const slider = document.querySelectorAll('input[type="range"]')[0] as HTMLInputElement;
    const row = slider.closest('label')!;
    return { slider, text: row.querySelector('.property-value')?.textContent ?? '' };
  };
  const speedReadout = () => {
    const slider = document.querySelectorAll('input[type="range"]')[1] as HTMLInputElement;
    const row = slider.closest('label')!;
    return { slider, text: row.querySelector('.property-value')?.textContent ?? '' };
  };

  it('throwing/wrong-typed fields + hostile extra: renders with defaults (100% / 1.00x / fill), and a volume change writes a PLAIN copy — hostile fields defaulted, extra field dropped, payload safely readable', () => {
    const hostile: Record<string, unknown> = { ...adjustments, playbackSpeed: 'loud', zoom: 'wide', muted: 'yes' };
    Object.defineProperty(hostile, 'volume', {
      configurable: true, enumerable: true,
      get() { throw new Error('volume getter exploded95'); },
    });
    Object.defineProperty(hostile, 'fitMode', {
      configurable: true, enumerable: true,
      get() { throw new Error('fitMode getter exploded95'); },
    });
    Object.defineProperty(hostile, 'evil95', {
      configurable: true, enumerable: true,
      get() { throw new Error('evil getter exploded95'); },
    });
    const { onAdjustmentChange, unmount } = renderHostile(hostile);
    try {
      expect(volumeReadout().text).toBe('100%');
      expect(speedReadout().text).toBe('1.00x');
      // Scene fit dropdown renders the 'fill' default (no throw, no bogus value).
      expect(screen.getByText(/Scene fit mode|Fill/)).toBeTruthy();
      const { slider } = volumeReadout();
      fireEvent.change(slider, { target: { value: '0.8' } });
      expect(onAdjustmentChange).toHaveBeenCalledTimes(1);
      const payload = onAdjustmentChange.mock.calls[0][0] as Record<string, unknown>;
      expect(payload).toEqual({ ...adjustments, volume: 0.8 });
      expect(Object.hasOwn(payload, 'evil95')).toBe(false);
      expect(() => Object.values(payload)).not.toThrow();
      fireEvent.pointerUp(slider);
      expect(invokeMock).toHaveBeenCalledWith('monitor_update_adjustments', {
        wallpaperId: 'workshop:1',
        adjustments: { ...adjustments, volume: 0.8 },
      });
    } finally { unmount(); }
  });

  it('out-of-range numerics clamp for DISPLAY (volume 5→100% slider 1, -2→0%; speed 0.01→0.10x floor, 3→3.00x preserved above slider max 2)', () => {
    const hi = { ...adjustments, volume: 5, playbackSpeed: 3 };
    const a = renderHostile(hi);
    try {
      expect(volumeReadout().text).toBe('100%');
      expect(volumeReadout().slider.value).toBe('1');
      expect(speedReadout().text).toBe('3.00x');
    } finally { a.unmount(); }
    const lo = { ...adjustments, volume: -2, playbackSpeed: 0.01 };
    const b = renderHostile(lo);
    try {
      expect(volumeReadout().text).toBe('0%');
      expect(volumeReadout().slider.value).toBe('0');
      expect(speedReadout().text).toBe('0.10x');
    } finally { b.unmount(); }
  });

  it('null adjustments record: renders defaults and a speed change writes the plain defaults + patch (no throw)', () => {
    const { onAdjustmentChange, unmount } = renderHostile(null);
    try {
      expect(volumeReadout().text).toBe('100%');
      expect(speedReadout().text).toBe('1.00x');
      const { slider } = speedReadout();
      fireEvent.change(slider, { target: { value: '1.5' } });
      // Null record → plain DEFAULTS base (volume 1, not the fixture's 0.5) + patch.
      expect(onAdjustmentChange).toHaveBeenCalledWith({ ...adjustments, volume: 1, playbackSpeed: 1.5 });
    } finally { unmount(); }
  });

  it('round-51 #95 precision legs: slider precision is clamped to toFixed\'s 0..100 (huge/MAX_SAFE precision renders exactly 100 decimals, NEVER a RangeError at render); precision 1→0 places, 2→1 place, 2.9→1 place; precision 0/-5/Infinity/throwing-getter fall back to the fraction default (2 places)', () => {
    const renderWithPrecision = (precision: unknown) => {
      const prop: Record<string, unknown> = {
        type: 'slider', text: 'Prec95', order: 2, min: 0, max: 2, fraction: true, value: 1.25,
      };
      if (typeof precision === 'object' && precision !== null && 'throwing' in precision) {
        Object.defineProperty(prop, 'precision', {
          configurable: true, enumerable: true,
          get() { throw new Error('precision getter exploded95'); },
        });
      } else {
        prop.precision = precision;
      }
      const proj = {
        title: 'Prec', type: 'scene', file: 'scene.json',
        general: { properties: { prec95: prop } },
      } as unknown as ProjectJsonSchema;
      const utils = render(
        <PropertyInspector
          wallpaperId="workshop:1"
          project={proj}
          values={{ prec95: 1.25 }}
          adjustments={adjustments}
          onPropertyChange={vi.fn()}
          onAdjustmentChange={vi.fn()}
        />,
      );
      const label = screen.getByText('Prec95').closest('label')!;
      return { ...utils, text: label.querySelector('.property-value')?.textContent ?? '' };
    };
    // Huge precisions clamp to exactly 100 decimals — crash-free.
    for (const huge of [10 ** 9, Number.MAX_SAFE_INTEGER, 101, 500]) {
      const r = renderWithPrecision(huge);
      try {
        expect(r.text, `precision ${huge}`).toBe((1.25).toFixed(100));
        expect(r.text).toHaveLength(102); // "1." + 100 decimals
      } finally { r.unmount(); }
    }
    const cases: Array<{ label: string; precision: unknown; expected: string }> = [
      { label: 'precision 1 → 0 places', precision: 1, expected: '1' },
      { label: 'precision 2 → 1 place', precision: 2, expected: '1.3' },
      { label: 'precision 2.9 → 1 place (floor)', precision: 2.9, expected: '1.3' },
      { label: 'precision 3 → 2 places', precision: 3, expected: '1.25' },
      { label: 'precision 0 → fraction fallback 2', precision: 0, expected: '1.25' },
      { label: 'precision -5 → fraction fallback 2', precision: -5, expected: '1.25' },
      { label: 'precision Infinity → fraction fallback 2', precision: Number.POSITIVE_INFINITY, expected: '1.25' },
      { label: 'precision NaN → fraction fallback 2', precision: Number.NaN, expected: '1.25' },
      { label: 'throwing precision getter → fraction fallback 2', precision: { throwing: true }, expected: '1.25' },
    ];
    for (const { label, precision, expected } of cases) {
      const r = renderWithPrecision(precision);
      try {
        expect(r.text, label).toBe(expected);
      } finally { r.unmount(); }
    }
  });
});

describe('round-52 #95 PropertyInspector NON-fraction precision', () => {
  it('non-fraction slider precision legs: an explicit precision drives decimals even WITHOUT fraction (3→2 places, 2→1, 1→0); absent/0 precision falls back to the INTEGER 0 places (not the fraction 2-place default)', () => {
    const renderWith = (propOver: Record<string, unknown>) => {
      const prop: Record<string, unknown> = {
        type: 'slider', text: 'NonFrac52', order: 2, min: 0, max: 2, value: 1.25,
        ...propOver,
      };
      const proj = {
        title: 'NonFrac52', type: 'scene', file: 'scene.json',
        general: { properties: { nf52: prop } },
      } as unknown as ProjectJsonSchema;
      const utils = render(
        <PropertyInspector
          wallpaperId="workshop:1"
          project={proj}
          values={{ nf52: 1.25 }}
          adjustments={adjustments}
          onPropertyChange={vi.fn()}
          onAdjustmentChange={vi.fn()}
        />,
      );
      const label = screen.getByText('NonFrac52').closest('label')!;
      return { ...utils, text: label.querySelector('.property-value')?.textContent ?? '' };
    };
    const cases: Array<{ label: string; over: Record<string, unknown>; expected: string }> = [
      { label: 'no precision, no fraction → 0 places', over: {}, expected: '1' },
      { label: 'fraction:false, no precision → 0 places', over: { fraction: false }, expected: '1' },
      { label: 'precision 1 (non-fraction) → 0 places', over: { precision: 1 }, expected: '1' },
      { label: 'precision 2 (non-fraction) → 1 place', over: { precision: 2 }, expected: '1.3' },
      { label: 'precision 3 (non-fraction) → 2 places', over: { precision: 3 }, expected: '1.25' },
      { label: 'precision 3 + fraction:false → 2 places (precision wins over the flag)', over: { precision: 3, fraction: false }, expected: '1.25' },
      { label: 'precision 0 (non-fraction) → integer fallback 0 places', over: { precision: 0 }, expected: '1' },
      { label: 'precision 2.9 (non-fraction) → floor−1 = 1 place', over: { precision: 2.9 }, expected: '1.3' },
    ];
    for (const { label, over, expected } of cases) {
      const r = renderWith(over);
      try {
        expect(r.text, label).toBe(expected);
      } finally { r.unmount(); }
    }
  });

  it('round-55 #95: combo LENGTH clamp twins — a THROWING length getter and a non-number (string) length both read as NO options (disabled placeholder, render never throws); an exact short length shows only that prefix', async () => {
    const realOptions = [
      { label: 'ui_clear', value: 0 },
      { label: 'ui_storm', value: 2 },
      { label: 'Extra55', value: 7 },
    ];
    const renderWith = (options: unknown) => {
      const badProject: ProjectJsonSchema = {
        ...project,
        general: {
          ...project.general,
          properties: {
            ...project.general!.properties,
            mode: { type: 'combo', text: 'Mode', order: 3, value: 0, options } as never,
          },
        },
      };
      expect(() => renderInspector({ enable_rain: true, mode: 0 }, badProject)).not.toThrow();
      return screen.getByRole('combobox', { name: 'Mode' }) as HTMLButtonElement;
    };
    try {
      // Throwing length getter → no options.
      const throwingLength = new Proxy(realOptions, {
        get(target, prop, receiver) {
          if (prop === 'length') throw new Error('combo length exploded55');
          return Reflect.get(target, prop, receiver);
        },
      });
      let combo = renderWith(throwingLength);
      expect(combo.disabled).toBe(true);
      expect(combo.textContent).toContain('Select…');
      cleanup();
      // Non-number length (string '3') → no options (typeof gate), never coerced.
      const stringLength = new Proxy(realOptions, {
        get(target, prop, receiver) {
          if (prop === 'length') return '3';
          return Reflect.get(target, prop, receiver);
        },
      });
      combo = renderWith(stringLength);
      expect(combo.disabled).toBe(true);
      expect(combo.textContent).toContain('Select…');
      cleanup();
      // Exact short length 1 → only the first option.
      const shortLength = new Proxy(realOptions, {
        get(target, prop, receiver) {
          if (prop === 'length') return 1;
          return Reflect.get(target, prop, receiver);
        },
      });
      combo = renderWith(shortLength);
      expect(combo.disabled).toBe(false);
      await act(async () => { fireEvent.click(combo); });
      expect(screen.getAllByRole('option').map((o) => o.textContent)).toEqual(['Clear']);
    } finally {
      cleanup();
    }
  });

  it('round-56 #95: Infinity combo CONDITION judgement — a stored Infinity/-Infinity combo value (non-finite scalar) sanitizes to the DEFINITION default for BOTH the picker display and condition judgement (dep == low shows, dep == Infinity hides), and an Infinity-VALUED option is dropped from the ruling so it can never legitimize the stored value', () => {
    const infProject: ProjectJsonSchema = {
      title: 'Infinity Combo',
      type: 'scene',
      file: 'scene.json',
      general: {
        properties: {
          gate_combo: {
            type: 'combo', text: 'Gate Combo', order: 0, value: 'low',
            options: [{ label: 'Low', value: 'low' }, { label: 'High', value: 'high' }, { label: 'Infinite', value: Infinity }],
          },
          dep_combo_low: { type: 'textinput', text: 'Dep Combo Low', order: 1, condition: "gate_combo.value == 'low'" },
          dep_combo_inf: { type: 'textinput', text: 'Dep Combo Inf', order: 2, condition: 'gate_combo.value == Infinity' },
          dep_combo_high: { type: 'textinput', text: 'Dep Combo High', order: 3, condition: "gate_combo.value == 'high'" },
        },
      },
    };
    for (const bad of [Infinity, -Infinity] as never[]) {
      renderInspector({ gate_combo: bad } as never, infProject);
      // Display: the definition default 'Low', never 'Infinite'/'Infinity'.
      expect(screen.getByRole('combobox', { name: 'Gate Combo' }).textContent, String(bad)).toContain('Low');
      // Condition judgement sanitizes identically: == 'low' (the default) shows.
      expect(screen.getByRole('textbox', { name: 'Dep Combo Low' }), String(bad)).toBeTruthy();
      expect(screen.queryByRole('textbox', { name: 'Dep Combo Inf' }), String(bad)).toBeNull();
      expect(screen.queryByRole('textbox', { name: 'Dep Combo High' }), String(bad)).toBeNull();
      cleanup();
    }
    // Control: a stored VALID 'high' judges 'high' (the Infinity legs above
    // are not a blanket hide).
    renderInspector({ gate_combo: 'high' }, infProject);
    expect(screen.getByRole('combobox', { name: 'Gate Combo' }).textContent).toContain('High');
    expect(screen.getByRole('textbox', { name: 'Dep Combo High' })).toBeTruthy();
    expect(screen.queryByRole('textbox', { name: 'Dep Combo Low' })).toBeNull();
    expect(screen.queryByRole('textbox', { name: 'Dep Combo Inf' })).toBeNull();
  });

  it('round-56 #96: changing-getter combo SNAPSHOT — an options getter returning a DIFFERENT list per read: the picker renders its ONE snapshot (first read) and condition judgement sanitizes from that SAME snapshot (stored low displays Low + dep == low shows), never re-reading the mutated later spelling', async () => {
    let optionsReads = 0;
    const changingOptions = () => {
      optionsReads += 1;
      return optionsReads === 1
        ? [{ label: 'Low', value: 'low' }, { label: 'High', value: 'high' }]
        : [{ label: 'High', value: 'high' }];
    };
    const gateProp: Record<string, unknown> = {
      type: 'combo', text: 'Gate Combo', order: 0, value: 'low',
    };
    Object.defineProperty(gateProp, 'options', {
      configurable: true, enumerable: true,
      get: changingOptions,
    });
    const changingProject = {
      title: 'Changing Getter Combo',
      type: 'scene',
      file: 'scene.json',
      general: {
        properties: {
          gate_combo: gateProp,
          dep_combo_low: { type: 'textinput', text: 'Dep Combo Low', order: 1, condition: "gate_combo.value == 'low'" },
          dep_combo_high: { type: 'textinput', text: 'Dep Combo High', order: 2, condition: "gate_combo.value == 'high'" },
        },
      },
    } as unknown as ProjectJsonSchema;
    renderInspector({ gate_combo: 'low' }, changingProject);
    expect(optionsReads).toBeGreaterThanOrEqual(1); // the getter really was consulted
    // Display + condition both judge the FIRST-read snapshot: 'low' is a
    // ruling option there, so it displays AND shows its dependent. A
    // condition re-read (second spelling: only 'high') would sanitize
    // 'low' to the default... which is also 'low' — so the discriminating
    // pin is the PICKER: opening it must offer BOTH first-read options,
    // never just 'High' from a later re-read.
    expect(screen.getByRole('combobox', { name: 'Gate Combo' }).textContent).toContain('Low');
    expect(screen.getByRole('textbox', { name: 'Dep Combo Low' })).toBeTruthy();
    expect(screen.queryByRole('textbox', { name: 'Dep Combo High' })).toBeNull();
    await act(async () => { fireEvent.click(screen.getByRole('combobox', { name: 'Gate Combo' })); });
    expect(screen.getAllByRole('option').map((o) => o.textContent)).toEqual(['Low', 'High']);
  });
});
