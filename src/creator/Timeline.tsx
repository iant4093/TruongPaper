import { useLayoutEffect, useRef, useState, type PointerEvent, type KeyboardEvent } from 'react';
import {
  ChevronDown,
  ChevronUp,
  ClipboardPaste,
  Copy,
  Diamond,
  DiamondMinus,
  DiamondPlus,
  Pause,
  Play,
  SkipBack,
  SkipForward,
  Trash2,
  ZoomIn,
  ZoomOut,
} from 'lucide-react';
import { Dropdown } from '../components/Dropdown';
import {
  canKey,
  curveOf,
  setKey,
  tracksOf,
  tracks,
  snapTime,
  type Layer,
  type Project,
  type Track,
  type Key,
} from './model';
import { captureKeys, keyToken, placeKeys, refs, type KeyClip, type KeyRef } from './keyframes';
import { toast } from '../store/feedback';

interface Props {
  doc: Project;
  playing: boolean;
  time: number;
  layer?: Layer;
  change: (fn: (doc: Project) => Project, group?: string) => void;
  select: (id: string) => void;
  selection: KeyRef[];
  setSelection: React.Dispatch<React.SetStateAction<KeyRef[]>>;
  removeSelectedKeys: () => void;
  seek: (time: number) => void;
  toggle: () => void;
  toggleKey: (layer: Layer, track?: Track) => void;
  currentTrack?: Track;
  setTrack: (t?: Track) => void;
}
const clock = (ms: number) => (ms / 1000).toFixed(ms % 10 ? 3 : 2) + 's';
const names: Record<Track, string> = {
  position: 'Position',
  size: 'Size',
  rotation: 'Rotation',
  opacity: 'Opacity',
};
const LABEL = 126;
interface Drag {
  clip: KeyClip[];
  doc: Project;
  start: number;
  time: number;
  width: number;
  group: string;
  moved: boolean;
}
export function Timeline({
  doc,
  playing,
  time,
  layer,
  change,
  select,
  selection,
  setSelection,
  removeSelectedKeys,
  seek,
  toggle,
  toggleKey,
  currentTrack,
  setTrack,
}: Props) {
  const { duration } = doc;
  const [expanded, expand] = useState(false);
  const [zoom, setZoom] = useState(1);
  const [clipboard, setClipboard] = useState<KeyClip[]>([]);
  const [text, setText] = useState<string | null>(null);
  const drag = useRef<Drag | null>(null);
  const scroll = useRef<HTMLDivElement>(null);
  const rail = useRef<HTMLDivElement>(null);
  const focus = useRef<HTMLDivElement>(null);
  // Edits from the inspector, a layer switch or undo can remove keys
  // without going through this timeline. Never act on stale references.
  useLayoutEffect(() => {
    setSelection((prev) => {
      if (!prev.length) return prev;
      const next = prev.filter((r) => {
        const row = doc.layers.find((l) => l.id === r.id);
        const key = row?.keys.find((k) => k.time === r.time);
        return !!key && tracksOf(key).includes(r.track);
      });
      if (!next.some((r) => r.id === layer?.id)) return [];
      return next.length === prev.length ? prev : next;
    });
  }, [doc, layer?.id, setSelection]);
  const keys = layer?.keys ?? [];
  const animatedTracks = tracks.filter((track) =>
    keys.some((key) => tracksOf(key).includes(track)),
  );
  const autoKey = currentTrack ? animatedTracks.includes(currentTrack) : keys.length > 0;
  const targetTrack = currentTrack
    ? names[currentTrack]
    : animatedTracks.length === 1
      ? names[animatedTracks[0]]
      : animatedTracks.length === tracks.length
        ? 'Transform'
        : animatedTracks.length + ' tracks';
  const active = keys.find((k) => k.time === time);
  const k = currentTrack && active && !tracksOf(active).includes(currentTrack) ? undefined : active;
  const prev = keys.filter((k) => k.time < time).at(-1),
    next = keys.find((k) => k.time > time);
  const limit = !!layer && !canKey(layer, time);
  const disabled = !layer || layer.locked;
  const selected = new Set(selection.map(keyToken));
  const [message, setMessage] = useState('');
  const labels = expanded ? LABEL : 0;
  const commitTime = () => {
    if (text?.trim() && Number.isFinite(+text)) seek(Math.round(+text * 1000));
    setText(null);
  };
  useLayoutEffect(() => {
    const el = scroll.current;
    if (!el) return;
    const progress = (time / duration) * (el.scrollWidth - labels);
    if (progress < el.scrollLeft || progress > el.scrollLeft + el.clientWidth - labels - 1)
      el.scrollLeft = Math.max(0, progress - (el.clientWidth - labels) * 0.4);
  }, [duration, time, zoom, labels]);
  const copy = () => {
    const clip = captureKeys(doc, selection);
    if (clip.length) {
      setClipboard(clip);
      setMessage('Copied. Move the playhead to paste.');
    }
  };
  const erase = () => {
    removeSelectedKeys();
    setMessage('');
  };
  const paste = () => {
    if (!clipboard.length) return;
    const target = new Set(clipboard.map((k) => k.id)).size === 1 ? layer?.id : undefined;
    const result = placeKeys(
      doc,
      clipboard,
      time - Math.min(...clipboard.map((k) => k.time)),
      false,
      target,
    );
    if ('error' in result) {
      toast.error(result.error);
      return;
    }
    change(() => result.doc);
    setSelection(result.selection);
    setMessage('Pasted');
  };
  const keydown = (e: KeyboardEvent) => {
    if ((e.target as HTMLElement).closest('input')) return;
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'c') copy();
    else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'v') paste();
    else if (e.key === 'Delete' || e.key === 'Backspace') erase();
    else if (e.key === 'Escape') {
      setSelection([]);
      setMessage('');
      setTrack(undefined);
    } else return;
    e.stopPropagation();
    e.preventDefault();
  };
  const at = (e: PointerEvent) => {
    const b = rail.current!.getBoundingClientRect();
    return snapTime((duration * (e.clientX - b.left)) / b.width, duration);
  };
  const pick = (l: Layer, key: Key, track?: Track, multi = false) => {
    const hits = refs(l.id, key, track);
    const set = new Set(hits.map(keyToken));
    const rest = selection.filter((r) => !set.has(keyToken(r)));
    const chosen = multi
      ? hits.every((h) => selected.has(keyToken(h)))
        ? rest
        : [...rest, ...hits]
      : hits;
    if (l.id !== layer?.id) select(l.id);
    setSelection(chosen);
    setTrack(track);
    setMessage('');
    seek(key.time);
    return chosen;
  };
  const start = (e: PointerEvent<HTMLDivElement>) => {
    if (e.button !== 0) return;
    const node = e.target as HTMLElement;
    if (node.closest('.cr-track-label')) return;
    e.preventDefault();
    focus.current?.focus({ preventScroll: true });
    const row = node.closest<HTMLElement>('[data-lane]')?.dataset;
    const l = doc.layers.find((l) => l.id === row?.lane);
    const frame = node.closest<HTMLElement>('[data-frame]')?.dataset.frame;
    const key = l?.keys.find((k) => k.time === Number(frame));
    const track = row?.track as Track | undefined;
    if (l && key) {
      const multi = e.ctrlKey || e.metaKey || e.shiftKey;
      let chosen = selection;
      if (!multi && refs(l.id, key, track).every((r) => selected.has(keyToken(r)))) {
        seek(key.time);
        select(l.id);
        setTrack(track);
      } else chosen = pick(l, key, track, multi);
      if (multi || l.locked || chosen.some((r) => doc.layers.find((l) => l.id === r.id)?.locked))
        return;
      drag.current = {
        doc,
        clip: captureKeys(doc, chosen),
        start: e.clientX,
        time: key.time,
        width: rail.current!.getBoundingClientRect().width,
        group: 'drag:' + e.timeStamp,
        moved: false,
      };
    } else {
      if (l && l.id !== layer?.id) select(l.id);
      setSelection([]);
      setMessage('');
      setTrack(track);
      seek(at(e));
    }
    e.currentTarget.setPointerCapture(e.pointerId);
  };
  const move = (e: PointerEvent<HTMLDivElement>) => {
    if (!e.buttons || !e.currentTarget.hasPointerCapture(e.pointerId)) return;
    const g = drag.current;
    if (!g) {
      seek(at(e));
      return;
    }
    if (!g.moved && Math.abs(e.clientX - g.start) < 2) return;
    g.moved = true;
    const t = snapTime(g.time + ((e.clientX - g.start) * duration) / g.width, duration);
    const result = placeKeys(g.doc, g.clip, t - g.time, true);
    if ('error' in result) {
      setMessage(result.error);
      return;
    }
    setMessage('');
    change(() => result.doc, g.group);
    setSelection(result.selection);
    seek(t);
  };
  const playKeys = (e: KeyboardEvent) => {
    if (e.key === 'ArrowLeft' || e.key === 'ArrowRight')
      seek(time + (e.key === 'ArrowRight' ? 1 : -1) * (e.shiftKey ? 1000 : 100));
    else if (e.key === 'Home' || e.key === 'End') seek(e.key === 'Home' ? 0 : duration);
    else return;
    e.preventDefault();
    e.stopPropagation();
  };
  const row = (l?: Layer, track?: Track) => {
    const list = (l?.keys ?? []).filter((key) => !track || tracksOf(key).includes(track));
    const name = track ? names[track] : l?.name;
    const onKey = list.some((key) => key.time === time);
    return (
      <div
        className={'cr-lane' + (l === layer && track === currentTrack ? ' active' : '')}
        key={(l?.id ?? 'empty') + track}
        data-lane={l?.id}
        data-track={track}
      >
        {expanded && (
          <div className={'cr-track-label' + (track ? ' child' : '')}>
            <button
              onClick={() => {
                if (l) select(l.id);
                setTrack(track);
                setSelection([]);
              }}
              title={name}
            >
              {name ?? 'No layer'}
            </button>
            {l && (
              <button
                className="cr-icon"
                aria-label={(onKey ? 'Remove ' : 'Add ') + (track ? name : l.name) + ' key'}
                disabled={l.locked || !canKey(l, time)}
                title={
                  l.locked
                    ? 'Unlock this layer to animate it'
                    : !canKey(l, time)
                      ? 'This layer has 200 keys'
                      : (onKey ? 'Remove ' : 'Add ') + (track ? name : l.name) + ' key'
                }
                onClick={() => {
                  select(l.id);
                  setTrack(track);
                  toggleKey(l, track);
                }}
              >
                {onKey ? <DiamondMinus size={13} /> : <DiamondPlus size={13} />}
              </button>
            )}
          </div>
        )}
        <div className="cr-rail">
          {l &&
            list.map((key) => {
              const text = (track ? names[track] + ' ' : '') + 'Keyframe at ' + clock(key.time);
              const picked = refs(l.id, key, track).some((r) => selected.has(keyToken(r)));
              return (
                <button
                  key={key.time}
                  data-frame={key.time}
                  className={'cr-marker' + (picked ? ' picked' : '')}
                  aria-label={expanded ? l.name + ' ' + text : text}
                  title={text + ' · ' + curveOf(key, track ?? tracksOf(key)[0])}
                  style={{ left: 'clamp(9px, ' + (key.time / duration) * 100 + '%, 100% - 9px)' }}
                  aria-pressed={time === key.time}
                  onClick={(e) => {
                    if (e.detail === 0) pick(l, key, track, e.shiftKey || e.ctrlKey || e.metaKey);
                  }}
                >
                  <Diamond size={track ? 10 : 12} fill="currentColor" />
                </button>
              );
            })}
          <i style={{ left: (time / duration) * 100 + '%' }} />
        </div>
      </div>
    );
  };
  const activeKeys =
    selection.length && selection.some((r) => r.time === time && r.id === layer?.id)
      ? selection
      : layer && k
        ? refs(layer.id, k, currentTrack)
        : [];
  const ease = k
    ? currentTrack
      ? curveOf(k, currentTrack)
      : curveOf(k, tracksOf(k)[0])
    : 'smooth';
  return (
    <section
      className={'cr-timeline' + (expanded ? ' is-open' : '')}
      aria-label="Animation timeline"
      onKeyDown={keydown}
    >
      <div className="cr-transport">
        <button
          className="cr-icon"
          title={expanded ? 'Collapse timeline' : 'Expand timeline'}
          aria-label={expanded ? 'Collapse timeline' : 'Expand timeline'}
          onClick={() => {
            expand(!expanded);
            setTrack(undefined);
            setSelection([]);
          }}
        >
          {expanded ? <ChevronDown size={16} /> : <ChevronUp size={16} />}
        </button>
        <button
          className="cr-icon"
          aria-label="Previous keyframe"
          title="Previous keyframe or start"
          onClick={() => seek(prev?.time ?? 0)}
        >
          <SkipBack size={14} />
        </button>
        <button
          className="cr-icon cr-play"
          aria-label={playing ? 'Pause' : 'Play'}
          title="Play or pause (Space)"
          onClick={toggle}
        >
          {playing ? (
            <Pause size={14} fill="currentColor" />
          ) : (
            <Play size={14} fill="currentColor" />
          )}
        </button>
        <button
          className="cr-icon"
          aria-label="Next keyframe"
          title="Next keyframe or end"
          onClick={() => seek(next?.time ?? duration)}
        >
          <SkipForward size={14} />
        </button>
        <label className="cr-time">
          <input
            aria-label="Time in seconds"
            type="number"
            min={0}
            step={0.01}
            max={duration / 1000}
            value={text ?? Number((time / 1000).toFixed(3))}
            onFocus={(e) => {
              if (playing) seek(time);
              e.currentTarget.select();
            }}
            onChange={(e) => setText(e.target.value)}
            onBlur={commitTime}
            onKeyDown={(e) => {
              if (e.key === 'Enter' || ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 's')) {
                // Moving focus commits on blur and keeps paste/delete in the timeline.
                focus.current?.focus({ preventScroll: true });
                if (e.key === 'Enter') e.preventDefault();
              }
              if (e.key === 'Escape') {
                setText(null);
                e.preventDefault();
              }
            }}
          />
          s<span> / {clock(duration)}</span>
        </label>
        <button
          className="button cr-addkey"
          disabled={disabled || limit}
          aria-label={k ? 'Remove keyframe' : 'Add keyframe'}
          title={
            limit
              ? 'Keyframe limit reached'
              : disabled
                ? 'Select an unlocked layer'
                : 'Toggle keyframe (K)'
          }
          onClick={() => {
            if (layer) toggleKey(layer, currentTrack);
          }}
        >
          {k ? <DiamondMinus size={15} /> : <DiamondPlus size={15} />}
          <span>{k ? 'Remove keyframe' : 'Add keyframe'}</span>
        </button>
        <Dropdown
          label="Keyframe easing"
          value={ease}
          disabled={disabled || !k}
          options={[
            ['smooth', 'Smooth'],
            ['linear', 'Linear'],
            ['in', 'Ease in'],
            ['out', 'Ease out'],
            ['hold', 'Hold'],
          ]}
          onChange={(ease) =>
            change((p) => ({
              ...p,
              layers: p.layers.map((l) => {
                if (l.locked) return l;
                for (const item of activeKeys)
                  if (l.id === item.id && l.keys.some((k) => k.time === item.time))
                    l = setKey(l, item.time, { ease }, [item.track]);
                return l;
              }),
            }))
          }
        />
      </div>
      <div className="cr-key-tools">
        <span
          className={limit ? 'cr-limit' : autoKey && !layer?.locked ? 'cr-auto' : ''}
          title={
            autoKey
              ? 'Auto-key records edits to ' + animatedTracks.map((t) => names[t]).join(', ')
              : 'Add a key on a track to animate it.'
          }
        >
          {limit
            ? '200 keys · edit an existing key'
            : layer?.locked
              ? 'Layer locked'
              : autoKey
                ? 'Auto-key · ' + targetTrack
                : 'Add a key to animate' + (currentTrack ? ' ' + names[currentTrack] : '')}
        </span>
        <span className="cr-grow" />
        {expanded && (
          <>
            <button
              className="cr-icon"
              disabled={!selection.length}
              aria-label="Copy keys"
              title="Copy selected keys"
              onClick={copy}
            >
              <Copy size={13} />
            </button>
            <button
              className="cr-icon"
              disabled={!clipboard.length}
              aria-label="Paste keys"
              title="Paste at playhead"
              onClick={paste}
            >
              <ClipboardPaste size={13} />
            </button>
            <button
              className="cr-icon"
              disabled={!selection.length}
              aria-label="Delete keys"
              title="Delete selected keys"
              onClick={erase}
            >
              <Trash2 size={13} />
            </button>
            <span className="cr-divider" />
          </>
        )}
        <button
          className="cr-icon"
          aria-label="Zoom timeline out"
          disabled={zoom <= 1}
          onClick={() => setZoom(zoom / 2)}
        >
          <ZoomOut size={13} />
        </button>
        <button className="cr-scale" title="Fit timeline" onClick={() => setZoom(1)}>
          {zoom}×
        </button>
        <button
          className="cr-icon"
          aria-label="Zoom timeline in"
          disabled={zoom >= 64}
          onClick={() => setZoom(zoom * 2)}
        >
          <ZoomIn size={13} />
        </button>
      </div>
      {message && (
        <div className="cr-key-message" role="status">
          {message}
        </div>
      )}
      <div className="cr-time-scroll" ref={scroll}>
        <div
          className="cr-track"
          ref={focus}
          tabIndex={-1}
          style={{ width: 'calc(' + labels + 'px + (100% - ' + labels + 'px) * ' + zoom + ')' }}
          onPointerDown={start}
          onPointerMove={move}
          onLostPointerCapture={() => {
            drag.current = null;
          }}
        >
          <div className="cr-ruler" ref={rail} style={{ marginLeft: labels }}>
            <div
              className="cr-seek"
              role="slider"
              aria-label="Playhead"
              tabIndex={0}
              aria-valuemin={0}
              aria-valuemax={duration}
              aria-valuenow={time}
              aria-valuetext={clock(time)}
              onKeyDown={playKeys}
            />
            {Array.from({ length: 5 * zoom + 1 }, (_, i) => (
              <span key={i}>{+((duration * i) / (5000 * zoom)).toFixed(3)}s</span>
            ))}
          </div>
          {(!expanded || layer || doc.layers.length === 0) && row(layer)}
          {expanded && layer && tracks.map((t) => row(layer, t))}
          {expanded &&
            doc.layers
              .slice()
              .reverse()
              .filter((l) => l !== layer)
              .map((l) => row(l))}
        </div>
      </div>
    </section>
  );
}
