# Code-review round 48 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 47 (`aabf487`).
Process: 100 fresh read-only slice reviews, ten parallel fix agents with
disjoint ownership, main-agent integration.

## Verification (at integration)

- `cargo test --workspace --locked` — all suites pass except the known
  scenescript round35 scanner test, which flakes under parallel load and
  passes standalone and in a full serial scenescript run (181 passed).
  Approx. 2,090+ passed (round 47: 2074).
- `npm test` — 1790 passed (33 files; round 47: 1741)
- `npm run build` — clean
- `cargo fmt --all` applied; `stash@{0}` ("r22wip-check") intact/unapplied.

Clean/verify-only slices (final reports): 5, 6, 9, 15, 23, 27, 28, 29,
31, 32, 33, 35, 38, 40, 41, 45, 46, 47, 49, 51, 54, 55, 56, 57, 61, 62,
63, 66, 72, 76, 83, 84, 87, 90, 100. All other slices had at least one
finding; prelim/final duplicates deduped (final supersedes prelim).

## Integration work (main agent)

- `useAppStore.ts` `legacyAlbumsToMigrate`: blank/whitespace-only slugs
  (rustTrim-empty) are skipped in both backend and legacy loops, matching
  the round-48 test pins (non-string slugs were already dropped).
- `PropertyInspector.tsx`: file-dialog results that are empty or
  whitespace-only are treated as cancel (no property write); added the
  missing `rustTrim` import.
- `scene_renderer.rs` WGSL blending fallback: mode 3 uses the exact
  endpoint `layer` (select on `l <= 0`, unclamped dodge base) and mode 8
  selects `l` at `l >= 1`, matching the GLSL scalar parity landed in
  round 46/47 (the steam agent flagged the remaining `max(l, 1e-4)`
  guard as outside its ownership).
- `.github/workflows/ci.yml`: macOS smoke step added (runs
  `cargo run --example wallpaper_smoke` without the Windows Progman
  probe env), per the renderer agent's report-only item.
- `applicationTrust.ts` boolean-exact verdicts (store agent): the
  round-47 truthy-nonboolean pin was rewritten by the tests agent to
  the `=== true` doctrine.
- `store.test.ts` legacy-migration identity pins updated to the
  snapshot-copy semantics (values equal, references differ).

## Cluster outcomes (condensed)

- **Store/mock/App**: feedback dismiss replace fallback presence
  recheck; legacy-migration plain-snapshot capture with shape-throw
  retryable distinction (no MIGRATED_KEY write on getter-throw);
  `wallpaper://changed` captured id/title snapshot for deferred flush;
  loadAll snapshot-validated merge/spend; delete-recovery captured ids;
  `currentWallpaperForMonitor` per-half guarded reads; `steam_account`
  string|null shape guard at all landings; verbatim trust key in the
  mock spawn gate; svgThumb XML-escaping; playlist_save seq-form
  single-read elements; installer field-by-field repair on
  non-configurable window fields, data-delivering callback probe,
  async-rejecting/timeout invoke probe with boot awaits; guarded
  reload/reportModalError/drawer-escape/opener writes; boot appended
  flag only on actual append; updates install re-verifies usable
  methods and rejects non-string appVersion; TrayApp guarded reads.
- **Views A**: module-shared load-retry flight guards with
  disabled-drop successor refocus; per-button retry guards in
  AllWallpapers; MonitorsView guarded activeSource/coords/labels/
  clone-verify keys/titles/dims; SettingsView restore snapshot,
  rustTrim non-string guards, GpuPicker value normalization;
  PlaybackBar safe dismiss, guarded playlist find and hasOwn maps;
  SteamAuthModal seen-error stamp retention, canvas need2Fa dep,
  draw-failure retry state; WorkshopBrowser integer page/totalItems
  guards, guarded apply revalidation and tracking wrapper;
  WallpaperCard/VirtualGrid guarded observer/ResizeObserver teardown.
- **Views B**: PlaylistsView canonical seq-form export drives presets/
  caps/dup loop/file, sanitize-normalized changed-elsewhere compare,
  delete/undo incarnation fingerprints, guarded exporting notify with
  finally releases; ContextMenu intentLost recheck after focus and
  before selection reads; PlaylistEditor sanitized draft items/
  wallpapers, sparse-title and photo-type fallbacks, limit hint held
  until a photos commit succeeds; PresetBar malformed-save validation
  preserving the typed name; SourceDetails/Drawer trim-keyed delete
  close and parks, strengthened save trust gate, guarded remaining
  reads, toast name snapshots; LocalImport per-leg guarded listener
  registration/cleanup and string dialog results; useModalFocus
  ancestor-chain fingerprint (depth 4), widened bounds, media range
  feature parsing in both copies, per-element guarded focusable walk.
