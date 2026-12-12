# Code-review round 10 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 9 (`7c4d523`).
Process: 100 fresh read-only slice reviews, nine parallel fix agents with disjoint
file ownership, then main-agent integration. Clean slices (34): 1 (App shell),
3 (feedback queue), 4 (drain writes), 5 (updates), 9 (PhotosApiView),
11 (SettingsView), 16 (VirtualGrid), 19 (SteamAuthModal), 20 (LocalImport),
21 (SourceDetails), 25 (menus/dropdown), 27 (ui cards/controls), 28 (trust flow),
31 (lib tray gate), 32 (db.rs), 33 (state sanitize), 34 (models.rs — clean ten
rounds running), 43 (backup), 44 (lock screen), 45 (updater gates),
53 (gpu_select/secrets), 54 (photo helpers), 62 (windows desktop),
63 (application host), 64 (policy/cursor), 66 (windows misc), 69 (scene graph),
71 (scene render), 83 (steam id parity), 87 (scene schema), 90 (build config),
97 (feature tests), 99 (scripts), 100 (CI/README). The other 66 slices reported
findings.

Note on agent tracking: the platform agent's report never arrived (it appears to
have wedged in a long verification step after landing its edits; a status ping
initially reached the already-finished hosts session). Integration verified the
platform diff directly, completed the remaining items (clock `eu`/`gl`/`cy` arms,
`play()` shared-rate timing, parked-release observer removal, detached-release
flush, setter watcher-marker dedupe, transitive parent bound, `Allow` header,
child-enumerator exclusion in no-`UID` primaries), and the full workspace suite
passes over the combined tree.

## Verification (at integration)

- `cargo test --workspace --locked` — 1145 passed, 0 failed, 1 ignored
- `npm test` — 658 passed (23 files; all round-10 SRC-BUG pins green)
- `npm run build` — clean (both tsconfig projects + Vite)
- `cargo fmt --all` applied and check-clean; Windows files rustfmt-parsed and
  audited against vendored `windows` 0.62.2 sources (no MSVC toolchain here, as
  before); `node --check` clean on edited JS/MJS.
- `Cargo.lock` unchanged.

## Integration work (main agent)

- Platform completions: `clock.rs` `eu`/`gl`→ES and `cy`→GB arms (+ tests);
  `macos_video::play()` stores `shared_rate` before dispatch and restores it on
  timeout (mirroring `set_rate`); parked AV releases now `removeObserver:` +
  pause before dropping the token (no retained center→block→player cycle), and
  `spawn_detached_release` flushes parked entries first; preload setter replay
  also consults `watcherReplayMatches` (fresh-bound getters deduped);
  `wpe_protocol` 405 responses carry `Allow: GET, HEAD, OPTIONS`;
  `display_identity`: no-`UID` primaries drop the rotating child enumerator from
  `stable_tail_segments` (format `target:adapter` when nothing stable remains,
  tests updated); `memory`: transitive ancestor creation bound via the snapshot
  parent chain (known creations only, cycle-guarded).
