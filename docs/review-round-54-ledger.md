# Code-review round 54 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 53 (`7ad5869`).
Process: 100 fresh read-only slice reviews, ten parallel fix agents with
disjoint ownership, main-agent integration.

## Verification (at integration)

- `npm test` — 2128 passed (33 files; round 53: 2067)
- cargo: truongpaper lib 731 (agents: bin 46, core 61, renderer 476 +
  integration suites, steam 171, photo-api 118, we-formats 108,
  audio 63, platform 93, scenescript 187 serial) — 0 failed.
- `npm run build` — clean; `cargo fmt --all` applied
- `stash@{0}` ("r22wip-check") intact.

Clean slices: 1? (1 Low — no), 2, 7? (findings — no), 8, 10, 18, 21,
27, 28, 31, 32, 33? (1 Low — no), 34, 37, 39, 40? (1 Low — no), 41?
(1 Low — no), 44, 46? (findings — no), 48, 50, 51, 52, 55, 57, 59, 60,
61, 62, 63? (1 Low — no), 66, 74, 75, 76, 81? (1 Low — no), 82, 84,
85? (3 Low — no), 87, 90, 100? (1 Low — no). Final clean: 2, 8, 10,
18, 21, 27, 28, 31, 32, 34, 37, 39, 44, 48, 50, 51, 52, 55, 57, 59, 60,
61, 62, 66, 74, 75, 76, 82, 84, 87, 90.

## Integration work (main agent)

- `PlaylistsView.tsx` `parsePlaylistExport`: dedupe presets by trimmed
  presetId (first wins; duplicates count as dropped, never invalid)
  — the tests agent's kept leg.
- `useModalFocus.ts`: `tabbableIn` wrapped (inner implementation
  renamed) so hostile computed-style/matching throws degrade to []
  instead of escaping tracker paths.
- `tests/libraryDownloads.test.tsx`: hostile-activeElement leg
  asserts on the captured Retry node (jsdom's own `getByRole`
  consults `:focus` internally — harness divergence, not app code).
- Earlier integration this round (from R53): guarded unlisten
  cleanups, mock media-file rejection, SMIL record-before-pause pin
  inversion, banner churn same-object pin, round12 settings
  snapshot-identity pin.

## Cluster outcomes (condensed)

- **Store/mock/App**: Retry heading landing re-attempts on remount;
  guarded wallpaper-id reads in merge/scrub/changed landings;
  tombstone-blocked changed bumps no seqs; settings epoch bumped on
  backup_import commit + sync-throw refresh sets loadFailed; TrayApp
  guarded error text + normalized dismiss; updates duplicate-null
  suppression; C0-inclusive guard trim; mock span-shadowed delete
  advance, playlist-index rollback restoration, installer event
  re-probe.
- **Views A**: guarded photoStatus/settings scalar snapshots,
  plain-copy photo completeness, catalog/saved-album completeness
  gates, guarded albumTitles/name reads, featured-settle guards,
  deduped override names, cache-debounce pending preservation;
  SteamWorkshop snapshot monitor id + entry states, guarded focus
  helpers everywhere; AllWallpapers guarded selector/snapshots/
  lengths/trackers; MonitorsView fingerprint-sensitive trust keys,
  timeout landing recheck, terminated volume keys, normalized
  refreshLive, lock-reset deps; PlaybackBar backup-import gates on
  all actions + drawn-disconnect claim release; Workshop positive
  page guard, unclamped jump page, label-before-dedupe tags.
- **Views B**: PlaylistsView original-null reconciliation, per-key
  guarded rollback reads, installed-spelling queue ops (from R53);
  PlaylistEditor/PresetBar index-loop iterations, unambiguous
  signature, shared snapshot, plain-copy wallpapers; SourceDetails/
  Drawer fingerprint-rechecked delete + current-copy undo, eligible-
  only span recounts, blank-id fallthrough, cross-clearing focus
  records, trim-matched diagnostics; PropertyInspector single-read
  localization + values snapshot, label-cache byte bound, combo/
  file/shortcut sanitize parity, trimmed alt names, empty-key
  shortcut arming; ContextMenu CE island respect, drift disabling
  Paste/Select-all, verify-first activation, range-identity Cut,
  composedPath entry targets; Feedback first-wins banner births,
  birth-keyed undo flights, single-walk prune; focus tracker
  pending-root consultation + verified final restore.
- **Hosts**: batch last-wins property collapse; heap releases on
  scene drop paths; generation-guarded block-expiry forget;
  entry-less direct-transition provenance; NaN-safe snapshot match;
  pinned span-move carry skip; macOS tray up-cursor pairing;
  controls drained-restart derivation.
