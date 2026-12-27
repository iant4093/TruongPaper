import { useId, useMemo, useState, type ReactNode } from 'react';
import { Lock, Maximize, Monitor, Settings2, SlidersHorizontal, Sparkles } from 'lucide-react';
import { ColorPicker } from '../components/ColorPicker';
import { Dropdown } from '../components/Dropdown';
import {
  clamp,
  layerOf,
  canKey,
  canEditTracks,
  dimensions,
  fonts,
  resize,
  retime,
  type Control,
  type Layer,
  type Project,
} from './model';
import { fontPixels, poseAt } from './runtime';
import { Alignment, Section, Reset, EffectSamples } from './Tools';
import type { Arrange } from './arrange';
import type { Meter } from './audio';

export type Pane = 'layer' | 'effects' | 'controls';

export function NumberField({
  label,
  value,
  min = -32768,
  max = 32768,
  step = 1,
  onChange,
  unit,
  commitOnBlur = false,
  reset,
}: {
  label: string;
  value: number;
  min?: number;
  max?: number;
  step?: number;
  onChange: (n: number) => void;
  unit?: string;
  commitOnBlur?: boolean;
  reset?: number;
}) {
  const [draft, setDraft] = useState<string | null>(null);
  const fieldId = useId();
  return (
    <div className={'cr-num' + (reset !== undefined ? ' resettable' : '')}>
      <label htmlFor={fieldId}>{label}</label>
      <input
        id={fieldId}
        aria-label={label}
        type="number"
        min={min}
        max={max}
        step={step}
        value={draft ?? Number(value.toFixed(2))}
        onChange={(e) => {
          setDraft(e.target.value);
          const n = e.target.valueAsNumber;
          if (!commitOnBlur && Number.isFinite(n) && n >= min && n <= max) onChange(n);
        }}
        onKeyDown={(e) => {
          if (e.key === 'Enter') e.currentTarget.blur();
        }}
        onFocus={(e) => e.currentTarget.select()}
        onBlur={(e) => {
          const n = e.target.valueAsNumber;
          if (
            Number.isFinite(n) &&
            draft !== null &&
            (commitOnBlur || n > max || n < min) &&
            clamp(n, min, max) !== value
          )
            onChange(clamp(n, min, max));
          setDraft(null);
        }}
      />
      {unit && <span>{unit}</span>}
      {reset !== undefined && (
        <Reset
          label={label}
          disabled={Math.abs(value - reset) < 0.001}
          reset={() => onChange(reset)}
        />
      )}
    </div>
  );
}

function Slider({
  label,
  value,
  onChange,
  min = 0,
  max = 100,
  step = 1,
  reset = 0,
}: {
  label: string;
  value: number;
  onChange: (value: number) => void;
  min?: number;
  max?: number;
  step?: number;
  reset?: number;
}) {
  return (
    <div className="cr-slider">
      <span>{label}</span>
      <input
        type="range"
        aria-label={label}
        min={min}
        max={max}
        step={step}
        value={value}
        onChange={(e) => onChange(+e.target.value)}
      />
      <NumberField
        label={label + ' value'}
        min={min}
        max={max}
        step={step}
        value={value}
        onChange={onChange}
      />
      <Reset label={label} disabled={value === reset} reset={() => onChange(reset)} />
    </div>
  );
}
function Field({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="cr-field">
      <span>{label}</span>
      {children}
    </div>
  );
}
export function CanvasSettings({
  doc,
  change,
}: {
  doc: Project;
  change: (fn: (p: Project) => Project, group?: string) => void;
}) {
  const size = dimensions.find(([, w, h]) => doc.width === w && doc.height === h);
  const setSize = (w: number, h: number) =>
    change((p) => resize(p, Math.round(w), Math.round(h)), 'canvas:size');
  return (
    <div className="cr-controls">
      <h4>
        <Monitor size={15} />
        Canvas
      </h4>
      <Section title="Dimensions">
        <Field label="Size">
          <Dropdown
            label="Canvas size"
            value={size?.[0] ?? ''}
            placeholder="Custom"
            options={dimensions.map(([name]) => [name, name])}
            onChange={(name) => {
              const option = dimensions.find(([id]) => id === name);
              if (option) setSize(option[1], option[2]);
            }}
          />
        </Field>
        <div className="cr-pair">
          <NumberField
            label="Width"
            commitOnBlur
            min={64}
            max={8192}
            value={doc.width}
            onChange={(n) => setSize(n, doc.height)}
          />
          <NumberField
            label="Height"
            commitOnBlur
            min={64}
            max={8192}
            value={doc.height}
            onChange={(n) => setSize(doc.width, n)}
          />
        </div>
        <ColorPicker
          label="Background"
          value={doc.background}
          onChange={(background) => change((p) => ({ ...p, background }))}
        />
      </Section>
      <Section title="Playback">
        <NumberField
          label="Duration"
          commitOnBlur
          min={1}
          max={600}
          step={0.1}
          value={doc.duration / 1000}
          unit="sec"
          onChange={(s) => change((p) => retime(p, Math.round(s * 1000)), 'canvas:duration')}
        />
        <Field label="Frame rate">
          <Dropdown
            label="Frame rate"
            value={doc.fps}
            options={[15, 24, 30, 60].map((f) => [f, f + ' fps'])}
            onChange={(fps) => change((p) => ({ ...p, fps }))}
          />
        </Field>
        <small>Changing the duration stretches the keyframes to fit the loop.</small>
      </Section>
      <h4>Quick start</h4>
      <ol>
        <li>Add a layer and drag it on the canvas.</li>
        <li>Set a keyframe, move the playhead, then change the layer’s position or size.</li>
        <li>Press Space to play the loop.</li>
      </ol>
    </div>
  );
}

