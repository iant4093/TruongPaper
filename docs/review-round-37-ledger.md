# Code-review round 37 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 36 (`ba1e488`).
Process: 100 fresh read-only slice reviews, ten parallel fix agents with
disjoint ownership, main-agent integration. Clean slices (46): 2, 6, 10, 16,
17, 18, 19, 21, 28, 29, 31, 32, 33, 35, 36, 37, 42, 43, 44, 45, 47, 48, 49, 52,
53, 54, 55, 58, 60, 63, 65, 67, 76, 80, 84, 85, 88, 90, 98, 99, 100 and 5, 13,
34, 61, 62-ish (62 had 2 Low — findings). The other 54 slices reported
findings.

## Verification (at integration)

- `cargo test --workspace --locked` — 1887 passed, 0 failed, 1 ignored
  (round 36: 1862)
- `npm test` — 1263 passed (29 files incl. new `tests/updatesUi.test.tsx`;
  round 36: 1235)
- `npm run build` — clean
- `stash@{0}` ("r22wip-check") intact/unapplied.

## Integration work (main agent)

- `tests/store.test.ts`: flipped the applyPreset re-list pin to the
  round-37 targeted-replace behavior (preset values land, settled favorite
  preserved) — the old test asserted the wholesale-skip the fix removes.
- `web-wallpaper-playback.js`: nothing needed — the platform agent's
  round-37 guards (collectors skipping throwing-state refs) already landed
  with its prompt items; suite green at 176→203 tests.

## Cluster outcomes (condensed)

- **Store/feedback/mock/boot**: canonical Application classifier; caption
  canonicalization (null→{}, seq-form parts, surviving-entry cap); trust
  promotion on fingerprint-failure exits; migration any-committed toggle
  honor; applyPreset targeted replace; bounded cache-converge retries;
  snapshot item cap; dismiss-fallback ask settling from captured tokens;
  mock same-account/switch quiesce rules, wallpaper-first preset error,
  limiter seed+window replenishment, 2FA sender lifetime, pinned rotate
  message; readable boot errors; falsy-throw boundary state + banner-outside
  boundary.
- **Views A**: span-eligibility gate on useHere verification; shared
  module in-flight registry; Edit/Delete load gates; safe playlist-id
  helpers; fail-closed import rechecks; trimmed export workshop set;
  canonical album slug preflight; missing-map priors in preset restore;
  GG badge Application suppression.
- **Views B**: banner recovery reselect without shownId clearing; per-index
  guarded queue promotion (confirm + trust); separately guarded undo read;
  charged+memoized numArg conversions; nonce-remount refocus reclaim;
  synthetic-draw-excluded cap hints; stamp-ordered featured-only sends;
  modifier-aware Tab trap; descent caps + guarded initial focus; frame-doc
  removal detaches; navigation document pruning.
- **Hosts**: live-semantics monitors_showing; first-apply chain refresh;
  root-only `.cache` skip; completable-detached position rebase; dismissal-
  signal startup-dialog grace; build-failure dialog routing (pre-setup
  limitation documented); raw-twin maximized parity.
- **Backend**: O(1) brace counting; per-start salvage budgets; tightened/
  widened span-name grammar; GDPC/UnityFS/SPIR-V/DXBC/cpio/compress/ITSF
  magics; `.ins/.isp/.msp`, `qmldir`, `.uproject` bindings; companion
  double-pass already; tolerant pending-favorite/preset/album reads with
  sanitized pending exports; dirfd-relative preview writes + per-deletion
  confinement + macOS case-insensitive fresh checks; triple-decode NUL
  guard.
- **Platform/preload**: dispatch+watcher listener sync with replay;
  setPaused instrumentation + host-paused hook; directory snapshot diff
  delivery; unresolved-dispatch replay generation; prototype-walk caps;
  always-answer random files; bounded randomBags; guarded animation.id
  reads; per-element SMIL/volume/rate/context guards; Progman-anchored
  DefView search; pre-recreation-only event drain; pass-1 link-order
  union admission.
- **Renderer**: layout skipping across varying/attribute/declared scans;
  comment-stripped UBO/sampler parsing; interp-qualifier preservation;
  integer-only index modulo; static const acceptance; depth-capped int-flip
  recursion; return/nested-logical ternary conversion; localize layout
  regexes; conflict-cancelled decl types; single-pass paren match table;
  masked main-signature protection; correct look_at columns (High); wrapped
  conditional raw-bound names; fallback-retaining raw bindings; whole-map
  sole-value preservation (combos/conditions); capped condition values;
  scriptproperties unwrap; magnitude-rescaled orientation; scaled composite
  copies; sign/cone WE semantics; vortex_v2 flag/ring semantics;
  base-captured oscillate; control-point initializers; per-period caps;
  substepped periodic transitions; legacy event-follow children; hvar
  delta-set charging; subtable-scaled kern charges; gvar fingerprint memo
  keys; sample-verified directory memo; shared CFF memo + charged gate;
  aggregate range-cache budget; memo-charged neighbour scoring; control-
  byte candidate generation; composite uniform defaults + identity
  fallbacks; exact frozen-frame storage; zero-area dropped sprite frames.
- **Steam/we/audio**: depth+total keyed special-blocker cache; clamped
  metadata u64s; overlapped Windows seek_read_at; VP8X-gated EXIF verdict;
  bounded ANMF walk; APP14-aware shortcut accounting; partial-sync on
  truncation/cursor/NoPhotos; transactional album spelling writes; UTS#39
  skeleton completions; fallback blending modes 14–17/21–23; spec-frame
  WAV bounds; BOS ident reset (conditional).
- **Scenescript**: sumPrecise counting wrapper; RegExp.compile guard;
  TypedArray.from counted pre-consumption for non-function this;
  AggregateError counting wrapper; Iterator.toArray counting wrapper;
  TypedArray sort/toSorted/join/toLocaleString caps (5 Severe closed).
- **Tests**: per-slice soft-fails + stale guards; promotion negatives;
  canonical rollback fields; distinct scene-fit seed; Web chip positive;
  act-wrapped stubs; grace-distinct timings; overlapped pause; banner
  pause legs; store-eviction premise; reverse busy gates; hotkey save gate;
  updates UI suite (new file); legacy battery spelling; reverse pull-in;
  focus preconditions; optimistic publish pins; PageJump relatedTarget leg;
  boundary-key reopen; NS verbatim fakes; volume/rate query legs;
  element-aware stage fake; handler-count pins.

## Residuals carried (unchanged, documented)

All round-36 residuals carry, plus: span literally named like a range
class (`a-b`) read as class in RUST_LOG salvage; pre-setup Tauri build
failures cannot present a dialog (loop-independent native dialog would be
needed); TypedArray `set` iterator non-consumption matches native;
Windows guest-download overlapped reads audit-verified only (no MSVC
headers here); Windows-target full-workspace compilation remains
unverifiable here.
