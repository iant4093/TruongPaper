# Code-review round 41 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 40 (`cb735df`).
Process: 100 fresh read-only slice reviews, ten parallel fix agents with
disjoint ownership, main-agent integration.

## Verification (at integration)

- `cargo test --workspace --locked` — 1998 passed, 0 failed, 1 ignored
  (round 40: 1962)
- `npm test` — 1358 passed (30 files; round 40: 1333)
- `npm run build` — clean
- `stash@{0}` ("r22wip-check") intact/unapplied.

## Integration work (main agent)

- `wallpaper-stage.js`: subframe gate on cover re-append (test pin).
- `importLinks.ts`: terminal-segment guard extended to steam-scheme /
  slash-bearing CommunityFilePage forms without `/album/` (test pin).
- `SteamAuthModal.tsx`: submit label reverted to `steamSigningIn`-keyed
  (disabled gating retained) — the busy-label variant broke 18 test
  locators for a cosmetic distinction; residual documented below.
- Caption dedupe aligned to Rust first-wins in store + mock (deserializer
  contains-key guard), incl. mock duplicate-skip before validation;
  `tests/mockTauri.test.ts` cap expectation updated to wire-order first-64.
- `tests/photoCaption.test.tsx`: mockImplementation cast fix for the new
  catalog leg typing.
- `scripts/bundle-depotdownloader.mjs`: JSDoc Promise<void> annotations
  for the streaming-download write/end promises (node typecheck).

## Cluster outcomes (condensed)

- **Store/feedback/mock/App**: case-insensitive album marker in all ports;
  wire-order trimmed caption canonicalization; wire-roundtripped patch
  snapshot taken once; deferred mirror merge removed in favor of
  read-converge; fingerprint rustTrim; dismiss-style promotion after settle
  replace fallback; suffix tokens settled post-verify; replace-mode settle
  last resort; mop-up after promotion publishes; mock budget-before-fetch,
  catalog budget text, title sanitize, hasOwn reads, playlist trim
  resolution, unconditional spanSourceId stamping, cloned handler returns,
  logged listener isolation; guarded boundary console/onError/cleanup;
  selector shape guards; hook-free tray banner boundary wrapping;
  closed-guard notify, promise-normalized appVersion, guarded retry delay,
  non-nullish throw fallback, finite string fields; failed-only lazy
  rotation (already); shell boundary reset (already via subscription).
- **Views A**: canonical saved slugs; landed-wins featured toggle;
  hasOwn fit-mode/current-photo lookups; canonical type labels/guards in
  Steam + AllWallpapers (High crash closed); event-target-first away
  resolution in both download surfaces; spanSourceMonitor evidence tiers
  (backend id → geometry (0,0)-or-first → non-default routed group →
  span-mode primary fallback) consumed by PlaybackBar with evidence gate;
  own-entry removal verification via changed receipts; click-time Next
  identity snapshots; sync busy rechecks everywhere (export/import/install/
  check/hotkeys); Install disabled while saving; progress cleared in
  finally; auth inputs disabled during cancel-await; star/VirtualGrid
  record hygiene; per-tick cached modal queries.
- **Views B**: import post-confirm gate recheck; edit existence recheck;
  trimmed snapshot ids; scalar-only rollback priors; guarded error reads;
  answered-latch reset on occupant change/failure; sliding evidence-gated
  double-click guard (600ms, blocked attempts refresh anchor);
  primitive banner deps; guarded rect reads; UTF-16-unit maxLength;
  live Next closure rebuilds; top-layer-gated focus; Unicode identifiers;
  seq-owned queued-pick clearing; blur/Enter-only photos commits (+fraction
  rejection); claim-time routing snapshots for Next; refcounted drawer
  apply registry + entry guards; panelDisabled incl. ready gate; guarded
  selectors; existence-checked parking with incarnation purge; canonical
  classifier + backdrop guards in preview; whitespace-safe LocalImport
  errors; token retargeting on flush (no phantom layers); guarded dialog
  ref reads (all sites); body-capture tracker preference (exit-deferred);
  guarded+verified final restore; strided author-rule signatures;
  trap-entry iframe rescans.
