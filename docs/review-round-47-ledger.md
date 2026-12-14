# Code-review round 47 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 46 (`31d01ac`).
Process: 100 fresh read-only slice reviews, ten parallel fix agents with
disjoint ownership, main-agent integration.

## Verification (at integration)

- `cargo test --workspace --locked` — 2074 passed, 0 failed, 1 ignored
  (round 46: 2061)
- `npm test` — 1741 passed (33 files; round 46: 1675)
- `npm run build` — clean
- `stash@{0}` ("r22wip-check") intact/unapplied.

Clean slices (32): 5, 6, 9, 18, 23, 27, 28, 29, 31, 33, 35, 38, 39, 41, 46,
48, 52, 53, 54, 55, 56, 57, 59, 61, 62, 66, 72, 76, 81, 82, 83, 87, 90, 100
(33 by some counts incl. prelim-final duplicates at 5/7/14/78/81; deduped).

## Integration work (main agent)

- `useAppStore.ts` loadAll: monitors/playlist/preset slice validation
  (soft-fail preserving priors; presets settled-loaded semantics match
  the reject path), unified winner ordering already in.
- `applicationTrust.ts`: whitespace-only fingerprints read as missing.
- `TrayApp.tsx`: guarded error-map/activeSource/message reads.
- `AllWallpapersView.tsx`: retry toast suppressed after same-tick dismiss.
- `mockTauri.ts`: EVENT-holder repair re-reads the window holder and
  escalates to wholesale replace on identity change.
- `useAppStore.ts` `currentWallpaperForMonitor`: fully guarded with
  read-failure degrading photo to undefined (PlaybackBar parity).
- `SteamAuthModal.tsx`: 2FA had-focus record survives blur-to-body so
  the ack heading-park still fires with the form mounted on the QR tab;
  corresponding test pins updated to the round-47 mounted-form behavior.
- `scene_renderer.rs`: embedded container decode pre-charges
  `embedded_retained_bound` before constructing the decoder.
- `common_blending.h`: mode 3/8 scalar parity (endpoint `layer`,
  unclamped dodge base) in the bundled copy.

## Cluster outcomes (condensed)

- **Store/mock/App**: mop-up on every confirm-publish exit; validate
  -before-bump landings (monitors, wallpapers, albums, catalogs, photo
  status, playlists, presets), per-entry validation, landed-epoch
  deferred gates, per-slug stamp guards; chain-slot reservation before
  snapshot/optimistic writes; boolean-exact trust, blank-fingerprint
  refusal; verbatim trust keys, serde-parity event targets/names,
  behavioral installer probes, wholesale internals replacement;
  visibility-seeded show epoch, confirm/trust reset signals, guarded
  selectors/refs/dropdown; close dedupe, membership notify, clones,
  settled progress; guarded boot-error DOM legs.
- **Views A**: shared-claim Next held to item change, settle pending
  includes shared claims, settle-key clearing, landed-wins rollback;
  normalized download/favorite/retry/refresh invocations with
  finally-cleared marks/flights/refs, cancel-during-retry deferral
  completion, active-gated recovery, this-card scoping; park-aware
  trust recheck retirement, boolean-exact verdicts, snapshot adapters,
  validated summaries, guarded busy notifies, successor refocus on
  external emptying; guarded error entries, safe arrays; need2Fa
  mounted on QR tab, snapshot canvas matrix, attempt-keyed error tabs;
  shape-guarded browse pages/tiles/previews, source-aware labels.
- **Views B**: pre-write restore capture with revert clearing,
  exception-safe validation, guarded stash/flag/snapshot reads,
  trim-matched identities, scalar rollback targets, field-keyed
  export selection; shared toast double-click guard + synchronous undo
  latch; highlighted-item-only Space/Enter interception; drawn-keyed
  menu Next with landed verification, focus/readOnly rechecks,
  hidden-field inertness; synthetic-draw retention, live-list save
  guards, interval/mode/kind/transition validation, blur-commit on
  segment clicks; bounded memoized localization, guarded callbacks,
  shell-routed links, raw-path labels; sanitized drafts, existence/
  load-gated delete/undo, dirty-confirm detail, chained featured
  restore, trim-keyed park/delete-close, guarded drawer fields,
  loading placeholders; generation-keyed Escape timers, guarded DOM
  reads/calls everywhere; single-incarnation escape tokens, media-only
  author scans with sheet state, fingerprint cache keys, guarded
  cleanup/restore, reachable deep-focus fallback, failed-frame rescue.
