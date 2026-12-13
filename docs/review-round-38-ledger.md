# Code-review round 38 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 37 (`8d967f1`).
Process: 100 fresh read-only slice reviews, ten parallel fix agents with
disjoint ownership, main-agent integration.

## Verification (at integration)

- `cargo test --workspace --locked` — 1905 passed, 0 failed, 1 ignored
  (round 37: 1887)
- `npm test` — 1281 passed (29 files; round 37: 1263)
- `npm run build` — clean
- `stash@{0}` ("r22wip-check") intact/unapplied.

## Integration work (main agent)

- `commands/photo.rs`: catalog-fetch spawn gated on updater-shutdown
  requested before consuming the once-flag (hosts agent flagged residual).
- `data_dir.rs`: `for old in &expanded_olds` → `.iter()` compile fix in
  the backend agent's expanded-variants wiring (2 sites).
- `tests/steamAuthModal.test.tsx`: dropped unused `React` type import
  blocking typecheck.

## Cluster outcomes (condensed)

- **Store/feedback/mock/App**: status refresh on album add/remove; rustTrim
  seq keys; known-key filtering + toJSON-aware caption canonicalization;
  dismiss fallback promotion; incomplete-snapshot propagation; sliding
  mock limiter + budget acquisition; hasError boundary twins (both App
  boundaries); retryable lazy chunks; banner-isolation boundary; boot
  message fallback; boundary-key now pinned through real App.
- **Views A**: span-eligibility in currentPhoto; shared in-flight set +
  cross-view flight registry module; clone timer restore clearing; star
  record preservation; VirtualGrid jump-state clearing.
- **Views B**: render shape guards; post-confirm load rechecks; fail-closed
  undo; guarded preset duplicate checks; revoked-proxy-safe prune;
  guarded fingerprint reads; capped foreign iterations; backdrop press-origin
  tracking; past-cap photos-edit refusal; CancelledError suppression;
  pluralized hints; stamp/token-ordered featured sends; modifier-aware Tab
  trap (already), capped descents (already), frame detach/prune (already).
- **Hosts**: startup-failure exit latch (ExitRequested prevented); bounded
  detached-advance log with per-seq outcomes; sanitized settings salvage
  base; caption-refresh shutdown recheck.
- **Backend**: escaped-quote prev-significant fixes; unicode target heads;
  db_presence distinguishing NotFound from transient errors (High);
  precomputed variant threading; expanded marker matching; .mst/.xbap/
  .vsto/.appintel/.phar/.crx+Cr24/shader-source/.csx/.fsx/UE-package/
  .jl/.r bindings; tolerant album export reads; sanitized pending saves;
  raw-dirty pending rewrite; snapshot column-scoped reads; full wrapper
  byte charges; PhotoApi-default supersede equivalence; tombstone snapshot
  restore around commit clear; restored-copy row resync.
- **Platform/preload**: generation-keyed setPaused dedupe; sync delivery
  reordering; safe console wrappers; directory stale rechecks; getter-throw
  handler preservation; attached-tracking waivers; attach reverify;
  per-dimension plausibility bounds; show-only-on-success; accent
  re-enumeration broadcast; macOS unknown-sample cursor/occlusion holds.
- **Renderer**: declared-int call typing for modulo; comment-masked const/
  attribute/scalar/operand scans; layout skipping in widths/uniforms;
  struct-body decl exclusion; scalar/narrower varying localization;
  struct-var conflict cancellation; duplicate-location stripping; bool-set
  conflicts; uniform-block device-limit rejection (High); cached scaled
  copies; precomputed group flags/text totals; weighted particle lerps;
  endpoint-inclusive mirror periods; perpendicular arc fallback; per-period
  accumulation; zero-period continuous-on; emitter cap accounting;
  substepped periodic transitions; legacy follow children; full-record dir
  fingerprints; legacy-only kern charges; pre-insert range budget;
  per-glyph delta charges; memo-shared puppet rescoring; f64 sprite
  timing; zero-area out-of-slot frames; saturating depth bytes; checked
  atlas ids; capped exact frames; frozen-frame loop sampling; blend
  14/15 correction in bundled header.
- **Steam/we/audio**: depth+total blocker cache keys; Arc-interned author
  strings; 1TiB size plausibility; pre-2001 timestamp drops; special-file
  account fail-closed; field-count parse cap; overlapped Windows reads
  (already), VP8X EXIF gate (already), overwritten-charge JPEG metadata
  (store agent slice-59 in photo-api); partial-sync rejections; transactional
  album upserts; zero-dim orientation unknowns; UTS#39 completions
  (percent/Lisu/ignorable ranges); spec-frame WAV bounds (already);
  BOS ident latch; exec-bit restore + last-target anchoring in scripts;
  smoke scene pipelines (already by steam agent round-38? smoke scene
  entries added).
- **Scenescript**: Object.fromEntries, Iterator consumers, groupBy pair,
  Promise combinators, TypedArray traversals — all counting/pinned wrapped
  (2 Severe closed).
- **Tests**: promotion occupant+queue leg; r37 canonicalize branches;
  classifier spelling leg; converge bound; exact recovery lists; stale
  settle assert; chip predicates; distinct seeds; seeded pause leg;
  own-try restores; grace-distinct timings; overlap pause; banner pause;
  eviction premise; queue resets in 3 files; Restore-disabled leg;
  Checking… intermediate; PageJump stepper twins; real-App boundary pin;
  NS verbatim fakes (remaining sites); thaw poison-after-pause legs;
  element-aware stage fake (current root); throwing-id replay assert;
  banner Undo clicks; Undo eviction exemption; stationary resample;
  overlap twins; focused-undo refocus; timer re-arm; close-disabled;
  non-vacuous banner asserts; same-preset rollback; modifier+Tab legs;
  Save-button mid-apply; export slug/trim legs; round13 resets.

## Residuals carried (unchanged, documented)

All round-37 residuals carry, plus: span named like a range class in
RUST_LOG salvage; pre-setup build failures cannot show a dialog without a
loop-independent native dialog; catalog spawn gated at fetch entry too;
Windows overlapped guest reads audit-verified only; TypedArray set()
iterator non-consumption matches native; Windows-target full-workspace
compilation remains unverifiable here.
