# Code-review round 45 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 44 (`4ca4c0e`).
Process: 100 fresh read-only slice reviews, ten parallel fix agents with
disjoint ownership, main-agent integration.

## Verification (at integration)

- `cargo test --workspace --locked` — 2051 passed, 0 failed, 1 ignored
  (round 44: 2043)
- `npm test` — 1620 passed (33 files; round 44: 1555)
- `npm run build` — clean
- `stash@{0}` ("r22wip-check") intact/unapplied.

Clean slices (27): 6, 8, 15, 18, 19, 29, 31, 35, 38, 39, 41, 48, 49, 52,
54, 55, 57, 61, 62, 66, 75, 76, 83, 84, 87, 90, 100. Duplicates deduped
(36/37 vanished preview, 1/2 pending-nav internals getter, 34/66 schema
checks, 91/94 albums shape legs are distinct store/mock angles).

## Integration work (main agent)

- `lib.rs`: watcher consumer now uses `begin_watcher_consumer_sync()`
  guard (in-flight counter) around `sync_library` instead of the bare
  cancelled check.
- `commands/steam.rs`: `abort_all_and_wait` drains detached pending
  kills via `truongpaper_steam::await_pending_kills_pub()` (30 s bound)
  after task drain, so no DepotDownloader child outlives quiesce.
- `SettingsView.tsx`: GpuPicker option labels guarded per entry
  (`gpuKindLabel` with `other` fallback, hostile entries skipped).
- `tests/propertyInspector.test.ts`: oversized-flood expectation
  updated to the 4096 output bound (round-45 prod behavior).
- `secrets.rs`: seeded-vault blank-put test leg added.

## Cluster outcomes (condensed)

- **Store/mock/App**: malformed-payload soft-fails at every settings
  boundary (no partial mutation/boot reject), entrypoint-aware strict
  seq coverage (chain-delayed writes at equal seq supersede),
  boolean-exact trust reads, rustTrim-empty fingerprints; landed-epoch
  gates for deferred photo events, entry-validated catalogs/albums,
  shape-guarded photo status, per-slug landed stamps, albumsSeq bumps;
  preset trim-match, validated event targets, getter-only internals
  replacement + callback/metadata/inert repair probes; visibility-seeded
  show epoch, single-read platform variant, sentinel-guarded tray
  reset; guarded App selectors/refs/dropdown; closed-update dedupe,
  membership-checked notify, per-caller clones, settled progress gate,
  function error text.
- **Views A**: drawn-keyed Photos Next claims, canonical type/pinned
  checks, loading sentinel; normalized retry/cancel/favorite/refresh
  invocations with finally-cleared marks/flights/refs (both download
  surfaces), active-gated recovery, this-card focus scoping;
  park-aware trust recheck retention; sign-out blur modal exemption;
  guarded error-map entries, carrier fallbacks; usable-QR gating
  (already), shape-guarded browse resolutions, source-aware retry
  labels, failed-page resubmit retry, page-draft signature resync.
- **Views B**: restore-time edit preservation by captured value,
  exception-safe playlist/preset validation, guarded stash/flag reads,
  hide-aware field inertness with focus-landed verification, drawn-
  keyed menu Next with landed verification, post-focus readOnly
  rechecks; synthetic-draw non-capture, live-list save guard; bounded
  memoized localization (High closed), guarded write-error callback,
  shell-routed modified links, raw-path file labels; sanitized drafts
  with malformed-means-dirty diffs, trim-matched playlist identity,
  string-only drawer titles, shared-removing registry checks, loading
  placeholders; guarded LocalImport DOM reads everywhere; single-
  incarnation escape tokens, media-only author evaluation with
  sheet state, reachable deep-focus fallback, registration-failure
  frame rescue.
- **Hosts**: dirty+marker-clearing vanished previews with engaged
  present_clear; OR-ed sound_dirty; epoch-rechecked stale-window
  removal; token+generation mark_not_loaded; smallest-stable-id clone
  migration renames; stderr-safe startup failure reporting; exact-cap
  scheduler bounds and required ready-token test pins.
