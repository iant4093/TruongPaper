import { useEffect, useRef, type ReactNode } from 'react';
import {
  AlignStartVertical,
  AlignCenterVertical,
  AlignEndVertical,
  AlignStartHorizontal,
  AlignCenterHorizontal,
  AlignEndHorizontal,
  AlignHorizontalSpaceBetween,
  AlignVerticalSpaceBetween,
  ChevronDown,
  RotateCcw,
} from 'lucide-react';
import { blank, layerOf, type Layer } from './model';
import { createPainter } from './runtime';
import type { Arrange } from './arrange';

export function Section({ title, children }: { title: string; children: ReactNode }) {
  return (
    <details open className="cr-section">
      <summary>
        <ChevronDown size={13} />
        {title}
      </summary>
      <div>{children}</div>
    </details>
  );
}
export function Reset({
  label,
  disabled,
  reset,
}: {
  label: string;
  disabled: boolean;
  reset: () => void;
}) {
  return (
    <button
      type="button"
      className="cr-icon cr-reset"
      title={'Reset ' + label}
      aria-label={'Reset ' + label}
      disabled={disabled}
      onClick={reset}
    >
      <RotateCcw size={12} />
    </button>
  );
}
const alignments = [
  ['left', 'Align left', AlignStartVertical],
  ['center-x', 'Center horizontally', AlignCenterVertical],
  ['right', 'Align right', AlignEndVertical],
  ['top', 'Align top', AlignStartHorizontal],
  ['center-y', 'Center vertically', AlignCenterHorizontal],
  ['bottom', 'Align bottom', AlignEndHorizontal],
  ['space-x', 'Distribute horizontally', AlignHorizontalSpaceBetween],
  ['space-y', 'Distribute vertically', AlignVerticalSpaceBetween],
] as const;
export function Alignment({ count, align }: { count: number; align: (mode: Arrange) => void }) {
  return (
    <div
      className="cr-alignment"
      role="group"
      aria-label={count === 1 ? 'Align to canvas' : 'Align selection'}
    >
      {alignments.map(([mode, title, Icon], i) => {
        if (i >= 6 && count < 3) return null;
        return (
          <button
            key={mode}
            className="cr-icon"
            title={title}
            aria-label={title}
            onClick={() => align(mode)}
          >
            <Icon size={15} />
          </button>
        );
      })}
    </div>
  );
}

const samples = [
  ['Bloom', { bloom: 65 }],
  ['Light', { light: 90 }],
  ['Water', { water: 85 }],
] as const;
function Sample({ patch }: { patch: Partial<Layer> }) {
  const ref = useRef<HTMLCanvasElement>(null);
  useEffect(() => {
    const p = blank();
    p.width = 180;
    p.height = 112;
    p.background = '#101538';
    const painter = createPainter(ref.current!);
    p.layers = [
      layerOf('shape', p, {
        width: 180,
        height: 112,
        color: '#252452',
        gradient: '#765d8a',
        angle: 90,
      }),
      layerOf('shape', p, {
        shape: 'ellipse',
        x: 84,
        y: 51,
        width: 70,
        height: 70,
        color: '#ffc594',
        ...patch,
      }),
      layerOf('shape', p, {
        shape: 'ridge',
        x: 90,
        y: 99,
        width: 192,
        height: 92,
        color: '#232349',
        ...patch,
        bloom: 0,
      }),
    ];
    painter.draw(p, 1500);
    return () => painter.dispose();
  }, [patch]);
  return <canvas ref={ref} width={180} height={112} aria-hidden="true" />;
}
export function EffectSamples({ change }: { change: (patch: Partial<Layer>) => void }) {
  return (
    <div className="cr-samples">
      {samples.map(([title, patch]) => (
        <button
          key={title}
          title={'Apply ' + title + ' sample'}
          aria-label={'Apply ' + title + ' sample'}
          onClick={() => change(patch)}
        >
          <Sample patch={patch} />
          <span>{title}</span>
        </button>
      ))}
    </div>
  );
}