- `PropertyInspector::effectiveValues`: defaults are installed via
  `Object.defineProperty` so a `__proto__` property becomes an own entry instead
  of invoking the prototype setter (tests agent's red pin now green).
- Classifier test expectations updated to verified backend `parse_album_slug`
  behavior where the old pins contradicted it (lookalike hosts, `/albums/`,
  bare slugs, all-zero ids classify as albums; `/extra` segments and `?id=`
  forms stay null) — each case re-derived from `truongpaper-core` models.rs.

## Cluster outcomes (condensed)

- **Store/lib/types/mock**: steady-state refreshLive relaunch, post-row-confirmed
  delete repairs with global+per-monitor epoch bumps, removed-monitor landing
  bumps, confirmation-gated scrubs, preset cascade deletion in scrubs, catalog
  sequencing, adopted-only `playlistsLoaded`; `ProjectJsonProperty.type` completed;
  30-minute download timeout override; mock backend-exact eviction accounting,
  per-photo history upserts, serde-accurate adjustments/playlist/filter/pause
  validation, renderGpu validity parity, Rust-trim accelerators and fingerprint
  ids (raw-id lookup), queue emissions, previously-shown pool with reset return,
  canonical guest availability, empty-runtime rotation; literal `parse_album_slug`
  port; IME Escape stop-without-preventDefault, radio-group stops, iframe stops,
  host-only contenteditable stops.
- **Views/components/tray**: persisted-value Featured switches, inspect-in-flight
  debounce holds with re-arming on settle/hide, pointer-away clearing on
  cancel/blur with DOM-modal exemption and close-time refocus, footer-exit focus
  tracking with programmatic-refocus tagging, body-rechecked undo refocus with
  mount hover recompute and corrected bounds, distinct hover/highlight styling
  with offscreen-trigger close, deleting busy registry with failing busy Undo,
  aggregate import budgets, f32-π bounds, identity-captured draft closes,
  live-store overwrite prompts, rollback re-snapshots, module-store preview
  attempt/stale/download state, latest-probe-settled gating, exact routed span
  eligibility, shared Hide/Next busy sets with token-keyed switch marks and
  live-state re-reads, sequenced single-flight tray queries, playlist-aware
  empty states with soft-failure Retry, ColorPicker IME ordering, full WE
  condition syntax (brackets, multi-arg members, arithmetic/bitwise with correct
  precedence, JS missing-arg coercions, hex/binary/underscore literals,
  token-based group detection, static layout rendering).
- **Backend core**: blacklist-excluding favorites listing; revision-aware position
  persistence with distinct dropped/superseded outcomes, Restore stamps,
  drain-time mirror updates, generation-reverting note eviction; duplicate manual
  bump removed (verified single under-lock bump remains).
- **Backend commands**: correct 52-byte `WIN32_FIND_DATAW` + `VOLUME_NAME_DOS` +
  `FindExSearchNameMatch`, `NtQueryDirectoryFile` handle-relative enumeration with
  identity re-verification; deleting-set lifetime via importing registry +
  monotonic delete generations checked at commit, aside markers with startup
  sweep recovery, post-upsert orphan reconciliation; paired-field unshow installs,
  pinned-aware favorite/rotate checks, widened apply locks (targets+routed+
  siblings), source-covering manual bumps under lock, logical-monitor recovery
  notes, partial-failure outcome collection; bootstrap-draining quiesce, token-owned
  deleting claims, fail-closed logout vault semantics, completion-only legacy
  migration marking, backup-retained staged installs with watcher abort.
- **Hosts**: seq-defined chain heads with generation-current fit sourcing,
  lock-held span publish/routing/drains, in-lock pause snapshots; reveal
  re-dispatch for loaded unrevealed windows, generation-gated reuse recovery with
  latest-spec scripts, load-finish `awaiting_home` clearing; no-follow anchor-walk
  roots with deny-when-unpinned, handle-captured parents with post-rename
  verification, correct Win32 struct/flag in both copies; symlink-safe merging,
  fail-closed leftovers, sigma/micro folds, opened-handle identity, old-gone
  rewrite continuation; bidirectional power seeding with in-loop class
  registration; strike-on-exchange layer pulls (in-crate attribution residual
  documented), drain-first re-enables, O(1) cycle checks; stable-pair accent
  refresh with install-time seq bumps (host API + integration call sites),
  routed-entry accent gating, seq-gated demand retries; shadow animation wiring
  with prune/rewire and record draining, WeakRef master contexts, stale-handle
  timer cancellation; preview ctime/inode/post-read revalidation and EOI checks;
  duplicate-HWND guards, abandonment-token macOS close-out, success-path +
  rebuild-drain + GPU-loss diag clears with peek-consume, post-swap owner
  recomputation, single-pick tray scaling with SNI logical conversion.
- **Platform crate**: standalone-Windows feature completeness, all-admission and
  transitive parent bounds, unconditional adapter-segment primaries, twenty-plus
  likely-region languages, poison-recovering scoped locks, parked-release
  observer detachment, wrapper-unwrapping preload resolution with shared delivery
  markers and snapshot dispatch, `Content-Length`/`Allow` protocol headers.
  (Agent report lost; verified by integration diff review + full test suites.)
- **Renderer**: segment-wise anchored passes, bitwise/logical distinction,
  grouping-aware `bool(call)`, target-typed conversions, multi-loop/multi-statement
  handling, substatement widths, mid-line consts, compact-main renames; capped
  modulo width inference with unary stripping, flexible qualifier/varying parsing,
  scalar-only `float()` modulo with vector promotion, uncapped rewriting,
  swizzle-aware integer detection, known-width overload preference,
  precision-qualified varyings, grad/proj sample handling; bounded additive
  blending via the ±32752 write invariant (documented tradeoff), clamped layer
  alpha; r16f/rg1616f formats, evaluated pass/bind/FBO conditions against
  per-pass merged combos, swap execution with no-step restoration, longest-side-cap
  `fit`, plumbed `unique`, fractional-combo rejection, trim-empty slots,
  composite-aware target resolution; earliest-exact puppet resync with
  predecessor/peer scoring; modelview×capture determinant culling (projection
  excluded), texture-identity depth keys with count enforcement, rescaled-cofactor
  normal matrices, ancestor-aware camera selection; proportional text caps,
  joint sprite clamping, zero-room suppression, early-exit measuring; frozen-frame
  timeline holds with f64 math; reserved-alias parity; f64 particle computations.
- **Steam/photo/six crates**: globbed alternate-kept accounting with per-file
  aging and single-charge-at-fetch downloads; char-indexed escape decoding with
  decoded-prefix duplicate handling and origin-validated latch expiry;
  image-webp-mirroring prescans (sequential ANMF reads, saturating rounding,
  header-dim YUV, bounded JPEG reads, zero-dimension rejection); locked Array/
  Promise/RegExp species and frozen intrinsic/iterator prototypes with captured
  functions and engine refs; stamp-verified sidecar kills with single-listing
  root-absent proofs and microsecond macOS stamps; zip-9.5-faithful EOCD
  validation (memoized walks, stage-A ZIP64 selection, strict extra fields,
  cancellation polls, prepended offsets, fail-closed bounds); HTML-faithful browse
  scanning v3 (attribute states, tokenized templates, foreign stacks, framesets,
  abrupt forms); parser-exact `#base` gating incl. comment backtracking;
  fail-closed empty-root account scans with numeric UID matching; folded-segment
  VFS sanitization with separator re-splitting and full compatibility folds;
  first-VP8X/first-ALPH retained gating with VP8L charges and meta-group refusal
  (shared `webp_retained_peak` probe used by both decoders); atomic WAL-safe
  backups with validity-checked snapshots and temp sweeps; `featured_only_persisted`
  PhotoStatus field populated from the raw setting.
- **Tests/scripts/config**: downloaded-item tombstones, load-first favorite
  restore, soft-fail flags, epoch-moving staleness, both logout branches, settled
  post-drain writes, superseded re-reads incl. rejection; eviction arithmetic,
  pool order/retirement, inline-refill counters, sanitizer rejects, raw-id lookup
  pins, unknown-id asymmetry, exact-budget stopping; independently-guarded finally
  restores with backend-list deletes and returned-id captures; refreshing
  disambiguation, rejection late-settles, cancel-window pins, `onImported` guards;
  RAF-waited tabbed-away focus, target-only opener restore, reopen reseeding,
  vertical-move controls, fast prefix accumulation; ternary/length/methods/
  prototype/group/non-array/exhaustion pins; shadow animations, ancestor scans,
  AudioContext subclassing, stale-rAF guards, isolated sweeps, same-rate updates,
  port forwarding, paused-timer thaw safety; `release.mjs` later-wins config
  merging verified pre-bundle; scripts/config verified clean.

## Documented residuals (carried or new this round)

- Scenescript Array.prototype methods on host arrays rely on frozen prototypes
  (no per-method captures for filter/find/every/map/push); internal await-resume
  hangs stay neutral-attributed; layer-exchange attribution falls back to
  last-slot in-crate (host trigger works meanwhile).
- Puppet empty-first-name resync ambiguity (documented).
- `uvs` FBO field parsed and stored but not applied (no WE evidence).
- Additive blend saturation is bounded by the ±32752 write invariant, not
  guaranteed against destinations written by other pipelines (documented).
- VP8L meta-group counting bails to "unknown" for transformed/>1Mpx entropy
  streams rather than guessing (documented); unparseable consumed streams fail
  closed via the sentinel.
- Windows photo-preview hash cache always rehashes (ctime unavailable).
- Prior rounds' residuals stand (scheduler in-flight tick during updater shutdown,
  tray pending trust vs destroyed popover, frame-blind top-frame navigation,
  persisted per-origin grants, primary-rate reporting, Windows lock seeding,
  Windows VFS link count, display-asleep seeding, event-timestamp read-time
  mapping, closed shadow roots).
