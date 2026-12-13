# Code-review round 43 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 42 (`6b2d459`).
Process: 100 fresh read-only slice reviews, ten parallel fix agents with
disjoint ownership, main-agent integration.

## Verification (at integration)

- `cargo test --workspace --locked` — 2022 passed, 0 failed, 1 ignored
  (round 42: 2007)
- `npm test` — 1502 passed (32 files, incl. new
  `tests/bootDevImport.test.tsx`; round 42: 1438)
- `npm run build` — clean
- `stash@{0}` ("r22wip-check") intact/unapplied.

Clean slices (12): 6, 13, 31, 35, 49, 61, 63, 76, 81, 83, 85, 90.
Duplicates deduped (36/37 upload arm, 1/2 pending-nav, 34/66 stamped-v4).

## Integration work (main agent)

- Scenescript scanner hot loop: `isIdStart`/`isIdChar` short-circuit
  ASCII before the Unicode-separator call; the round35 scanner test
  split across two frame runs (per-eval caps unchanged — one frame
  doing every heavy scan blew the wall-clock deadline under parallel
  load, passing standalone).
- `scripts/bundle-depotdownloader.mjs`: `any` annotation on the
  manual body iterator for the node typecheck.
- Watcher token type change (`Mutex<Option<…>>` in state.rs) and its
  lib.rs spawn adaptation landed consistently across agents.

## Cluster outcomes (condensed)

- **Store/feedback/mock/App**: RTN-boundary transition canonicalization
  (corrects round-42); guarded delete-recovery/album-add landings;
  safe `Array.isArray`, function-step iterators with `return()`
  cleanup, undo-degraded toasts; code-point stem slicing, per-listener
  payload cloning + all `wallpaper://changed` payload clones, cloned
  `state()`, Rust wire-shape album fields, empty-runtime lock-screen
  errors; installer label switching + partial repair, event target
  filtering; subscription-only boundary resets (App + tray mirrors);
  guarded focus paths everywhere (heading, retry, pending-nav with
  activeElement verification, capture handler); update method-pair
  requirement, promise-adopted close, plain-object error text;
  DEV boot import guarded.
- **Views A**: toggle pending/refill rechecks, full CSS escaping with
  scan fallback, guarded error text; workshop selector port, null-
  download guards, percent clamps, exact 431960 segment; guarded
  empty-library/apply/settle paths; promise-normalized GPU load,
  usable-adapter filtering, module-shared check sequence; whole-
  selector guarded PlaybackBar info with carrier fallback, click-
  captured claim gating, fail-closed pending checks, sync-throw toast
  routing; SteamAuth attempt error surfacing; attribute-watching
  modal cache + guarded subscriptions; guarded cancel/subscriber/
  browse invoke.
- **Views B**: live-state exports, Undo load gate, input clearing,
  trim-equivalent playlist lookup, occurrence-accurate dup counts;
  flight-gated banner wheel-away; top-layer click gating, ul/separator
  mousedown guards, refresh-before-disabled, armed keyup swallow;
  canonical workshop eligibility, live-list applied-id guard;
  displayed-value empty-string judging, digit-led ID_Continue-only
  ident lexing; strong-evidence span gates + canonical pinned/trust
  checks, string-only diagnostics; exception-safe shared-busy pick,
  armed Escape repeats, guarded settle refocus; unconditional queued-
  entry cancel, guarded scheduling chains, per-leg listener teardown,
  guarded Tab focus, stale-frame clearing, lazy invoker tracking.
- **Hosts**: span-source generation resolution for photo drain (High);
  post-upload retry reset + first-failure error emission; finished-
  failed-load home derivation; guarded materialization at all 7 host
  sites; position-queue move-to-back dedupe; CG→top-left placement
  rect conversion with CG-space test rects; fail-closed monitor-id
  migration pending; suspend/resume notification registration;
  non-vacuous scheduler timer legs (300 s photo minimum probed);
  self-trip-free startup dialog pin.
- **Backend**: hex-escaped separators, end-to-end codepoint escapes
  (`\x{}`→`\uXXXX`, braced `\p` braces escaped — upstream matchers
  still rejects braced `\p`, documented), paren frames, class-aware
  brace frames, 4096 salvage budget; link-rollback target restoration,
  descendant remapping, own-metadata dir-ness, preserved merged keys,
  validated manifest recapture, alias spellings; Rust-trim wallpaper
  resolution everywhere, unified playlist winner ordering, savepoint
  release rollback; in-tx marker clearing on tombstone, backdated
  aside-marker test; pre-hash trust reads, geometry-named unnamed
  displays; deferred-id caps, batched favorite restore, preset
  adjustment salvage completion; generation-filtered login cancels;
  riscv64gc arm, RemoteRelease-shaped verdicts, immediate non-JSON
  abort; drawn-entry blacklist protection, locked skip-mismatched
  reload, blurhash preservation; fresh canonical sweep rechecks,
  exact-u16 Windows parent compare, fail-closed eviction, repin-first
  creation, keep-oldest eviction test; canonical slug equivalence via
  core parser, deterministic duplicate winners, read-path caps;
  prune-on-stale/failure lock stills; watcher token taken before
  checkpoint at shutdown; `.and_then` Windows accent compile fix;
  stamped-v4 column/index verification with healing; zero-dims
  orientation fallthrough; trimmed blacklist writes; comma-vector
  script initials, finite-safe script-owned layers; BOM stripping in
  stored-JSON salvage paths.