- **Hosts**: installed-canvas tracking (already); preservable-load guard
  ignoring stale ready scenes; pending_error on photo/webview failures;
  same-gen retry-counter preservation; macOS insert-race deferral with
  grace; policy reapply on recreation (verified); raw-evidence macOS
  holds (verified); crash-candidate folding into bridge changed + step-4
  dirty marking; WorkerW bit re-read; dialog grace sender retention +
  failure-class advice; tray Y-flip, context-menu blur discrimination,
  blur-hide consumption, rebuild placement recompute + shown recheck;
  media-key leak cleanup on register error + classified failure messages;
  pre-flip clock guards (platform); pin/generation-keyed temp sweeps with
  pid-liveness (below).
- **Backend**: depth-gated trim boundaries; custom directive construction
  (quantifier expansion, literal escaping); verbatim name whitespace;
  effective salvage budgets; persisted pre-move link manifest (crash-
  resume); normalized moved-link detection; uncollapsed suffix keys;
  escape-then-reenter detection; absolute link target remapping; bounded
  merge recursion; Unicode playlist resolution in SQL paths; trimmed
  monitor source ids; padded-source delete cleanup; reparse-point Windows
  project opens; max-folded generation bumps (High root, library side);
  tombstone re-snapshot; transactional local upserts; companion bindings
  (disk images, web spellings, server pages, VPK/Bethesda, server configs,
  JVM launchers, shader stages already); library-index synthesis for
  pending sources; aggregate reapply caps; favorites-blob warnings;
  dropped-source tallies; continue-past-cap direct staging; retained
  over-cap pending presets; per-field pending salvage; validated-backup
  recovery with delete recheck; marker rename retries; account re-read
  under write lock; concurrent quiesce drain; GG title fallback;
  two-pass relaunch with liveness poll; atomic log rotation; writable-log
  redirect fallback; all-404 feed verdict; endpoint templating; body-
  parsed feed status; per-group filter reloads in rotation; per-field
  album metadata preservation; post-loop unfiltered refill pass;
  token-before-swap retry guard; accent refresh on preset schemecolor;
  stable-level percent decoding (already); caption key trimming (already
  core); sanitized pending favorites with full duplicate purge.
- **Platform/preload**: subframe conceal gate; cover re-append (final
  subframe gate at integration); defined-before-conceal entry points;
  guarded clocks before pause flip; per-entry frame cancel/schedule
  guards; per-root prune guards; always-propagate adjustments; guarded
  timer/idle/subframe installs; tracked HWND retention through failed
  attaches (proven-dead/foreign only clears) with Option pid ownership;
  per-dimension plausibility bounds (verified); cloaked-window exclusion;
  generation-keyed setPaused (already); sync reorder (already); safe
  console (already); deliveredMatchesSince guard; prototype-walk caps
  (already); unknown-snapshot directory reconcile; ZZ sentinel stripping;
  empty-subtag filtering.
- **Renderer**: masked directive/include/define/combo/join scans;
  struct-body exclusions across all declared scans; same-type duplicate
  int fns kept; outermost comment-JSON selection; comment-tokenized
  scalar decls; wrapped const joining; split function headers; struct
  instances at definition (incl. anonymous); matrix column widths;
  for-init extra vars; layout skips in remaining scans; location
  renumbering with array counts + strict decimal parsing; sole-value
  graph unwrapping; placeholder sound fallthrough (verified); live
  anchor/sound bindings (verified); wrapped-null ortho; rotated GIF fit;
  depthtest solid suffix; exponent-split rescaling for eye/orientation/
  mirrored inverse with cumulative tracking; binding-shaped camera
  objects; raw-first conditions (verified); usability-based condition
  selection; trimmed combo/constant keys; dedupe-then-cap collections;
  1MiB total fingerprint budget across ranges; per-face directory sample
  shares; legacy-only kern charges (already); memo-bounded resync with
  genuine-None distinction; horizon-aligned name caps; linear dotted-I
  stripping (we-formats twin in steam scope); capped text lines;
  SAT sprite collapse with correct V axis + f64 projections; canonical
  model floats (verified); shared f64 inverses; capped timeline keys +
  binary-search sampling; exact frozen frames preserved across
  play→pause; play() no-op when already playing; RG88 `.a` reads with
  WithMask `.g` preservation; R8 float return; pre-clamp NaN tests;
  size-guarded effect divisions; production-layout smoke incl.
  bounded-rewrite asserts and variant coverage; local tp* effect copies.