- **Hosts**: dirty+marker-clearing vanished previews (verified),
  failure-arm layer/cache clears, span-toggle keep rule, OR-ed
  sound_dirty; epoch-bumping attach flips, stable-triple load order,
  currency-checked home queueing; pending-entry photo-default refresh;
  CG-space icon-scale picking; smallest-stable clone renames;
  stderr-safe startup logging; suspend-resume retry loop (round 46);
  exact-cap scheduler bounds, adjacency-pinned exit guard.
- **Backend**: assertion-preserving directive rewrites (upstream drops
  `\b{…}` fields regardless — documented residual), stacked-quantifier
  atoms, verbose comment/whitespace handling, spaced named groups,
  depth-0 escape splitting; canonical-first relative remapping,
  junction recreation, manifest union recapture, no-follow capped
  reads, O_NONBLOCK opens, ordered marker clears; canonical-key winner
  ranks, twin-aware favorites/presets/scrubs, tx-aware writes,
  validated preset properties, fast-path favorite lookups;
  generation-rechecked login spawns, owner-aware importing skips,
  pending-kills drains in quiesce/cancel paths, dual-name forget
  loops, atomic account writes; platform-missing verdicts; entry-time
  apply guards, post-await filter reloads, canonical removal checks;
  swept-set failure accounting, tri-state unlink, strict JPEG
  structure (defined-table checks at the SOS gate), repin-first
  creation; canonical title caps, unused-column drops; atomic live
  fallback persist + extended delete claim-check; f64 elapsed clock,
  single-probe cursor dispatch; drawn-holds accent recheck, checked
  pixel products, alpha-skipped accent sampling, stop-before-forget
  loser bridges; full-scan schema verification (defect wins, post-heal
  recheck), permission-repairing path healing with alternate backup
  names, Windows file-index identity; canonical album slugs at cache
  writes; marker-clear retry success conditions; contained login-item
  test pins, direct retry-guard tests.
- **Platform/preload**: bare-filename cwd, typed window-list elements,
  incomplete-on-unreadable layer/onscreen/alpha, creation-discriminated
  broadcast dedupe (documented same-everything residual), generation
  -tagged video events with pre-SetSource drains; called-only delivery
  accounting, post-record/post-mark generation rechecks, per-key clone
  isolation, length-preserving clones, hole/null skipping, once-guarded
  random invoke, undelivered-attempt watch retention; fingerprint
  -spared source removals, ended-deferred replay across reattach,
  per-record drain isolation, nested suspend save/restore, guarded
  thaw/reattach reads.
- **Renderer**: segment-based const stripping, cross-stage name dedupe,
  comment-aware scans with carried state, live-only require emission,
  whole-source texcoord masking, comment-aware prefix tracking,
  scalar-ctor widths, texSample2D widths; typed scalar chains in wraps,
  `#undef` shadow handling with carried comment state and brace-less
  prefixes, custom-type declarators, grouped alias conversion, masked
  main search, struct-depth stacks, nested-ternary bool fixes, fused
  -token sampler rejection, typedef-array aliases, struct-instance
  shadows; f64 saturating eye offsets, unwrapped attachment leaves,
  composition-first classification, animations re-sampled on property
  apply; op-aware conditions, combos unwrapping, per-component eye
  exponents, sole-array effect/material/texture flattening; shared
  prewarm budgets, finite particle fields, orphan-aware trimming, array
  vec3s with exponent rendering, canonical limitbehavior; height-scaled
  metrics, coordinate-priced delta estimates, last-duplicate searches,
  unknown-safe certifications, charged CFF operand pushes, wrapping
  animator time; clamped particle capacities, unconditional planner
  resyncs, load-failed allocation retries, remainder-covering spectrum
  groups, base-slot default textures, top-level full-frame copy gate;
  f64 timeline offsets with exact-frame preservation, bounded
  alignment scans, any-axis sprite collapse, f32-overflow-free deltas;
  conditioning-gated normal matrices; clamped shader params (filmgrain
  exponent); distinguishable direct-draw counters, warning/diagnostic
  -checked smoke with HDR readback, RAII smoke temp dir.
