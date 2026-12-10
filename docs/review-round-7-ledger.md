# Code-review round 7 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 6 (`9ab9a39`).
Process: 100 fresh read-only slice reviews, nine parallel fix agents with disjoint
file ownership, then main-agent integration. Clean slices: 1 (App shell),
3 (feedback queue), 5 (updates), 6 (ipc types), 19 (SteamAuthModal), 23 (PlaybackBar),
28 (trust flow), 31 (lib tray gate), 32 (db.rs), 34 (models.rs — clean seven rounds
running), 43 (backup), 44 (lock screen), 53 (gpu_select/secrets), 63 (application host),
64 (policy/cursor), 73 (particles), 83 (steam id parity), 85 (account store),
87 (scene schema), 90 (build config), 97 (feature tests), 99 (scripts). The other
78 slices reported findings.

## Verification (at integration)

- `cargo test --workspace --locked` — 1106 passed, 0 failed, 1 ignored
- `npm test` — 548 passed (23 files; includes the previously-red SRC-BUG pin, now green)
- `npm run build` — clean (both tsconfig projects + Vite)
- `cargo fmt --all` applied and check-clean; Windows files rustfmt-parsed and
  audited against vendored `windows` 0.62.2 sources (no MSVC toolchain here, as
  before); `node --check` clean on edited JS/MJS.
- `Cargo.lock` unchanged this round (no new dependencies).

## Integration work (main agent)

- `web-wallpaper-playback.js::fireTimer`: paused guard added (stale native
  callbacks queued before a pause no longer run handlers while paused; entries
  stay pending and `thawTimers()` re-arms them) — turns the tests agent's
  intentional SRC-BUG pin green.
