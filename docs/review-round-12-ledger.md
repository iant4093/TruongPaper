# Code-review round 12 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 11 (`28524cd`).
Process: 100 fresh read-only slice reviews (batches of 25), nine parallel fix
agents with disjoint file ownership (platform crate gets its own agent this
round), then main-agent integration. Clean slices (25): 5 (updates), 6 (IPC
types), 9 (PhotosApiView), 11 (SettingsView), 16 (VirtualGrid),
26 (ColorPicker), 27 (UI primitives), 31 (lib tray gate), 32 (db.rs),
34 (models.rs — clean eleven rounds), 45 (updater), 48 (tray.rs),
53 (gpu_select/secrets), 60 (display identity), 62 (windows desktop),
63 (application/macOS desktop), 64 (policy/cursor/macOS video),
77 (timeline/json), 83 (steam id parity), 84 (local sync/import),
87 (scene schema — five rounds), 89 (audio), 90 (build config),
94 (workshop tests), 100 (CI/README). The other 75 slices reported findings.

## Verification (at integration)

- `cargo test --workspace --locked` — 1202 passed, 0 failed, 1 ignored
- `npm test` — 710 passed (23 files)
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied; Windows-only bodies rustfmt-parsed (no MSVC
  toolchain here; the `memory.rs` Windows capture closure remains
  pattern-verified only); `node --check` clean on edited JS.
- `Cargo.lock` changed intentionally: photo-api gains a truongpaper-we-formats
  dependency (shared VP8L meta-group counting for the decoder).

## Integration work (main agent)

- Scenescript `resolveLayerOwner` (slice 51 residual flagged by the hosts
  agent): removed the first-match `break` so owner resolution scans every
  key like collect/sync (first identity owner still wins), so trapping slots
  after the owner are attributed and struck instead of being skipped.
- Test-pin rewrites to final mandated semantics: favorite-toggle tests now
  assert serialized invoke order (`[true]`, then `[true,true]`/`[true,false]`)
  instead of awaiting a superseded toggle before releasing the first gate
  (which deadlocked against the per-wallpaper chain and cascaded into the
  applyPreset re-list test); mock pool-fallback premise derives the matching
  queue from status (orientation-aware scheduled refill changed the fixture);
  tray offline-retry test world made consistent with landed-check semantics
  (refresh stub keeps `offline: true` when the retry genuinely fails).

## Cluster outcomes (condensed)

- **Store/lib/mock/modal**: scrub/recovery prune presets+diagnostics to the
  landed set; load-landing diagnostics prune has an arrival guard; `answer()`
  resolves before promotion (subscriber-throw safe); settings rollback
  rechecked after its read; apply seq assigned synchronously at entry;
  trust parking identity-guarded (occupied slot throws, never overwritten),
  null fingerprints abort pre-prompt, local-miss fetches by id and parks;
  `savePlaylist` per-id seq + tombstones; favorite toggles serialized
  per-wallpaper with rollback to last backend-confirmed value. Modal focus:
  keyboard-focusable radio representatives, referenced-map `area[href]`,
  summary-less `details`, generalized host absorption, positional iframe
  entry, realm-safe instanceof, form-only `disabled`, invalid-tabindex
  handling. Mock: orientation-aware scheduled refills, rotation-refill empty
  draws, updater-window gating, source/array/String() validation parity,
  logout quiesce, unit `playback_next`, lexicographic caption cap, f32
  rounding boundary, `__proto__` own entries.
- **Views**: usershortcut capture disarmed when the drawer closes; evaluator
  literals (`null`/`undefined`/`Infinity`/`NaN`), JS string concatenation,
  maximal-munch `++`/`--`, octal escapes, lazy branch skipping, bounded
  `\u{` scan; SourceDetails save/delete/Undo all registry-aware with
  deleting guards, post-row-rethrow Undo, photos-dropdown first-status gate,
  Next pending guard, save-focus recovery; PlaylistEditor missing-id tiles,
  mode-allowed validity, 1000 caps; PlaylistsView quiescent dual drains,
  imported-value re-write before `savePreset`, duplicate-name rechecks,
  partial-adjustment fill, independent rollbacks; focus-rescue family
  (DetailsDrawer Remove guard + settle refocus, PresetBar, WorkshopBrowser
  Clear/Retry, banner successor, trust-settle opener rescue, SteamAuthModal
  supersede-window tab lock); WallpaperCard star in-flight disable +
  wheel-away; PlaybackBar/TrayApp live re-reads in every catch;
  LocalImport pointercancel/drag-off close; MonitorsView `firstError`
  recompute; AllWallpapersView loadFailed/softPlaylistsFailed gates;
  Dropdown hidden/clip detection, ResizeObserver+rAF repositioning,
  type-ahead resets, keyboard-active hover suppression.
