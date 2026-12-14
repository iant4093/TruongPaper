# Code-review round 49 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 48 (`f4ff7c2`).
Process: 100 fresh read-only slice reviews, ten parallel fix agents with
disjoint ownership, main-agent integration.

## Verification (at integration)

- `cargo test --workspace --locked` — all suites pass, 0 failed
  (round 48: ~2090 passed; scenescript serial-verified by its agent)
- `npm test` — 1841 passed (33 files; round 48: 1790)
- `npm run build` — clean; `cargo fmt --all` applied
- `stash@{0}` ("r22wip-check") intact/unapplied; no untracked scratch.

Clean slices (final): 15, 16, 27, 31, 32, 33, 35, 36, 37, 38, 39, 41,
44, 46, 48, 49, 52, 56, 61, 63, 66, 75, 76, 82, 83, 85, 87, 90.
All other slices had findings; prelim/final duplicates deduped.

## Integration work (main agent)

- `PresetBar.tsx`: synchronous `savingRef` claim in `onSave` (the
  render-state `saving` guard allowed two same-tick submits to invoke
  `wallpaper_save_preset` twice — failing tests-agent pin, now fixed).
- `ContextMenu.tsx`: `execCommand` results now require `=== true`
  (insertText and cut/copy sites) so truthy non-boolean foreign
  returns fall through to the clipboard fallbacks — failing
  tests-agent pin, now fixed.

## Cluster outcomes (condensed)

- **Store/mock/App**: closeUpdate exactly-once + post-download gate
  close; `usePageVisible` guarded; drawer Escape fail-closed with
  per-field event guards; string-id `currentInspectable`, first-valid
  `activeId`; loadAll monitors snapshot (volume/userPaused/
  policyState captured at validation, soft-fail slice only);
  `flushPendingWallpaperChangedReAdd` consults write-schedule
  generation; guarded settings spreads; feedback promotion
  post-snapshot rechecks, incomplete-read fail-closed, `answer()`
  version recheck; mock single-read snapshots (guest ids, browse
  tags, seq lengths, playlist items, caption parts); invoke probe
  treats resolved-undefined as dead; `resetBrowserPreviewMocks`
  awaits installer; TrayApp fully guarded reads/finds/captures;
  importLinks terminal guard on URL-normalized paths.
- **Views A**: SettingsView claim/release per-leg guards, dialog
  path validation, `===true` summary booleans, per-field
  `safeStringList` with drop-empty/dedupe, single-read missing ids,
  canonical (trim/leading-zero/prefix) presence matching, per-id
  recheck in downloadMissing workers, sanitized counts, falsy-
  rejection failure flag; PhotosApi gate-before-claim with
  settle-focus preservation; SteamWorkshop dismiss-suppressed retry
  toast, downloads-map guard; AllWallpapers retry refocus on
  resolved-but-blocked and guard-before-activeElement, offline
  Retry-now focus; MonitorsView routed-group before primary
  fallback, guarded refresh-rate/trust walks/routed photo, title
  fallbacks, captured monitorId in setShows; PlaybackBar null-id
  geometry guard, structural power-reasons guard, per-field claim
  snapshot; SteamAuth draw-failure outranks signing-in; 
  WorkshopPreview marks cleared in finally, guarded
  guest/downloads/wallpapers reads; VirtualGrid root-scroller
  offset, jump-expiry viewport recompute, `removing` focus deps.
- **Views B**: PlaylistsView `snapshotPlaylistRow` canonicalize-first
  (seq parity), canonical id resolution in import prompt/recheck,
  index-loop export with hole refusal, canonical numeric wallpaper
  matching, guarded draftDirty; PlaylistEditor item snapshot probing
  wallpaperId, guarded scalar snapshot, trimmed id matching,
  single-read validity; PresetBar single-read saved id/name,
  rustTrim option skips; SourceDetails/Drawer stable diagnostics
  selector, max-tick base lookup, writeTick park choice with
  variant purge, no manufactured landed-wins, guarded delete-close
  captures; LocalImport rect field guards, guarded success title;
  PropertyInspector adjustments numeric guards; useModalFocus
  per-element guarded walks, cheap-key fingerprint cache +
  precomputed sort keys, head/tail allHash, ancestor sibling index,
  tracker opener restoration.
- **Hosts**: monitor-id migration gated on complete enumeration via
  new platform `display_identities_with_status()` (incomplete →
  error before any DB write, migrated flag not persisted);
  capability test hardened (array/string asserts + per-file counts).
