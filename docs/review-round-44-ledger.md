# Code-review round 44 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 43 (`3a25d94`).
Process: 100 fresh read-only slice reviews, ten parallel fix agents with
disjoint ownership, main-agent integration.

## Verification (at integration)

- `cargo test --workspace --locked` — 2043 passed, 0 failed, 1 ignored
  (round 43: 2022)
- `npm test` — 1555 passed (32 files; round 43: 1502)
- `npm run build` — clean
- `stash@{0}` ("r22wip-check") intact/unapplied.

Clean slices (25): 3, 6, 8, 13, 15, 22, 27, 29, 31, 35, 39, 44, 48, 55,
58, 59, 61, 62, 66, 75, 82, 83, 85, 87, 90. Duplicates deduped (36/37
upload arm, 1/2 drawer-hide, 34/66 stamped schema).

## Integration work (main agent)

- `lib.rs`: watcher consumer checks `watcher_consumer_cancelled()`
  before `sync_library` (backend follow-up) so queued notifications
  can't sync across the shutdown checkpoint.
- `scene_renderer.rs`: embedded/native tex decode switched to
  `decode_tex_mipmap_to_rgba8_with_dims`, sizing textures from the
  decoded dims (TGA/embedded dims may differ from the mip record).
- `mockTauri.ts` installer: replaces the internals object wholesale
  before reinstall so a getter-only callback field can't make
  `mockIPC`/`mockWindows` throw (tests-agent pinned failure).
- `display_identity.rs` test corrected at integration: exact
  identity/GDI count parity false-fails cloned topologies (several
  target ids share one GDI name) — now asserts non-empty, every
  identity names a connected GDI device, every device appears.

## Cluster outcomes (condensed)

- **Store/mock/App**: shape-guarded album/catalog/import landings
  (High closed: malformed albums no longer write the migrated flag or
  delete legacy keys), strict migration flag; pinned-target span
  routing, trimmed blacklist/lookups everywhere, deterministic
  pre-track shutdown refusal; callback-field partial repair; guarded
  drawer-hide/settle/setState paths, single-read platform, subscription
  -only boundary reset (App + tray), guarded write-error dismissal;
  dropped-update close, per-listener payload clones.
- **Views A**: live refill/busy rechecks on every handler (toggles,
  export-family, steam auth), normalized invokes and adapter entries,
  module-shared check sequence; guarded selector fallback fields,
  claim-keyed retry gating, verification inside pending scope,
  shape-guarded LoadErrors; 2FA attempt bumps on close, verifying tab
  lock, usable-QR render gating, guarded canvas reads; NaN-safe
  percent everywhere; page-jump resync on query change.
- **Views B**: occurrence-accurate export tails, non-cancelled failure
  counts, trim-matched usedBy, guarded draft trims; hidden-field
  inertness + focus-landed verification before execCommand fallbacks,
  left-click-only activation; O(n) group membership, memoized markdown
  bracket scans (High closed); sanitized playlist drafts with
  malformed-means-dirty stash diffs, shared-removing registry checks,
  loading placeholders; exception-safe shared-busy pick, armed Escape
  repeats, guarded focus/rect/timer legs; latch-after-install frame
  listeners with per-frame scan isolation, guarded neighbour searches.
- **Hosts**: span-source generation resolution already in; vanished
  preview now resets content/diag (previous scene no longer lingers);
  fresh-properties desc write-back; host-currency scene install gate;
  streak-recorded reveal retries; single-snapshot preview deferral;
  transition-only span-move carry (transition_secs only); symlink-
  aware scene revision hashing; CG work-rect bottom-inset conversion;
  strict-setting migration loaders (undecodable = fail-closed);
  independent suspend/resume retry loop.
- **Backend**: paren frames everywhere, `]`-first class rule, O(1)
  brace-depth tracking; relative-escape link remapping, lexical
  escape guards, capped no-follow marker reads; trim-resolved
  wallpaper upserts/lists/favorites/presets, tx-or-savepoint deletes;
  watcher-cancel flag shared with lib consumer, integral fpsCap,
  cleared-not-truncated hotkeys; visited-symlink fallthrough fix, ar/
  WAD/RDP bindings; null-adjustment preservation, merge-aware pending
  charging; signed-in GG bootstrap, incomplete activity walks, account
  re-reads, RAII deleting-folder claims; platform-key feed verdicts;
  drawn-entry blacklist protection for any routed entry, trimmed ids,
  locked skip-mismatched reload, blurhash preservation; swept-set
  failure accounting, tri-state Unix unlink, strict JPEG structure,
  repin-before-create; canonical capped title reads, unused-column
  drop; atomic live-fallback persist, extended delete rescan passes;
  f64 elapsed clock, single cursor probe; offloaded loser joins;
  case-insensitive schema verification, distinct backup snapshots,
  PK columns in expectations.