interface Props {
  doc: Project;
  layer: Layer;
  time: number;
  pane: Pane;
  setPane: (name: Pane) => void;
  change: (patch: Partial<Layer>, group?: string) => void;
  demo: boolean;
  toggleDemo: () => void;
  replaceMedia: () => void;
  align: (mode: Arrange) => void;
  liveAudio: boolean;
  toggleAudio: () => void;
  meter: Meter;
}

const panes = [
  ['layer', 'Layer', Settings2],
  ['effects', 'Effects', Sparkles],
  ['controls', 'Controls', SlidersHorizontal],
] as const;
const fields = [
  ['x', 'X'],
  ['y', 'Y'],
  ['width', 'Width'],
  ['height', 'Height'],
] as const;
export function Inspector({
  doc,
  layer: l,
  time,
  pane,
  setPane,
  change,
  demo,
  toggleDemo,
  replaceMedia,
  align,
  meter,
  liveAudio,
  toggleAudio,
}: Props) {
  const pose = poseAt(l, time);
  const positionLocked = !canEditTracks(l, time, 'position');
  const sizeLocked = !canEditTracks(l, time, 'size');
  const rotationLocked = !canEditTracks(l, time, 'rotation');
  const { width, height } = doc;
  const defaults = useMemo(() => layerOf(l.kind, { width, height }), [l.kind, width, height]);
  const media = l.kind === 'video' || l.kind === 'image';
  const controls: Control[] = ['visible', 'opacity'];
  if (!media) controls.push('color');
  if (l.kind === 'text') controls.push('text');
  const set = <K extends keyof Layer>(key: K, value: Layer[K]) =>
    change({ [key]: value }, l.id + ':' + key);
  const tab =
    pane === 'layer' ? (
      <>
        <input
          className="cr-input"
          aria-label="Layer name"
          value={l.name}
          maxLength={80}
          onChange={(e) => set('name', e.target.value)}
          onBlur={() => {
            if (!l.name.trim()) set('name', l.kind);
          }}
        />
        <Section title="Appearance">
          {l.kind === 'text' && (
            <>
              <textarea
                className="cr-input"
                id="creator-text"
                aria-label="Text content"
                rows={2}
                maxLength={2048}
                value={l.text}
                onChange={(e) => set('text', e.target.value)}
              />
              <Field label="Font">
                <Dropdown
                  label="Font"
                  value={l.font}
                  options={fonts.map((f) => [f, f])}
                  onChange={(v) => set('font', v)}
                />
              </Field>
              <div className="cr-pair">
                <NumberField
                  label="Size"
                  min={1}
                  max={2000}
                  reset={defaults.fontSize}
                  value={fontPixels(l.fontSize)}
                  onChange={(v) => set('fontSize', v)}
                />
                <button
                  className="button"
                  aria-pressed={l.bold}
                  onClick={() => set('bold', !l.bold)}
                >
                  <strong>Bold</strong>
                </button>
              </div>
              <Field label="Alignment">
                <Dropdown
                  label="Alignment"
                  value={l.align}
                  options={[
                    ['left', 'Left'],
                    ['center', 'Center'],
                    ['right', 'Right'],
                  ]}
                  onChange={(v) => set('align', v)}
                />
              </Field>
            </>
          )}
          {l.kind === 'shape' && (
            <>
              <Field label="Shape">
                <Dropdown
                  label="Shape"
                  value={l.shape}
                  onChange={(v) => set('shape', v)}
                  options={[
                    ['rectangle', 'Rectangle'],
                    ['ellipse', 'Ellipse'],
                    ['triangle', 'Triangle'],
                    ['ridge', 'Mountain ridge'],
                  ]}
                />
              </Field>
              {l.shape === 'rectangle' && (
                <Slider
                  label="Corners"
                  value={l.radius}
                  onChange={(v) => set('radius', v)}
                  max={Math.max(1, Math.round(Math.min(pose.width, pose.height) / 2))}
                />
              )}
            </>
          )}
          {l.kind === 'particles' && (
            <>
              <Field label="Style">
                <Dropdown
                  label="Particle style"
                  value={l.weather}
                  options={[
                    ['dust', 'Dust'],
                    ['rain', 'Rain'],
                    ['snow', 'Snow'],
                    ['fog', 'Fog'],
                    ['sparks', 'Sparks'],
                  ]}
                  onChange={(v) => change({ weather: v, count: v === 'fog' ? 20 : 110 })}
                />
              </Field>
              <Slider
                label="Density"
                reset={l.weather === 'fog' ? 20 : 110}
                min={1}
                max={l.weather === 'fog' ? 48 : 800}
                value={l.count}
                onChange={(v) => set('count', v)}
              />
              <Slider
                label="Speed"
                reset={1}
                min={0.1}
                max={4}
                step={0.1}
                value={l.speed}
                onChange={(v) => set('speed', v)}
              />
            </>
          )}
          {media ? (
            <>
              <button className="button" onClick={replaceMedia}>
                Replace {l.kind}…
              </button>
              <Field label="Fit">
                <Dropdown
                  label="Media fit"
                  value={l.fit}
                  options={[
                    ['cover', 'Cover'],
                    ['contain', 'Contain'],
                    ['stretch', 'Stretch'],
                  ]}
                  onChange={(v) => set('fit', v)}
                />
              </Field>
              {l.kind === 'video' && <small>Videos loop without sound.</small>}
            </>
          ) : (
            <ColorPicker label="Color" value={l.color} onChange={(v) => set('color', v)} />
          )}
          {l.kind === 'shape' && (
            <>
              <label className="cr-check">
                <input
                  type="checkbox"
                  checked={!!l.gradient}
                  onChange={(e) => set('gradient', e.target.checked ? '#303060' : '')}
                />{' '}
                Gradient fill
              </label>
              {l.gradient && (
                <>
                  <ColorPicker
                    label="End color"
                    value={l.gradient}
                    onChange={(v) => set('gradient', v)}
                  />
                  <Slider
                    label="Angle"
                    reset={90}
                    max={360}
                    value={l.angle}
                    onChange={(v) => set('angle', v)}
                  />
                </>
              )}
            </>
          )}
        </Section>
        <Section title="Transform">
          {!canKey(l, time) && (
            <small role="alert">
              All 200 keys are in use. Select an existing key or remove one to edit an animated
              track.
            </small>
          )}
          <div className="cr-transform">
            <fieldset className="cr-row" disabled={positionLocked}>
              <Alignment count={1} align={align} />
              <button
                className="cr-icon"
                aria-label="Fill canvas"
                disabled={sizeLocked || rotationLocked}
                title="Fill canvas"
                onClick={() =>
                  change({
                    x: doc.width / 2,
                    y: doc.height / 2,
                    width: doc.width,
                    height: doc.height,
                    rotation: 0,
                  })
                }
              >
                <Maximize size={14} />
              </button>
            </fieldset>
            <div className="cr-pair">
              {fields.map(([field, label]) => (
                <fieldset
                  key={field}
                  disabled={field === 'x' || field === 'y' ? positionLocked : sizeLocked}
                >
                  <NumberField
                    label={label}
                    min={field === 'x' || field === 'y' ? -32768 : 1}
                    reset={defaults[field]}
                    value={pose[field]}
                    onChange={(v) => set(field, v)}
                  />
                </fieldset>
              ))}
            </div>
            <fieldset disabled={rotationLocked}>
              <NumberField
                label="Rotation"
                unit="°"
                reset={0}
                value={pose.rotation}
                onChange={(v) => set('rotation', v)}
              />
            </fieldset>
            <fieldset disabled={!canEditTracks(l, time, 'opacity')}>
              <Slider
                label="Opacity"
                reset={100}
                value={pose.opacity}
                onChange={(v) => set('opacity', v)}
              />
            </fieldset>
          </div>
          <Field label="Blend">
            <Dropdown
              label="Blend mode"
              value={l.blend}
              options={[
                ['source-over', 'Normal'],
                ['screen', 'Screen'],
                ['multiply', 'Multiply'],
                ['overlay', 'Overlay'],
                ['lighter', 'Add'],
              ]}
              onChange={(v) => set('blend', v)}
            />
          </Field>
          {l.keys.length > 0 && <small>Animated properties record a key at the playhead.</small>}
        </Section>
      </>
    ) : pane === 'effects' ? (
      <>
        <Section title="Light and motion">
          <EffectSamples change={change} />
          <Slider label="Bloom" value={l.bloom} onChange={(v) => set('bloom', v)} />
          <Slider label="Lighting" value={l.light} onChange={(v) => set('light', v)} />
          <Slider label="Water" value={l.water} onChange={(v) => set('water', v)} />
        </Section>
        <Section title="Mouse parallax">
          <Slider
            label="Depth"
            min={-250}
            max={250}
            value={l.depth}
            onChange={(v) => set('depth', v)}
          />
          <small>Move the pointer during playback. Negative values reverse direction.</small>
        </Section>
        <Section title="Audio response">
          <Field label="Frequency">
            <Dropdown
              label="Frequency"
              value={l.band}
              options={[
                ['bass', 'Bass'],
                ['mid', 'Midrange'],
                ['treble', 'Treble'],
              ]}
              onChange={(v) => set('band', v)}
            />
          </Field>
          <Slider label="Strength" value={l.audio} onChange={(v) => set('audio', v)} />
          <button
            className="button"
            disabled={!l.audio && !demo}
            aria-pressed={demo}
            onClick={toggleDemo}
          >
            {demo ? 'Stop test pulse' : 'Test with a pulse'}
          </button>
          <button className="button" aria-pressed={liveAudio} onClick={toggleAudio}>
            {liveAudio ? 'Stop live audio' : 'Monitor system audio'}
          </button>
          {liveAudio && (
            <div className="cr-meter">
              {(['bass', 'mid', 'treble'] as const).map((band) => (
                <div key={band}>
                  <span>{band}</span>
                  <meter
                    aria-label={band + ' level'}
                    min={0}
                    max={1}
                    value={meter.bands?.[band] ?? 0}
                  />
                </div>
              ))}
              <small role="status">
                {meter.status === 'unavailable'
                  ? 'No loopback device. Check your audio output or try the test pulse.'
                  : meter.status === 'starting'
                    ? 'Connecting to system sound…'
                    : 'Listening to system output'}
              </small>
            </div>
          )}
          <small>On the desktop, the layer grows and glows with system audio.</small>
        </Section>
        <button
          className="button"
          onClick={() => change({ bloom: 0, light: 0, water: 0, audio: 0, depth: 0 })}
        >
          Reset effects
        </button>
      </>
    ) : (
      <>
        <Section title="Wallpaper settings">
          <small>
            Choose what people can adjust for this layer in the Library without opening Creator.
          </small>
          {controls.map((key) => (
            <label className="cr-check" key={key}>
              <input
                type="checkbox"
                checked={l.controls.includes(key)}
                onChange={(e) =>
                  change({
                    controls: e.target.checked
                      ? [...l.controls, key]
                      : l.controls.filter((k) => k !== key),
                  })
                }
              />
              {
                { visible: 'Show layer', opacity: 'Opacity', color: 'Color', text: 'Text content' }[
                  key
                ]
              }
            </label>
          ))}
          <small>Saved Library settings override the defaults on your desktop.</small>
        </Section>
      </>
    );
  return (
    <>
      <div className="cr-tabs">
        {panes.map(([id, label, Icon]) => (
          <button key={id} aria-pressed={pane === id} onClick={() => setPane(id)}>
            <Icon size={13} />
            {label}
          </button>
        ))}
      </div>
      <div key={pane} className="cr-controls">
        {l.locked ? (
          <>
            <h4>
              <Lock size={14} />
              {l.name}
            </h4>
            <small>Unlock this layer to edit it.</small>
            <button className="button" onClick={() => change({ locked: false })}>
              Unlock layer
            </button>
          </>
        ) : (
          tab
        )}
      </div>
    </>
  );
}
