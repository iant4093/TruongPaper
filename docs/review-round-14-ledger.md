# Code-review round 14 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 13 (`4168d8d`).
Process: 100 fresh read-only slice reviews (batches of 25), nine parallel fix
agents with disjoint file ownership, then main-agent integration. Clean
slices (18): 5 (updates), 6 (IPC types), 19 (SteamAuthModal),
26 (ColorPicker), 32 (db.rs), 34 (models.rs — clean thirteen rounds),
45 (updater), 47 (power.rs), 53 (gpu_select/secrets), 60 (display identity),
64 (policy/cursor/macOS video), 66 (memory.rs), 77 (timeline/json),
78 (video/web/math), 83 (steam id parity), 84 (local sync/import),
90 (build config), 100 (CI/README). The other 82 slices reported findings,
including a tray DB-lock self-deadlock Critical (introduced by the round-13
label fix), a Windows-only compile Critical in photo_preview (`take()`
move), scenescript SEVEREs (regexp interrupt starvation, JSON C-recursion
stack overflow), scheduler routed-group Highs, and trust-fingerprint
memoization Highs.

## Verification (at integration)

- `cargo test --workspace --locked` — 1250 passed, 0 failed, 1 ignored
- `npm test` — 755 passed (24 files)
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied; Windows-only bodies rustfmt-parsed and
  read-audited (no MSVC toolchain here); `node --check` clean.
- `Cargo.lock` unchanged.

## Integration work (main agent)

- Credentials/QR success transitions now clear `steamAuthError` (the
  tests agent's one SRC-BUG red pin; mid-attempt seeded errors survived
  success before).
