# Code-review round 5 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 4 (`f0b955a`).
Process: 100 fresh read-only slice reviews, nine parallel fix agents with disjoint
file ownership, then main-agent integration. Clean slices: 5 (updates), 6 (ipc
types), 20 (LocalImport), 32 (db.rs), 34 (models.rs — clean five rounds running),
53 (gpu_select/secrets), 56 (core), 59 (photo decoder/limiter — clean three rounds
running), 73 (particles), 100 (CI/README). The other 90 slices reported findings
(81 regressed from clean after the round-4 archive-validation rewrite).

## Verification (at integration)

- `cargo test --workspace --locked` — 1070 passed, 0 failed, 1 ignored
- `npm test` — 489 passed (23 files)
- `npm run build` — clean (both tsconfig projects + Vite)
- `cargo fmt --all` applied and check-clean; Windows files rustfmt-parsed and
  audited against vendored `windows` 0.62.2 sources (no MSVC toolchain here, as
  before); `node --check` clean on edited JS/MJS.
- `Cargo.lock` carries only the intended edge: `lz4_flex` added to the renderer
  package (bounded decompress for the estimator's `ftyp` sniff).

## Integration work (main agent)

- `commands/steam.rs`: logout and switch-account verification now use
  `has_login_token_or_guard_data()` (guard-data-inclusive, fail-closed); the
  password path deliberately keeps the token-only `has_login_token` so retained
  GuardData cannot permanently block password sign-in after `forget_login_token`
  (the round-5 High).
- `WindowControls` close fallback flipped fail-closed: a rejected
  `tray_is_reopenable` query now closes (quits) instead of hiding; `lib.rs`
  doc updated; caption tests mock `tray_is_reopenable` explicitly (true → hide,
  false → close, rejection → close).
- `desktop_host.rs` adopts `spawn_desktop_lifecycle_watcher_owned`: the owner
  token is stored beside the receiver and dropped with the surfaces (initial
  spawn, supervision respawn, and watcher-death paths).
- `scripts/verify-depotdownloader.mjs`: entitlements blobs removed from
  `machoCodeHash` (slice-99 High the assigned agent had verified as
  already-handled). The pinned source carries no entitlements while Tauri
  re-signs sidecars with the app's `Entitlements.plist`, so binding them failed
  every legitimate signed release. SuperBlob structure is still
  bounds-validated; pinned hashes unchanged.

## Cluster outcomes (condensed)

- **Store/lib/types/mock**: mid-flight refreshLive relaunch at loadAll landing,
  `steamAccountLandedSeq` epoch, settings publish bumping landed seq,
  schedule-generation pending unions, favorite/preset live-epoch bumps,
  single-entry `showList` merge, pending-aware download completion, queued-event
  seq guards, Steam attempts awaiting prior cancellation, settled-confirm queue
  pruning, cross-prefix drain failure consultation, mock blacklist/rotate/
  favorite/logout/duplicate-download parity, fingerprint-bound trust refusal,
  backend-mirrored nested-openurl preprocessing, trapped modal focus.
- **Views/components/tray**: error-boundary `onError` + per-episode toast
  dedupe, inspect-before-select details, externally-reseeded playlist stash
  with synthetic-draw exclusion, per-toast undoing keys, hover+focus
  auto-dismiss pause, grid focus ownership, module-registry settings busy
  state surviving unmount (external store) with backup summary lifted, hotkey
  saves through the ordinary saving counter, focus recovery on settle,
  stored-filter normalization, module-level retrying registry, per-probe
  preview tokens, attempt-guarded 2FA settle, item-identity `nextPending`,
  native capture Escape in ColorPicker, Blink-safe focus refs, tray
  seq-guarded refresh, distinct missing-vs-null-vs-parse-failure sentinels in
  the condition evaluator.
- **Backend core**: legacy battery `"continue"` → `"continue_playing"`
  canonicalization, per-kind scheduler manual generations, cloned-draw
  rechecks, retry-due wake priority, press-time forced stamps, per-entry
  playability timestamps, `stopped()` rechecks, scheduler-exact
  `forced_next_can_advance` seeding, orphan-kind upgrading.
- **Backend commands**: persisted seed-at-creation with per-setter rechecks,
  compute-union lock reacquisition with post-write revalidation, canonical
  live-row sweep + per-delete tombstone owner tokens, photo unshow/rollback on
  every post-show error path with previous-runtime restoration, sidecar
  slot reservation before spawn with single-flight drain and download
  quiesce before logout verify, dedupe-before-cap backup favorites + 10 MB
  export cap + pervasive trimming, pre-pass lock-screen signatures, spawn-point
  updater gates with epoch-quiet drain.
- **Hosts**: guard-matched span stash drains (no cross-target restore bleed),
  entry-preserving no-previous restore with adjustments carried,
  entry-less-secondary audio demand, macOS `create_except` keep handling,
  `geoms_at` resets on partial records, target-only change emission, Windows
  pid-ownership gates, watcher supervision with backoff, PollOnDrop verified
  correct as-is, tray logical-containment monitor pick, webview snapshot
  without holding the windows lock, token-keyed cursor state, geometry
  recorded only after placement, VIEW `data_dir`/`protocol` NUL hardening,
  script-frame timer-active slots, fd-relative `openat` walks + Windows
  final-path verification, ctime-keyed hash cache with sidecar pairing hash,
  accent sequencing under the tail lock, shadow-tree media sync.
- **Platform crate**: independent fullscreen/maximized occlusion checks,
  LUID-free connector discriminators with per-clone identities and
  case-folded hashing, `ku_SY` 24-hour override, macOS video rate
  store-before-dispatch with timeout restore and bool-returning setters,
  enumeration-completeness fingerprinting with single-snapshot payloads,
  Progman cache revalidation, owner-token watcher lifetime with RAII slot
  clearing, `PROCESS_QUERY_LIMITED_INFORMATION` in `suspend_pid` (the round-5
  Critical — job suspension actually works now), snapshot-completeness
  deferred applies, per-window shared-deadline accent broadcasts, pass-union
  descendants with snapshot-timestamp guards.
- **Renderer**: define-slice and bracket-folding fixes in the preprocessor,
  balance-aware `shader_compat` conversions (comparison `=`, nested groups,
  `!` runs, loop bounds, width-1 swizzles, whole-ternary wraps), manual
  f64-basis look-at, sanitized ortho/world matrices, missing-source copy
  skips, whole-chain `samples_scene`, all-mip estimator with decompressed
  `ftyp` sniff, HDR clamps (±65504 clear/ambient/skylight, bounded bloom),
  orphan-propagating static particles with a shared prewarm budget, puppet
  resync verbatim-header requirement + f64 adjugate inverse, proportional
  text rasterization with bounds-clipped glyph draws, held-frame timeline
  pause.
- **Steam/photo/six crates**: locked scenescript slot descriptors with a
  token-guarded internal setter and creator-stamped drained continuations,
  periodic descendant re-snapshots with full-tree leaves-up kills and
  kill-time creation re-verification, comment-validated EOCD + ZIP64
  locator + typed size errors + mirror fallthrough, context-aware browse
  markers with numeric canonicalization, parser-mirroring VDF pre-scans
  (both depth-cap Highs), fail-closed staging sweeps, token-only
  `has_login_token` with guard-inclusive sign-out checks, metadata-family VFS
  fd identity with hardlink rejection and `O_NONBLOCK` opens, range-checked
  tolerant schema ints with bind-index enforcement, video-flag LZ4 exemption
  and 512 MiB decoder alignment, per-plan audio volumes.
- **Tests/scripts/config**: behaviour-pinned deferred close (install gate +
  download failure), attempt-token QR seeding, seq-bearing monitor events,
  fingerprint round-trip against the Application row, `finally`-restored
  view-test state with original-rotation capture, failed-login flows through
  the real modal, Space/clamp/type-ahead dropdown pins, `ku`/caption/
  inspector discriminators, paused/nonzero-rate playback pins, LINKEDIT VM
  overlap validation, sub-delim shell regex, `core:window:allow-close` in
  `main.json` only.

## Documented residuals (carried or new this round)

- EXIF confinement still accepts any direct `wallpapers/photos/` child; the
  fd-relative open landed, but threading the real app-data root through
  `read_exif_line`/`caption_for` signatures is blocked on `commands/photo.rs`
  ownership (partial mitigation in place).
- Windows VFS cannot reject true hardlinks (`nNumberOfLinks` needs a
  `windows-sys` dependency we-formats deliberately avoids); reparse-point
  rejection on the handle is in.
- Windows display-asleep state is not seeded at startup (no feasible query
  in vendored `windows` 0.62.2; documented at `seed_initial_state`).
- Playback event timestamps for events first read after a pause/rate change
  map at read time (documented in `web-wallpaper-playback.js`); closed shadow
  roots remain unreachable for media sync.
- Windows inner-attach failures after a successful dispatch are covered by
  the periodic re-place rather than immediate geometry clearing.
- Prior rounds' residuals stand (scheduler in-flight tick during updater
  shutdown, tray pending trust vs destroyed popover, frame-blind top-frame
  navigation, persisted per-origin grants, primary-rate reporting, Windows
  lock seeding).
