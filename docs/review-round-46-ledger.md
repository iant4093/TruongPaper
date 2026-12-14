# Code-review round 46 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 45 (`cb25841`).
Process: 100 fresh read-only slice reviews, ten parallel fix agents with
disjoint ownership, main-agent integration.

## Verification (at integration)

- `cargo test --workspace --locked` — 2061 passed, 0 failed, 1 ignored
  (round 45: 2051)
- `npm test` — 1675 passed (33 files; round 45: 1620)
- `npm run build` — clean
- `stash@{0}` ("r22wip-check") intact/unapplied.

Clean slices (32): 5, 6, 23, 27, 28, 29, 31, 33, 35, 39, 40, 46, 48, 49,
52, 53, 54, 55, 56, 57, 59, 60, 61, 62, 69, 72, 76, 82, 83, 87, 90, 100.
Duplicates deduped (36/37 vanished preview, 34/66 schema scan).

## Integration work (main agent)

- `importLinks.ts`: terminal-segment workshop guard now also covers
  `/workshop/filedetails` (tests-agent pinned prod failure).
- `common_blending.h` (bundled): mode 3 endpoint is `layer` (scalar
  parity) and mode 8 drops the base clamp with `layer` endpoint —
  byte-parity with the we-formats fallback copy.
- Round-45 integration items from this round's agents (watcher-consumer
  guard, pending-kills drain) were already landed in round 45's commit;
  this round's agents built on them.

## Cluster outcomes (condensed)

- **Store/mock/App**: mop-up after every feedback publish path
  (reentrant asks settle instead of hanging); validate-before-bump
  landings for monitors/photos/wallpapers/albums/catalogs with entry
  validation, landed-epoch deferred gates, per-slug stamp guards;
  chain-slot reservation before optimistic settings writes; boolean
  -exact trust reads; preset trim-match, serde-parity event targets/
  names, behavioral installer probes (invoke/convert/callbacks/
  unregister), wholesale internals replacement, label-complete
  metadata repair; visibility-seeded show epoch, confirm/trust reset
  signals, guarded selectors/refs/dropdown, single-read platform
  variant; method-less close dedupe, membership-checked notify,
  per-caller clones, settled progress gate.
- **Views A**: shared-claim Next held to item change, settle pending
  includes shared claims, settle-key clearing on early returns,
  landed-wins featured rollback; normalized download/favorite/retry
  invocations, guarded dismiss/details, minted-focus clearing,
  active-gated recovery, initiation-ref clearing; boolean-exact trust
  badges, park-aware recheck retention, single platform read;
  snapshot-once GPU adapters with guarded kind labels, validated
  backup summaries, per-listener busy notifies, guarded cancel clears;
  safe error-map entries, guarded subscription arrays; 512px QR cap,
  guarded close action; browse page/item/tag shape guards, preview
  shape guards, null-resolve errors, still-current refocus.
- **Views B**: pre-write restore capture with revert clearing,
  exception-safe playlist/preset validation, guarded stash/flag reads,
  trim-matched wallpaper identity, scalar rollback targets, field-
  keyed export selection; one shared confirm/trust double-click guard
  (High closed) + successor banner guards; hidden-field inertness with
  focus/readOnly rechecks, drawn-keyed menu Next with landed
  verification, left-click-only activation; synthetic-draw retention
  in toggles, live-list save selection, interval/mode validation;
  bounded memoized localization, guarded callbacks, shell-routed
  modified links, raw-path labels; sanitized drafts, existence/load
  -gated delete/undo, dirty-confirm detail, guarded save results,
  chained featured-failure restore, trim-matched selectors, guarded
  drawer fields, non-undefined geometry evidence; guarded LocalImport
  event reads/calls/targets; correlated-token cleanup, media-only
  author scans with sheet state, fingerprint cache keys, guarded
  cleanup/restore, reachable deep-focus fallback, failed-frame rescue.
- **Hosts**: dirty+marker-clearing vanished previews with engaged
  present_clear; OR-ed sound_dirty; epoch-rechecked stale removal
  (attach flips bump epoch); stable-triple load-finish ordering;
  currency-checked home queueing; pending-entry photo-default refresh;
  CG-space icon-scale picking; smallest-stable clone renames; bounded
  watcher-sync drain wiring (round 45) plus pending-kills drain in
  quiesce paths; stderr-safe startup logging; exact-cap scheduler
  bounds, adjacency-pinned startup exit guard, required ready-token.
- **Backend**: depth-0 escape splitting, assertion preservation,
  de-captured quantifier repeats, stacked-quantifier atoms, verbose
  -mode whitespace, anti-reclassification wraps; canonical-first
  relative remapping, junction creation, manifest union recapture,
  no-follow capped reads, O_NONBLOCK opens, surfaced marker clears;
  unified winner ordering, canonical-equivalent playlist scrubs,
  twin-aware favorites, validated preset properties, fast-path
  favorite lookups, tx-aware writes; atomic account writes, dual-name
  forget loops, owner-aware importing skips, pending-kill drains in
  quiesce/cancel paths; distinct platform-missing verdicts; entry-time
  apply guards, post-await filter reloads, canonical None-safe
  removal checks; swept-set failure accounting, tri-state unlink,
  deep JPEG structure validation; alpha-aware accent sampling,
  stop-before-forget loser bridges; full-scan schema verification
  (defect wins over healable, post-heal recheck before stamp);
  distinct-file backup gates incl. Windows file-index identity;
  contained launch-at-login test pins, direct retry-guard tests.