- **Platform/preload**: identity-fresh enumeration completeness at
  all gates; incomplete identity queries uncached; invalid cursor
  bounds counted missing; alias-canonical grandfathered regions;
  descriptor-throw instrumentation abort, reentry-guarded resolve,
  null-delivery reconcile refusal, unknown-fn adoption without
  delivered-clear, guarded listener install, generation-rechecked
  payload invocation; shadow-media sweeps, pause-on-play, drain-spare
  cancellation, guarded volume sync, unknown-state seek re-pause,
  per-node subframe walk, guarded SMIL stepper.
- **Renderer**: fully-masked varying/texcoord/conversion scans,
  shift/bitwise/cast dimension expressions, trimmed return checks,
  linear comment-JSON scan, single-pass modulo rewrite; complete
  nonconst tracking, elem-width scalar classification, multi-index
  and struct-field widths, spaced-array detection, matrix ctor
  families; binding-shaped general/objects unwrapping (High),
  effective-visibility GIF fit, clamped camera params; multi-key
  binding conditions, array-item conditions recursion; memoized
  EventFollow lookup, canonical name dispatch, followed-set updates,
  finite-guarded legacy builders; amortized memo eviction (High),
  charged hash work, deduped key-table ranges, unknown-safe successor
  certification; checked downscale products; preserved exact frames
  across non-finite set_frame and zero-delta play; f64 sprite/packer
  corners; canonical DOS folds, whitespace-empty overlays; blending
  amount/endpoints completed; production-path smoke (bundled tint
  through SceneGraph/SceneRenderer load), depth/front-face/format
  pipeline variants, NaN-aware A/B with positive path assertions,
  declared-TGA scene routing with retained-input peak proxy.
- **Steam/we/audio**: form veto ordering, cross-stack scope/SPECIAL
  barriers, boundary-threaded auto-close, ancestor reprocessing in
  browse (4 High); queued-dir depth exceptions, byte-exact home
  paths; JoinError-tolerant probe collection, explicit unpack-cleanup
  failure; uncounted-ancillary charging, fail-closed IDAT prescan
  (High); usable-final bounds in deck scan; exact Retry-After epoch
  pin; TGA colour-map peak buffer, phantom-less text charges;
  root/list/section sole-array unwrapping (2 High), numeric-bool
  condition cross-match; validated section-tag candidates with retry;
  fallback blending clamp parity; codeword synthesis simulation
  (High); fetch deadlines + stall aborts, capped license reads,
  age-only temp sweeps, src-tauri-anchored CARGO_HOME.
- **Scenescript**: comment/Unicode-separator declaration frames,
  postfix-aware regex allowance, full line-terminator set (3 High
  cap bypasses); constructor-prologue precedence for TypedArray
  conversions (documented flip-trap residual); mutation-verified
  ghost-timer test.
- **Tests**: migration gate, RTN window, reversed-wire caption cap +
  astral ordering, signed-in shutdown progress, extended clone
  isolation, remove-album/property-validation/export-cap legs;
  driven comboboxes/chips/pickers, verified restores; volume/observer/
  rAF/prune/clock-value/cancel/thaw fault legs, stage all-throw crosses;
  live-option busy leg, collision/slug-dup/deletingPlaylist export
  legs, away-focus, cancelled prune, registry claims, held-Escape
  repeats; primary fallbacks, featured args pinning, field-focus
  during open, sync-throw auth legs, astral/continue-only idents,
  version subtitle, null-kept re-offer, reinstall seed asserts;
  unmount/retry-identity/contrast/unmount-callback/listener-leak/
  prefix-isolation/disabled-control/platform-getter legs; Proxy
  sessionStorage named-property fidelity, payload clone isolation,
  label switching, target filtering, boot-import rejection; CI
  >60 disclosure trigger with branch-conditional wording.

## Residuals carried (documented, unchanged)

All round-42 residuals carry, plus: braced `\p{…}`/`\P{…}` RUST_LOG
directives still drop (upstream matchers rejects every brace-free
form — empirically verified against the vendored parser; `\u` forms
now parse); TypedArray prologue probes run twice on valid receivers
(flip-trap divergence documented in code); tray pause-label first-open
staleness (round 42). Windows-target full-workspace compilation
remains unverifiable here (accent/power fixes signature-verified
against vendored windows 0.62.2).
