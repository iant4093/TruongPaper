# Code-review round 35 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 34 (`d22050b`).
Process: 100 fresh read-only slice reviews, ten parallel fix agents with
disjoint ownership, main-agent integration. Clean slices (46): 1, 2, 6, 10,
17, 19, 20, 21, 22, 23, 27, 28, 31, 33, 34, 35, 39, 42, 44, 45, 46, 47, 48, 52,
53, 54, 55, 56, 58, 60, 61, 63, 64, 66, 68, 76, 77, 81, 83, 85, 86, 87, 90, 98,
99, 100. The other 54 slices reported findings.

## Verification (at integration)

- `cargo test --workspace --locked` — 1842 passed, 0 failed, 1 ignored
  (round 34: 1801)
- `npm test` — 1207 passed (28 files; round 34: 1188)
- `npm run build` — clean
- No untracked scratch. `stash@{0}` ("r22wip-check") intact/unapplied.
  No integration edits needed this round (agents landed cleanly; the
  scenescript ghost-layer timing flake passed on rerun).

## Cluster outcomes (condensed)

- **Store/feedback/mock/updates**: cache mirror defers to in-flight writes;
  migration latest-op-wins stamps; seen-entry WeakSet distinguishes
  landed-then-dismissed toasts; mock sign-in cancelled text + catalog
  status emit; closed-Update resurrection guard.
- **Views A**: span carrier latest-wins before direct entry; workshop
  static-photo drawn gate; shared module flight generations across
  remounts; newest-click-wins applies; keyboard scroll seq bumps;
  trust-recheck retirement in finally; VirtualGrid away expiry;
  ref-held DownloadCard unmount callback.
- **Views B**: export duplicate preflight + shape guards in try +
  single New affordance + precise oversize sizes; trust re-park by core
  identity with raw-slot verification; token-matched confirm fallback;
  prune sentinel gating; banner settled hover resample; single-read
  kind snapshot; Next-claim 8s failsafe; number-paste float validity;
  execCommand copy fallback; selection-keyed Remove refocus;
  context-checked external refocus; cycle-guarded ancestor walks;
  outermost inert stop; value+media/import-aware author-rule scan;
  popover/shadow iframe discovery; guarded passive cleanup.
- **Hosts**: capped walks still stat-check later roots; broken symlink
  roots abort; last-announced geometries drive monitors-changed
  announcements (supervisor + run entry + internal sites); fault ledger
  cleared at run entry; target-vs-target keep diffs.
- **Backend**: quote/escape-aware RUST_LOG salvage with sibling split,
  `::` padding, bounded normalization; junction-spelled rewrites by
  lexical prefix with aligned coverage; separator-root prefix matching;
  tolerant per-field salvage for user_properties/app_settings/
  adjustments (overflow + depth); Ren'Py `.rpa`, Tcl, `.uplugin`, Godot
  scripts, AHK/AutoIt, archive containers bound; pending sources win on
  export; reachable trim backstop; serde-Number overflow detection;
  canonical-prefix confinement; paired blacklist clears; quiet-gen
  recheck under lock; preview panic negative-cache + under-lock recheck
  + save-failure propagation; TIFF magic validation.
- **Platform/preload**: buffered replay on listener switch with watcher
  retirement; token-guarded audio strikes on catch; post-resolve
  listener identity rechecks; stored HWND preserved for our attached
  windows with plausibility waivers + reattach_pending on failure.
- **Renderer**: branch-aware int defines; layout(...) uniform skipping;
  `%` texcoord truncation; comment-masked brace depth; case-label
  stripping in declared scans; bare-uniform hoisting; vector-return
  width awareness; const tail preservation; right-to-left renames;
  grouped-param qualifier inheritance; float-arg-only builtin flips;
  HLSL/spaced ctor recognition; wrapped conditional names in raw
  collectors; value-unwrapping mirror helpers; unusable-primary
  fallthrough; last-wins combo/constant duplicates; last-cmap cost;
  per-face contents-hash memoization charged once; widened key-table
  sampling incl. CFF; alphachange/oscillate operators + turbulent
  initializer + emitter delay/duration/flags; diagnostics suffix check;
  deterministic case-variant const resolution.
- **Steam/photo/we/audio**: form remove-only end tags; leading-`=`
  attribute names; td/th table scope; breakout p close; CREATE_NO_WINDOW
  on release spawns; marker-gated tmp adoption; prefix-h_max JPEG
  scratch (both crates); APP14/ExtXMP via zune offsets; first-ANMF EXIF
  scope; TGA unknown-type acceptance; offline partial deck sync;
  random-path deck invalidation; deck-id revalidation; per-candidate
  .part failures; equal-symbol 1-bit Huffman; floor1 short-block
  rangebits bound; symphonia-derived extensible mask gate.
- **Scenescript**: literal string-search caps (replace/split/indexOf/
  includes); Set-algebra size+stream caps; Async/GeneratorFunction
  wrapping; nested flat/flatMap length prescans; declarator-counting
  eval scanner; matchAll species argument.
- **Tests**: synthesized-write + counters legs; fetched-row field
  asserts; exact stale lists; scene-fit seed guard; queue cancel/Escape
  promotion; backup reconciliation/cancel/busy gates + real busy
  producers; post-write trust rejection; GPU in-use/recommended +
  refocus + host-disabled legs; rust-trim scheme mock; hoisted rAF
  freeze; combo-enabled mid-apply; seeded selection preservation;
  absolute grid cap; string cancel positives; one-add-in-flight;
  saveMock reset; NS Attr fakes + in-use + FakeAttr seeding; stage
  covered semantics + getter legs; per-element/detached pause legs;
  idle-throw fallback.

## Residuals carried (unchanged, documented)

All round-34 residuals carry, plus: flat prescan element getters re-read
by native delegation (documented in code); scenescript `eval` remains
necessarily indirect; ONNX-style OLE magic deliberately not bound for
MSI (extension-bound only); data_dir junction rewrites preserve raw
subpaths (dotdot uncollapsed by design); Windows-target
full-workspace compilation remains unverifiable here.
