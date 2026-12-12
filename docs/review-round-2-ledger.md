# Code-review round 2 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 1 (`ac3412f`).
Process: 100 fresh read-only slice reviews (batches of 25 explore agents), findings
deduplicated, then nine parallel fix agents with disjoint file ownership, then
main-agent integration. Clean slices this round: 24 (WallpaperCard/SceneReport),
34 (models.rs), 59 (photo decoder/limiter), 94 (workshop/auth/import tests),
95 (downloads/menu/GPU-picker tests). All other 95 slices reported findings
(~450 raw, heavily duplicated around a few root causes).

## Verification (at integration)

- `cargo test --workspace --locked` — 1009 passed, 0 failed (35 suites)
- `npm test` — 363 passed (23 files)
- `npm run build` — typecheck (root + node configs) and Vite build clean
- `cargo fmt --all` applied; Windows-only code rustfmt-parse-checked and audited
  against vendored `windows` 0.62.2 sources (no MSVC toolchain here, same as round 1)

## Notable integration find

Two agents' test runs hung ~80 minutes at 0% CPU. Diagnosis via macOS `sample`:
every scene-runtime test thread was parked in
`SceneScriptEngine::guarded → drain_jobs → Runtime::execute_pending_job → Mut::lock`.
`Context::with` holds the rquickjs runtime mutex for the whole closure, and the drain
call resolved to the locking `Runtime::execute_pending_job`, self-deadlocking.
Fixed by forcing the inherent non-locking `Ctx::execute_pending_job` via UFCS in
`drain_jobs` (with a comment explaining the trap); the previously hanging test then
passes in 0.01s. Lesson recorded: never call runtime-level locking APIs inside
`Context::with`.

## Cluster outcomes (condensed)

- **Store/lib/types**: `loadAll` sequencing + field-wise pending-write merge,
  pending-volume preservation on all reload paths, scrub-on-delete-failure,
  WriteQueue looping `drain()` that rejects on newest-write failure, toast Undo
  preservation + queued confirms, updates `close()` of replaced `Update`,
  `batteryPolicy: 'continue_playing'`, `'clone'` mode, `hotkeysSkipped`, legacy
  transition aliases, mock fidelity (validation, trust, scoped history reset,
  strict workshop-ID parsing via shared parser), tabbable-only focus trap,
  `Object.hasOwn` lookups, anchored import-link parsing.
- **Views/components/tray**: trust prompt identity-keyed remounts held until settle
  (no retargeting, no mid-flight unmount), single-modal arbitration, Settings
  battery literal + legacy effective-policy mapping + partial-restore surfacing,
  PlaylistsView trimmed/deduped IDs, full pre-validation, capped imports, lifted
  draft, precise preset restore; Inspector recursive-descent condition parser,
  bool-encoding normalization, prototype-safe localization, 3-digit hex;
  VirtualGrid paging/focus/clamp; workshop stale-preview guards, library-presence
  "Added", backend-mirrored preview URL validation; menus capture-phase Escape/Tab
  with focus restore; contextual error-card names; honest Hide-window labels.
- **Backend core**: bounded `read_project_json`, scrub mode invariant, playlist
  caps, corrupt pending-delete preservation, read-time sanitization, JSON-parsed
  assignment matching; cache/rotation/caption bounds in sanitize; scheduler retry
  revalidation, persisted fallback index, resumed draws, short-interval retry
  guard, detached-outcome watcher, supervisor launched-after-success; hotkey
  rollback tracking; corrupt-vault recovery; awaited exit teardown;
  close-to-hide only after tray creation.
- **Backend commands**: trust fingerprint is now a streaming SHA-256 content hash,
  re-verified inside `spawn_blocking` immediately before launch from a single
  `project.json` snapshot; property locks cover pending applies; pruned-entry
  persisted fallbacks in `monitors_list`; tombstone lifecycle (clear on recreate,
  record for Steam-managed folders, sync filtering); import-failure reapply;
  guarded cache-clear claims; blacklist generation guard; fresh-filter rotation
  with post-decode recheck; RAII refill flag; canonical album URLs on read;
  login-gate-serialized logout with token verification; generation-token saves;
  awaited guest cancel; joining bootstrap single-flight, tracked in shutdown;
  backup hotkey-drop retry actually runs, bounded reads, deduped favorites
  (bulk restore wired at integration), O_EXCL atomic writes; lock-screen span
  routing + generation recheck + all-platform pruning + exact filename format;
  updater stops hotkeys and (new) the scheduler.
- **Hosts/platform glue**: span stash refresh/guard/drain, transition routing,
  shadow-aware audio demand, atomic generation install; surface recreation retry,
  hidden-window re-hide on drift repair, `device.poll` before rebuild; stalled
  flag recomputed per pass; photo-decode worker `catch_unwind` + respawn semantics;
  spanned `note_presented` identity and union canvas sizes; property-event replay
  on scene finish; per-flag power states; replug policy announcement; tray
  logical/physical conversion per platform, Down-bound blur suppression, ksni
  position fallback; webview per-wallpaper stores, off-origin load recovery,
  origin-guarded init scripts, non-literal ready token, success-tracked evals;
  migration marker verification; scene-runtime slot-value sync, timer stepping
  without slots, settle-input fidelity, graph-aware sound plans, applied
  `effectvisible.*`; audio demand sequencing + gain reapply + `resume()` wiring;
  accent generation ordering + accurate `LAST`; bounded/fingerprinted previews;
  playback page-clock freeze (timers, WAAPI, contexts created while paused) with
  token-gated host controls (verified by a new gating test).
