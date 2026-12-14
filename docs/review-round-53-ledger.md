# Code-review round 53 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 52 (`da22605`).
Process: 100 fresh read-only slice reviews, ten parallel fix agents with
disjoint ownership, main-agent integration.

## Verification (at integration)

- `npm test` — 2067 passed (33 files; round 52: 2016)
- cargo: truongpaper lib 714 + bin 46 (agent), core 61, renderer lib
  457 (+ all integration suites agent-verified), steam 165,
  photo-api 117, we-formats 107, audio 62, platform 93, scenescript
  185 serial (186 with new tests) — 0 failed.
- `npm run build` — clean; `cargo fmt --all` applied
- `stash@{0}` ("r22wip-check") intact; no untracked scratch.

Clean slices: 1, 2, 7, 8, 18, 21, 27, 28? (2 Low — no), 31, 32, 33, 38?
(1 Low — no), 40, 41? (1 Low — no), 46, 48, 49? (1 Medium — no), 50,
51, 52, 55, 57, 59, 60? (1 Low — no), 61, 62, 63, 66, 74, 75, 81, 82,
84? (1 Low — no), 85, 87, 88? (1 Low — no), 90, 100. Final clean:
1, 2, 7, 8, 18, 21, 27, 31, 32, 33, 40, 46, 48, 50, 51, 52, 55, 57, 59,
61, 62, 63, 66, 74, 75, 81, 82, 85, 87, 90, 100.

## Integration work (main agent)

- `useAppStore.ts`: `initAppListeners` cleanups guard each `unlisten()`
  (throwing unlisten no longer aborts remaining cleanups or masks the
  original error) — closing tests-agent kept legs.
- `mockTauri.ts`: `library_import_local` rejects known media files
  outside the video list (avi/m4v/wmv/...), matching Rust's
  file-branch rejection, while dotted folder names still import as
  scenes — closing the last kept mock leg.
- `useAppStore.ts` `downloadWorkshopItem` (round 52): source memory
  resolves through the exact `?id=` parameter both ways.
- Test pins updated to intentional new semantics: banner churn leg
  (same-object churn, birth-keyed successors re-arm), SMIL #21c leg
  (record-before-pause resumes at thaw), round12 settings identity
  (snapshot copies on landing).

## Cluster outcomes (condensed)

- **Store/mock/App**: settings landings publish guarded snapshot
  copies (loadAll both paths, settings://changed, updateSettings
  all publishes; confirmed target notes the snapshot); importBackup
  re-runs refresh until its own flight lands; delete scrub +
  pending-write captures tolerate hostile entries; TrayApp
  Promise-normalized selectMonitor/run/retry/focus/escape paths,
  per-op studio window guards, CancelledError suppression; updates
  captured installFn re-gate routing through install-failure
  recovery; format queue guards; importLinks empty-segment/FEFF
  guard fixes + boolean orientation guard.
- **Views A**: partial-restore from fresh slice-flag deltas; sign-out
  toast gated on actual clear; clamped download percent; PhotosApi
  drawingSpan requires routed source, completeness gates for saved
  albums/catalog/photos/monitors, guarded names/scalars/coords;
  SteamWorkshop snapshot-retained prev downloads, guarded focus,
  non-array maps excluded; AllWallpapers sanitized snapshots in
  effects/entries, safe collection derivations, document-level
  favorite tracker, guarded capture reads; MonitorsView id-keyed
  trust effect deps; PlaybackBar non-empty live ids + claim-id
  fallback; SteamAuth guarded arrival focus only; Workshop usable-
  preview gate, contained guest loads, sanitized tags, snapshot
  group names.
- **Views B**: PlaylistsView installed-spelling rollback queues,
  existed flag on refresh adopt, null bare-prefix canonical values,
  guarded restore adjustments, clamped new-playlist interval;
  PlaylistEditor primary-button save-capture with data-action
  tagging, explicit-zero photos commits, deduped preset options,
  photos-transition normalization, prefix-keeping sanitizers;
  SourceDetails/Drawer snapshot-only playlistId in remove/effects/
  save/cleanups (zero re-reads), plain trust snapshots, selector-
  matched wallpaper id fallback, single-read kinds; PropertyInspector
  condition caps + token-bounded cache, combo length clamp;
  ContextMenu contenteditable=false islands respected, CE verify-
  first + range identity, guarded entry reads; Feedback single-walk
  banner births, birth-keyed keys/dismissals/timers, synchronous
  busy refs; focus tracker flag held during collection + cached
  gather dedupe.
