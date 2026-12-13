# Code-review round 39 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 38 (`8d6ede3`).
Process: 100 fresh read-only slice reviews, ten parallel fix agents with
disjoint ownership, main-agent integration.

## Verification (at integration)

- `cargo test --workspace --locked` — 1927 passed, 0 failed, 1 ignored
  (round 38: 1905)
- `npm test` — 1303 passed (29 files; round 38: 1281)
- `npm run build` — clean
- `stash@{0}` ("r22wip-check") intact/unapplied. No main-agent edits needed
  (photo catalog gate landed via backend; playback guards via platform).

## Cluster outcomes (condensed)

- **Store/feedback/mock/App/updates/ipc**: wire-round-tripped patch
  canonicalization; caption toJSON-undefined omission sentinel; single
  partial snapshot; mirror commit-seq merge gating; dismiss promotion after
  replace fallback; incomplete-snapshot propagation to push/dismiss/entry
  landed; mock budget-before-fetch + catalog budget text + sliding limiter
  (already), listener isolation; guarded error-text derivation in all
  boundaries/boot paths with cached messages; shell feedback isolation;
  tray banner reset on toast/show change; failed-only lazy nonce rotation;
  sync-throw-safe update recovery with early latch; guarded download-event
  parsing; non-throwing summarize; safe feed diagnosis; IPC payload
  interfaces incl. `'cancelled'` download state.
- **Views A**: span-eligibility in currentPhoto; event-target-first card
  resolution for shared flights; synchronous cancelling-mark clear on retry
  settle; routed-evidence spanSourceMonitor derivation (geometry-origin via
  routed group) rekeying clone/volume/verify; invocation-recorded stub
  asserts moved post-settle (tests); 6-worker downloadMissing pool with
  sync busy recheck; settings loadFailed Retry; span-routed PlaybackBar
  now-playing; VirtualGrid focusKey clearing in effect expiry branches;
  day-rollover verdict; zero-byte clear-cache disable.
- **Views B**: render shape guards + dedupe; post-confirm load rechecks;
  fail-closed undo; guarded preset-name checks; canonicalizing playlist
  validator (serde defaults/aliases/seq-forms); blank/oversized item drops;
  token-keyed ConfirmDialog remounts; non-array unreadable banner handling;
  pointermove hover resample; text-type allowlist field checks (type-flip
  corruption closed); live Next/pause item refresh; maxLength/code-point
  paste truncation; guarded fingerprint reads; capped Feedback iterations;
  backdrop press-origin (already); typed combo option identity; load gates
  in SourceDetails save/remove; existence-checked unmount parking;
  conclusive drawer-Next refresh; safe playlist-id helpers; had-focus
  preservation on settles; canonical Application classifier in preview;
  backdrop button guard; guarded LocalImport error text; guarded observer/
  ref/flush paths with retained-batch retry; body-capture tracker
  preference (deferred during exit animations); guarded final restore;
  memoized author-rule scans; trap-entry iframe rescans.
- **Hosts**: ExitRequested latch during startup dialog; bounded detached
  log (8/monitor, per-seq outcomes); sanitized settings salvage clamp;
  caption-refresh shutdown recheck; installed-canvas tracking fixing
  wrong-span strand; DEVMODE dmSize; raw-evidence macOS occlusion holds
  with always-collect; true-desktop-parent webview attachment; hardened
  ready-token script; controls publish-before-register + orphan-skip;
  lock-screen folder-type error; launch-at-login shutdown deferral.
- **Backend**: brace-top quote-start; padded-:: heads; widened span names;
  successful-candidate salvage budgets; pre-move link snapshots preserving
  junction tails; db_presence unknown handling (already High fix); frozen
  variant threading (already); no-follow project.json reads; sanitized
  titles/playlist rows; union-key preset property forwarding passing through
  the same expression. Fixed by code inspection: monitor companion
  bindings for shader sources, XAML/BAML (High), LuaJIT magic, .luau,
  .jnlp, .nut/.as, JVM script hosts, .awk; CGDisplay-UUID stable Mac
  monitor ids with composite fallback; savepoint-joined album bulk import
  (High, nested-tx album loss); drop-set hotkey/autostart flags; invalid
  preset tallies; bounded refused-copy removal retry + withheld reapply;
  legacy vault clearing on sign-in; two-pass relaunch wait with alive
  fallback + diagnostic log; first-success endpoint probing; post-decode
  source revalidation; stale temp sweeps; stable-level percent decoding;
  core transition clamp, slug grammar (first segment, charset/caps),
  caption scalar arms.