- **Platform/preload**: incomplete layer/bounds -> unknown cursor
  lists; NOEXPAND accent snapshots; unknown-sentinel adoption with
  last-known-fn preservation, setPaused plain-read fallback,
  post-record generation rechecks, per-key clone guards, stale-handler
  delivery aborts, sparse-hole skipping; per-record source-reset
  isolation, guarded AudioNode listener, nested host-suspend token
  save/restore; non-vacuous windows video/identity tests (identity
  parity corrected at integration).
- **Renderer**: block-comment-aware join/masked terminators (3 High
  closed), unioned cross-stage defines, masked assignment detection,
  located scalar varyings, extended cast folding; inheritedtype
  continuator widths, arbitrary-depth index widths, struct-aware
  scalar splats, struct exclusions; trimmed `.mdl`, segment-boundary
  solid/composition matches; smart conditions fallback, per-component
  exponent eye rebalance; step-wide transition budget (High),
  lazy/reused follow-parent map; gated mvar work estimates, charged
  hash verification, deduped key-table hashing, unknown-safe successor
  certification; 16384 particle clamp, planner resync ordering,
  load-failed allocation retries, remainder-covering spectrum groups;
  held-exact preserving samples, bounded alignment scans; affine-only
  bind degeneracy; smoothstep edge clamps, visible-resolution aspects;
  RGBA-sRGB overlay pairing, full model descriptor cross-product,
  warning-threading GPU harness, RAII smoke temp dir.
- **Steam/we/audio**: cross-truncation and cross-stack barrier/current
  -node completion in browse (3 High), integration-point loop bounds;
  plausible preview fields, canonical sync ids; NaN-progress exemption;
  overlapped-handle span reads on Windows, Unknown verdicts for panicked
  probes, metadata-based event classification; saturating stale sweep;
  keyword-expansion and vec-growth peak charges, slice-skip exemptions;
  partial-sync unsupported decks, boundary URL clears, saturating
  cooldowns; colour-map retained charge, dims-returning decoders;
  playbackmode alias capture, meta-key unwrapping, combos/effects/bind
  sole-array flattening; endpoint blending parity completed; first-Y
  floor gate (High), block-model LUT charging; bounded fetch/stall
  aborts, capped license reads, age-only sweeps, src-tauri CARGO_HOME,
  JSON5/TOML strictness, dead feather term removal.
- **Scenescript**: property-script prescan before Module::declare,
  parameter counting across eval/Function/constructors (caps before
  native quadratic compile); Zl/Zp + bidi controls escaped in logs.
- **Tests**: RTN boundaries across fields, NEL/FEFF trims, astral
  exact bounds, extended clone isolation, emit payload pins, URL-form
  positives, bogus-first captions, shutdown precedence; driven
  tray/buttons/comboboxes, rejecting-sync and clear-history legs,
  verified finally restores, virtualization threshold pin; shadow-media
  insertion, SMIL rAF faults, raw-playing pause, harness instanceof
  fidelity, observer double-faults, volume accessor faults, seek
  crosses, subframe tagName faults; collision/slug-dup export legs,
  real albumsLoadFailed seeding, same-tick slice swap, savingDraft
  choice guard, inspector Escape repeats, during-flight applied-id,
  queued-pick clearing, light-load repair; latch retries, method-pair
  legs, click gates, stored-empty conditions, hostile error text,
  toggle rechecks, sync-throw invokes; settle witnesses, lazy-view
  platform degradation, predicate throws, unmount-in-flight loads,
  prefix boundaries; reserved-name storage parity (Proxy stub),
  callback partial reinstalls, tray boot guard; reachable >60-commit
  disclosure via full-range count.

## Residuals carried (documented, unchanged)

All round-43 residuals carry. Clean-slice count is rising (12 → 17 →
25 over rounds 42–44) but every round still surfaces new defects in
remaining slices; the loop continues until a full round is clean.
Windows-target full-workspace compilation remains unverifiable here.