- **Steam/we/audio**: slot-stable blocker cache (no rebuild); `dialog`
  special (verified); in-select modes (ordinary/template/foreign) with
  raw-text gating and popping starters; svg/math gating; foreign select
  stops; script end-tag exemption; hr select-only close; password-less
  stdin shutdown (verified); stateful prompt-scan chunk filter; retained
  unexpired kill handles (verified); offset-aware CIM compares at all
  sites; passwd struct per-platform sizing (High UB closed) with ERANGE
  growth; CoInitializeEx guard; tag-varint bounds; BFS visited-by-depth;
  inter-IDAT ancillary charging incl. post-final-IDAT peek-only rule;
  telescoping growth charges; full-remainder gain-map charges; early
  ancillary length caps; generic-error partial syncs (all arms log-and-
  continue); keyed unpersisted-downloads (verified); linear dot stripping
  (verified); cache-first mdl budget; µ-law GUID Data1=4 (verified);
  8-byte packet floors (verified); block_align gate+charge (verified);
  serial caps (verified); u32-mirrored Vorbis lookup-1 pow with dims≥32
  rejection (High); declared-length WAV packet charges; TEXB0004
  conditional layout; prefix-only no-observe (verified);
  TOML whitespace-tolerant headers; literal `~/` include joins; locked-
  stale digest credit; streaming download with cap; temp-file cleanup
  sweeps; trimmed env values; fresh-copy exec verification (already).
- **Scenescript**: WeakMap/WeakSet counted wrappers (already High);
  String.concat total-length cap with single-allocation join;
  Array.concat summed-length cap; JS-loop indexOf/includes/lastIndexOf
  over pinned snapshots; default-sort byte-budget snapshot routing;
  normalize combining-mark budget; Object.assign total-key prescan;
  Math.min/max operand-byte budgets. Residuals: BigInt primitive
  arithmetic/abstract conversion bounded only by memory limit (no engine
  hook — documented in code); Proxy ownKeys >4096 default-trap proxies
  RangeError (documented).
- **Tests**: ancestor-lock structural pin; actual-serialization mock;
  distinct seed/reread captions; stub-assert relocation; body-marker
  waits; seeded baselines; own-try restores; jsdom focus-drop simulation;
  entry-transform rects; held-gate timer origin; press-origin legs;
  queue resets (round11/photoCaption/photoSchemeColor); checkMock default
  reinstall; rAF id offset; node storage stub parity + Node25 shapes;
  native timer throw legs; top-frame gate legs; pendingAttempts
  exhaustion legs; cover re-append legs; page-suspended poison legs;
  event/onPlay poison legs; ctor/connect accessor legs; timing-trap
  accessor leg; retention/resync asserts; banner Undo clicks; Undo
  eviction exemption; stationary resample; overlap twins; close-disabled
  asserts; non-vacuous banner asserts; double-click guard legs; rect-throw
  leg; snapshot-churn leg; hostile queue seed leg; download cap finally-
  release; same-tick legs (export/import/install/check); Settings Retry
  legs (success + failed twin); canonical trust legs incl. NEL/FEFF;
  returned-fingerprint legs; same-id/different-title leg; onSave submit
  legs; export gate/caps/invalid/duplicate refusals; export-write failure
  leg; transient-404 twin; playlistsBusy legs; reconciliation leg;
  settle-refocus legs; operand-isolation legs; superseded-failure leg;
  slug numbering/twins; distinct-error rollback; cancel anchors; exact
  playlist contents; body-focus pin; catalog canonical leg; CommunityFilePage
  guard legs; singular plural legs; Applications chip leg; orientation
  false twin; bidirectional pause-changed legs; CI exactly-one installer +
  non-empty sig checks.

## Residuals carried (unchanged, documented)

All round-40 residuals carry, plus: span-mode primary fallback in
`spanSourceMonitor` when no backend/geometry/group evidence has landed
(non-primary ineligible origin indistinguishable until reload stamps
`spanSourceId`); SteamAuthModal submit label does not show a busy state
during the cancel-await window (disabled gating retained); BigInt
primitive conversion residual (above); Windows-target full-workspace
compilation remains unverifiable here.