- **Hosts/desktop**: `finish_scene` success clears same-pass
  `pending_error`; scheduler due-retry renderable gate exempts
  `plan_runs_despite_suspended` retries; power seeding emits all
  pauses before resumes; workshop watcher uses the re-scanning roots
  provider plus a fixed app-dir watcher with shutdown drain.
- **Backend cmds**: main.rs verbose `#`-comment-aware field scanners,
  comment-stripped directive rebuild, group_verbose_state and
  spaced-named-group single-pass fixes, x-mode quantifier/escape
  whitespace; data_dir coverage/rename typeof parity, physical
  intermediate-symlink resolution, clear_marker both-gone success
  with marker rewrite on manifest failure, lexically-cancelled
  moved-link prefix; monitor photo-fallback post-show persisted
  recheck, companion extensions (.cljs/.cljc/.tm/.pyo/.gawk/.lisp/.lsp);
  backup pending-key canonical cache and properties union by key;
  wallpaper_preview DHT Kraft oversubscription reject; lock_screen
  WinRT on a fresh MTA thread per attempt (RPC_E_CHANGED_MODE retry);
  scene_runtime ownerless-readback tombstone/accept after exhausted
  re-strikes; core alt-backup distinctness, INT-before-TEXT affinity,
  expression index columns included; library any-aside pending check
  and resolved-id workshop NULL; protocol percent-decode to stable
  output (≤16 levels).
- **Platform/playback**: stored-window plausibility requires
  GW_OWNER-null unowned; preload replay unmark-on-listener-switch,
  per-iteration generation recapture, dispatch/setPaused listener
  rechecks, Math.random range validation in the shuffle; playback
  guarded `paused` reads in pauseMedia/play and rejection cleanup,
  stage reveal guard armed before DOM reads.
- **Renderer**: preprocessor 3-valued `#if` evaluator
  (comparisons/compounds), modulo call widths via fn_returns,
  sampling-call width lists (textureOffset/texelFetch/textureGather),
  comment-aware const/uniform scans, whole-source masked linked
  varying vertex scan, directive-wrapped sampler hoisting; compat
  shadow qualifiers incl. varying/attribute, unterminated-tail
  struct-close carry, conditional macro-active snapshots, prefix
  fallthrough to recorded widths, comment-tolerant varying
  localization, struct-ctor bool arg typing; scene_graph multi-key
  objects failure-unwrap, view-matrix determinant check, trimmed
  paths; scene_assets/camera multi-key failure-unwrap at roots,
  scalars, lists, textures, combos, camera objects; particles
  BigNumber exponent rendering, top-level wrapped vec3 unwrap,
  charged identity by particle id; compositor full-frame flag from
  shader-comment defaults; timeline non-finite set_frame preserves
  the shown exact frame; shine EDGES clamp, filmgrain frame modulo;
  smoke bloom + predecode load path + production particle layout GPU
  test.
- **Steam/photo/we/audio**: browse template pop-through, table
  insertion auto-close and CDATA `]` frameset-ok; sidecar progress
  exemption before password send, bounded-command reap on wait
  error; account_store varint overflow rejection; we binary probe
  drop before second decode and cap-parameterized retained bound;
  scene_schema multi-key condition/name/user/script failure-unwrap;
  audio Vorbis/OggFLAC ident retention on failed BOS detect and
  zero-length codebook rejection; core-assets dir memoized with TTL
  + mtime signature; libraryfolders absolute-only paths.
- **Scenescript**: bare `extends` after ASI is an identifier (line-
  terminator tracking); await/yield no longer makes a following
  function/class statement-position; `\uXXXX`/`\u{...}` escapes
  tokenize as identifier chars; newline-ASI decl-frame pop requires
  expression-complete prev token and treats `{`/identifier
  continuations as frame-keeping. 47-payload regression test added.
- **Tests/CI**: store legs for truthy-nonboolean trust, whitespace
  fingerprints, malformed loadAll/settings/diagnostics payloads,
  remaining isValidWallpaperList sites, per-half changed guards,
  shell-open scope matrix, verbatim trust cross-spellings; views
  finally-verifies and act-wrapped stub restores; playback
  throwing-getter thaw/reattach legs; round11–13 light-malformed,
  PresetBar, landed-write, export-guard and keyboard legs; misc
  QR-dimension, away-mid-check, cache-limit, LocalImport callback,
  ContextMenu flip, 6-column legs; misc2 cancel-during-retry,
  settle-focus drop replay, WriteQueue boundaries, sort, omnibar
  preprocessing, Dropdown Tab; harness sessionStorage reserved-name
  interface-wins, prototype order, symbol defines, installer probes.
  Two legs initially failed against prod (blank-slug migration,
  empty dialog result) and were fixed at integration above.

## Residuals carried (unchanged from round 47 ledger unless noted)

Windows-target full-workspace compile remains unverifiable on this Mac;
GUI/runtime behaviour audit-verified only; scenescript round35 test
flakes under parallel load (passes standalone/serial); all round-47
documented residuals carry forward.
