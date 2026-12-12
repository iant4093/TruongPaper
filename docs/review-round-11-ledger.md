# Code-review round 11 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 10 (`92c742e`).
Process: 100 fresh read-only slice reviews (batches of 25), nine parallel fix
agents with disjoint file ownership plus one main-agent integration agent for
the platform crate and leftover mock/playback pins, then main-agent
integration. Roughly 40 slices came back clean; the rest reported findings,
including Criticals (WebP prescan fail-open, `#base//comment` backtrack,
guest-download ZIP64 selection parity), Highs (scenescript timer-`this`
attribution spoof, shader compat/preprocessor brace-less and precision cases,
VFS fold completeness, puppet predecessor penalty, browse decoys) and the
long tail catalogued below.

Note on dispatch: the platform-crate slice fixes (65 preload, 66 memory) were
missed in the original nine-agent dispatch and were completed by the
integration agent; verified in-tree directly.

## Verification (at integration)

- `cargo test --workspace --locked` — 1171 passed, 0 failed, 1 ignored
- `npm test` — 686 passed (23 files)
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied; Windows-only bodies rustfmt-parsed (no MSVC
  toolchain here, as before — the `memory.rs` on-demand ancestor-capture
  closure on the Windows path is pattern-identical to the direct-parent
  capture but not target-compiled on this Mac); `node --check` clean.
- `Cargo.lock` unchanged.

## Integration corrections (main agent)

- Hotkey pin (slice 92 follow-up) was a false positive: backend
  `commands/settings.rs` rejects >64 code points as "too long" BEFORE
  sanitizing, `state.rs` truncates with `chars().take(64)`, and exactly-64
  astral input then fails Tauri `Shortcut` parsing in `apply_hotkeys` —
  rejecting the whole update, exactly as the mock's `canonicalAccelerator`
  does. Pin rewritten to assert parse-rejection at 64 and at 33 emoji
  (33 code points / 66 UTF-16 units — distinguishes code-point counting
  from UTF-16 length), "too long" at 65, stored value unchanged throughout.
- Eviction test setup: `photo_set_filter`'s backend-accurate
  orientation-aware inline refill changed the byte totals, so the fixed
  100 MB floor no longer landed mid-candidate-list. The test now derives
  the limit from the actual evictable total (excess past candidate 0,
  within candidate 1) and asserts it stays above the 100 MB clamp.

## Cluster outcomes (condensed)

- **Store/lib/types/mock**: scrub fallbacks cover direct + surviving-playlist
  monitors; diagnostics pruned on scrub and both load landings; selection
  repair in showList/deletePlaylist landings; settings consumption gated on
  start-seq AND published-seq; catalog newest-success tracking. Feedback
  queue promotes past settled visible confirms in both `ask()` and reset.
  `ProjectJsonProperty` completed (`divider`/`image`/`usershortcut` + layout,
  precision, fileType/mode fields). Mock: browse-query validation mirroring
  `browse_url`, empty-display draws after refills, pinned-favorite refusal,
  lock-screen validation, string-required id/key args, >f32::MAX sanitizer
  defaults, `backup_export` counts, loaded-after-changed emissions,
  orientation-aware inline refills, caption-key C0/C1-only control filter.
- **Views**: preload catch guards, drawer IME guard, custom-color default
  (no 3-digit expansion), source control disabled until first status,
  WebKit focusout pointerdown-inside-menu guard, settle-consumed
  pointer-away flags (WallpaperCard/PlaybackBar), banner successor refocus,
  trust-settle dialog refocus, disabled dropdown hover guards, scroll-clip
  dropdown placement, per-key playlist adjustment rollback with f32-tolerant
  comparisons, flush-before-import ordering, shared `playlistsBusy` registry
  (view + drawer + SourceDetails), disclosed missing-keys import errors,
  live-store import rechecks, draft-overwrite warnings, resolved-first routed
  span photos, all-display clone re-verification, live-state re-reads in
  tray Hide/retry catches. Inspector: WE `precision` decimals, strict
  `===`/`!==`, unary-before-`**` fail-open, paren-required method calls,
  assignable `usershortcut`, Markdown-lite labels, `fileType` filters with
  decoded labels, linked image entries.
