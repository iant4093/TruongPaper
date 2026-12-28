// The playlist form, shared by the Playlists page and the details dialog.
import React, { useCallback, useMemo, useRef } from 'react';
import { Check } from 'lucide-react';
import {
  canPlayWallpaper,
  ROTATION_INTERVALS,
  TRANSITION_LABEL,
  wallpaperTypeLabel,
  wallpaperPreviewSrc,
} from '../lib/paperFormat';
import { useAppStore } from '../store/useAppStore';
import { toast } from '../store/feedback';
import type { Playlist, TransitionType, WallpaperItem } from '../types/ipc';
import { Dropdown } from './Dropdown';
import { VirtualGrid } from './VirtualGrid';
import { SegmentedControl } from './ui';
import { Thumb } from './Thumb';

/** "Same as photos" uses the Photography transition. */
type TransitionChoice = 'photos' | TransitionType;
export const TRANSITION_LENGTHS: ReadonlyArray<readonly [number, string]> = [
  [0.5, '0.5 s'],
  [1, '1 s'],
  [1.5, '1.5 s'],
  [2, '2 s'],
  [3, '3 s'],
];

const canPick = (item?: WallpaperItem) => !!item && item.type !== 'photo' && canPlayWallpaper(item);

export const PlaylistEditor: React.FC<{
  value: Playlist;
  onChange: (next: Playlist) => void;
  /** Narrow layout for the details drawer. */
  compact?: boolean;
}> = ({ value: draft, onChange, compact }) => {
  const wallpapers = useAppStore((s) => s.wallpapers);
  const approveApplication = useAppStore((s) => s.approveApplication);
  const photoSeconds = useAppStore((s) => s.settings?.transitionDurationSeconds ?? 1.2);
  const workshopItems = useMemo(() => wallpapers.filter(canPick), [wallpapers]);
  const byId = useMemo(
    () => new Map(wallpapers.map((item) => [item.wallpaperId, item])),
    [wallpapers],
  );
  const chosen = new Set(
    draft.items.flatMap((i) => (i.kind === 'workshop' ? [i.wallpaperId] : [])),
  );
  const unavailable = [...chosen].filter((id) => !canPick(byId.get(id)));
  const photoDraws = draft.items.filter((i) => i.kind === 'photo_api_draw').length;
  const transition: TransitionChoice = draft.transition?.type ?? 'photos';
  // The newest draft for the stable toggle below (and for an add that waited on a question).
  const latest = useRef({ draft, onChange });
  latest.current = { draft, onChange };
  const toggle = useCallback(
    (wallpaper: WallpaperItem) => {
      const { wallpaperId } = wallpaper;
      const isPick = (i: Playlist['items'][number]) =>
        i.kind === 'workshop' && i.wallpaperId === wallpaperId;
      const add = () => {
        const { draft: now, onChange: change } = latest.current;
        if (!now.items.some(isPick))
          change({ ...now, items: [...now.items, { kind: 'workshop', wallpaperId }] });
      };
      const { draft: now, onChange: change } = latest.current;
      if (now.items.some(isPick)) change({ ...now, items: now.items.filter((i) => !isPick(i)) });
      else if (wallpaper.type !== 'application') add();
      // A program wallpaper asks once before it can run, also from a playlist.
      else
        approveApplication(wallpaperId).then(
          (ok) => {
            if (ok) add();
          },
          (err) => toast.error(err, 'Could not add the wallpaper'),
        );
    },
    [approveApplication],
  );

  return (
    <div className={`playlist-editor${compact ? ' is-compact' : ''}`}>
      <label className="settings-field">
        <span>Name</span>
        <input
          type="text"
          className="text-input"
          aria-label="Playlist name"
          value={draft.name}
          onChange={(e) => onChange({ ...draft, name: e.target.value })}
        />
      </label>

      <div className="settings-field">
        <span>Shows</span>
        <SegmentedControl
          value={draft.mode}
          options={[
            ['photos_only', 'Photos'],
            ['workshop_only', 'Wallpapers'],
            ['mixed', 'Both'],
          ]}
          onChange={(mode) =>
            onChange({
              ...draft,
              mode,
              items:
                mode === 'photos_only'
                  ? [{ kind: 'photo_api_draw' }]
                  : mode === 'workshop_only'
                    ? draft.items.filter((i) => i.kind === 'workshop')
                    : draft.items.some((i) => i.kind === 'photo_api_draw')
                      ? draft.items
                      : [{ kind: 'photo_api_draw' }, ...draft.items],
            })
          }
        />
      </div>

      <div className="playlist-editor-row">
        <div className="settings-field">
          <span>Change every</span>
          <Dropdown<number>
            label="Change every"
            value={draft.intervalSeconds}
            options={ROTATION_INTERVALS.map((r) => [r.seconds, r.label] as const)}
            onChange={(intervalSeconds) => onChange({ ...draft, intervalSeconds })}
          />
        </div>
        {draft.mode === 'mixed' && (
          <label className="settings-field">
            <span>Photos per round</span>
            <input
              type="number"
              className="text-input"
              min={0}
              max={10}
              value={photoDraws}
              aria-label="Photos per round"
              onChange={(e) => {
                const n = Math.max(0, Math.min(10, Number(e.target.value) || 0));
                onChange({
                  ...draft,
                  items: [
                    ...Array.from({ length: n }, () => ({ kind: 'photo_api_draw' as const })),
                    ...draft.items.filter((i) => i.kind === 'workshop'),
                  ],
                });
              }}
            />
          </label>
        )}
      </div>

      <div className="playlist-editor-row">
        <div className="settings-field">
          <span>Transition</span>
          <Dropdown<TransitionChoice>
            label="Playlist transition"
            value={transition}
            options={[
              ['photos', 'Same as Photography'],
              ...(Object.keys(TRANSITION_LABEL) as TransitionType[]).map(
                (k) => [k, TRANSITION_LABEL[k]] as const,
              ),
            ]}
            onChange={(choice) =>
              onChange({
                ...draft,
                transition:
                  choice === 'photos'
                    ? undefined
                    : {
                        type: choice,
                        durationSeconds: draft.transition?.durationSeconds ?? photoSeconds,
                      },
              })
            }
          />
        </div>
        {draft.transition && (
          <div className="settings-field">
            <span>Effect length</span>
            <Dropdown<number>
              label="Playlist effect length"
              value={nearestLength(draft.transition.durationSeconds)}
              options={TRANSITION_LENGTHS}
              onChange={(durationSeconds) =>
                onChange({ ...draft, transition: { ...draft.transition!, durationSeconds } })
              }
            />
          </div>
        )}
      </div>

      {draft.mode !== 'photos_only' && (
        <div className="settings-field">
          <span>Wallpapers · {chosen.size} chosen</span>
          {unavailable.length > 0 && (
            <div className="playlist-picks">
              {unavailable.map((id) => {
                const item = byId.get(id);
                const name = item?.title ?? id.replace(/^workshop:/, 'Workshop #');
                return (
                  <div className="playlist-row" key={id}>
                    <div className="playlist-row-main">
                      <div className="playlist-name">{name}</div>
                      <div className="view-subtitle">
                        {item?.windowsOnly
                          ? 'Windows only'
                          : item
                            ? 'Unsupported'
                            : 'Missing from Library'}
                      </div>
                    </div>
                    <button
                      type="button"
                      className="button button-quiet"
                      aria-label={`Remove ${name} from playlist`}
                      onClick={() =>
                        onChange({
                          ...draft,
                          items: draft.items.filter(
                            (i) => i.kind !== 'workshop' || i.wallpaperId !== id,
                          ),
                        })
                      }
                    >
                      Remove
                    </button>
                  </div>
                );
              })}
            </div>
          )}
          {workshopItems.length === 0 ? (
            <div className="view-subtitle">No compatible wallpapers in the library yet.</div>
          ) : (
            <div className="playlist-picks">
              <VirtualGrid
                items={workshopItems}
                getKey={(w) => w.wallpaperId}
                label="Wallpapers in this playlist"
                minColumn={compact ? 100 : 132}
                rowGap={10}
                colGap={10}
                infoHeight={PICK_INFO_HEIGHT}
                renderItem={(w, cell) => (
                  <PlaylistPick
                    wallpaper={w}
                    on={chosen.has(w.wallpaperId)}
                    tabIndex={cell.tabIndex}
                    onToggle={toggle}
                  />
                )}
              />
            </div>
          )}
        </div>
      )}
    </div>
  );
};