- `photo_preview.rs::open_windows_no_follow`: `FILE_FLAG_BACKUP_SEMANTICS`
  OR'd into `CreateFileW` flags so directory opens succeed on Windows
  (commands agent's local helper already had it; the shared helper now matches).
- Caption EXIF confinement threaded through `commands/photo.rs`: both call sites
  (`photo_evict_missing`-style stale scan and `set_host_caption`) now pass the
  real app-data photos root (`data_dir::photos_root`) to
  `read_exif_line_in`/`caption_for_in`; the legacy suffix fallback now only
  serves pre-pin internal callers.
- Renderer WebP probe mirror: `scene_renderer::decode_container_image` peak
  check now adds the same retained-buffer estimate as
  `we_formats::binary` (animated +2×RGBA, lossy+alpha +RGBA/2) via a local
  `webp_retained_extra` RIFF/VP8X sniff.
- `albumsFeaturedOnly` is seeded view-side from a mode-independent
  localStorage mirror (the backend exposes no raw persisted field on
  `PhotoStatus`); left as a documented residual rather than widening four
  crates' IPC surface for it.

## Cluster outcomes (condensed)

- **Store/lib/types/mock**: favorite success restores the committed value
  (per-wallpaper toggle seq), `loadAll` landings bump both landed epochs,
  recovery/download stale branches are upsert-only with delete tombstones,
  `playlistsLoaded` store flag (success-only), sticky drain rethrow removed,
  Rust-trim album matching with JS workshop trim preserved, IME-aware Escape;
  mock awaited refills, cache-limit eviction, previously-shown rotate pool,
  playlist caps, unknown-id no-ops, pause validation, backend adjustment
  sanitization, battery/scheme canonicalization.
- **Views/components/tray**: direct-flip Apply focus recovery, body-only
  LocalImport refocus, stash-pure synthetic draws, module-registry
  saving/importing flags with mutual exclusion, BigInt u64 interval bound,
  null-prototype `__proto__` writes, registry prev-props + preserved hotkey
  drafts, honest GPU loading/failed/empty states with single guarded timers,
  store-flag filter normalization subscribed to Retry refreshes, unfiltered-count
  banner logic, split hover/focus pause with pointer recomputation, successor
  Undo refocus, filtered-set focusKey clearing, height-aware measuring,
  scrollable-parent verification, debounce-vs-preview token independence,
  module-store preview starting state with episode-keyed tokens, clone
  re-reads/routed verification/lock-pending resets, position-resetting
  Dropdown with tracked pointer, top-layer Tab/Escape gates, ColorPicker
  layer popping + ancestor visibility, LoadErrorCard rescue without the
  frozen-retrying deferral, retrying tray-reopenable hook, per-monitor
  switching sets cleared on item change, inspector ternary/length/text-method
  syntax with own-property lookups and combo guards.
- **Backend core**: transition-alias canonicalization, locked cloned draws
  (deadlock-safe variant), batch-take generation stamps, entry-less restart
  consumption at seed, shared cloned-draw deadline, pending-reset-aware
  hotkey advance checks via a live schedule mirror, scheduler-cache
  playability verdicts, swap-scoped rollback error counts.
- **Backend commands**: per-retry deletion rechecks, fail-closed live-row
  resolution, lock-free listing canonicalization, routed-entry photo reads
  everywhere, transactional rotation assign+mark, absent-staging download fix,
  per-entry recovery rechecks, migration empty-file recheck + save re-read
  loop, erroring quiesce (no forget/verify on timeout), detached-reaper
  reservations, pre-destructive vault checks, entry-point apply guards +
  counted refills + generic apply counter in the drain, in-lock playlist
  recheck, handle-based directory listing, pinned-runtime rollback preference,
  files-by-prop rebuilds, post-activation rect rechecks, in-lock pause emits,
  deterministic clone id resolution.
- **Hosts**: transitive cascade photo-defaults refresh, locked mutator
  snapshots, `landed` re-stash marking, interleave-safe runtime replacement,
  class+pid handle staleness, present-class survivor recreation,
  generation-tokened macOS creates, clearable diagnostics, reseeding power
  retry loops, scale-consistent tray fallbacks, outcome-atomic suspends,
  channel-waited attaches, post-token `page_loaded`, recovered-load emissions,
  fail-closed streamed data-dir identity with symlink-safe merging and
  recursive leftover checks, pre-`?` idle accrual with per-context disable
  reasons, tail-rechecked accent claims, no-follow pinned photo writes with
  pinned cache roots and fd hard-link rejection, nonzero-ctime hash trust,
  EXIF orientation on decode, shadow-aware animation sweeps, subclass-safe
  AudioContext, diffed sound replanning with pre-flush state sync, timed
  sound construction retries, stop-before-start ownership.
- **Platform crate**: public `stable_id_for_gdi_name`, unconditional
  adapter-suffixed UID primaries, adapter-free no-UID primaries, ca/hr likely
  regions, reclaimable parked AV releases (never off-main dealloc), completeness-
  gated poll fingerprints with silent baseline seeding, verified attach
  rollback, merged GPU counts, wrapper-unwrapping preload resolution with
  shared delivery markers and payload-change-only retries, parent-bounded
  descendant admission, enum-failure accent errors, applied-rate reporting.
- **Renderer**: value-context bare-bool negation, int index negation,
  param-width scanning, normalized loop bounds, multi-statement lines,
  per-declarator target typing, parenthesized ternary wrapping, int modulo;
  typed modulo rewriting with int-context retention, inferred RHS widths,
  shared flexible declaration parsing, sign-aware modulo operands,
  param-width texcoord truncation, bounded expression recursion; f64
  eye/delta direction; composite-aware copy fallback, tkhd placeholder
  sizing, payload-byte estimator floors, 64 MiB probe heads, trimmed slots,
  capped track dims; per-component NaN bloom suppression, [0,1] particle
  alpha, headroom-clamped combine via pre-bloom snapshot, sanitized layer
  backdrops, vertex-stage clamping; rgba16f mapping, omitted empty copy
  targets, bind trim-skips, FBO dedupe; scan-back puppet resync with
  terminator-consistent headers; evict-before-charge LRU depth cache,
  guarded normalizes, FOV binding unwrap; native-box text layout with
  out-of-clamp scaling, all-corner sprite clamping, room-clamped EXIF,
  binary-search word breaking; set_frame-invalidated pause freezing;
  fullwidth/hash-alias reserved folds; poison-proof loop clock.
- **Steam/photo/six crates**: atomic `.bak` publishing, kept-file sweep
  reconciliation + budget counting + deferred mismatched deletion +
  skip-not-abort promotion failures + kept-restore on DB failure,
  depth-aware exact-match 404 classification with escape decoding and
  per-endpoint decaying width latch, ANMF-descending + VP8X-extended WebP
  prescans with pre-`into_decoder` limits on every path; scenescript locked
  `globalThis` + IIFE-captured intrinsics + token-guarded runtime helpers for
  every Rust eval snippet (no bare globals remain in host paths); sidecar
  stamp-verified descendant kills from unverified leaders, trusted-root-only
  snapshot merging, deadline-checked Unix kills, registered explicit kills
  with loop-drained pending set, fresh Windows snapshots, pre-reap escalation
  snapshots; zip-faithful single-backwards EOCD scan with disk/CD-walk
  validation, full-range signature searches, complete ZIP64 triggers;
  state-machine browse scanning (attr-value ownership, `=`/tag-end edges,
  noscript/template/CDATA contexts, delimiter-aware extraction);
  preamble-only `#base` raw handling with parser-exact skip; deny-by-default
  VFS roots with VFAT truncated-stem aliases; pkg entry cap + WebP retained
  probe estimates; unconditional pause ring reset.
- **Tests/scripts/config**: landing-race pins for store/download/settings/
  preset/favorite/logout, both-blob preset pins, trim/code-point/boundary
  pins, finally-isolated cleanups with a valid-id retry, disambiguated
  probe/debounce/2FA/cancel-pending pins, expiry-vs-wrap disambiguation,
  focus established/tabbed-away pins, rendered null-default + relativization
  edges, click-path IPC asserts, nested-shadow/injected-token/subclass/
  redundant-pause-at-distinct-times playback harness; shell regex `+`→`*`
  for the empty slug; README unsigned-build config override.

## Documented residuals (carried or new this round)

- Scenescript pure async-resume hangs stay neutral in drain attribution
  (QuickJS exposes no creator hook; documented).
- Puppet empty-first-name resync ambiguity (documented, unchanged).
- `shader_compat` int-modulo of untyped operands still rewrites to `mod()`
  (documented limit; blanket int-decl skipping would break float-returning
  helpers).
- Tray near-corner monitor ambiguity (documented).
- Windows photo-preview hash cache always rehashes (ctime unavailable;
  correctness over speed, documented).
- `albumsFeaturedOnly` seeding uses a view-side mirror until the backend
  exposes the raw persisted preference on `PhotoStatus`.
- Prior rounds' residuals stand (scheduler in-flight tick during updater
  shutdown, tray pending trust vs destroyed popover, frame-blind top-frame
  navigation, persisted per-origin grants, primary-rate reporting, Windows
  lock seeding, Windows VFS link count, display-asleep seeding, event
  timestamp read-time mapping, closed shadow roots, caption pre-pin legacy
  fallback for internal callers).
