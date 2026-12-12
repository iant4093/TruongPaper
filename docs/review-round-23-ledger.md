# Code-review round 23 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 22 (`eec4e41`).
Process: 100 fresh read-only slice reviews (batches of 25), nine parallel fix
agents with disjoint ownership, main-agent integration. Clean slices (49):
1 (bootstrap), 2 (App shell), 5 (updates), 6 (IPC types),
17 (PlaybackBar), 18 (WallpaperCard/VirtualGrid), 21 (imports UI),
22 (PlaylistEditor/PresetBar), 24 (SourceDetails/DetailsDrawer),
26 (main.rs), 28 (state.rs), 29 (app models), 30 (data_dir/protocol),
31 (tray gate), 32 (db.rs), 34 (core models), 35 (settings cmds),
36 (surfaces), 37 (desktop render loop), 40 (monitor trust),
43 (playlist/backup), 44 (lock_screen/steam cmds), 45 (updater cmds),
46 (power/pause), 47 (audio_bridge/controls), 52 (runtime cmds),
53 (gpu_select/secrets), 54 (photo_preview.rs), 55 (core lib),
56 (core repo/error), 57 (photo queue), 58 (photo client/limiter),
60 (photo lib/error), 61 (platform clock), 62 (windows platform),
64 (policy/cursor), 65 (application/discovery), 66 (memory.rs),
67 (wpe/preload), 68 (renderer lib/diagnostics),
76 (video/web runtime), 77 (timeline/json), 78 (shaders),
83 (workshop id), 85 (account store), 88 (formats binary),
91 (updates/auth tests), 99 (scripts), 100 (CI/README).
The other 51 slices reported findings.

## Verification (at integration)

- `cargo test --workspace --locked` — 1588 passed, 0 failed, 1 ignored
  (round 22: 1546)
- `npm test` — 1002 passed (27 files; round 22: 983)
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied; Windows-only bodies rustfmt-parsed and
  signature-audited. Per-crate windows-msvc checks pass for
  truongpaper-platform (incl. `--tests`), truongpaper-we-formats, and
  truongpaper-audio.
- `Cargo.lock` changes intentional: symphonia direct dep (streaming
  capped decode). No untracked scratch in tree (new test files
  `tests/wallpaperStage.test.ts`, `tests/setup.test.tsx` are part of fixes).
- Local-only note: `stash@{0}` ("r22wip-check") from a mid-round shared-tree
  stash incident remains **unapplied and intact**; the working tree
  supersedes it (scenescript agent recovered its WIP from it and tests pass
  on the tree). It is not part of the branch/PR and was not dropped.

## Integration work (main agent)

- `WindowControls.tsx`: `getCurrentWindow()` calls in the two layout
  effects are sync-throw guarded (async-wrapped `isMaximized` sync;
  synchronous `onResized` registration inside try/catch), so a throwing
  getter fails closed to the unknown "Toggle window size" state instead
  of escaping to the app ErrorBoundary.
- `SteamAuthModal.tsx`: QR button label no longer flips at click time
  (which broke the supersede-while-pending affordance): `qrGenerated`
  now sets only on matrix arrival or a settled QR attempt
  (signing-in true→false transition on the QR tab).
- `WorkshopBrowser.tsx`: modal-close tile restore retries per frame until
  the dialog has exited and focus lands on `<body>` (bounded), instead of
  a single rAF that fired mid-exit with focus still in the dialog.
- Test pins updated to landed behavior: guest-probe settled-fail publishes
  retained status at settle; usershortcut queries accept the
  combo-appended aria-label; mock download tests use the `ggnetwork`
  source or a signed-in backend (sign-in gate is Rust parity — the
  singleton preview backend is signed in via the real credentials+2FA
  flow in `libraryDownloads` beforeAll and in the uiFeatures retry test,
  scoped so signed-out status tests stay valid); local-import ids updated
  to the SHA-256-derived hashes.

## Cluster outcomes (condensed)

- **Store/feedback/mock**: monitor-existence gate on park/restore/replay;
  canonicalized rollback-intended comparison (backend sanitize mirror,
  superseded-writes included); best-effort post-apply refresh; cancelled
  preview cleanup; migration validation + invalid-slug skip; pending-write
  merge on local import; ASCII NOCASE + BINARY album ordering; publish
  token pinning across intervening notifications; in-updater single-read
  toast allocation; mock span routing for rotate/favorite/playback_next
  with target-id changed events, read-resolved changed payloads,
  `policyState` seeding, cancelled-error omission, exact Rust slugify,
  ordered albums/favorites with lastShownAt write-back, monotonic ids,
  f32 storage.
