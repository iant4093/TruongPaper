# Code-review round 36 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 35 (`651778b`).
Process: 100 fresh read-only slice reviews, ten parallel fix agents with
disjoint ownership, main-agent integration. Clean slices (52): 1, 2, 5, 6, 8,
10, 16, 17, 18, 19, 20, 21, 23, 28, 29, 33, 34, 35, 36, 42, 43, 44, 45, 46, 47,
48, 49, 51, 52, 53, 54, 55, 56, 57, 58, 60, 61, 62, 65, 66, 67, 76, 80, 81, 84,
86, 87, 90, 94, 99. The other 48 slices reported findings.

## Verification (at integration)

- `cargo test --workspace --locked` — 1862 passed, 0 failed, 1 ignored
  (round 35: 1842)
- `npm test` — 1235 passed (28 files; round 35: 1207)
- `npm run build` — clean
- No untracked scratch. `stash@{0}` ("r22wip-check") intact/unapplied.

## Integration work (main agent)

- `web-wallpaper-playback.js`: per-element guards in the detached SMIL
  collection loop and both pause-sweep media loops (`activeMedia`,
  `liveDetachedPlaying`) — the round-36 test agent's new legs correctly
  failed without them (throwing parked/ggetter elements aborted the sweep);
  suite now 171/171.

## Cluster outcomes (condensed)

- **Store/mock**: settled-favorite preservation on changed/recovery/re-add
  paths; uncertain-delete trust promotion; mock login quiesces downloads.
- **Views A**: span source-keyed latest-wins + exact-source-only generic
  fallback; primary-based useHere verification; featured-tracker gating;
  status-gated queue heading; reveal guards in Steam twin; shared retry
  owner generations; per-id apply seq; module-level Library flight gens;
  favorite-tracker reveal exemption; Monitors recheck re-derivation with
  ownership-scoped retirement.
- **Views B**: import shape guards + partial-summary toasts; `\u0000`
  separator; exact oversize bytes; guarded prune/verifiedGone/token
  fallback; readability-aware slot-empty clear; prefix-preserving
  safeToasts; guarded optional reads; 500ms re-arm grace; stash-total
  hint; rollback selection clearing; suppressed-ref clearing on flip;
  missing-monitor Next release; flush-token tree slotting; no-tabbable
  iframe rescue; null-anchor seq; nested-rule author checks; structural
  supports evaluation; depth caps on all composed walks; moved-frame
  detachment.
- **Hosts**: seq-max standing in ensure_photo_runtime; transition-only
  paired rescue; atomic routed snapshot sampling; per-pass device poll;
  mark_current in post-flush loop + deferred video dispatch; COSMIC
  tray watcher; presentation-driven startup dialog exit.
- **Backend**: generalized absorbed-sibling salvage; unclosed-quote raw
  fallback; value-start quote tracking; per-start salvage budget;
  oversized-segment salvage; canonical-key merges + fixpoint variant
  expansion; playlist per-item salvage + read-sanitize + preset
  existence; final companion confirm pass; archive/pak/pyvenv/Ren'Py/
  shell/launch/Godot-scene bindings + magics (tar 512B probe); pending
  source live-divergence rule; tolerant pending load; pinned preview
  cache dir with confined eviction.
- **Platform**: foreground-only maximized parity; ultra-low-fps frame
  duration precision.
- **Renderer**: block-comment-masked paren depth (High); layout-prefix
  varying/attribute parsing; static qualifiers; directive-break joins;
  ternary width repair; `}` segmentation for combos/metadata; same-line
  sampler hoisting; callee-classified int flips; call-LHS bool chains;
  spaced-ctor width validation; comment-stripped const depth; comment-
  aware grouped continuators; wrapped-declaration join; wrapped user
  specs in raw_bound/collectors; array/entry/combo/texture unwrapping;
  binding-shaped unwrap recursion; final-only eye clamp; f64
  orientation normalization; camera objects unwrapping; nested
  copybackground for any dest; base-pass texel_scale; shader-content
  cache keys + reload clearing; particle spec fields (sign/cone/speed),
  vortex_v2+flags, exponent draws, oscillate multiply-current, spec-swap
  clock reset, WE defaults, per-particle turbulence; periodic burst
  re-arm; gvar hash dedup/budget/memo; endchar width pop; wild-successor
  veto refinement; const candidate usability; atlas out-of-range
  zero-sizing; wraploop duplicate fixup; composite/format/tangent/
  blend/blur header completions; smoke pipelines + error scope.
- **Steam/we/audio**: Fenwick slot-order form removal (3 Highs);
  tag-independent blocker cache; scope-checked breakout p; blank-title
  defaults; registered-EXIF prescan; retained-output post-decode peaks;
  per-kind text capacity charges; first-ident-wins; symphonia-exact WAV
  LIST pad consumption.
- **Scenescript**: spreadable-arg concat caps; toLocaleString cap;
  normalize/localeCompare caps; String.raw caps; JSON replacer/node
  caps; replacement-string caps; TypedArray ctor/from/set caps (5 Severe
  round-34 bypasses closed).
- **Tests**: concurrent-confirm failure sharing; chained synthesis;
  shortcut fallthrough; post-record gates; restore-behind-occupant;
  cache-limit overlap; changed-since refresh paths; dismiss promotion;
  canonical rollback compares; independent finally restores; backend-keyed
  tray restore; confirmQueue leak fix; toast slicing/hover-pause/close/
  backdrop/FIFO/banner-duration legs; framer freeze migration; NS
  local-name fakes; detached SMIL/iframe/idle guards; stage re-entrancy
  spans; CI publish concurrency + non-main guard.

## Residuals carried (unchanged, documented)

All round-35 residuals carry, plus: scenescript TypedArray `set` does
not consume iterators (matches native/QuickJS — array-like/typed sources
capped); concat/flat prescan getters re-read once by native delegation
(documented); Windows-target full-workspace compilation remains
unverifiable here.
