# Code-review round 8 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 7 (`e03c519`).
Process: 100 fresh read-only slice reviews, nine parallel fix agents with disjoint
file ownership, then main-agent integration. Clean slices (27): 1 (App shell),
3 (feedback queue), 4 (drain writes), 5 (updates), 9 (PhotosApiView),
11 (SettingsView), 16 (VirtualGrid), 19 (SteamAuthModal), 20 (LocalImport),
25 (menus/dropdown), 28 (trust flow), 31 (lib tray gate), 32 (db.rs),
33 (state sanitize), 34 (models.rs — clean eight rounds running), 43 (backup),
44 (lock screen), 45 (updater gates), 53 (gpu_select/secrets), 62 (windows desktop),
63 (application host), 64 (policy/cursor), 87 (scene schema), 90 (build config),
97 (feature tests), 99 (scripts), 100 (CI/README). The other 73 slices reported
findings (73 particles regressed from clean on f32 overflow edges).

## Verification (at integration)

- `cargo test --workspace --locked` — 1125 passed, 0 failed, 1 ignored
- `npm test` — 597 passed (23 files)
- `npm run build` — clean (both tsconfig projects + Vite)
- `cargo fmt --all` applied and check-clean; Windows files rustfmt-parsed and
  audited against vendored `windows` 0.62.2 sources (no MSVC toolchain here, as
  before); `node --check` clean on edited JS/MJS.
- `Cargo.lock` unchanged; platform crate `Cargo.toml` gained the
  `Win32_System_SystemInformation` feature locally (standalone Windows builds).

## Integration work (main agent)

- `PhotoStatus.featured_only_persisted` populated in
  `commands/photo.rs::status()` from `truongpaper_core::repo::load_photo_settings`
  (the crates agent's field landed without its only construction site, which was
  commands-scope; the tree did not compile until this).
- Manual-rotation generation bumps moved under the apply locks:
  `rotate_photo_next` gained a `manual: bool` parameter and bumps per drawn
  monitor while still holding `_apply` (command wrapper and hotkey caller pass
  `true`); `monitor.rs` apply notes before dropping its lock. The favorite site
  was verified already compliant (guard in scope at the bump).
- Renderer WebP retained mirror updated to the round-8 formula: first-VP8X-only
  flags, ANMF first-two-subchunk ALPH scan, ALPH compression-method bits
  (lossless temp+green vs raw plane), lossy YUV charge — matching
  `we_formats::binary::sniff_webp_retained` additively.

## Cluster outcomes (condensed)

- **Store/lib/types/mock**: tombstone/present-at-start guards extended to
  recovery, Steam-folder sync, failed-delete re-list, preset fallback, and
  playlist-delete reloads; monitors-epoch bumps on delete scrubs and
  `applyMonitorSource`; landed-empty `loadAll` via epoch presence;
  `playlistsLoaded` adopted-snapshot-only semantics; toggle-seq favorite
  restore; backend-exact mock eviction (non-favorite shown only, budget excludes
  favorites), previously-shown pool with reset-history return, inline refills,
  reject-don't-coerce adjustments/playlist saves, alias canonicalization,
  filter-scoped budgets/refills, Rust-trim fingerprint checks; slug-segment
  Rust trim + line-terminator tails; IME Escape propagation stop.
- **Views/components/tray**: pointer-away vs programmatic blur discrimination
  with modal-focus exemption, PlaybackBar busy-settle refocus, single-Retry
  surfaces, own-property preset priors with null-prototype rollback maps,
  delete/import busy guards at every phase, identity-captured draft closes,
  exact f32 bound, `??` manual-rotation default, 1000-property preset cap,
  debounce rescheduling for token-bumped pendings, token+inspected preview
  closes with module-store download state, routed-entry span eligibility,
  persisted featured-only field seeding with mirror reconciliation,
  `indexOf`/`split` + group visibility + value-space parens + full-expression
  method args + whitespace-tolerant tokenizing + decoded escapes + non-editable
  layout entries in the inspector, occluder-aware hover recompute, switching
  failsafe timeouts with live re-reads, single-flight sequenced tray queries,
  ColorPicker IME guard.
- **Backend core**: checkpoint-propagating atomic-bitmap backup with fsyncs,
  atomic drain+snapshot generation stamps, playlist-revision execute rechecks,
  bounded cloned-draw locks, queued-restart mirror reads, cache-storing
  playability verdicts, swap-scoped rollback counts.
- **Backend commands**: deleting-set registration closing the removal
  check-then-act window, post-read liveness rechecks, canonical token clears,
  source-aware unshow fallbacks with routed generation ties, dual-lock
  blacklist clears, bootstrap-draining quiesce, recovery folder claiming,
  all-cases vault pre-checks, completion-only `legacy_checked`, entry-point
  apply guards with counted refills, handle-held Windows enumeration with
  index re-verification, no-follow exe hashing, post-route install decisions,
  entry-captured rollback sources, clone name/id unity, errno-true readdir.
- **Hosts**: deterministic chain-head fit refresh, landed routed entries,
  cascading retain restores, lock-held runtime replacement with previous
  restoration, outcome-clearing suspend backoff gates, channel attach waits
  (round 7) followed by loaded-after-scripts ordering, retried ready signals,
  navigate-home retries, no-follow-walk confinement roots with deny-when-unpinned,
  handle-captured parents with post-rename verification, symlink-safe merging,
  fail-closed leftovers, sigma/micro folds, reseeding power loops, best-effort
  layer pulls, pre-`?` idle accrual + failed-slot caps with disable reasons,
  stable-pair accent refresh, shadow animation wiring with host-removal pruning,
  WeakMap audio nodes, ctime+revalidation preview hashes with error-flowing
  cache writes, sorted-set sound plan equality with stored-volume rewrites and
  pre-flush sync, replace-on-reload diagnostics with per-wallpaper refcounts,
  post-staging generation rechecks, HWND-collision rebuilds, center-based tray
  logical sizing.