/** Title and type lines under a pick's picture; keep in sync with .playlist-pick in theme.css. */
const PICK_INFO_HEIGHT = 36;

const PlaylistPick = React.memo<{
  wallpaper: WallpaperItem;
  on: boolean;
  tabIndex: 0 | -1;
  onToggle: (wallpaper: WallpaperItem) => void;
}>(({ wallpaper: w, on, tabIndex, onToggle }) => {
  const program = w.type === 'application';
  return (
    <button
      type="button"
      className={`playlist-pick${on ? ' is-on' : ''}`}
      data-grid-select
      tabIndex={tabIndex}
      aria-pressed={on}
      aria-label={`${on ? 'Remove' : 'Add'} ${w.title}`}
      title={program ? `${w.title} (runs a program)` : w.title}
      onClick={() => onToggle(w)}
    >
      <span className="playlist-pick-thumb">
        <Thumb src={wallpaperPreviewSrc(w)} alt="" height="auto" lazy />
        <span className="playlist-pick-check" aria-hidden="true">
          {on && <Check size={12} strokeWidth={3} />}
        </span>
      </span>
      <span className="playlist-pick-title">{w.title}</span>
      <span className="playlist-pick-kind">
        {wallpaperTypeLabel(w.type)}
        {program && ' · runs a program'}
      </span>
    </button>
  );
});
PlaylistPick.displayName = 'PlaylistPick';

function nearestLength(seconds: number): number {
  return TRANSITION_LENGTHS.reduce(
    (best, [s]) => (Math.abs(s - seconds) < Math.abs(best - seconds) ? s : best),
    1,
  );
}

/** True when the playlist can be saved. */
export const playlistIsValid = (p: Playlist) => p.items.length > 0 && !!p.name.trim();