- **Backend**: main.rs bracket resets in all scanners, single-letter
  \p conversions only, colon gc forms, span hug exemption;
  data_dir supplied-spelling marker keys, every-state link prefix
  checks, unicode byte-fold canonical compares (+97 WTF-8 legs);
  state adapter trim + spawn_blocking watcher stop; monitor
  Application rollback persist, routed photo locks, trimmed
  property keys, companion additions (.rbw, Access formats);
  backup canonical charge cache, presets-null salvage; library
  last-forwarded corrective diffs, covered-set union-lock apply;
  steam sibling-restore on rename failure, mtime-newest guest
  claims, unreadable-newest-no-downgrade, atomic marker writes;
  photo settle-time favorite notes, claimed-only cache restore,
  refill/error logging (R53 items verified); caption cross-APP1
  merging with usable-return on truncation, byte-capped IFD entry
  iteration; playlist span-delete successor from drawn entry (no
  DB relock deadlock, fail-closed); scene_runtime layer-key +
  bounded diagnostics notes; updater current_exe fallback, 20s
  probe timeout, 16MiB feed cap, plist entity decoding, helper
  log cleanup. Slice-97 legs landed (reserve/reaper, covered gate,
  claimed sink, quiet insert, render_gpu e2e).
- **Platform/playback**: preload union-restore undo, post-marking
  and post-copy already-called rechecks, stale snapshot guards,
  init backing re-read, fallback-wrapper Since checks; playback
  suspend-generation thaw retention, play-gen rejection cleanup,
  output-first disconnect overloads, SMIL stepper skip-on-throw;
  windows_video RESOURCELOST reset ordering.
- **Renderer**: texcoord numeric-token widths, decimal exponent
  signs, multi-sign operands, masked bracket depth, bool std140
  packing; compat whole-arg float casts, bare-bool indices with
  tables, alias-canonical struct vars, alias return resolution,
  shadow-knowable header admission, probe carry commits, struct-
  skipping localize placement; scene_graph sole-array bound unwrap,
  complete ENTRY_DATA_KEYS, looping perspective absence, sole-
  array attachments, text-kind find fallback; scene_assets gated
  condition-item unwrap, sole-array scalar step, cross-candidate
  combos/conditions, placeholder-gated roots; compositor carrier-
  inclusive precheck/peak, direct-output population on retry,
  signed MP4 dims; particles per-axis box minima, WE mapsequence
  keys/flags/defaults, Between velocity/offset, Around +=,
  scalar sphere radius, per-bound color scaling, angular speed
  override; text/puppet memoized dir hashes, incremental cluster
  winners with charged sorts, memoized fallback face indices;
  shaders phase wraps (shake/vhs/nitro/shine/godrays/cloudmotion/
  waterripple); smoke RGB lit checks, bright predecoded texel,
  distinct kawase patterns, validation scopes, dead Progman check
  removal; WGSL blending modes 14–30 implemented.
- **Steam/photo/we/audio**: browse innermost-template in-select
  bounds, single-pass quirks comment cursor; local_import unified
  DOS fold (we-formats dep), DT_UNKNOWN fallbacks, byte identities;
  local_sync case-insensitive project.json; schema/vfs fixpoint
  unwrap chains, sole-array scalars/conditions, bare-object lists,
  FE30/Fold-table completions; we binary byte-budget JPEG walk +
  fixed-chunk growth (R53 items verified); decoder keyword-capacity
  peaks, APP14 peek mirroring, SOF-aware scan caps, DC symbol
  checks, GIF transient charges, TGA cmap capacity; audio FLAC
  fragment pre-validation gate (panic-shape rejection), per-serial
  Vorbis bounds + EOF MP3 search (R53); scripts help-cluster
  left-to-right scan, isFile archive pick, age-guarded temp sweep,
  escape-decoded versions. Metadata/hash legs landed.
- **Scenescript**: block-comment LT tracking for HTML-close
  detection (main scan, lookahead, ASI pop), saw-LT restore at
  comment close, member-aware typeof/extends continuation clauses.
  Regression test added.
- **Tests/CI**: +60 npm tests (2128); kept legs fixed at integration
  (unlisten guards, mock media rejection, export dedupe above).
  CI predecessor-tag exclusion fixed (same-commit newer tags).
  Rust legs landed with prod agents.

## Residuals carried

Windows full-workspace compile unverifiable here (per-crate
windows-msvc checks used); GUI runtime audit-only; scenescript
round35 parallel-load flake (serial passes); particles boids/path
operators unimplemented (documented since R49); main.rs braced
\p{two-letter} categories stay verbatim (upstream tokenizer
limitation, documented R52); all round-53 documented residuals
carry forward.