- **Backend**: main.rs comment-aware trim/unbalanced/salvage and
  fields-brace-only quote guards, enclosing-verbose spaced named
  groups; data_dir dangling-symlink `Blocked` presence, per-column
  TEXT rewrite/coverage, physical marker match; state async drain
  sleep, bounded checkpoint lock, trimmed settings enums; monitor
  fallback recheck loop, photo-preserving rollback, generation/
  route rollback guard; backup canonical preset resolution, pending
  merge cleanup, no-op adjustments exemption, workshop-id fallback;
  steam install rollback deletion recheck; photo orientation
  zero-dims + post-mutex reload; caption titles truncate-first;
  accent primary recheck; core file-identity offsets 44/48,
  stamped-index verification (autoindexes, partial, xinfo
  desc/coll/key, hidden/collation, FK cascade); repo symlink-safe
  sidecars, final-name kept attribution, pending-twin purges;
  wallpaper_preview SOS/DHT/RST validation; scene_runtime trap
  accept, hoisted camera states, collision-key pull handling,
  NaN visibility false, untrimmed text constants, diagnostics cap
  reservation.
- **Platform/playback**: `display_identities_with_status` exported;
  sibling walks to 10k; Progman cache-hit handle revalidation; GPU
  enumeration NOT_FOUND-only end + per-adapter skip; suspended
  resume spawns pending attach; display path uppercase
  normalization; cursor bounds magnitude cap; clock `ar-bbz`;
  preload generation-move unmarking (all sites), fallback listener
  recheck, watcher baseline-on-first-success; playback guarded
  AudioContext state and playState (unknown=running),
  wrapped-play throw cleanup, thaw activeMedia delete.
- **Renderer**: embedded probe drop in scene_renderer; preproc
  masked linked assignments, same-line sampler joining,
  textureBias/ProjBias widths, octal/0b literals, signed define
  chaining; compat struct-ctor comparison + brace-init conversion,
  field-family arithmetic, shadow-scan paren/wrapped continuators,
  masked varying writes, block-state rename loop; scene_graph f64
  determinant; scene_assets/camera multi-key failure-unwrap
  (entries, roots, conditions, camera); particles: capvelocity/
  remapvalue/maintain-distance/reduce-movement/collision
  operators, operator blend envelopes, six new initializers,
  flag-bit planar sphere spawn, controlpointattract flags,
  refcounted charged ids, bounded vec3 array parsing, wrapped
  scalar/list json helpers; text mvar scale-factor once-per-
  instance (advance/kern/outline); TEXB0004 conditional layout,
  per-factor tint gate, unparseable-constant fallback;
  finite_inverse roundtrip verification; shake analytic
  derivative; smoke bounded halo band.
- **Steam/photo/we/audio**: browse caption/colgroup auto-close,
  in-column-group pop, doctype quirks tracking for table p-closer,
  persistent form pointer, clear-back-to-table-context,
  in-select-in-table reprocessing; sidecar bounded CIM kill-wait;
  local_sync absolute-only registry SteamPath, signature-before-
  compute core-assets cache; queue api_rejections reset,
  sweep reclassification before delete; we VP8L cap threading,
  TEXS dimension validation, zero-mip decode error; scene_schema
  multi-key bind/effect/list/root failure-unwrap, non-scalar
  condition fails spec; audio MP3 resync-candidate charging,
  OggFLAC verdict clearing on chained streams; scripts TOML
  fail-closed composites + multiline literal strings, JSON5
  unterminated-comment errors.
- **Scenescript**: control-named method params charged in
  object/class brace contexts; await newline-ASI continuation;
  import local bindings counted in prescan; class private names
  counted (uses/brand checks exempt). Regression test added.
- **Tests/CI**: +51 npm tests (1839 at agent time) across store,
  views, playback, round11–13, misc, misc2, harness; two legs
  initially failed on prod (PresetBar double-submit, ContextMenu
  execCommand truthiness) and were fixed at integration above,
  closing at 1841 passed. CI concurrency keyed per dispatch run;
  publish `--latest` only for newest/current version; README macOS
  smoke documented. Rust test legs landed with prod agents
  (capability counts, eocd expect, quiesce precondition).

## Residuals carried

Windows-target full-workspace compile unverifiable on this Mac
(per-crate windows-msvc checks used); GUI runtime audit-only;
particles boids/path operators and remapvalue-controlpoint output
not implemented (need cross-particle/path state — documented by
renderer agent); scenescript round35 parallel-load flake
(standalone/serial passes); all round-48 documented residuals
carry forward.