- **Backend core**: routed-span manual generations supersede sibling plans
  (stamped atomically with the note drain + current-entry revalidation);
  restart=false manuals revert unconfirmed advances; seed rollback base for
  first-ever advances; detached successes persist immediately; post-install
  revision recheck (`PLAN_REVISION_DROPPED`); forced-Next no-plan discard;
  supervisor-restart seeding from live mirrors; `toggle_pause_now` updater
  gate; `sync_photo_deck` orientation from effective cached dims.
- **Backend commands**: trust fingerprint binds canonical exe path + sibling
  loadable companions (re-trust required for stored fingerprints);
  row-removed deletes bump completed generation on all paths, final-window
  misclassification closed, `.discard` aside markers, live-row copy
  preservation; steam recovery skips stale-sibling dirs, completed-delete
  generations persisted per-folder in settings (restart-safe), logout
  forget-before-clear, dir-only sibling restore, password-login login-task
  cancel, cancel-abort target verification, `steam_cancel_login` generation
  bump, cancel-commit upsert undo; photo entryless-source notes, drawable
  carrier grouping, span-source recovery eligibility, post-await rechecks;
  backup entry/blob caps with single warnings, existence-first favorable
  caps; lock-screen live-monitor enforcement.
- **Hosts**: landings materialize written fields everywhere (incl. retain/
  cascade), pinned targets route to themselves, pending-successor divergence
  preserves original `previous`, identical-rewrite `landed` handling,
  `ensure_photo_runtime` installs under the check lock, `connected_monitors`
  published after pruning, `routed_entry_id()` follows actual landings;
  pump mismatches trigger rebuilds, backoff refreshes preserve diffs, cache
  generation watermark, panic-snapshot renderer-live clears, own-monitor
  clear consumption, newly-blocked fault gating; webview bridge wakes on
  stale home-queues, `awaiting_home` lifecycle, bounded load-script history;
  data-dir leftover rewrite contract, marker truthiness merge, error-kind
  existence; photo-preview handle-pinned Windows fallback (documented
  by-path rename residual), overlapped opens, exact wide-path compares,
  no-follow component walks; wallpaper-preview exclusive `.part`, restored
  multi-link refusal, fd-first freshness, structural JPEG validation;
  playback `Animation.play/reverse` interception, media load/src clearing,
  WeakRef dedupe; scene-runtime per-layer strikes, read-back sync marking,
  partial pulls, per-class text equality, buffered push failures, strike
  guard; power `WTSSessionInfoEx` seeding, dimmed=on, `GetMessageW` −1.
- **Renderer**: preprocessor precision/interpolation-qualified decls, opaque
  types out of UBOs with texture splits, array×matrix location strides,
  indexed/swizzled-indexed widths, assignment/return conversion, call-RHS
  truncation; compat grouped bools, zero-bool-var conversion, target-typed
  compound wrapping, multi-const lines, brace-less return negation,
  `)`/else/do prefixes, whole-body width/uniform scans; estimator probes
  every payload with simultaneous-sum reservations and pre-probe bounding;
  clear/refract clamped ±32752 with the every-write invariant documented,
  direct-draw bypass requires bundled provenance; effect-chain copy-source
  allocation, ping-pong tracking, declared-FBO resolution, swap survival;
  puppet penalty tries t−1/t−2 peers with successor exemption (one
  documented byte-identical convention change: genuine empty-first id=256
  now loses to the successor parse — no deterministic scorer satisfies both);
  mirrored key uses capture 2D determinant (3D det was always 0), f64 camera
  composition with attachment offsets and cycle parity; scene-graph
  cross-class dup keys, pseudo-layer writes, collision-checked dup keys,
  alignment-aware attachments, O(n) cycle breaking; text full-bounds budget
  charging; particles saturating parsers, f64 oscillate/turbulence/age;
  web-runtime fold-first segments, backslash trims, NUL/DOS stem rejection,
  sanitized stored view, fd-first non-blocking video cache opens.
