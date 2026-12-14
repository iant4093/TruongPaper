# Code-review round 50 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 49 (`5400fda`).
Process: 100 fresh read-only slice reviews, ten parallel fix agents with
disjoint ownership, main-agent integration.

## Verification (at integration)

- `cargo test --workspace --locked` — all suites pass except the known
  scenescript round35 flake under parallel load (passes standalone);
  approx. 2,150 passed (round 49: all suites green).
- `npm test` — 1902 passed (33 files; round 49: 1841)
- `npm run build` — clean (after removing the now-unused
  `validMonitorIdsOf` helper, superseded by `snapshotValidMonitors`)
- `cargo fmt --all` applied; `stash@{0}` ("r22wip-check") intact.

Clean slices (final): 5, 15, 18, 19, 31, 33, 38, 40, 41, 44, 46, 47,
48, 49, 51, 52, 53, 55, 58, 61, 62, 63, 66, 74, 75, 76, 81, 82, 84, 85,
90. All other slices had findings; duplicates deduped.

## Integration work (main agent)

- `useAppStore.ts`: the three raw monitors landing sites now use
  `snapshotValidMonitors` like loadAll — `refreshLive` (whole-slice
  soft-fail), deletePlaylist reload (skip landing, local repair
  stands), applyMonitorSource `showList` (skip landing, prior entry
  preserved) — closing the tests agent's 5 kept legs; removed the
  superseded id-only `validMonitorIdsOf` helper.
- `format.ts` `photoAlbumTitle`: empty/blank known titles now fall
  back to the readable slug (closing the photoLinks pin).

## Cluster outcomes (condensed)

- **Store/mock/App**: page-visible mount re-read + focus recovery
  while hidden, guarded slash-to-focus, boot-retry settle only on
  verified landing, dormant derived without blank flash; trim-
  matched current-source ids, guarded draft clear, first-usable
  fallback consistency, none-kind drawer latch clear, non-empty
  preview workshop id; immediate changed landing consults arrival
  write-schedule captures; non-empty-string monitorId for the photo
  half; feedback exhaustion version-after-free-read, invalid-slot
  promotion triggers, queued-branch promote; mock canonical numeric
  twins (resolver/playable/delete scrub), captured-length seq reads,
  Rust-parity error texts and validation order, probe label guard;
  TrayApp usable-id options, guarded catches/captures/selectors,
  init-failure focused retry; importLinks TAB/LF/CR stripping;
  format double-encoded dot slugs.
- **Views A**: SettingsView guarded summary snapshot, array-summary
  rejection, snapshot refreshFailures, bare/prefixed dedupe,
  downloading-aware downloadMissing with memoized presence set,
  sign-out record clear, load-failed Retry heading successor;
  PhotosApi inert/hidden settle skip + verified landing; 
  SteamWorkshop pre-guard activeElement, guarded installed renders,
  terminal download states excluded, string-guarded children,
  per-listener notifiers; AllWallpapers guarded retry reads and
  frame reads with finally mint-clear; MonitorsView snapshot
  monitors everywhere, single-read spanSourceId/logical/resolved
  fields, sanitized volume, usable-id options, guarded clone/slot
  walks; PlaybackBar captured-id parity, eligible-only routed
  recount, synchronous action guards, per-field selector guards,
  validated playlist target; WorkshopPreview guarded guest copies
  and single workshopId snapshot, guarded inspectedId/percent/tile
  stats.
- **Views B**: PlaylistsView workshop:-prefixed canonical export
  ids, seq-aware stored-playlist lookup, canonical imported item
  ids; PlaylistEditor blank-pick drop, name-valid live predicate,
  single-read validity, guarded photoSeconds, found-entry previews;
  SourceDetails/Drawer guarded selector, per-field live-selection
  snapshots, ''-parity drawn id, content-fingerprinted diagnostics
  cache; LocalImport synchronous busy claim with owner stamp,
  touch drag-off click suppression, single body snapshot;
  PropertyInspector safeNumber everywhere, guarded project/values
  reads, shared sanitizeStoredValue, guarded adjustments copy,
  clamped displays; ContextMenu selection save/restore around
  focus, per-leg guarded activation; useModalFocus disconnected-
  prev tracker fallback, layout-effect scope registration,
  boundary tracker hygiene.
