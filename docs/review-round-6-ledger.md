# Code-review round 6 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 5 (`f075173`).
Process: 100 fresh read-only slice reviews, nine parallel fix agents with disjoint
file ownership, then main-agent integration. Clean slices: 4 (drain writes),
5 (updates), 6 (ipc types), 20 (LocalImport), 28 (trust flow), 32 (db.rs),
33 (state sanitize), 34 (models.rs — clean six rounds running), 43 (backup),
53 (gpu_select/secrets), 56 (core crate), 73 (particles), 90 (build config),
100 (CI/README). The other 86 slices reported findings.

Round 6 also caught several round-5 items that had fallen between agents'
itemized scopes and confirmed them still live; each was explicitly owned this
round (photo-api queue/client/decoder, preview fd rewind, desktop-host audio
items, cursor Progman-root requirement).

## Verification (at integration)

- `cargo test --workspace --locked` — 1102 passed, 0 failed, 1 ignored
- `npm test` — 517 passed (23 files)
- `npm run build` — clean (both tsconfig projects + Vite)
- `cargo fmt --all` applied and check-clean; Windows files rustfmt-parsed and
  audited against vendored `windows` 0.62.2 sources (no MSVC toolchain here, as
  before); `node --check` clean on edited JS/MJS.
- `Cargo.lock` unchanged this round (no new dependencies).

## Integration work (main agent)

- `controls.rs::apply_hotkeys`: in-lock `UPDATER_SHUTDOWN_REQUESTED` recheck
  under the `APPLYING` mutex — non-empty targets degrade to the empty
  force-clear path, atomically closing the sample→register gap the settings-side
  double-check could not.
- Escape layering converged on the existing `src/lib/escapeStack.ts` registry
  shared by Dropdown/ContextMenu/ColorPicker/useModalFocus (views agent
  confirmed no duplicate stack was created).
- `playlistsLoaded` exact gating would need a store field; the view instead
  probes `playlist_list` itself before normalizing the stored filter (sound,
  one extra IPC on load). Noted as a residual simplification candidate.

## Cluster outcomes (condensed)

- **Store/lib/types/mock**: settled-invalidated refreshLive relaunch,
  download-complete landed-epoch guard, logout landing when the superseding
  login produced no account, queued `settings://changed` re-read after publish,
  post-drain scheduled-field preservation in `applyPreset`, favorite success
  epoch re-mark, `failuresByKey` cleared on superseding success, cloned-confirm
  settle, full C0∪JS-trim importLinks parity both directions, first-summary
  tabbability + closed-details/`content-visibility` visibility walk, mock
  per-filter refills/draws/validation (credential/property/preset/cache-limit/
  Rust slug trim) and superseding sign-ins; `safeAlbumUrl` shell-safe as-is path.
- **Views/components/tray**: modal episode cleared only on successful render +
  Reload-app boundary affordance, backend-mirrored span-lock enablement,
  clone awaiting/verifying applies with parked-state surfacing, album-load
  failure marking, stash-derived synthetic draws, live-draft completion refs,
  import in-flight guard, registry-lifted settings/update/hotkey state,
  shared retrying registry across Library+Workshop, per-attempt preview tokens
  with module-level starting map, cross-playlist deferred-reset application,
  shared topmost Escape stack, placement-ordered scroll-into-view,
  stationary-cursor hover guard, truthful Hide-vs-Close caption labels,
  split hover/focus pause refs with Undo refocus, body-reclaim had-focus
  gating, item-identity PlaybackBar with tolerated photo status-refresh
  failure, per-monitor TrayApp seq guards/sets, null-default substitution and
  numeric bool parsing in the inspector evaluator.
- **Backend core**: tray-less Studio close now `prevent_close()` + `exit(0)`
  (windowless-strand High), per-monitor cloned draws, absent-monitor manual
  notes, unified manual-generation lock, scheduler-restart `seq_floor`,
  per-entry cache times, commit-rollback unregistering unreached
  pre-registrations, live-entry raw-index mirroring in `forced_next_can_advance`.
- **Backend commands**: DB-lock-held pause/volume persist+set, routed-entry
  photo previous/generation lookups, Application post-hash recheck, no-follow
  directory enumeration, marker-alone sweep fix + deletion-time owner recheck +
  tombstone adoption, span-photo unshow restoring on the routed source,
  per-monitor recording-error collection, sign-in quiesce + refcounted
  registration gate, RAII reservation release, logout migration-before-clear,
  CAS shutdown reset, applied-key lock-screen recording with 60s backoff cap,
  photo apply gates + in-flight counter in the updater drain, settings
  post-lock flag rechecks, per-iteration playlist gates.