- **Platform crate**: inverted `call_once_force` fixed; `AVPlayerItemTrack`
  unwrapped to `assetTrack`; correct composition selectors with `AVAsset`;
  async-load transform application; loop-seek pause respect; `on_main` timeout
  drops work instead of running it inline; pooled-buffer return; attach
  rollback/rect restore, DefView→wallpaper→WorkerW order verification, setup
  retry, unconditional 24H2 DefView, watcher handshake ordering + DPI polling,
  enumeration retry; application pid-reuse guard, suspend re-snapshot,
  `keep_in_place` desktop/order/pid verification, lock re-reads, job drain;
  maximized/fullscreen classification separation; cursor top-level stop;
  `@rg=` locale overrides + full CLDR hour-cycle table; port-independent
  display IDs (one-time orphaning on upgrade, documented); uncached partial
  query results; saturating ranges, bodyless HEAD, late-attach property replay,
  audio snapshot dispatch, held-canvas refresh; video Failed-latch clearing +
  backoff, accent broadcast propagation + rollback, memory snapshot errors.
- **Renderer**: combo-name sanitization, include caps/quoted paths, mid-line
  linked-varying rewrites, generalized texcoord sampling, grouped widths,
  std140 integer types, collision-free sampler slots; compat: bound-expression
  conditions, macro-const chaining, `#version`-safe localize ordering, matrix
  widths, `lerp`→`tp_mix`, subexpression float wrapping, `==` negation context,
  index ternaries; scene-graph slot-preserving components, failed-load group
  promotion, vertical-view up fallback, `effective_visible` particles;
  scene-load budget reservation/negative caching, slot-0-only capture disable,
  budgeted bloom, device-limit clamps; nested-composition scene-clip capture;
  HDR-safe tint sanitization; effect cap counts runnable effects; particle
  debt/clock/cache fixes; puppet bind-pose fallbacks and overflow checks;
  timeline proper Bézier (handle x = time fraction), wraploop, relative keys,
  distinct TimeOfDay mode, per-channel parsing, strict JSON grammar; video
  cache symlink refusal + hashed names + boundary-safe suffixes; text area cap,
  all-faces CJK fallback, atlas layout search, hard-broken long words.
- **Steam/photo/core/we-formats/audio/scenescript crates**: cache/rotation/
  caption bounds in core sanitize+deserialize, bulk favorite restore,
  single-transaction filter save; queue eviction/deck/pagination correctness;
  client initial+final host validation, status-first Retry-After preservation,
  parameterized fetch caps, calendar-valid HTTP dates, 5xx throttling, port/
  trailing-dot handling; scenescript capability-token host API (closure-only,
  non-enumerable), read-only breaker thresholds, attributed drains with strikes,
  descriptor-safe slot reads, Rust-side tombstones, ghost-proof dispatch,
  atomic registration; sidecar pgid capture + group kill on all paths, prompt
  tail retention, 2FA-wait scanning, drain-to-completion, capped QR retention;
  guest ZIP-magic mirror validation + in-entry cancel polling; SSR marker
  attribute matching, char-boundary slicing, u64-first range checks, canonical
  workshop IDs, fail-closed `banned`; nested-`steam://` trim + depth cap;
  bounded VDF with depth pre-scan, in-copy byte counting, marker-gated
  `.previous` recovery, validated planned IDs, staging sweep, SHA-256 import
  IDs; account store fail-closed token detection, owner-only temps with
  `sync_all`, last-wins protobuf keys, checked forget outcomes; VFS path
  normalization; scene-schema null-as-field-default throughout, rescoped
  overflow guard; binary RGBA bounds, WEBP-via-FIF35 handling, validated
  FIF/PKG ranges; sound `set_paused` preserving Loop/Random layers, clamped
  delays.
- **Tests/scripts/config**: false-positive suites rewritten (real paste
  dispatch, settle-then-recount migration, real App Escape layering, exact
  VirtualGrid counts, arg-asserted cancel, driven sign-in form, playback
  listener capture + token gating + virtual-scheduler assertions, default-gated
  slider, positional ordering, applied custom colours); DepotDownloader macOS
  packaged binding via signature-truncated Mach-O code hash (validated against
  a locally re-signed copy without executing the binary), triple-derived
  packaged paths, no MSI fallback, stale-archive mtime guard, O_EXCL temps,
  atomic texture writes; shell regex anchored, CSP bare hosts added; MSRV
  raised to 1.88 with CI pinned to 1.94.0; README speed claim corrected;
  `checkJs` enabled for checksum/signing scripts (generator script excluded
  with reason).

## Residuals / deliberate tradeoffs carried forward

- Scheduler stop: a rotation already executing inside a tick may finish during
  updater shutdown (hosts teardown runs immediately after and clears it).
- `WallpaperType` keeps `'photo'`: live view branches still reference it;
  removing it is a views cleanup, not a contract fix.
- Mock download still resolves immediately (timer-driven progress is what the
  preview UI/tests exercise); cancel does stop the timers.
- Preview-grant revoke unavailable (Tauri `forbid_file` is irreversible
  per-process); mitigated by exact-file + image-type grants.
- macOS top-frame navigation cannot be distinguished from subframes in Tauri's
  API; off-origin finishes now clear loaded state and navigate home instead.
- Persisted per-origin permission grants can still bypass the deny handler
  (Tauri limitation, documented in code); per-wallpaper stores shrink the blast
  radius to the granting wallpaper.
- Timeline `x` convention follows the review-stated WE format (no in-repo
  sample pins it); TimeOfDay falls back to UTC absent wall-clock plumbing.
- Preset creation still snapshots the backend's full stored property map (no
  subset-create IPC exists).
- Per-monitor refresh rates still report the primary display's measured rate
  for every display (labelled as such in the UI).
- Smart Pause badge: a first-sighting landing between the `monitors_list`
  snapshot and listener registration can still be stale until next transition.