- **Platform/preload**: bare-filename cwd, typed window-list elements,
  incomplete-on-unreadable layer/onscreen/alpha; NOEXPAND accent
  snapshots, creation-discriminated broadcast dedupe, generation
  -tagged video events; called-only delivery accounting (High),
  post-record/post-mark generation rechecks, per-key clone isolation,
  length-preserving clones, hole/null skipping, once-guarded random
  invoke, undelivered-attempt watch retention; fingerprint-spared
  source removals, ended-deferred replay across reattach, per-record
  drain isolation, nested suspend save/restore.
- **Renderer**: masked const/directive segmenting, comment-aware
  line splitting with carried state, live-only require emission,
  whole-source texcoord masking, comment-aware prefix tracking,
  scalar-ctor widths; typed scalar chains in wraps, `#undef` shadow
  handling with carried comment state and brace-less prefixes,
  custom-type declarators, grouped alias conversion, masked main
  search, struct-depth stacks, nested-ternary bool fixes; unwrapped
  attachment leaves, composition-first classification, f64 eye
  offsets; op-aware conditions, combos unwrapping, per-component
  eye exponents, sole-array effect entries; shared prewarm budgets,
  finite particle fields, orphan-aware trimming, array vec3s;
  height-scaled metrics, coordinate-priced delta estimates,
  last-duplicate table searches, unknown-safe certifications;
  clamped particle capacities, unconditional planner resyncs,
  load-failed allocation retries, remainder-covering spectrum groups;
  f64 timeline offsets with exact-frame preservation, bounded
  alignment scans, any-axis sprite collapse; conditioning-gated
  normal matrices; clamped shader params; base-slot default textures,
  distinguishable direct-draw counters, diagnostic-checked smoke.
- **Steam/we/audio**: deeper-root close gates, cross-scope breakout
  handling, template CDATA discipline, tokenised template contents;
  NaN-split progress buffering, terminal phrase mappings, progress
  -exempt password prompts; S_FALSE COM balancing; redacted CDN
  errors, receiver-drop watcher exit; saturating sweep clocks;
  keyword-accurate text charges, fail-closed prescan walks, vec
  growth peaks; partial unsupported decks, boundary URL clears,
  saturating cooldowns; two-component JPEG acceptance, growth-peak
  entry charges, dims-returning decoders (already integrated);
  playbackmode alias capture via helper struct, meta-key unwrapping,
  combos/effects/bind/texture/sound sole-array flattening; blending
  endpoint/clamp parity in both copies; sync-candidate MP3 bounds,
  long-block packet floors, all-format capture conversion with
  config search; bounded fetch/stall aborts, guarded license/rename
  cleanup, streaming pin hashes, quote-aware TOML, post-`--` `-r`,
  JSON5 escape parity, help passthrough, sig-collection tolerance,
  temp cleanup on atomic-write failure.
- **Scenescript**: member/dot-guarded keyword contexts, expression
  -body division, contextual default/of/extends handling, restricted
  -production line-terminator tracking (4 High bypasses closed);
  catch-pattern and declaration-name charging; remaining bidi marks
  escaped; log-flood slot liveness pinned.
- **Tests**: entry-malformed catalog/albums/photo-status legs,
  malformed-ack synthesis, extended clone isolation, emit payload
  pins, NEL/FEFF trim matrix; driven tray/next/favorite legs,
  verified finally restores, fresh-import platform degradation,
  virtualization boundary; shadow-media insertion, SMIL faults,
  raw-playing freeze, harness prototype fidelity, observer crosses,
  nested suspend, stage crosses; collision/slug-dup/deleting export
  legs, same-tick slice swaps, savingDraft choice guard, IME shield,
  light-load emit legs, quiet-filter clearing-on-success legs;
  span-routed/rejected-but-landed menu Next, hidden-field matrix,
  QR usability shapes, albums failure UI, signature resync, hostile
  import doubles, listener isolation, window-getter install,
  auxiliary clicks; landed-suppression witnesses, rejecting-refresh
  loops, stale-rejection twins, NaN percents, strict seq boundaries,
  hostile GPU entries, http links, exact encodings; storage
  reserved-name parity, callback/metadata/inert install repairs,
  tray boot guard, reachable disclosure (already); Rust-side direct
  retry/reservation/pending-kill legs assigned to crate agents.

## Residuals carried (documented, unchanged)

All round-45 residuals carry. Clean slices: 12 → 17 → 25 → 27 → 32.
The loop continues until a full round reports no issues anywhere.
Windows-target full-workspace compilation remains unverifiable here.
