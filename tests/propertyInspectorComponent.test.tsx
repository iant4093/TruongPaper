// @vitest-environment jsdom
// tests/propertyInspectorComponent.test.tsx — dynamic project.json controls
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';

const invokeMock = vi.fn(async (_cmd: string, _args?: unknown): Promise<unknown> => null);
const dialogOpenMock = vi.fn(async (_opts: unknown): Promise<string | null> => '/Users/ian/Pictures/logo.png');
vi.mock('@tauri-apps/api/core', () => ({ invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args) }));
vi.mock('@tauri-apps/plugin-dialog', () => ({ open: (opts: unknown) => dialogOpenMock(opts) }));

import {
  PropertyInspector,
  evaluatePropertyCondition,
  hexToWeColor,
  weColorToHex,
} from '../src/components/PropertyInspector';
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
      caption: { type: 'text', text: 'Caption', order: 6, value: 'hi', condition: 'mode.value == 2' },
    },
  },
};

beforeEach(() => invokeMock.mockClear());
afterEach(cleanup);

function renderInspector(values: Record<string, string | number | boolean>, usedProject: ProjectJsonSchema = project) {
  const onPropertyChange = vi.fn();
  const onAdjustmentChange = vi.fn();
  const { container, unmount } = render(
    <PropertyInspector
      wallpaperId="workshop:1"
      project={usedProject}
      values={values}
      adjustments={adjustments}
      onPropertyChange={onPropertyChange}
      onAdjustmentChange={onAdjustmentChange}
    />
  );
  return { onPropertyChange, onAdjustmentChange, container, unmount };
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
    expect(dialogOpenMock).toHaveBeenCalledWith({ directory: false, multiple: false });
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