- **Views**: preview latch consumed on next open; settle refocus pattern
  across PhotosApiView controls with per-photo aria labels; SettingsView
  park-self-cancel and confirm-modal recording fixes + GPU settle refocus;
  SteamWorkshop per-id settle consultation + shared syncing registry +
  polite empty state; AllWallpapers live card-element resolution +
  per-flight away clearing on refocus/unmount validation; MonitorsView
  queue-order park proof (trust-as-parked branch removed), monitors-landing
  trust recheck, seq-guarded rechecks, span-partner volume cache; Feedback
  malformed-occupant eviction with promotion, all-shown marking, hover
  resampling, subscribe-before-sync; ContextMenu selection-snapshot
  rechecks for Cut/Copy/Paste, stable escape layer, gated activation keys,
  disabled-opener skipping; SteamAuthModal per-tab error scoping,
  session-keyed QR label, live-region QR readiness; LocalImport
  repeat-keyed Escape guard + menu arrow navigation; PlaylistsView loaded
  gating + entry plural + bounded overwrite prompt + null-root guard;
  PresetBar wholesale-replace reconciliation; PropertyInspector bounded
  localize/plain scans, escape-aware closers, nested-bold handling,
  plain-text aria/combo labels, slider-null display, 4096 cap, capture
  disarm on hidden/modal, image alt/onError, trailing-separator fallback;
  SourceDetails identity-gated refocus + away tracking; DetailsDrawer
  onClose on successful deletes by captured identity; WorkshopBrowser
  describedby metadata + stale-total clearing; PreviewModal progressbar
  semantics, installed gating, scrollable description, BBCode-empty
  non-focusable description; WallpaperCard removing-gated apply + star
  record clearing; modal-focus top-gated initial focus, flush-tree-ordered
  escape pushes, transitive batch comparator, reading-order sort key,
  spec-only reading-flow keywords, role token-list/case parsing,
  layout-effect closeRef, nested close-restore into remaining scopes.
- **Backend/core/lib**: diverging startup exits; deferred popover rebuild
  polling for label removal; final-path delete rebinding before row
  deletion with retry-then-abort; switch-off authoritative re-reads
  (skip only on different wallpaper); override-marker clearing on rollback;
  counted pending-playlist guards from apply entry; drawn-entry-only
  resurrection checks; two-pass shadow fixup storing transition_secs;
  single checked-persist choke point for all rollback paths; backup
  refresh live recheck under lock; accurate skipped-field reporting;
  `--args` relaunch forwarding; limiter-routed catalog fetches with
  cooldown-respecting cached failures; quiet-filter clearing on blacklist;
  catalog title trim + status emission; canonical-head token precedence;
  canonicalized junction marker matching; autostart persist-then-apply
  with startup two-way sync; startup hotkey failure tracking with
  same-value retry.
- **Hosts**: Restore/forced-Next exempt from suspension recheck (High
  fixed — paused-at-launch installs on unpause, Next press not lost);
  detached in-flight `position_prev` protection; snapshot recomputation
  loop; uniform chain refresh; pending-photo defaults reach; bounded/
  tolerant revision walk (cap during enumeration, error tolerance,
  shallow-path visited); routed confirmation checks; atomic mirror holds
  with drained-note retention; cloned-draw timeout enters draw phase;
  wedger attribution per-layer sync construction; victim accepted-as-synced
  after wedger disable; effectvisible real booleans; origin port matching
  Rust+JS; suspend seq invalidation on `Started` and at execution;
  accent entry-time seq allocation + primary re-drive; EXIF count-0
  guards; pause-first console connect; fresh-stamp confirmations.
- **Platform/preload**: main-queue seek-completion rate dispatch with
  in-block shared-rate re-read; unconditional detached-park withdrawal on
  all reset legs (+ `emptied` listener ensured at park sites); detached
  playing media included in all sweeps; reattach rate sync; reveal latch
  after success; NS attribute wraps; DOS-device cache stems; U+02CD/U+203F
  fail-closed folds (verified not NFKC `_` mappings).