- **Hosts**: batch last-wins property collapse before pair dedupe;
  entry-less restore resets transition to default; macOS tray click
  requires up-cursor inside rect; scheduler live routed-group
  recheck for empty stamps; slice-97 host/scheduler legs.
- **Backend**: main.rs span-bracket resets in all scanners,
  single-letter-only \p conversions (two-letter stay verbatim),
  colon gc forms, span-interior trim preservation, fields-frame
  '=' gating; data_dir lossless Windows marker bytes + byte-wise
  canonical compares; state adapter-name trim + spawn_blocking
  watcher stop; db preset key ranking; monitor routed-lock photo
  installs + routing rechecks in forwards; backup canonical charge
  cache + per-preset salvage + single-scan preset resolution +
  queued absent-service refresh; library deduped union locks with
  covered-set apply, last-forwarded corrective diffs; steam
  occupant-aware recovery restoring valid stale siblings, marker
  exclusion, first-own guest claims, propagated renames; photo
  routed rechecks, hot-plug manual notes, claimed-only cache
  restore, refill logging, cover/blurhash pairing; caption cross-
  APP1 field merging, usable-entry IFD latch, control-stripped
  titles; core WITHOUT ROWID rejection; scene_runtime scene-order
  group keys + layered-parent exclusion + NaN initial bool;
  playlist span-shadowed delete re-applies successor source.
  Slice-97 legs landed (snapshot negatives, guest claims, pending
  guards, verbatim/lexical, merge ranking, cache restore, HEAD).
- **Platform/playback**: factory-failure warning; own-process
  foreign-thread title reads skipped (no timed stack writes);
  preload recorded-fn file delivery, post-copy called rechecks,
  stale snapshot guards, pre-Removed fn check; playback direct
  rate sync on wrapped play, document transitionrun rate leg,
  record-before-pause animations/SMIL, thaw retention on failed
  resume, replay rejection cleanup, finite SMIL stepper times.
- **Renderer**: joined-context texcoord widths, held directive-
  broken attribute segments, numeric-token exponent guards, %=
  identity filler; compat whole-arg int-cast check, bare-bool
  bracket indices with tables, typedef-alias struct vars, typedef
  header admission, full shadow probe carry, struct-skipping
  localize placement; scene_graph batched sole-array bound unwrap,
  complete general data keys, looping perspective absence, text-
  kind find fallback; scene_assets placeholder-gated passes,
  failure-unwrapped condition items, cross-candidate constants;
  compositor carrier+bound pre-check, direct layer-output retry,
  tint into blend composite; particles planar cone, vec3 sphere
  distances, unknown-emitter no-spawn, discrete hue steps,
  normalized float colors; text/puppet charged resync scans,
  16/record directory charges, large gvar range pooling;
  attachment matrix-rank plausibility; shaders phase wrapping
  (scroll/waterflow/film-grain period/shake continuity from R52);
  smoke kawase-blurred sampling, production model draws, GPU
  validation scopes, finite asserts, predecoded pixel assert.
- **Steam/photo/we/audio**: browse bounded template in-select,
  single-pass quirks comment scan; local_import fullwidth DOS fold,
  DT_UNKNOWN fallbacks, byte-hashed identities; local_sync case-
  insensitive project.json events; schema/vfs sole-array scalar
  unwraps, cross compositions, bare-object lists, FE30 reserved
  normalization; we binary eXIf 2x charge, GIF doubling capacity,
  terminator byte, byte-budget JPEG walk, fixed-chunk growth;
  decoder keyword-capacity charges, APP0 AVI1 mirror; audio WAV
  mask overflow guard; scripts help clusters, isFile archive pick,
  temp sweep, quoted TOML version scan. Metadata exact-decimal
  legs landed.
- **Scenescript**: comment-aware ASI continuation lookahead + pop
  re-evaluation at block-comment close; regex-close completeness;
  await-operand continuation exclusions. Regression test added.
- **Tests/CI**: +51 npm tests (2067); two kept legs fixed at
  integration above; CI verified clean. Rust legs landed with
  prod agents (hosts/backend/steam/platform).

## Residuals carried

Windows full-workspace compile unverifiable here (per-crate
windows-msvc checks used); GUI runtime audit-only; scenescript
round35 parallel-load flake (serial passes); particles boids/path
operators unimplemented (documented since R49); main.rs braced
\p{two-letter} categories stay verbatim (upstream field-parse
limitation, documented R52); commit-message style note: round-52
commit exists as `da22605`. All round-52 documented residuals
carry forward.