- **Platform/preload**: subframe conceal gate; cover re-append on dispatch
  throw; per-ref thaw prune guards; onPlay/timing/ctor/connect/timer/media
  event guarded reads; attached-tracking adoption + rollback style restore
  with tracked-hidden rediscovery (High); reattach re-pend on drift;
  per-dimension plausibility bounds; show-only-on-success; incomplete-list
  unknown samples; generation-keyed setPaused (already).
- **Renderer**: masked varying/attribute/join/const/scalar parsing;
  same-type duplicate int fns kept; outermost comment-JSON selection;
  struct-body exclusions in widths; comment-stripped const pairs; layout
  skipping in struct/non-constant scans; location renumbering on split;
  sole-value unwrapping in raw graph accesses; placeholder fallthroughs;
  live alignment/font bindings; raw-first conditions (already); trimmed
  combo/constant keys; cumulative-scale mirrored inverse; per-ancestor
  eye rescaling; incremental text-byte totals; FullFrame model slots;
  trimmed image slots; banked burst remainders; largest-fraction box
  push-out; bidirectional zero-period detection; bounded directory sample
  verification (High regression closed); legacy-only kern charges (already);
  pre-insert range budget (already); per-glyph delta charges; memo-bounded
  resync scoring + capped memo retention; control-byte candidate starts;
  line caps before materialization; zero-area outside rects; canonical
  model floats; f64-guarded inverse; exact frozen frames in all modes
  (already capped); RG88 `.a` channel fixes; R8 float/alpha semantics;
  vec4 tangent overloads; overlay/model smoke pipelines; bounded-variant
  smoke layouts.
- **Steam/we/audio**: slot-keyed blocker cache (no rebuild); `dialog`
  special tag; ordinary in-select mode; Arc-interned authors; 1TiB size
  cap; pre-2001 timestamp drops; fail-closed relative HOME; dual-root
  Windows scans; BFS depth-ordered store scan; prefix-only APP no-observe;
  whole-input APP14 peek; colour-mapped-only TGA charges; gain-map exact
  charges; generic-error partial deck sync; keyed unpersisted-downloads
  map; FEFF deletion folding; fixed-point dotted-I stripping; BOS-page
  ident latch (already High fix); A/µ-law 1-byte frames incl. extensible
  GUID; blocksize-derived tiny-packet floors + OggFLAC frame scan; Layer II
  combo validation; 64-band silence checks; TA_CONFIG scrub, first-token
  CARGO_BUILD_TARGET, BOM stripping, locked-stale digest gate, fresh-copy
  exec verification.
- **Scenescript**: WeakMap/WeakSet counting wrappers (High closed).
- **Tests**: refresh sentinel legs; toJSON/boxed/circular caption legs;
  stray-key legs at all filters; seeded-true loadFailed clears; rustTrim
  differentiators; non-Application direct-apply leg; brace-depth source
  pin; stub-assert relocation; seeded baselines; own-try restores;
  jsdom focus-drop simulation; entry-transform rect stub; failure-origin
  timer leg; press-origin legs; queue-reset verification; stale-check vs
  newer-check leg; real-App boundary error-reset leg; operand-isolated
  rollback legs; superseded-failure leg; slug numbering/fallback/twins;
  distinct rollback errors; cancel anchor negatives; exact playlist
  contents; body-focus pin; NS verbatim fakes (remaining sites); thaw
  poison-after-pause legs; element-aware heal fake; current-root stage
  fake; throwing-id replay assert; master-context retention assert;
  banner Undo clicks; Undo eviction exemption; stationary resample;
  overlap twins; close-disabled asserts; non-vacuous banner asserts;
  confirmQueue resets.
- **CI/scripts**: signed .sig collection hard-fails; publish concurrency
  (already).

## Residuals carried (unchanged, documented)

All round-38 residuals carry, plus: Mac monitor ids change once on upgrade
to UUID scheme (documented); composite fallback ids can rename on
rearrangement when UUID matching is ambiguous; span names resembling range
classes in RUST_LOG salvage; pre-setup build failures still cannot show a
dialog; Windows overlapped guest reads audit-verified only; Windows-target
full-workspace compilation remains unverifiable here.