- **Backend core**: `sync_photo_deck` propagates featured/album/orientation
  reclassification to `photos_cache`; scheduler retry cleanup clears
  deferred marks/queued changes/`position_prev` and reverts the index;
  controls selection honours `{monitor_id, seq}` tokens; atomic
  `live_reset_snapshot()` under one lock scope; shared-statics test lock.
- **Backend commands**: Windows directory enumeration is
  `NtQueryDirectoryFile`-only (path fallback deleted); completed-vs-aborted
  delete generation split (aborted deletes never refuse commits), unplanned
  imports get planner-canonicalized destinations + global completed-delete
  fallback; steam install backup ordering (never delete sole copy before
  verified swap, generation markers, recovery refuses user-deleted items),
  reapply only after commit success, password-login quiesce, logout forgets
  file AND vault accounts, join-error watcher abort + monitor reapply;
  photo pinned guards, per-routed-entry rotation grouping, stranded-entry
  exclusion, photo-showing-source requirement (favorite pinned check and
  blacklist accent bump verified already present from round 10).
- **Hosts**: occupied routed rewrites refresh `previous` on any divergence;
  span-drain materializes written fields; `ensure_photo_runtime` single lock
  hold; single-snapshot `audio_demand`; webview home-queue recorded only
  after successful navigate, generation bump on any load start with 10 s
  bridge re-navigation, property forwards update stored load scripts;
  data-dir pending-delete marker keys renamed with the root; photo-preview
  captured parent confined to the canonical root; playback light-DOM descent
  on reinsertion, WeakRef suspended contexts, page-pause wrapping so thaw
  cannot resurrect page pauses; scene cursor events buffered/redelivered,
  init outputs pushed before first `applyUserProperties`; accent install-time
  routing via `routed_entry_id()`; seq-gated audio demand/retry clearing;
  diagnostics deferred-clear consumption, wall-clock settle gating for paused
  scenes, GPU-loss clears on all drop paths; pump post-repair rect/order
  verification, backoff-respecting geometry refresh, caller-geoms Windows
  creation, pre-armed abandonment tokens, monotonic cached-monitor stores;
  center-consistent tray scaling. `RegisterClassExW` u16 handling and macOS
  session seeding verified correct as-is.
- **Renderer**: shader_compat brace-less/const/qualifier prefixes, grouped
  declarators, int/uint target typing, sampled `.x` on brace-less assigns,
  unsized-array alias trailing-text preservation; shader_preprocessor
  `parse_varying_decl` in GLSL450 upgrade, whitespace-skipping modulo
  extraction, int-vector ctor widths, exponent/ternary width classification,
  binary-before-swizzle widening, declared-return-width call RHSs,
  qualifier-first scalar decls, indexed-RHS scalar widths; additive ±32752
  invariant extended to composite/layer pipelines, refract backdrop
  sanitized; effect_chain FBO reference scans include override/material
  bindings, read/write target asymmetry with ping-pong fallback, swap
  restoration before Composite, exact-match-first unique FBOs, integral-float
  combo strings; puppet predecessor penalty via exact-neighbour check;
  model3d mirrored key includes capture determinant, depth eviction spares
  cleared-this-frame targets, legacy wrapper-address draw deprecated;
  camera ancestor full 3×3 composition; text total raster budget with
  clipping instead of dropping, photo-overlay full-width measuring;
  web_runtime fold delegated to shared we-formats `fold_case`, alphanumeric
  8.3 suffixes, folded trims and `..` rejection; particles f64 saturation
  paths; mp4 moov-range caps, aspect-preserving video placeholders.
