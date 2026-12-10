# Code-review round 9 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 8 (`9dca115`).
Process: 100 fresh read-only slice reviews, nine parallel fix agents with disjoint
file ownership, then main-agent integration. Clean slices (26): 1 (App shell),
3 (feedback queue), 4 (drain writes), 11 (SettingsView), 16 (VirtualGrid),
19 (SteamAuthModal), 20 (LocalImport), 27 (ui cards/controls), 28 (trust flow),
31 (lib tray gate), 32 (db.rs), 33 (state sanitize), 34 (models.rs — clean nine
rounds running), 43 (backup), 44 (lock screen), 45 (updater gates),
53 (gpu_select/secrets), 62 (windows desktop), 63 (application host),
64 (policy/cursor), 69 (scene graph), 87 (scene schema), 90 (build config),
97 (feature tests), 99 (scripts), 100 (CI/README). The other 74 slices reported
findings.

Note on agent tracking this round: the platform agent's edits were present in-tree
but its report never arrived (a status ping reached the already-finished hosts
session instead; the platform agent appears to have wedged in a long verification
step). Integration verified the platform diff directly (edits present for all
items except the `eu`/`gl`/`cy` clock arms, added at integration) and the full
workspace test suite passes over the combined tree.

## Verification (at integration)

- `cargo test --workspace --locked` — 1133 passed, 0 failed, 1 ignored
- `npm test` — 628 passed (23 files; all round-9 SRC-BUG pins now green)
- `npm run build` — clean (both tsconfig projects + Vite)
- `cargo fmt --all` applied and check-clean; Windows files rustfmt-parsed and
  audited against vendored `windows` 0.62.2 sources (no MSVC toolchain here, as
  before); `node --check` clean on edited JS/MJS.
- `Cargo.lock` unchanged (platform crate feature flag is local to its Cargo.toml).

## Integration work (main agent)