- **Hosts**: standing-only stash written refresh under lock, cascading restores
  with landed flags, re-validated retain re-stash, carrying transition entries,
  pid+class `window_is_ours` with rebuild-on-foreign, present-mode-aware
  partial keep, target-change `platform_event`, backoff-respecting empty-next,
  post-settle diagnostics diffs, pre-clear polls, paused-first sound start +
  reload replanning + latch clearing, `DESKTOP_WRITEOBJECTS` corrected to
  `0x0080`, scale-consistent tray monitor pick, webview home-reload on
  token/script failure, synchronous suspend status, real attach success,
  `load_generation` sent-state, non-macOS 12s ready gate, destroy() funneling,
  verbatim/case-folded data-dir rewrite with coverage-checked marker, capped
  timer-active tracking, claim-time accent rechecks, caller-canonical final-path
  verification, dirfd-pinned writes, FILE_ID Windows identity, fd rewind +
  guessed-format preview decode, recursive shadow scans.
- **Platform crate**: Progman/WorkerW-root desktop detection (cursor + policy),
  UID-only panel suffixes with adapter-segment discriminators, deterministic
  clone resolution, likely-region clocks, main-queue `Retained` release in
  Drop, attached-only GPU ranking, widened topology fingerprint, pre-send id
  refresh, Progman style re-reads, `(pid, creation)` stability + exact-match
  confirmation + deferred consumption, preload replay dedupe/restart/isolation,
  partial-success accent broadcasts with fresh rollback budgets, pass-1-timestamp
  descendant admission.
- **Renderer**: define-strip for re-emitted folded macros, whitespace-flexible
  uniform parsing, grouped metadata declarators, multiplicative modulo chains,
  for-init width inheritance, indexed RHS widths, `uint` packing, suffixed
  literals; target-typed negation, index/nested-header contexts, scalar-decl
  truncation, mismatched-ternary branch wrapping, token-aware comparisons,
  inline-statement anchoring; sanitized inverses, delta-preserving clamps,
  binary-search `point_along`, f64 camera time; referenced-composite base-slot
  binding, payload-dimension estimator probes, particle empty-slot filter;
  HDR saturation in blend/particle/model shaders (alpha clamped to [0,1] as
  coverage), Inf/NaN bloom guards; effect-chain trimming and slot caps;
  charged ancestor prewarm, orphan-before-create statics, verbatim puppet
  resync with trailer tolerance; depth-budget refunds, normalized light
  direction, sanitized camera basis, folded material strings; production
  text scaling from the native layout box, f64 sprite corners, clamped EXIF
  lines; host-wall pause freezing; VFS-mirrored reserved-host fold; finite
  loop-clock positions.
- **Steam/photo/six crates**: kept-replacement reuse + held-skip accounting in
  the photo queue, boundary-safe 404 classification, pre-orientation decoder
  limits with an 8 MiB WebP EXIF pre-scan; scenescript locked Vec globals with
  captured constructors, closure-private slot authority behind a frozen registry,
  captured intrinsics, cleared drain stamps, pre-attribution owner resolution,
  descriptor-safe merges, frozen audio parents, primitive-field replacement;
  sidecar stamp-verified kills (never bare pgid/root `/T` without leader stamp),
  shared kill deadline, bounded drains, tracked pending kills; zip-crate-faithful
  EOCD/ZIP64 candidate validation rejecting before parse; HTML-faithful browse
  marker validation (quote closure, case-sensitive ids, raw-text skipping,
  end-tag delimiters, double-escape states) with exact decimal canonicalization;
  parser-exact `#base` pre-scans, staged-payload containment, extension-independent
  video sniffing, watcher identity on Windows; token-only unreadable-guard
  handling; mount-pinned VFS roots with NT hash aliases and fullwidth folds;
  Value-first schema parsers with placeholder list entries and `1..=64` scales;
  combined native+RGBA embedded-image caps with pre-allocation length checks;
  audio ring-buffer pause reset.
- **Tests/scripts/config**: deferred-dialog gating, trim/cache/fingerprint/
  preset pins against the fixed mock, finally-restored shared state with
  distinguished cancel-restore, out-of-order probe/late-settle pins,
  aria/focus-restoration pins, sentinel/null/relational/parse-bound pins,
  A→B→C rollback pin, shadow/injected-token/subclass/redundant-pause playback
  harness; packaged entitlements bound via per-target pins digests (generated
  by signing temp copies, never executing) with LINKEDIT vmaddr/vmsize
  cross-checks validated against tamper cases.

## Documented residuals (carried or new this round)

- Scenescript pure async-resume hangs stay neutral in drain attribution
  (QuickJS exposes no creator hook for internal await jobs; documented).
- Puppet `finish()` ambiguity for genuinely empty-first-name clips (true and
  true+1 both parse; documented, unchanged).
- `shader_compat` deliberately does not truncate call arguments (`foo(v4)`)
  or indexed operands — calls legitimately take the full vector.
- Tray monitor pick near shared corners retains inherent ambiguity (documented
  in `tray.rs`).
- Windows async photo-preview hardlink count and device-swap open blocking
  have documented residuals (sync paths are covered).
- `playlistsLoaded` store flag not added; the view probes `playlist_list` itself instead.
- Prior rounds' residuals stand (scheduler in-flight tick during updater
  shutdown, tray pending trust vs destroyed popover, frame-blind top-frame
  navigation, persisted per-origin grants, primary-rate reporting, Windows
  lock seeding, EXIF root threading, Windows VFS link count, display-asleep
  seeding, event-timestamp read-time mapping, closed shadow roots).
