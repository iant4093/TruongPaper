# Code-review round 40 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 39 (`e37c2cb`).
Process: 100 fresh read-only slice reviews, ten parallel fix agents with
disjoint ownership, main-agent integration.

## Verification (at integration)

- `cargo test --workspace --locked` — 1962 passed, 0 failed, 1 ignored
  (round 39: 1927)
- `npm test` — 1333 passed (30 files incl. new `tests/setupNode.test.ts`;
  round 39: 1303)
- `npm run build` — clean
- `stash@{0}` ("r22wip-check") intact/unapplied.

## Integration work (main agent)

- `applicationTrust.ts`: canonical Application classifier inline (rustTrim +
  ASCII fold) replacing exact match — the round-40 test legs correctly
  failed on the old exact check.
- `MonitorsView.spanSourceMonitor`: span-mode-aware evidence (backend
  `spanSourceId` first, geometry, routed group incl. `photo_api` only while
  spanning, span-mode primary fallback as documented last resort) + all
  callers pass span mode. Fixes the volume-partner regression from the
  evidence-only helper.
- Backend `MonitorInfo.span_source_id` (host `span_source()` getter,
  `monitors_list` stamp, mock `monitorsForRead` derivation, IPC type).
- `importLinks.parseImportLink`: terminal-segment guard so failed workshop
  URLs don't fall through to a bogus `filedetails` album slug under the
  query-cut-first grammar.
- `tests/steamAuthModal.test.tsx`: supersede-during-cancel leg rewritten to
  the new disabled-form behavior (attempt proceeds with captured pw2);
  cascade of 17 downstream failures cleared.
- `data_dir.rs`: pre-move link snapshot keyed by old root (parallel-test
  race in the single global caused intermittent full-suite failure).

## Cluster outcomes (condensed)

- **Store/feedback/mock/App**: wire-aware canonicalization incl. non-caption
  fields; caption omission sentinel; single partial snapshot; mirror merge
  dropped in deferred landing; safe error classification; fingerprint
  whitespace handling; legacy seq exemption; album slug grammar ports (all
  three frontend copies); snapshot cap propagation; post-publish token
  mop-ups; settle-after-verify suffix tokens; replace-mode settle fallback;
  mock budget-before-fetch + catalog text + title sanitize + hasOwn reads +
  listener logging + cloned settings; guarded boundary derivations with
  cached messages; loop-reset shell boundaries; failed-only lazy rotation;
  sync-safe update recovery; primitive-only summarize fields; clamped
  progress numbers; IPC payload interfaces (already).
- **Views A**: canonical saved slugs; synchronous cancelling-mark clear in
  Steam retry; Remaining-unmapped shared-flight seeding in AllWallpapers
  (mirrored at integration via span evidence); evidence-only span source
  with geometry/routed derivation; sync busy rechecks (export/import/
  install); 6-worker download pool; loadFailed Retry; span-routed
  PlaybackBar with click-time identity snapshots and own-entry remove
  verification; auth inputs disabled during cancel-await.
- **Views B**: load gate on saveDraft; trimmed duplicate preset checks;
  guarded draftDirty; token-keyed confirm remounts; evidence-gated
  double-click guards (detail≥2/same-task — pure timestamp window broke
  sequential legitimate confirms); primitive banner timer deps; guarded
  rect reads; UTF-16 maxLength truncation; guarded build-path monitor
  reads; live monitor re-derivation; Unicode identifier tokenization;
  seq-owned queued-pick clearing; blur/Enter-only photos-per-round commits;
  span-routed drawer Next identity; guarded save reconciliation; routed
  drawer photo preview; guarded remove errors; gated-button toasts;
  shared apply-in-flight registry (drawer-local portion); park purge on
  external deletion; canonical classifier in preview; backdrop button +
  press-origin guards; pluralized counts; unknown-error fallbacks;
  pre-minted flush tokens (no duplicates); anchorless seq compare;
  content-hashed rule-cache signatures; guarded initial ref reads;
  trap-entry iframe rescans.
- **Hosts**: installed-canvas tracking (wrong-span strand closed); stale
  ready no longer vetoes correct resubmit; pending_error on photo/webview
  decode failures; DMSize set; raw-evidence macOS holds (verified);
  policy reapply on entry recreation; eval-streak loaded-crash recovery;
  WorkerW revalidation; lock held out of await; transition-only landing
  rescue with transition overlay; position-persist backoff caps; clone
  lock-timeout retry outcome; pinned preview sweeps with dirfd/canonical
  rechecks, pid-liveness stale checks, post-success swept marking with
  bounded set (session-start touch at serve entry).
- **Backend**: brace-depth-aware trim boundaries; padded-head detection;
  widened span-name grammar; successful-candidate salvage budgeting;
  normalized moved-link tail detection with per-subtree budgets and
  snapshot-intersected live links; stable Windows file identity via
  GetFileInformationByHandle (Critical compile break closed); canonical
  playlist-id resolution across ops; salvaged preset apply; generic-Unix
  no-follow opens; max-folded delete-generation bumps (High root);
  tombstone re-snapshot in listings; transactional local upserts;
  companion bindings (web docs, AXAML/Qt, shader stages, SWF magic, WAT,
  brotli/LZMA, theme, server pages, XAML/BAML already High); CGDisplay
  UUID monitor ids (already); library-index synthesis for pending sources;
  aggregate reapply caps; favorites-blob warnings; dropped-source tallies;
  superseded-source logs; backup-validated leftover recovery; GG title
  fallback; concurrent quiesce drain; two-pass relaunch with liveness
  recheck + log rotation + /dev/null fallback; all-404 feed verdict;
  endpoint templating; post-decode source revalidation; stale-temp sweeps;
  stable-until-fixed percent decoding; core caption key trimming,
  sanitized pending favorites, case-insensitive album marker, caption
  scalar arms (already).
