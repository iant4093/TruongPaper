import { useEffect } from 'react';
import { X } from 'lucide-react';
import type { Layer } from './model';

interface Props {
  layer?: Layer;
  time: number;
  playing: boolean;
  addText: () => void;
  focusText: () => void;
  keyAtStart: () => void;
  seek: (at: number) => void;
  move: () => void;
  play: () => void;
  preview: () => void;
  close: () => void;
}

// The lesson watches the real canvas, so using the normal controls (including
// undo) works just as well as following the suggested buttons.
export function Tour({
  layer,
  time,
  playing,
  addText,
  focusText,
  keyAtStart,
  seek,
  move,
  play,
  preview,
  close,
}: Props) {
  const first = layer?.keys[0];
  const moved = first && layer?.keys.some((k) => k.x !== first.x || k.y !== first.y);
  const steps = [
    ['Start with a text layer.', 'Add text', addText, '[aria-label="Add text"]'],
    ['Replace “Your text” in the inspector.', 'Edit text', focusText, '#creator-text'],
    ['Set the starting position with a keyframe.', 'Add first key', keyAtStart, '.cr-addkey'],
    ['Move the playhead forward to create motion.', 'Go to 2s', () => seek(2000), '.cr-time'],
    [
      'Drag the text across the canvas. Auto-key records the new position.',
      'Move right',
      move,
      '.cr-outline',
    ],
    ['Play to watch the text move between your keys.', 'Play motion', play, '.cr-play'],
    [
      'Preview the result on your target display. Your project saves automatically.',
      'Preview result',
      preview,
      '[aria-label="Preview"]',
    ],
  ] as const;
  const step =
    !layer || layer.kind !== 'text' || layer.locked
      ? 0
      : !layer.text.trim() || layer.text === 'Your text'
        ? 1
        : !first || first.time !== 0
          ? 2
          : !moved
            ? !time || playing
              ? 3
              : 4
            : playing
              ? 6
              : 5;
  const [description, action, run, selector] = steps[step];
  useEffect(() => {
    const el = document.querySelector('.cr-editor ' + selector);
    el?.classList.add('cr-coach');
    return () => el?.classList.remove('cr-coach');
  }, [selector, layer?.id]);
  return (
    <div className="cr-tour">
      <strong>
        First animation · {step + 1}/{steps.length}
      </strong>
      <span aria-live="polite">{description}</span>
      <button className="button" onClick={run}>
        {action}
      </button>
      <button className="cr-icon" onClick={close} title="Exit tour" aria-label="Exit tour">
        <X size={14} />
      </button>
    </div>
  );
}