- **Hosts**: scene load-failure paced retry (photo-style backoff,
  first-failure-only error, generation rechecks); GPU target extent
  from device limits + pixel budget; webview VFS prune on destroy/
  retain; mark_current around sound-owner stops; scheduler
  exhausted-latest superseded capture; capability object-form
  parsing fail-closed; unreachable build-failure dialog removed.
- **Backend**: main.rs literal \p braces, bounded nested-optional
  depth with flat copies for large repeats, aggregate size cap,
  separator-only '=' trim, class-piece salvage fix, EOF comment
  fallback, span-name ordinary parens; data_dir create-before-
  delete link swap, physical .. resolution in marker match;
  state trim-before-sanitize; db.rs real windows identity compare
  + creation_time, dir identity len/mtime-free; monitor compare-
  at-persist expected-source chain; backup resolved preset keys,
  multi-candidate VACUUM INTO; steam dangling-symlink presence +
  blocked-rollback marker cleanup; photo first-valid album merge,
  sibling-aware cache restore, per-group portrait refresh; caption
  duplicate-tag first-valid, second-APP1 continuation, degenerate
  EXIF guards, canonical slug; protocol decode-to-stable; preview
  zero-DQT reject; core stamped checks (unique indexes any origin,
  extra columns, notnull/defaults, triggers, comment-stripped
  collation parsing, FK on_update/MATCH, partial predicates) plus
  slice-97 test legs across backend files.
- **Platform/playback**: deferred-resume attach spawn at all sites
  (transition-guarded); 10k sibling/z-order walks; output
  enumeration NOT_FOUND semantics; zero-size keep guard; alpha
  domain validation; raw-tail discriminator hash; preload
  setPaused unmark on gen-move, method-identity rechecks,
  bound-getter watcher adoption; playback play-gen-correlated
  spare, clear-after-native attribute removal, stage native
  timer/rAF capture, guarded thaw playState, unknown-context
  collector inclusion.
- **Renderer**: sampler last-chunk unterminated, layout/precision
  interleave in reflection, invariant qualifiers, %= compound,
  0b ints, preamble-seeded defines; compat per-field brace-init,
  bracket-index comparison conversion, paren-param shadow carry,
  broad is_decl_ty, masked inout args and builtin routing;
  scene_graph sole-entry failure-unwrap + scalar attachment name;
  scene_assets condition demotion regression fix + array-member
  unwrap; compositor retained-charge + probe drop, Pass(None)
  rebind on retry, fx.direct retry guard; particles anchored
  colliders, blend lifetime restore, step-exit CP velocity
  snapshots, saw x-key, scalar_unwrapped direct reads; text TTC
  face-keyed caches; common_fragment RG88/DXT5n conversions,
  per-define FORMAT guards, blending amount mix, xray hide;
  WGSL Darker/Lighter luminance cases, clamped mode 9; smoke
  model3d/puppet/video GPU end-to-end tests, Image-layer predecode
  assert, production layout imports, refract draw test, halo rows.
- **Steam/photo/we/audio**: browse template-only select blocker,
  nested-table pop-and-reprocess, foreign form-pointer clear;
  local_import trailing dot/space dest rejection; mdl flags word
  (u32 bit + extra word); scene_schema placeholder-gated root/
  section unwrap, sole-array map unwraps; photo client per-hop
  redirect validation, decoder eXIf double-charge, queue
  on-disk adoption; audio loopback config/device fallbacks;
  scripts quote-aware version scan, 4-quote endings, help-before-
  notes, strict TOML numbers/keys, guarded bundler stat.
- **Scenescript**: private charge after block-classified `}`;
  Annex-B HTML comments in script scans; export specifiers
  counted (prescan); computed class fields counted; class-
  expression hidden vars counted. Regression test added.
- **Tests/CI**: ~+90 npm tests across all slices (1902 total);
  6 legs initially failed on prod (5 raw monitor sites, empty
  album title) and were fixed at integration above. CI publish:
  explicit `--latest=false`, isLatest-based determination,
  serialized publish queue. Rust test legs landed with backend.

## Residuals carried

Windows full-workspace compile unverifiable here (per-crate
windows-msvc checks used); GUI runtime audit-only; scenescript
round35 parallel-load flake (standalone passes); particles
boids/path operators still unimplemented (documented R49);
all round-49 documented residuals carry forward.