- **Backend**: depth-aware quote starts, per-depth class stages,
  group-wrapped digit expansions, span `::` padding; junction-based
  Windows link recreation, canonical relative remapping, dead capture
  loop removal, lstat-first marker reads; twin-aware favorite inserts,
  validated preset properties, exact-first favorite lookups, tx-aware
  writes, numeric-canonical workshop equivalence; in-flight watcher
  sync drain; companion bindings (settings/sandbox XML, VB/VBA,
  PowerShell legacy, ar/WAD/RDP already), undecodable-photo draw-new
  fallback; canonical existing-id maps for backup staging/reapply;
  importing-aware synced upserts, raw-vault previous-account discovery,
  RAII folder claims (already); platform-missing verdicts distinct
  from unparseable, platform-independent tests; entry-time apply
  guards, post-await filter reloads, any-equivalent-enabled checks;
  swept-set iteration failures, tri-state unlink, strict JPEG tables,
  repin-first creation; deterministic capped caption titles (already);
  atomic live fallback persist + extended delete claim-check; f64
  elapsed, single-probe cursor dispatch; drawn-holds accent recheck,
  checked pixel products, stop-before-forget loser bridges; PK-typed
  schema verification with fail-closed defects, Windows file-index
  backup distinctness; BOM stripping (already); opener-forget
  companion spawn (via trusted account state).
- **Platform/preload**: bare-filename cwd fallback; typed CFArray
  element checks, incomplete-on-unreadable layer/onscreen/alpha;
  post-shutdown event drain, identity-keyed accent broadcast dedupe;
  called-only delivery records (High), setPaused generation rechecks,
  per-key clone isolation, length-preserving array clones, hole/null
  skipping in directory and random picks; fingerprint-spared source
  removals, ended-deferred thaw restarts.
- **Renderer**: segment-based const stripping, cross-stage name
  dedupe, real-comment linked scans, masked define stripping,
  once-only lighting stub, scalar-vector aliases, masked for-init
  and qualifier scans (High closed); typed scalar chains in wraps,
  `#undef` shadow handling, grouped unsized aliases, masked main
  search, struct-depth stack; f64 saturating eye offsets, unwrapped
  attachment leaves, composition-before-material classification;
  op-aware conditions demotion guard, combos unwrapped preference,
  per-component eye exponents; shared prewarm budgets, finite
  age/lifetime filters, cap-trimming reconcile, array vec3 parsing;
  raw-height scaling, coordinate-priced mvar estimates, last-duplicate
  searches; full-frame model copy gate, Copy-arm resync; held-exact
  timeline advancement in f64, multiplied-axis sprite collapse;
  clamp-safe shader params/masks/aspects; distinguishable direct-draw
  counters, warning/diagnostic-checked smoke with HDR readback,
  RAII smoke temp dir.
- **Steam/we/audio**: deeper-root close gates, cross-scope breakout
  `</p>`, template CDATA body discipline, template form p-closer;
  NaN-split progress buffering, real pubfile phrase mapping; S_FALSE
  COM balancing; saturating stale-sweep clocks; keyword-accurate
  text charges, prescan fail-closed walks (High), growth-peak vec
  charges; partial unsupported decks, boundary URL clears, saturating
  cooldowns; comma-segment sanitization, multi-key value unwraps;
  byte-parity blending endpoints, stale integration note correction;
  first-Y floor gate (already), block-model LUT charging, all-format
  capture conversion with config search; bounded fetch/stall aborts,
  iterable-return swallow, license directory handling, inline-TOML
  quote awareness, post-`--` `-r` handling, JSON5 escape parity,
  streaming pin hashes, help passthrough; pending-kills drain export.
- **Scenescript**: regex contexts after throw/block-close/control
  headers (2 High bypasses closed), catch-pattern charging,
  declaration-name charging, remaining bidi marks escaped.
- **Tests**: shape/ack/emit/clone/trim matrices for store+mock,
  RTN boundaries across fields; driven tray/next visibility legs,
  verified finally restores, virtualization boundary, fresh-import
  platform degradation; shadow-media insertion, SMIL faults,
  raw-playing freeze, harness prototype fidelity, observer crosses,
  volume accessor faults, seek crosses, stage append/restore crosses;
  collision/dup/slug export legs, real-field gate seeding, same-tick
  slice swaps, savingDraft guard, IME shield, light-load emit legs,
  QR corrupt legs, away-cycle legs, tail/pronoun pins; hidden-field
  matrix, QR usability shapes, albums failure UI, signature resync,
  hostile import doubles, listener isolation, window-getter install,
  auxiliary clicks; landed-suppression witnesses, rejecting-refresh
  loops, stale-rejection twins, NaN percents, strict seq boundaries,
  hostile GPU entries, http links, exact encodings; reserved-name
  storage parity, callback/metadata/inert install repairs, tray boot
  guard; snapshot reopen, log-flood slot, ready-token, exact-cap
  bounds, seeded blank secrets (last at integration).

## Residuals carried (documented, unchanged)

All round-44 residuals carry. Clean slices: 12 → 17 → 25 → 27. The
loop continues until a full round reports no issues anywhere.
Windows-target full-workspace compilation remains unverifiable here
(junction/file-index/audio-config Windows paths are signature- and
scratch-crate-verified).