- **Renderer**: parser-mirroring fractional truncation (subr/seac/vsindex/
  blend/mask-overrun/packed-points bound) — estimator no longer rejects
  work the parser executes; gvar tuple-header + packed-count charging;
  sfnt memo aggregate cap; glyph/kern caching; per-execution expansion
  charging; streaming MDLA resync; non-anchored middle-clip parsing;
  particle caps (emitter/controlpoint/renderer), memoized vec3/distance
  parses, worldspace centers, exact rescale propagation, lazy
  preallocation, distinct root/child seeds, indexed geometry gathering;
  shader_compat function-header guards, comment-safe joins, ternary-depth
  bool scans, splat-source recognition, grouped `main` locals, same-line
  function tracking, compound-op varying writes, mid-line varyings,
  case-label handling everywhere, parenthesised defines, precision
  qualifiers, uint workarounds, array-const declarations, mixed-branch
  ternary conversion, indexed varying writes, `^` neighbours, exponent/
  variable splats, per-declarator int splits, qualified `#undef`;
  preprocessor interpolation qualifiers, checked div/rem, per-segment
  uniform requeueing, per-stage int defines, constructor-excluded
  widening, boundary-aware texcoord splices, `in` attribute handling,
  joined declared scans, robust main detection, cold-include cap,
  comment-tolerant chunking; effective-slot FBO counting with pass_ctx
  combos; refract snapshot restore immediacy; translator-mirrored
  attribute/texture reflection; MP4 worst-case dims + capped fallbacks;
  `_rt_` particle binding + referenced allocation; sprite fallback frame
  rect; nested bound resolution through typed resolvers; per-resolve
  raw bounds; fractional-size rejection in `value_to_i32`; camera
  early-outs; validated empty MDAT candidates; case/slash-insensitive
  material prefixes.
- **Steam/photo/we-formats/audio**: NameIndex foreign stacks + stamped
  special-blocked cache; in-body pop-through for foreign end tags;
  cached raw-text needles; prompt-shape 2FA (later colons, verb-led
  progress exclusion incl. Pre-allocating/Validating/Deleted); unique
  decimal `-loginid` per run; scheme-position workshop URLs; zero-filled
  bootstrap detection (nonzero-sampled completeness); validated recovery
  dests incl. adopted prior asides; dir-safe marker removal; orphan-pass
  marker retention; sweep depth accounting; fail-closed activity walks;
  OrdinalIgnoreCase account matching; leading-`./` acceptance (preview +
  guest `safe_relative`); ZIP64 extra ordering/last-wins/overlong extras;
  deferred-outranks zero-requeue verdicts (deck + random); metadata
  refresh on random dup arms; charged resize intermediates pre-decode;
  baseline partial-scan coefficients; zune-faithful JPEG walks with
  inter-scan APP charging (both crates); growth-peak PNG charges +
  pre-construction gates (inspect incl. GIF); partial VP8 size arrays;
  MCU-padded blocks; TGA colour-map + expansion charges; GIF capacity
  charges; bounded owned-package reads; dot-fold segment dropping;
  streaming/capped MDLS+MDLA searches; embedded charge parity (GIF/JPEG/
  PNG); usable-value binding fallbacks (plain + conditional + Value);
  bool combo mapping; zero-rate rejection across FLAC (any STREAMINFO),
  OGG Vorbis/OggFLAC, WAV (any fmt chunk), ID3 window edges; streaming
  packet-capped decode; decoded-cache ABA validation.
- **Scenescript**: drain-run stamp ghost attribution (plant-time creator,
  neutral unattributable); split ERR/TIMER_ERR with per-path clearing;
  finally-based registration rollback + raw guaranteed cleanup; Windows
  Date.parse/local-string shim offset correction; slow_off cleared on
  re-registration; async update/init promise values never stored
  (settlement by stamped reactions, async init atomicity); notify-once
  disable transitions; longest-prefix owner resolution with thisLayer
  priority; ASYNC_PENDING/ERR invalidation on re-registration; canonical
  retained-byte accounting; RegExp constructor length pre-check with
  identity preservation.
- **Tests/scripts/config/CI**: macOS config unignored; Windows ARM64
  native detection + Rosetta; stale-exe removal + appeared-this-attempt
  extractor success; README pinned toolchain; idempotent publish with
  `--draft=false`; slices 91–98 legs (settle guards, ack focus, mock
  resets, trust promotion, GPU/fitMode/exhaustion pins, pager commit,
  import dismissal, concurrent flights, clipboard failures, clamp rects,
  caption copies, playback harnesses, omnibar gates, setup globals).

## Residuals carried (unchanged, documented)

All round-22 residuals carry, plus: tray compounds remain an explicit
verified list; generation wrapping at MAX is intentional; OGG ratio is a
gate only (streaming packet cap enforces); embedded/PNG charge models
mirror photo-api locally (constants must stay in sync); `autostartSkipped`
is optional in frontend types; the local `r22wip-check` stash remains as
an unapplied backup (tree supersedes it); Windows-target full-workspace
compilation remains unverifiable here.