- **Platform/preload**: top-frame conceal gate; cover re-append;
  pre-flip guarded clocks; per-entry frame loops; per-root prune guards;
  always-propagate adjustments; subframe mark removal on install throw;
  guarded timer clears; re-armable ready latch; tracked-HWND retention
  through failed/transient attaches with tracked marking on success;
  DWM-cloaked exclusion; generation-keyed setPaused dedupe (already);
  sync reorder (already); safe console (already); directory stale checks
  (already); unknown-list cursor holds (already).
- **Renderer**: masked midline/hoist/define/combo/UBO scans; directive-
  interrupting joins with resume; directive-aware const joins; outermost
  comment-JSON selection; comment-tokenized scalar decls; struct-body
  exclusions (anonymous too); stripped-body const pairs; layout skips in
  struct/non-constant scans; array-aware location renumbering; strict
  decimal locations with verbatim fallback; sole-value graph unwrapping;
  placeholder sound fallthrough; live anchor/sound bindings; shared
  f64-guarded inverses; exponent-chunked rescaling (eye + orientation +
  mirrored inverse cumulative tracking); binding-shaped camera objects;
  raw-first constants; deduped-then-capped combos/constants; 1MiB total
  fingerprint budget with per-face shares; legacy-only kern charges
  (already); memo-bounded resync with budget-veto certification;
  horizon-aligned puppet name caps; linear dotted-I stripping (we-formats
  twin); capped text lines before materialization; wholly-outside sprite
  collapse; canonical model floats (verified); saturating depth bytes
  (already); checked atlas ids (already); capped exact frames (already);
  frozen-frame all modes (already); RG88 `.a` normal reading with
  WithMask `.g` preservation; R8 float semantics; vec4 tangent overloads
  (already); production-layout smoke pipelines incl. overlay/model3d/
  bounded variants with rewrite asserts; local tp* copies in bundled
  effects.
- **Steam/we/audio**: slot-keyed blocker cache without rebuilds; `dialog`
  special; ordinary in-select mode with raw-text gating and
  input/keygen/textarea popping; Arc-interned authors (already);
  no-password stdin shutdown; progress-line prompt exemption; deadline-
  retained kill handles; offset-aware CIM instants; dual-root + known-
  folder Windows scans; getpwuid_r home resolution; BFS store scans;
  inter-IDAT ancillary charging (High closed); telescoping raw-buffer
  growth charges; full-remainder gain-map charges; early ancillary length
  caps; generic-error partial sync with original-error propagation;
  serial-capped Ogg walkers; µ-law GUID correction (Data1=4); 8-byte
  packet-floor units; block_align packetalloc gate+charge; TEXB0004
  conditional layout (WE 2.8 fixtures validated); prefix-only no-observe
  (already); scan-budget-after-cache in mdl.
- **Scenescript**: lazy Iterator helpers reimplemented with counted JS
  loops; BigInt conversion guards at JS-visible points (primitive
  abstract ToString residual documented — no engine hook exists);
  Proxy handler shim capping ownKeys at 4096 across all traps.
- **Tests**: pin hardening (brace-depth, exact gate lines); prod-reachable
  caption legs; refresh sentinels; toJSON/boxed legs; stray-key legs per
  filter; seeded loadFailed clears; rustTrim differentiators; direct-apply
  leg; stub-assert relocation; body-marker waits; seeded baselines;
  own-try restores; jsdom focus-drop simulation; entry-transform rects;
  failure-origin timing; press-origin legs; queue-reset completion;
  stale-vs-newer checking leg; real-App boundary error-reset leg;
  concurrent download cap legs; Settings Retry leg; canonical parity legs
  (now passing via integration fix); returned-fingerprint mismatch leg;
  same-id/different-title leg; confirmQueue resets in round11/photoCaption;
  mockReset default reinstall; rAF id offset; node-env storage stub +
  suite; native timer throw legs; top-frame gate legs; cover re-append
  legs; page-suspended poison legs; event/onPlay poison legs; ctor/connect
  accessor legs; timing-trap accessor leg; retention+resync asserts;
  stationary resample legs; banner replacement legs; isolated refocus
  legs; token-remount leg; non-array toasts leg; same-preset operand legs;
  superseded-failure leg; slug numbering/twins; distinct-error rollback;
  anchor negatives; exact playlist contents; body-focus pin; banner Undo
  clicks; Undo eviction exemption; close-disabled asserts; CI non-empty
  signature checks.

## Residuals carried (unchanged, documented)

All round-39 residuals carry, plus: span-mode coincidental `photo_api`
groups remain indistinguishable from routed groups until monitors reload
with backend `spanSourceId` (backend evidence now exists; primary fallback
covers the stale window); BigInt primitive arithmetic/abstract ToString
creation remains bounded only by the 64 MiB memory limit (no engine hook);
Proxy ownKeys cap RangeErrors default-trap proxies over >4096-key targets;
TEXB0004 conditional textures with format ∈ {−1,35} and count == 1 take
the legacy marker path; Windows-target full-workspace compilation remains
unverifiable here.