- `windows_desktop.rs`: the `RAISED` cache static stored `HWND`, which is
  not `Sync` in windows 0.62 — a pre-existing Windows compile error at HEAD
  (found via the platform agent's /tmp MSVC-workaround check). The cache now
  stores the raw address (`usize`) and reconstructs the handle per call.
- Diagnostics suppression reconciliation: the hosts agent made clear
  suppression same-monitor-only, which is only safe once the frontend keys
  diagnostics per monitor+wallpaper — it still keys by wallpaper alone.
  Reconciled backend-side: *empty* emissions (clears and empty stage-0
  payloads) are suppressed while another monitor runs the same wallpaper
  (their live list would otherwise be wiped with no re-emit coming);
  non-empty payloads always emit. Suppressed clears are still consumed at
  emission points so the idle-skip gate cannot wedge.
- `web_runtime` fold test updated: shared `fold_case` now covers
  negative-circled capitals (round-14 crates fix), so the delegation
  assertion flips to equality.

## Cluster outcomes (condensed)

- **Store/trust/modal/mock**: feedback settlements go through a private
  raw-resolver map (foreign `entry.resolve` mutation-proof), every deref
  guarded, non-array state coerced; tombstones spent on every authoritative
  re-adding landing incl. loadAll; local-miss upsert pending-write-aware;
  seq-ordered confirmed settings; restore rechecks after awaits with
  queue-on-occupied; stale occupants evicted; import clears tombstones;
  per-preset save seqs; trimmed/aliased playlist seq spaces; trust-prompt
  dedup; equal-seq selection rule aligned frontend↔backend; repairs
  persist+emit; modal focus resolves shadow deep-active elements, per-scope
  positive-tabindex ordering, flat-tree inert/modal-stop handling, per-root
  radio groups, missing-box-only contents exemption, flat-tree iframe
  discovery, negative-scope exclusion, visible-img area resolution. Mock:
  require-string completions, shutdown hotkey-registration skip, download
  updater gate, serde seq-form accepts, JSON undefined-drop semantics.
- **Views**: destination heading focus + observer disconnect; disabled-opener
  fallback; clone second-pass hotplugs, parked-only-if-parked, routed source,
  newest span photo; Hide-toast honesty (verified no backend unblacklist —
  wording corrected), caption null-settings gating, single-display default
  scope; restore quiescence by write generation under the shared registry,
  PresetBar consultation, draft clearing on drawer delete; delete-aware
  SourceDetails resets with base-version save rechecks; backup export/restore
  registry participation; per-action away refs, shared favorite-pending
  registry, drawer guard parity; evaluator whitespace/continuation/
  trailing-comma/octal-separator/array-concat correctness; exact grid
  breakpoint; the settle-refocus family (cancel-ack successors, QR unmount
  fallback, 2FA timeout rechecks, PageJump pager blur, progress-error
  invalidation); LocalImport pointerId/button-filter/drag-off/try-scoping/
  refocus completions; PlaylistEditor stash-preserving commits; PlaybackBar
  inconclusive-refresh handling; Dropdown repeat/synthetic-click/ancestor
  watching/type-ahead resets; ui.tsx away-kinds reclaim cancellation; TrayApp
  init retry on focus + Favorite in-flight guard.
- **Backend core**: revision-origin-only deferred marks on persist requeue;
  mark retained when rollback no longer applies; absent-sibling cleanup via
  drain-time routed groups; cloned-draw post-draw supersession recheck
  (brief stale show remains, success no longer recorded); shared
  persisted+host pause decision; garbage selection payloads ignored;
  GDI→stable selection migration; evictable-basis kept bytes; canonical
  orientation classification; blacklist-safe eviction restore.
- **Backend commands**: fingerprint memo identity (volume+index), hit
  identity comparison, post-hash re-enumeration, streaming caps, `.com/
  .bat/.cmd` binding, fail-closed dot/deep dirs; rollback retries+tombstones,
  actual-destination cleanup, generation-persistence-gated tombstone clears,
  in-process planned-aside restore; pre-rename marker capture with
  abort-on-write-failure, propagated rollback outcomes, verified reapply;
  own-entry blacklist clearing, cover filtering, blacklist-aware favorites;
  canonical Workshop-ID validation, pre-save dedupes, seen-on-store props,
  pending trim/dedupe, BOM stripping; lock-still handle confinement + link
  counts + claimed-handle writes.
- **Hosts**: tray label refresh posted to the main thread (deadlock closed,
  generation-ordered); seq-max chain-head helper everywhere; landed cleared
  on any rewrite; connected-only materialization; incoming-kind routing;
  pump visibility/alpha checks, generation+TTL cache returns, stable-run
  watcher backoff; panic-snapshot retention until emission; flush-loop
  `mark_current` before `fail_scene`; fault-expiry reloads; webview pacing
  streaks outside WINDOWS, mid-loop script adoption, destroyed-entry cleanup,
  eval retry queue, started-derived awaiting_home, tokened Place, key-merging
  eviction, removal-vs-bump reuse; suffix-matched marker renames;
  `by_ref().take()` compile fix + read-audited cfg blocks; subframe pause
  propagation, suspend/resume symmetry, sign-aware sweeps, complete reset
  interception, timeline/startTime traps, children-walk scans, SOF minimums;
  scene-runtime single-strike trap paths, ownerless unattributed sync,
  text-layer gating, re-enable init pulls; sound signature replans,
  error-path flush, sound-bound dirty gating, property-first flush ordering,
  owner-loss player retention.
- **Renderer**: member/indexed LHS conversions, combined index+swizzle
  widths, paren-aware segmenters + for-init conversion, helper widths
  through expressions, `%=` rewriting, linked-widening operand propagation,
  shadow-conflict width drops, multi-line logical-line passes; alias-line
  const rescans, exponent-aware modulo boundaries, return/bracket bool
  conversion, all-declarator for-init wrapping, grouped/bvec non-constant
  detection, negation-chain recursion; estimator `webp_retained_peak`
  charging, reserve-before-read, cancellation skips decode, capped marches,
  structural tail-tkhd preference; additive fs clamps + custom-effect output
  wrapper (blend-unit accumulation residual documented), keyframe-aware
  direct-draw eligibility, refract amount pre-clamp; plain-plan skip
  predicate, Copy effect indices with failed-effect clearing; puppet
  credible-successor exemptions generalized (documented ambiguities kept);
  current-transform camera composition, cycle parity, binary-search centre
  distance, bidirectional normal-matrix rescaling, f64 tint products,
  identity-offset depth keys; cycle-member-only rooting + camera parity;
  saturating particle/tree math, f64 rope corners, bounds-safe accumulators;
  glyph expansion caps, byte-capped outline/bitmap caches, budget-charged
  parse attempts, overlay short-circuits, sprite rect clamping.
- **Steam/photo crates**: regexp complexity bounds (documented residual for
  spelled backtracking), JSON depth pre-scans (documented accessor residual),
  holder fresh-swaps, raw attribution reads, unstamped-timer drops,
  per-layer collect isolation, handler slot restoration, FinalizationRegistry
  stamping (thenable residual documented), cursor-scoped strike clearing,
  wedger-tracked merge attribution; diff-only sound plans; queue outcome
  ordering/caps/canonical orientation; JSON-whitespace scanning; VP8
  frame-dims validation + 3× retention; sidecar armed-through-drain kills;
  guest global budgets, offset-keyed caches, zip-ordered charges, stage-A
  disk modeling; browse actual-namespace stacks, encoding-qualified
  integration points, adjusted-node CDATA, HTML-only title RCDATA, breakout
  pops, implied end tags, frameset-ok latching, HTML-current marker
  acceptance; full-scan passwd mismatch evidence; slash/colon/unit/fraction
  folds; assembled-depth schema probes with last-wins dup accounting.
- **Platform crate**: pre-recorded deliveries, fn-existence-gated catch
  records, assignment-time setter flags, replay guard parity, watcher
  refcounts, own-property lookups; CLDR-49 completions (Hant TW guards,
  Deva IN, legacy aliases, private-use extension stop); proven-classic
  tri-state + DefView pairing recheck; video size re-query loop; tri-state
  window ownership preserving HWNDs on query failure.
- **Tests/scripts/config**: ~21 new pins (migration flag, version call,
  throwing listener/close, shutdown refill suppression, caption forms,
  forged-lib fingerprint, duplicate directions, exact queue ids, `.`/`..`
  slugs, per-element scroll stubs, slot-derived grid layout, landed tray leg,
  real Steam strings, focus moves, descendant activations, keyboard-active
  paths, horizontal partial clips, unfocused dismiss, false-valued nesting,
  real drawer disarm, shortcut guards, numeric octal, split members, raw
  terminators, late-resolve, platform gate, open-menu recounts, focused/
  menu-open pastes, realistic clipboardData, Animation-global execution,
  sign-flipping reverse, Media prototype resets, async emptied isolation,
  prototype resume, never-connected sweep, closed-root collection/prune).
  `release.mjs`: exclusive per-dir cargo config, loud parse failures +
  includes, sole-file base chain, host/explicit platform slug, string-aware
  JSON5 scanner, token-aware debug/profile parsing.

## Residuals deliberately carried (new/changed this round)

- Scenescript regexp: differently-spelled overlapping classes/backrefs can
  still be slow on bounded input (vendored QuickJS never polls interrupts
  during native regexp execution; pattern/subject bounds + shape rejection
  mitigate). JSON depth pre-scan can't see accessor/`toJSON`/replacer-result
  depth without invoking script code twice. Thenable assimilation jobs have
  no creator hook (neutral drain; unstamped timers drop).
- Feedback `safeSet` residual: zustand applies state before notifying, so a
  throwing external subscriber still aborts that notification pass for later
  listeners (documented in code; our own transitions are isolated).
- Diagnostics are still keyed by wallpaper alone in the frontend (backend
  now suppresses empty emissions cross-monitor to compensate; per-monitor
  UI keying remains a larger refactor).
- Scheduler cloned-draw/execute-plan brief stale show before immediate
  replan (success/deferred confirmation is now correctly withheld).
- Lock-screen span-source read remains a separate host lock (single-snapshot
  monitors + fail-closed "not current" redo).
- Additive blend-unit accumulation past 32752 toward f16 overflow remains
  (fragment clamps bound sources; final blit clamps display).
- `shader_compat` comparison-`mod()` covers guarded simple shapes.
- VFS square-block kana/digit+点 (3300–3370) unfolded (no ASCII fold).
- Windows-target compilation remains unverifiable here (no MSVC headers);
  the `RAISED` Sync fix and other hunks are rustfmt-parsed + read-audited.
- Carried: tray pending trust at 60s popover destroy; macOS top-frame
  navigation frame-blind; per-origin grants bypass deny handler (Tauri
  limitation); playback token race only without backend injection; Timeline
  `play()` no production caller; preset whole-row snapshots; per-monitor
  refresh rates = primary's; VP8L meta-group bail-unknown for transformed/
  >1Mpx streams; Windows photo-preview hash cache always rehashes; preload
  own setter-only read-back residual; photo-preview FIFO residual (refused
  reparse/device paths only).
