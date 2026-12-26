import { useRef, type PointerEvent } from 'react';
import {
  Diamond,
  DiamondMinus,
  DiamondPlus,
  Pause,
  Play,
  SkipBack,
  SkipForward,
} from 'lucide-react';
import { Dropdown } from '../components/Dropdown';
import { MAX_KEYS, moveKey, setKey, removeKey, snapTime, type Layer } from './model';

interface Props {
  duration: number;
  playing: boolean;
  time: number;
  layer: Layer | undefined;
  change: (next: Layer, group?: string) => void;
  seek: (time: number) => void;
  toggle: () => void;
}

const clock = (ms: number) => (ms / 1000).toFixed(2) + 's';
export function Timeline({ duration, playing, time, layer, change, seek, toggle }: Props) {
  const ref = useRef<HTMLDivElement>(null);
  const drag = useRef<{ from: number; group: string } | null>(null);
  const k = layer?.keys.find((k) => k.time === time);
  const next = layer?.keys.find((k) => k.time > time);
  const prev = layer?.keys.filter((k) => k.time < time).at(-1);
  const disabled = !layer || layer.locked;
  const jump = (e: PointerEvent) => {
    const bounds = ref.current!.getBoundingClientRect();
    const t = snapTime((duration * (e.clientX - bounds.left)) / bounds.width, duration);
    if (drag.current && layer) {
      if (layer.keys.some((frame) => frame.time === t && t !== drag.current?.from)) return;
      const moved = moveKey(layer, drag.current.from, t);
      if (moved !== layer) {
        change(moved, drag.current.group);
        drag.current.from = t;
      }
    }
    seek(t);
  };
  const toggleKey = () => {
    if (layer && !disabled) {
      seek(time);
      change(k ? removeKey(layer, time) : setKey(layer, time));
    }
  };
  const limit = !!layer && layer.keys.length >= MAX_KEYS && !k;
  return (
    <section className="cr-timeline" aria-label="Animation timeline">
      <div className="cr-transport">
        <button
          className="cr-icon"
          aria-label="Previous keyframe"
          title="Previous keyframe or start"
          onClick={() => seek(prev?.time ?? 0)}
        >
          <SkipBack size={15} />
        </button>
        <button
          className="cr-icon cr-play"
          aria-label={playing ? 'Pause' : 'Play'}
          title="Play or pause (Space)"
          onClick={toggle}
        >
          {playing ? (
            <Pause size={16} fill="currentColor" />
          ) : (
            <Play size={16} fill="currentColor" />
          )}
        </button>
        <button
          className="cr-icon"
          aria-label="Next keyframe"
          title="Next keyframe or end"
          onClick={() => seek(next?.time ?? duration)}
        >
          <SkipForward size={15} />
        </button>
        <span className="cr-time">
          {clock(time)} <span>/ {clock(duration)}</span>
        </span>
        <button
          className="button cr-addkey"
          disabled={disabled || limit}
          onClick={toggleKey}
          title={
            limit
              ? 'Keyframe limit reached'
              : disabled
                ? 'Select an unlocked layer'
                : 'Toggle keyframe (K)'
          }
        >
          {k ? <DiamondMinus size={15} /> : <DiamondPlus size={15} />}
          {k ? 'Remove keyframe' : 'Add keyframe'}
        </button>
        <Dropdown
          label="Keyframe easing"
          value={k?.ease ?? 'smooth'}
          disabled={disabled || !k}
          options={[
            ['smooth', 'Smooth'],
            ['linear', 'Linear'],
            ['in', 'Ease in'],
            ['out', 'Ease out'],
            ['hold', 'Hold'],
          ]}
          onChange={(ease) => {
            if (layer) change(setKey(layer, time, { ease }));
          }}
        />
      </div>
      <div
        className="cr-track"
        ref={ref}
        onPointerDown={(e) => {
          if (e.button !== 0) return;
          e.preventDefault();
          e.currentTarget.setPointerCapture(e.pointerId);
          const key = (e.target as HTMLElement).closest<HTMLElement>('[data-frame]')?.dataset.frame;
          if (key !== undefined) {
            if (!disabled) drag.current = { from: Number(key), group: 'drag:' + e.timeStamp };
            seek(Number(key));
          } else jump(e);
        }}
        onPointerMove={(e) => {
          if (e.currentTarget.hasPointerCapture(e.pointerId) && e.buttons) jump(e);
        }}
        onLostPointerCapture={() => {
          drag.current = null;
        }}
      >
        <div className="cr-ruler">
          {Array.from({ length: 6 }, (_, i) => (
            <span key={i}>{+((duration * i) / 5000).toFixed(2)}s</span>
          ))}
        </div>
        <div className="cr-rail">
          <div
            className="cr-seek"
            role="slider"
            aria-label="Playhead"
            tabIndex={0}
            aria-valuemin={0}
            aria-valuemax={duration}
            aria-valuenow={time}
            aria-valuetext={clock(time)}
            onKeyDown={(e) => {
              if (e.key === 'ArrowRight' || e.key === 'ArrowLeft') {
                e.preventDefault();
                e.stopPropagation();
                seek(time + (e.key === 'ArrowRight' ? 1 : -1) * (e.shiftKey ? 1000 : 100));
              } else if (e.key === 'Home' || e.key === 'End') {
                e.preventDefault();
                seek(e.key === 'Home' ? 0 : duration);
              }
            }}
          />
          {layer?.keys.map((key) => (
            <button
              key={key.time}
              data-frame={key.time}
              className="cr-marker"
              aria-label={'Keyframe at ' + clock(key.time)}
              title={clock(key.time) + ' · ' + key.ease}
              style={{ left: (key.time / duration) * 100 + '%' }}
              aria-pressed={key === k}
              onClick={() => seek(key.time)}
            >
              <Diamond size={13} fill="currentColor" />
            </button>
          ))}
          <i style={{ left: (time / duration) * 100 + '%' }} />
        </div>
      </div>
    </section>
  );
}