- `photo_installed()` call sites wired (hosts agent's round-8 API): after every
  `host.set_photo(...)` in `commands/photo.rs::show_prepared` and both
  `commands/monitor.rs` photo-install sites (path/decoded cloned before the move).
- `featured_only_persisted` population was already landed by the commands agent
  in round 8's integration; verified compiling and consumed by both views.
- Audio ring reset on resume: PCM accumulated during pause (post-entry reset) is
  discarded by a second ring+analyzer reset on the resume transition
  (`truongpaper-audio` lib.rs), closing the hosts agent's reported residual.
- Mock `application_*` handlers now Rust-trim wallpaper ids (NEL trims, FEFF
  doesn't) for blank checks and lookups, matching backend `trim()`.
- `safeAlbumUrl`: lone trailing `?`/`#` delimiters treated as absent; the as-is
  path returns the canonical bare form so the shell-open regex accepts it.
- WorkshopPreviewModal: superseded probes may update the displayed stale status
  only while a newer probe is still in flight (`probeInFlightCounts > 1`), so a
  late superseded "available" can't flip GGNet­work on after the current probe
  settled failed.
- Renderer WebP mirror replaced by a delegate to the shared
  `truongpaper_we_formats::binary::webp_retained_peak` (single formula:
  per-consumed-path gating, first-ALPH-wins, VP8L charges, meta-group refusal);
  the we-formats decode site now calls the same function.
- Classifier test expectations updated to verified backend `parse_album_slug`
  behavior (lookalike hosts, `/albums/`, bare slugs and all-zero ids classify as
  album slugs; `/extra` segments and `?id=` forms stay null), after
  re-deriving each case from `truongpaper-core` models.rs.
- Platform clock: `eu`/`gl`→ES and `cy`→GB likely-region arms added with test
  assertions (the platform agent's remaining item).

## Cluster outcomes (condensed)

- **Store/lib/types/mock**: updater download timeout override (30 min, verified
  against vendored plugin-updater 2.14.1 semantics), steady-state refreshLive
  relaunch on invalidation settle, post-row-confirmed delete repairs, per-monitor
  landed-seq `showList`, confirmed-deletion scrub gating, preset scrub + seq bump,
  catalog sequencing, adopted-only `playlistsLoaded`; mock backend-exact eviction
  byte accounting, reject-don't-coerce adjustments/transitions/filter/pause/volume,
  renderGpu validity parity, Rust-trim accelerators and fingerprint ids,
  queue-update emissions, previously-shown pool with reset-history return;
  literal `parse_album_slug` port in importLinks (replacing the regex), IME Escape
  propagation stops.
- **Views/components/tray**: persisted-value mode switches (Featured no longer
  overwrites the Albums pref), debounce held during in-flight inspect, pointeraway
  clearing on cancel/blur with DOM-modal exemption and close-time refocus,
  busy-settle footer refocus with anti-stale tagging, body-recheck undo refocus,
  mount hover recompute + corner-aware bounds, deleting busy registry with
  failing busy Undo, aggregate import property budget, f32-π hue bound, live-store
  overwrite prompts, rollback-time re-snapshots, module-store staleGuest/applying/
  download-error/cancelling with episode-keyed tokens and subscribe-based
  transitions, exact routed span eligibility, soft-playlist-failure Retry with
  ungated type normalization, Hide/Next shared busy with token-keyed switch marks
  and apply-success re-reads, single-flight sequenced tray queries, distinct
  hover/highlight styling with offscreen-trigger close, bracket/multi-arg/
  arithmetic/member/escape/literal handling in the inspector with group tracking.
- **Backend core**: WAL-checkpoint/backup validity (magic + quick_check) with
  atomic publish and stale-temp sweep; revision-aware position persistence
  (persist only on executed success, distinct dropped/superseded outcomes),
  Restore-plan revision stamps, drain-time mirror updates, generation-reverting
  note eviction; duplicate manual bump removed in controls; cache-storing
  playability verdicts and queued-restart mirror reads.
- **Backend commands**: correct 52-byte `BY_HANDLE_FILE_INFORMATION` (the
  Critical, both copies), `VOLUME_NAME_DOS`, `FindExSearchNameMatch`, handle-held
  enumeration with identity discard; deleting-set registration at delete start and
  import pre-checks with aside-restore on refusal, single-lock download sync;
  paired-field unshow installs, pinned-aware rotate filtering, widened apply locks
  (targets+routed+siblings) with routing-change reacquisition, source-covering
  manual bumps under lock, logical-monitor empty-display recovery; token-owned
  deleting claims, vault-read-proceeds semantics, migration `legacy_checked`
  recheck under lock; bootstrap-draining quiesce; manual notes inside guards in
  playlist/backup paths.
- **Hosts**: seq-based chain-head standing (no self-match), generation-current
  fit sourcing, lock-held direct/routed writes and retains, pause snapshot under
  lock; reveal on every loaded path with retry, awaiting-home bridge navigation,
  generation-gated reuse scripts, outcome clearing with resume backoff; no-follow
  anchor-walk confinement with deny-when-unpinned, handle-captured parents with
  post-rename verification; symlink-safe merging, fail-closed leftovers, sigma/micro
  folds, opened-handle identity; bidirectional power seeding with in-loop class
  registration; strike-on-exchange layer pulls with drain-first re-enables and O(1)
  cycle checks; stable-pair accent refresh (install bump API added); paced audio
  bridge spawn retries; shadow animation wiring with prune/rewire and record
  draining, WeakRef master contexts, stale-handle timer cancellation; preview
  ctime+inode+post-read revalidation and EOI-validated cache hits; HWND duplicate
  checks, post-send generation close-out; success-path diag clears with
  peek-consume semantics; post-swap owner recomputation and adjustment-after-replan
  ordering; single-pick tray scaling.
- **Platform crate**: standalone-Windows feature fix + unsafe-block repairs,
  all-admission parent bounds, unconditional adapter-segment primaries, ten more
  likely-region languages, poison-recovering scoped locks, parked AV releases,
  wrapper-unwrapping preload resolution with delivered-match setter replay and
  snapshot dispatch, setter-only accessor preservation, `Content-Length` error
  responses. (Agent report lost; verified by integration diff review + tests.)
- **Renderer**: segment-wise anchored passes, bitwise-vs-logical distinction,
  grouping-aware `bool(call)`, target-typed bool conversion, multi-loop lines,
  sampled-assignment `.x`, substatement widths, mid-line consts; binary-first
  width inference, textureProj exemptions, scalar-only modulo wrapping with
  vector promotion, indexed-texcoord exclusion, flexible declarations, overload
  arity resolution, whitespace-flexible scalar conversion; destination-bounded
  blend variants, clamped layer alpha, NaN-selected taps and clamped blur sums;
  r16f/rg1616f formats, evaluated effect conditions, swap command, honored FBO
  geometry/clear (`uvs` parsed, not applied — no WE evidence), fractional combo
  rejection, trim-empty slots, composite-aware target resolution; earliest-exact
  puppet resync with bounded fallbacks and predecessor scoring; MVP-determinant
  culling; evict-until-fit LRU depth cache on texture identity, finite normalizers,
  inverse-transpose normals; native-box text layout (verified already-correct
  side caps), all-corner sprite clamps, zero-room suppression; frozen-frame pause
  holds with baselining; reserved-alias parity; preset loop-position wrapping;
  f64 particle computations throughout.
- **Steam/photo/six crates**: atomic WAL-safe backups; globbed alternate-kept
  accounting with per-file sweep/aging and download charging exactly once;
  char-indexed escape decoding with last-wins duplicates and recorded-not_found
  preservation; image-webp-mirroring prescans (sequential ANMF reads, saturating
  rounding, bounded JPEG reads); locked Array/Promise/RegExp/Number prototypes
  with captured functions and frozen iterators; stamp-verified sidecar kills with
  single-listing root-absent proofs and microsecond macOS stamps; memoized
  cancellation-aware EOCD validation with zip-faithful selection, added-field
  walks, and prepended-archive offsets; state-machine browse scanning v2
  (after-attr-name, tokenized templates, foreign-content stacks, abrupt forms);
  parser-exact `#base` gating with trailing-NUL-only boundaries; fail-closed
  empty-root account scans with numeric UID matching; folded-segment VFS
  sanitization with ADS/trailing stripping; first-VP8X/first-ALPH retained
  gating with VP8L charges and meta-group refusal; pkg entry cap; unconditional
  pause ring resets.
- **Tests/scripts/config**: downloaded-item tombstone, load-first favorites,
  soft-fail flags, staleness-via-loadAll/recovery, both logout branches, settled
  post-drain writes, superseded settings re-reads incl. rejection; eviction
  arithmetic, pool order/retirement, inline-refill counters, sanitizer rejects,
  settings-output pins; independently-guarded finally restores with backend-list
  deletes; disambiguated probe/debounce/cancel pins, rejection late-settles,
  `onImported` guards; RAF-waited focus pins, target-only opener restore, reopen
  reseeding, vertical-move controls, fast prefix accumulation; ternary/length/
  methods/prototype/group/non-array pins, stale-label click re-query, fake-timer
  exhaustion; shadow animations, ancestor scans, AudioContext subclassing,
  stale-rAF guards, isolated sweeps, same-rate updates, port forwarding,
  paused-timer thaw safety; scripts/config verified clean.

## Documented residuals (carried or new this round)

- Scenescript Array.prototype methods on host arrays rely on frozen prototypes
  (no per-method captures for filter/find/every/map/push); internal await-resume
  hangs stay neutral-attributed (documented).
- Layer-exchange strikes rely on engine blamed-slot attribution (last-slot
  fallback when a trap leaves no current slot; in-crate strike is scenescript-scope).
- Puppet empty-first-name resync ambiguity (documented).
- `uvs` FBO field parsed and stored but not applied as sampling semantics (no
  evidence it is an FBO field in WE/linux-wallpaperengine parsers).
- Additive blend saturation is headroom-bounded, not guaranteed (destination read
  would be a feedback hazard; bloom's snapshot approach is the model).
- VP8L meta-group counting bails to "unknown" (no charge) for transformed or
  >1Mpx entropy images rather than guessing (documented in code).
- Windows photo-preview hash cache always rehashes (ctime unavailable).
- Prior rounds' residuals stand (scheduler in-flight tick during updater shutdown,
  tray pending trust vs destroyed popover, frame-blind top-frame navigation,
  persisted per-origin grants, primary-rate reporting, Windows lock seeding,
  Windows VFS link count, display-asleep seeding, event-timestamp read-time
  mapping, closed shadow roots, caption pre-pin legacy fallback for internal
  callers — command callers now pass the explicit root).
