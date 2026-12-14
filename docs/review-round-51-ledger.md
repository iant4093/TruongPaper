# Code-review round 51 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 50 (`6b7de3e`).
Process: 100 fresh read-only slice reviews, ten parallel fix agents with
disjoint ownership, main-agent integration. (Server restarts during the
final verification killed two full-workspace cargo runs; suites were
re-verified per-crate instead.)

## Verification (at integration)

- cargo per-crate: truongpaper lib 688 + bin 44, core 60, audio 60,
  platform 90, steam 162, we-formats 103, photo-api 113, scenescript
  184 (serial), renderer lib 445 + all integration suites — 0 failed.
- `npm test` — 1953 passed (33 files; round 50: 1902)
- `npm run build` — clean (after adding an explicit `@returns` type to
  `outsideLineInfo` in scripts/release.mjs, whose inferred return type
  broke the node tsconfig check)
- `stash@{0}` ("r22wip-check") intact.

Clean slices: 1, 2, 10, 27, 28, 31, 33, 38, 41, 48, 49, 51, 52, 53, 55,
58, 60, 61, 66, 74, 76, 77, 81, 82, 84, 90. All other slices had
findings; duplicates deduped.

## Integration work (main agent)

- `tests/mockTauri.test.ts`: renderGpu sanitizer leg updated to the
  round-51 trim-then-match backend semantics (padded keywords
  canonicalize; adapter cap counts trimmed chars).
- `tests/webWallpaperPlayback.test.ts` round-38 #21 leg updated to
  round-51 semantics: throwing `state` reads as unknown/not-closed —
  the poisoned context is resumed once at thaw, its master restored,
  and the post-heal total resume count is 2.

## Cluster outcomes (condensed)

- **Store/mock/App**: feedback single-snapshot confirm reads (no
  second id re-read in settle/subscription); delete-recovery rowGone
  recognizes all post-row wordings; migration defers in-flight-at-
  baseline removes; deferred flush evaluates skip guard before
  consuming/spending/bumping; loadAll album copies + presets one-
  pass snapshot; TrayApp Promise-normalized init, guarded cleanups,
  first-usable monitor derivation, blank-title fallbacks; mock
  settings trim-then-match, playlist_save serde-first ordering,
  installer holder re-verification at live return + generation-
  counter probe reinstall; updates duplicate-null suppression;
  format unknown-dim orientation parity; importLinks segment-decoded
  markers + pre-strip rust-trim.
- **Views A**: Settings downloading-elsewhere ids retained on the
  missing list, canonical finally removal, loadFailed-aware import
  toast; PhotosApi guarded activeSource/sourceKey, shared drawnNext
  eligibility helpers, guarded lastShownAt and photo maps;
  SteamWorkshop finally mint-clear, renderable-count gates, guarded
  runSync/effects; AllWallpapers sanitized download entries,
  terminal-state filtering, capture-before-claim retries, id-less
  card live-resolve; MonitorsView single settings snapshot,
  guarded trust-park reads, geometry-preserving monitor copies;
  PlaybackBar settle-time span re-evaluation, rustTrim-blank field
  guards; SteamAuth external-close token mirror + verifying park;
  WorkshopPreview first-live monitorId, guarded settle reads,
  fresh-selection apply precedence, cancel-token-aware finally,
  store-first external source; VirtualGrid jump-expiry measure().
- **Views B**: PlaylistsView remainder-trim canonicalization,
  backend-range interval/duration clamps, tagged missing-keys on
  rollback-failure; PlaylistEditor stash-id snapshot, invalid-
  intermediate photos-per-round (no destructive 0 commit) with
  blur-reentrancy guard, custom transition options, deduped tiles;
  PresetBar guarded error message; SourceDetails/Drawer guarded
  ready-gate selector, Object.is diagnostics fingerprint, single-
  read playlistId snapshots; LocalImport timer-installed drag-off
  arming + closed-menu trigger suppression; PropertyInspector
  single-read combo options, guarded localization, safeString
  displays, per-entry props isolation, long-zero \u{} escapes,
  string-typed helper inputs + precision clamp already correct;
  ContextMenu promise-caught item runs, guarded drift refresh and
  restore reads, selection save/restore; Feedback successor-mount
  stamps + birth-keyed seen sets; focus tracker portal/direct-layer
  parity, escape-stack ancestor hedge.
- **Hosts**: scene extent mirrors renderer clamp exactly (no 8192
  pre-clamp), clamped size passed into SceneRenderer, post-GPU-stage
  generation/blocked rechecks; same-pass property delta dedupe
  against install/reapply snapshots; scheduler deferred-persist
  seq high-water marks, routed-group global supersede for all
  sources, partial cache eviction, slice-97 negative-guard/site
  legs; controls JSON-null selection tolerance, next_on_monitor
  currency recheck.