- **Steam/photo crates**: decoder three-buffer accounting, ~7.5 B/px VP8L
  floor, inner VP8 YUV charging, meta-Huffman parsing via shared counter,
  ALPH charges and registered-range reads; binary VP8 partition retention,
  ANMF dim refusal, 100 KiB/group Huffman charge, entropy buffers; queue
  effective-budget gates, favorite-exempt sweeps, skip-set window scanning,
  per-candidate limit abandonment; client escape divergence/leniency and
  matched-root scanning; scenescript frozen statics/constructors, locked
  bindings, `BigInt.prototype` freeze, attributed merge strikes,
  descriptor-safe layer APIs, guarded hierarchy writes; sidecar `LC_ALL=C`,
  pre-disarm kill registration, CIM truncation refusal, pending recheck,
  pre-query deadline gates; guest `disk_with_cd` equality, scan continuation,
  ZIP64 checked-add parity, work-budget scanning, cross-candidate caches,
  EOF walks; browse spec foreign-stack rules; account fallback skip on any
  mismatch evidence; VFS complete folds incl. multi-char expansions via
  `fold_str` (round-11's completion had not landed these ranges).
- **Platform crate**: preload verified-define claiming, reentrancy sequence
  guard, per-fn throw recording, delta-accurate delivery with key-coverage
  suppression, in-dispatch general-duplicate suppression, prototype-setter
  recapture, getter-stored wrapped dispatch, WeakMap-keyed delivery records;
  memory snapshot-guarded recapture with post-rejection memoisation;
  clock CLDR likely-region completion + `@hc=` keyword parsing.
- **Tests/scripts/config**: ~24 new pins (scrub branch isolation, diagnostics
  across landings, selection repairs, catalog overlap, settled-after-arrival
  settings, retry args, true empty-playlist rotation, skip-off refill,
  bundled-patch atomicity, orientation count, error-box scoping, applied
  playlist id, tray throwing-apply legs, overlay layout, pointer-sequence
  toggle-close, container scroll clips, reload retention, rerender values,
  rejected-retry recovery, paste events, false twins, `groupend`, token
  group refs, focus-after-unmount, capture-aware shadow roots, prototype
  pause paths, sweep isolation, outer-root wiring). `release.mjs`: platform
  `.json/.json5/.toml` chain, two-phase RFC 7396, cargo-config resolution,
  version paths, duplicate-notes consumption, signature non-empty check.

## Residuals deliberately carried (new/changed this round)

- Puppet byte-identical ambiguity: genuine empty-first id=256 vs t−1 phantom
  of id=1 — successor parse wins by convention (round-10 test updated).
- Photo-preview Windows rename remains by-path within the pinned parent
  (std lacks handle-relative rename; mitigations in place, documented).
- Scheduler post-install revision recheck: the brief stale show itself is
  not unwound (retry immediately replaces it).
- Windows-target compilation remains unverifiable here (no MSVC headers);
  `memory.rs` Windows capture closure and `sidecar.rs` CIM change are
  pattern/rustfmt-verified only.
- Carried from round 11: scheduler in-flight tick during updater shutdown;
  tray pending trust lost on popover destroy at 60 s idle; macOS top-frame
  navigation frame-blind; per-origin grants bypass deny handler (Tauri
  limitation); playback token race only without backend injection; Timeline
  `play()` has no production caller; preset creation snapshots the whole
  row; per-monitor refresh rates report the primary's; scenescript
  await-resume hangs stay neutral-attributed; `shader_compat` untyped-int
  modulo still rewrites to `mod()`; additive saturation bounded by the
  ±32752 every-write invariant (custom WE effects/bloom residual);
  VP8L meta-group counting bails unknown for transformed/>1Mpx streams;
  Windows photo-preview hash cache always rehashes; preload own
  setter-only accessors cannot deliver read-back values (documented).
  Mock residual beyond round-12 scope: `<= f32::MAX` thresholds remain in
  `sanitizeAdjustments`, playlist-transition duration, and property-value
  validation (noted by the store agent, not cited by any slice).