- **Steam/photo crates**: queue budget gate moved into the download step
  (kept/reusable at zero cost), preview bytes in eviction accounting,
  in-memory download ledger on persistence failure, displayed-guarded aged
  sweeps; client truncated-escape completability + root-close stop; decoder
  prescan fails CLOSED on budget exhaustion with retained-aware 4bpp bounds;
  scenescript timer callbacks get `globalThis` (no timer-record `this`),
  wedged-descriptor-skipping holder replacement, locked intrinsic bindings,
  remaining prototypes frozen, non-configurable `__layers` entries with
  repair-by-replacement; sidecar cancel-safe pending-kill awaiting,
  normalized macOS stamps, atomic stamp+parent rows, deadline-gated
  snapshots; guest download offset-read ZIP64 walks, EOF-bounded walks with
  EOCD-level fallback, locator-agreeing `disk_with_cd`, zip-tolerated extra
  overruns, validation counting only full validations; browse legacy
  backward-search fallback removed (forward scanner sole authority),
  current-node plaintext/frameset gating; account store EACCES-aware root
  classification, non-UTF8 env agreement, mismatch-aware fallbacks; VFS
  compat folds completed (mathematical alphanumerics, squared/letterlike
  singles, multi-char dot expansions, small-form underscore variants,
  line-separator whitespace) and exported `pub` for renderer sharing.
- **Platform crate**: preload per-function replay suppression (stable
  replacements receive buffered payloads), accessor-setter throw records
  delivery attempts, foreign setters (own and prototype) invoked on
  assignment; memory transitive bound is per-link with on-demand ancestor
  capture, fail-closed on uncapturable load-bearing ancestors, cycle/hop-cap
  rejection.
- **Tests/scripts/config**: ~28 new pins across store/mock/views/workshop/
  gpuPicker/contextMenu/inspector/caption/playback suites (removed-monitor
  races, pre-delete refreshLive landings, absent-at-start tombstones,
  same-name landed logins, history dedup, playlist-empty rotation, guest
  remount provenance, held-search re-arm, credentials null-guard, modal-cancel
  ack, outside-dismiss, expiry boundaries, toggle-close, resize dismiss,
  empty/reject GPU retry, compound-paren companions, focus single-flight,
  unmount cleanup, prune/reinsert with parent backlinks, receiver identity,
  closed-context prune, multi-arg vendor forwarding). `release.mjs`:
  attached/clustered `-c` and `-t` forms, RFC 7396 null-deletion semantics,
  `__proto__`-guarded merging, JSON file-path configs, platform-config base
  merging, `--` terminator. Capabilities: `core:window:allow-internal-toggle-maximize`
  added to `main.json` (drag-region double-click maximize).

## Residuals deliberately carried (unchanged from round 10 unless noted)

- Scheduler in-flight tick can finish during updater shutdown; tray pending
  trust lost if the popover webview is destroyed at 60 s idle; macOS
  top-frame navigation frame-blind; persisted per-origin grants bypass the
  deny handler (Tauri limitation); playback token race only if backend
  injection is absent (init script injects first); Timeline `play()` has no
  production caller; preset creation snapshots the whole backend row; per-monitor
  refresh rates report the primary's rate; Windows lock seeding
  best-available; scenescript await-resume hangs stay neutral-attributed
  (QuickJS has no creator hook); puppet empty-first-name resync ambiguity;
  `shader_compat` untyped-operand int modulo still rewrites to `mod()`;
  additive blend saturation bounded by the ±32752 write invariant (now
  extended to composite/layer pipelines; custom WE shaders/refract backdrop
  sanitized but bloom/custom remains residual); VP8L meta-group counting
  bails to unknown for transformed/>1Mpx entropy streams; Windows
  photo-preview hash cache always rehashes (no ctime); animation objects
  refusing own-property pause wrapping keep pre-fix playback behaviour;
  preload own setter-only accessors cannot deliver read-back values
  (documented in code); memory on-demand ancestor capture fails closed on
  uncapturable ancestors (stricter than the direct-parent path, by design);
  Windows-target compilation remains unverifiable here (no MSVC headers).