- **Steam/we/audio**: deeper-root close gates, cross-scope breakout
  handling, template CDATA discipline, tokenised template contents,
  abrupt doctype emission in quoted identifiers; NaN-split progress
  buffering, terminal phrase mappings, progress-exempt password
  prompts; S_FALSE COM balancing; redacted CDN errors, receiver-drop
  watcher exit, overlapped-handle span reads, Unknown verdicts for
  panicked probes, metadata-based event classification; saturating
  stale-sweep clocks; keyword-accurate text charges, fail-closed
  prescan walks, vec growth peaks; partial unsupported decks, boundary
  URL clears, saturating cooldowns; two-component JPEG acceptance,
  growth-peak entry charges, dims-returning decoders, bounded
  container decode export; alias-captured playbackmode, meta-key
  unwrapping, combos/effects/bind/texture/sound multi-key failure
  unwraps, comma-segment sanitization; blending endpoint/clamp parity
  in both copies, Darker/Lighter Color modes, cutout composite;
  sync-candidate MP3 bounds, long-block packet floors, first-Y floor
  gate, block-model LUT charging, all-format capture conversion with
  config search; bounded fetch/stall aborts, guarded license/rename
  cleanup, streaming pin hashes, quote-aware TOML, post-`--` `-r`,
  JSON5 escape parity, help passthrough (incl. clustered forms),
  sig-collection tolerance, temp cleanup on atomic-write failure;
  pending-kills drain export + host wiring (round 45/46).
- **Scenescript**: member-guarded keyword contexts, expression-body
  division, contextual default/of/extends handling, restricted
  -production line-terminator tracking, identifier-context await/
  yield/let handling, for-head `of` scoping (residuals documented:
  genuine await/yield regex operands misread as division);
  catch-pattern and declaration-name charging; remaining bidi marks
  escaped; log-flood slot liveness pinned.
- **Tests**: entry-malformed catalog/albums/photo-status/loadAll legs,
  malformed-ack synthesis, extended clone isolation, emit payload
  pins, NEL/FEFF trim matrix, RTN boundaries; driven tray/next/
  favorites legs, verified finally restores, virtualization boundary,
  fresh-import platform degradation; shadow-media insertion, SMIL
  faults, raw-playing freeze, harness prototype fidelity, observer
  crosses, volume accessor faults, seek crosses, stage append/restore
  crosses, ended-restart positives, prune-drain continuation; collision/
  slug-dup/deleting export legs, same-tick slice swaps, savingDraft
  choice guard, IME shield, light-load emit legs, quiet-filter legs;
  span-routed/rejected-but-landed Next, hidden-field matrix, QR
  usability shapes, albums failure UI, signature resync, hostile import
  doubles, listener isolation, window-getter install, auxiliary clicks;
  landed-suppression witnesses, rejecting-refresh loops, stale-rejection
  twins, NaN percents, strict seq boundaries, hostile GPU entries,
  http links, exact encodings; storage reserved-name parity, callback/
  metadata/inert install repairs, tray boot guard, reachable disclosure;
  direct retry/reservation/pending-kill legs, snapshot reopen, exact
  -cap bounds, seeded blank secrets, adjacency-pinned exit guard.

## Residuals carried (documented, unchanged)

All round-46 residuals carry, plus: `\b{start}`-family RUST_LOG field
directives are dropped by upstream's tokenizer with or without our
rewrite (skip-rewrite chosen; no wrong-matching literal); scenescript
genuine `await /re/`/`yield /re/` regex operands misread as division
(deliberate trade for identifier-division correctness); broadcast
dedupe cannot separate a same-thread/same-class successor reusing a
handle with identical title/rect/style within one broadcast (no
Win32 creation-stamp query exists). Windows-target full-workspace
compilation remains unverifiable here.