- **Platform crate**: feature-complete standalone Windows builds, all-admission
  parent bounds, unconditional adapter-segment no-UID primaries, ten more
  likely-region languages, poison-recovering scoped locks, wrapper-tagged
  preload resolution with delivered-match setter replay and snapshot dispatch,
  setter-only accessor preservation, `Content-Length` on error responses.
- **Renderer**: first-semicolon const macros, balance-aware target-typed
  negation incl. parenthesized operands, int index negation, param-width and
  mid-line declaration scans, normalized loop bounds, multi-statement lines,
  `bool(call)` ternary conditions, typed modulo with mixed-operand `mod()`,
  width-aware texcoord truncation never beside vec4, helper-aware sampling,
  flexible varying parsing, comment-aware scalar conversion, binary-first
  width inference, arity-resolved overloads, spaced-cast detection; f64
  eye/delta preservation; composite-aware fallbacks and direct-draw exclusion,
  structural tkhd placeholder sizing, all-branch payload floors, 64 MiB probes;
  per-component NaN suppression everywhere in HDR paths, [0,1] particle alpha,
  headroom-clamped bloom combine and blur sums; rgba16f mapping, omitted empty
  copy targets, bind trim-skips, integral scale/index enforcement; always-on
  scan-back puppet candidates with scored exact-header ranking; evict-until-fit
  LRU depth cache keyed by texture identity, finite normalizers,
  inverse-transpose normals, determinant-flipped culling, user-binding FOV
  re-resolution; proportional side caps, out-of-clamp text scaling, all-corner
  sprite clamping, zero-room EXIF suppression, binary-search word breaking;
  frozen-frame pause fallbacks; fullwidth/hash/truncated reserved folds;
  finite wrapped loop-clock positions; f64 particle emission/vortex/oscillate/
  attract computations.
- **Steam/photo/six crates**: atomic WAL-safe migration backups with fsyncs,
  globbed alternate-kept accounting, per-file sweep deletion, orphan-kept
  aging, capped local failures with charged downloads, removal-truthful
  eviction marks; char-indexed escape decoding with last-wins duplicates;
  image-webp-exact prescan boundaries (ANMF unclipped ends, <max_position
  headers) with pre-decoder JPEG SOF/bounded inspect reads; captured
  `Function.prototype.call/apply`/`Reflect.apply` with frozen intrinsic
  prototypes and individually captured Object/Map/Set/Array/String functions,
  completion-aware drain stamps, captured engine reference; root-absent-proof
  sidecar escalation merges, fresh Windows tick snapshots, caller-verified
  leader kills, post-verification deadline rechecks; memoized zip-faithful
  EOCD validation with cancellation polls, stage-A ZIP64 declared-total
  rejection, non-abutting count-walk acceptance, prepended-archive offsets;
  attribute-state-machine browse scanning with tokenized templates, nested
  raw-text/RCDATA modeling, foreign-content tracking, abrupt comment endings;
  parser-exact `#base` gating incl. bare values; absolute-only account roots
  with passwd/known-folder fallbacks; NUL-rejecting VFS sanitization with
  fail-closed reserved branch and full alias coverage; first-VP8X/additive-ALPH
  WebP retained estimates; pkg entry cap; unconditional pause ring reset;
  `featured_only_persisted` PhotoStatus field.
- **Tests/scripts/config**: downloaded-item tombstone, load-first favorite,
  soft-fail flag, staleness-via-loadAll/recovery, both logout branches,
  settled post-drain writes, superseded settings re-reads, restore dialog
  rejection; eviction arithmetic/pool order/inline refill/sanitizer-output/
  trim-parity/caps/unknown-id pins; independently-guarded finally restores,
  backend-list deletes, refill-after-clear; refreshing disambiguation,
  rejection late-settles, cancel-window + rejection-swallow pins, `onImported`
  failure/empty-library pins; RAF-waited tabbed-away, target-only opener
  restore, reopen reseeding, vertical-move control, fast prefix accumulation;
  ternary/length/methods/prototype/group/non-array pins, stale-label click
  re-query, fake-timer backoff; shadow animations, ancestor recursive scans,
  AudioContext subclassing, stale-rAF guard, isolated sweeps, same-rate
  updates, port forwarding, paused-timer thaw safety; scripts verified clean.

## Documented residuals (carried or new this round)

- Scenescript Array.prototype methods on host arrays rely on the frozen
  prototype rather than per-method captures (no guest code runs pre-lockdown);
  internal await-resume hangs stay neutral-attributed (documented).
- Puppet empty-first-name resync ambiguity (documented).
- `shader_compat` untyped-operand int modulo still rewrites to `mod()`
  (documented limit).
- Tray near-corner ambiguity (documented); caption confinement denies when
  unpinned (internal callers must pin or pass a root).
- Windows photo-preview hash cache always rehashes (ctime unavailable).
- Prior rounds' residuals stand (scheduler in-flight tick during updater
  shutdown, tray pending trust vs destroyed popover, frame-blind top-frame
  navigation, persisted per-origin grants, primary-rate reporting, Windows
  lock seeding, EXIF root threading now done for command callers, Windows VFS
  link count, display-asleep seeding, event-timestamp read-time mapping,
  closed shadow roots).