- **Backend**: main.rs span-name parens ordinary everywhere,
  ::-head resume, symmetric quantifier overflow, precomputed >
  scans; data_dir NotFound-tolerant link restore, short swap temp,
  parent-relative self-link probes, JSON marker encoding,
  canonical-first rewrite candidates, bounded leftover walk (+97
  legs); db trim-twin/invalid-property merge cleanup, displayed-
  name playlist ordering; monitor counted pending registries,
  spawn-after-persist-check, .kt/.library-ms companions; backup
  grouped preset scan, O_EXCL owner-only snapshot; library UNC
  verbatim fix, mtime-free dir identity, local-root pending check,
  snapshot-failed attribution, post-forward preset recheck +
  locked pending reapply, leading-.. preservation, fail-closed
  marker writes; steam recovery occupant collection, stall refresh,
  tracked guest-tempdir sweep skip, dir-link unlink fallback;
  photo restore-on-every-outcome cache limit, generation-stamped
  refill quiet hits, lock-free sibling scans; photo_caption
  checked segment ranges, zero-tolerant duplicate guards, unlatched
  ExifIFD pointer, bogus-IFD0 continuation, focal clamp; protocol
  linear decode-to-stable + ſ/Kelvin folding; core collation
  attached spellings + bracket quoting, CHECK/FK/STRICT/PK-clause
  rejection (+97 mutation legs).
- **Platform/playback**: ≤0 span guard, style-restore-before-parent-
  verify rollback, cel-gael promotion, own-process title timeout;
  preload pre-existing listener capture, pre-sync baselines,
  watcher rollback on method abort, fallback method recheck,
  accessor stable-non-function abort; playback unknown-state
  contexts included in master/suspended collectors, guarded SMIL
  animationsPaused.
- **Renderer**: sampler meaningful-chunk termination, layout
  interleave in rewrite+reflection, PrefixTracker division parens,
  literal-before-ident widening, ternary splat, scope-ambiguous
  overlay skip, masked logical chunks; compat array-of-struct
  brace typing, LHS/statement/condition index conversion, builtin
  vector call widths, typed return brace lists, struct-table field
  classification, paren-continuator shadow carry; scene_graph
  multi-key perspective null + bound name unwraps; scene_assets
  leaf guard chain, named-value unwrap, sole-array whole fields,
  pure-scalar multi-key leaf, rank-deficient camera fallback;
  compositor resize intermediate charge + u8 fallback gate,
  all-or-nothing effect rebuild, bundled-dir setter; particles
  depart-only bounce, CP-velocity rebaseline, scalar_unwrapped
  type/sign reads, degenerate quad guard, finite noise hashes,
  map-sequence counter reset; text face-scoped gvar work + face-
  threaded metric helpers; web_runtime folded segment drops;
  smoke finite centre asserts, explicit monitor size, passthrough
  R8/RG88 tuple asserts.
- **Steam/photo/we/audio**: browse foreign-stop p-breakout,
  caption end-tag lists, dialog/keygen SPECIAL correction,
  colgroup root pop, WHATWG quirks prefixes; local_import reserved
  stems + 8.3 tilde rejection; mdl Flat48 puppet layout, bitmask
  static strides, multi-submesh parse, structural-failure
  memoization; scene_schema presence-based binding recognition,
  extra-key authored extraction, sole-array user/script specs;
  blending.glsl amount mix; decoder zune-mirrored byte budgets +
  scan caps; queue reachable adoption with inspection parity +
  slice-97 legs (client redirect server tests, needs_adopt);
  audio started-device restart compare, codeword entry budget,
  transient-inclusive codebook estimate, resync CPU charge;
  scripts exact-token help passthrough, profile dir mapping,
  bracket-depth-aware version scan.
- **Scenescript**: shebang consumption to any line terminator +
  regex exit on all line terminators; named function-expression
  name charges. Regression test added.
- **Tests/CI**: ~+50 npm tests (1953); CI publish queue:max,
  paged isLatest lookup, fail-closed list errors. Two stale legs
  updated at integration above. Rust legs landed with prod agents
  (backend/steam/hosts/renderer-adjacent).

## Residuals carried

Windows full-workspace compile unverifiable here (per-crate
windows-msvc checks used); GUI runtime audit-only; scenescript
round35 parallel-load flake (serial passes); particles boids/path
operators unimplemented (documented since R49); all round-50
documented residuals carry forward.
