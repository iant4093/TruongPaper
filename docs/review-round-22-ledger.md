# Code-review round 22 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 21 (`b9e68ad`).
Process: 100 fresh read-only slice reviews (batches of 25), nine parallel fix
agents with disjoint ownership, main-agent integration. Clean slices (41):
1 (bootstrap), 5 (updates), 6 (IPC types), 17 (PlaybackBar),
19 (SteamAuthModal), 24 (SourceDetails/DetailsDrawer), 26 (main.rs),
27 (lib setup), 28 (state.rs), 29 (app models), 30 (data_dir/protocol),
31 (tray gate), 32 (db.rs), 34 (core models), 35 (settings cmds),
36 (surfaces), 40 (monitor trust), 44 (lock_screen/steam cmds),
45 (updater cmds), 47 (audio_bridge/controls), 48 (tray.rs),
52 (runtime cmds), 53 (gpu_select/secrets), 54 (photo_preview.rs),
55 (core lib), 56 (core repo/error), 57 (photo queue),
58 (photo client/limiter), 60 (photo lib/error), 61 (platform clock),
62 (windows platform), 63 (macOS platform), 64 (policy/cursor),
66 (memory.rs), 67 (wpe/preload), 68 (renderer lib/diagnostics),
76 (video/web runtime), 77 (timeline/json), 78 (shaders),
83 (workshop id), 85 (account store), 91 (updates/auth tests).
The other 59 slices reported findings.

## Verification (at integration)

- `cargo test --workspace --locked` — 1546 passed, 0 failed, 1 ignored
  (round 21: 1506)
- `npm test` — 983 passed (27 files inc. new `tests/wallpaperStage.test.ts`
  and `tests/setup.test.tsx`; round 21: 959)
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied; Windows-only bodies rustfmt-parsed and
  signature-audited. Per-crate windows-msvc checks pass for
  truongpaper-platform (incl. `--tests`), truongpaper-we-formats, and
  truongpaper-audio.
- `Cargo.lock` changes intentional: symphonia direct dep (streaming
  capped decode) already in; no version bumps this round beyond generated
  edges.
- Local-only note: a `stash@{0}` ("r22wip-check") created mid-round by a
  verification `git stash` in the shared tree remains **unapplied and
  intact** — the working tree supersedes it (the scenescript agent
  recovered its WIP from it and reapplied subsequent fixes; tree tests
  pass 1546). It is not part of the branch/PR.

## Integration work (main agent)

- `WindowControls.tsx`: `closeStudio` now requires `reopenable === true`
  (truthy non-booleans close instead of hiding, matching the label hook);
  `run()` async-wraps window calls so synchronous throws are swallowed
  like rejections.
- `ColorPicker.tsx`: `normalizeHex` uses `rustTrim` (backend parity:
  U+0085 not trimmed, U+FEFF trimmed).
- `photoCaption.ts`: `captionFor` normalizes partial per-monitor overrides
  (missing fields → `false`, never `undefined`).
- `WorkshopBrowser.tsx`: modal-close tile restore deferred with bounded
  frame retries until the dialog has exited and focus lands on `<body>`
  (the effect otherwise ran while focus was still on the dialog's Close
  button and gave up).
- Test pins updated to landed behavior: guest-probe settled-fail publishes
  retained status at settle (3 assertions), usershortcut aria-label now
  includes the assigned combo (regex queries), plus the round's
  f32/per-orientation/gone-monitor pins from the store cluster.
- Facebook `autostartSkipped` surfacing from round 21 verified intact.

## Cluster outcomes (condensed)

- **Store/feedback/mock**: best-effort post-apply/post-mutation refreshes
  (landed applies/mutations never falsely reject); rollback re-read
  matching intended values resolves; cancelled-preview cleanup; migration
  array validation + catch-cleanup; ASCII NOCASE comparators; publish
  token pinning across intervening notifications; in-updater id allocation
  with identity-verified landing; mock span routing, read-resolved changed
  events, `policyState` seeding, cancelled-error omission, exact Rust
  slugify, album/favorite ordering with lastShownAt write-back, monotonic
  ids, f32 storage.
- **Views**: preview latch consumed on next open; storage null-poses +
  downloadsToday guard; SettingsView away-tracked settle focus (hotkey
  heading-park self-cancel fixed, backup confirm-modal recording, sign-out
  record lifecycle, GPU retry clearing); SteamWorkshop per-id settle
  consultation + shared syncing registry; AllWallpapers per-flight away
  records validated on unmount/refocus; MonitorsView queue-order park
  inference + monitors-landing trust recheck; Feedback generation-tagged
  banner hold + local dismissal fallback + trust queue promotion;
  ContextMenu detached Cut recheck, stable escape layer, gated activation
  keys, intentLost toast suppression, disabled Select-all, clipboard
  availability guard; SteamAuthModal consecutive-prompt code clearing +
  primary-only backdrop; LocalImport repeat-keyed Escape guard + menu
  arrow navigation; PlaylistsView entry plural, new-draft focus, bounded
  overwrite prompt, null-root guard; PresetBar selection reconciliation;
  PropertyInspector slider-null display, 4096 cap, escape-aware markdown,
  nested-bold closer, capture disarm on hidden/modal, image alt/onError,
  plain-text aria labels with current values, trailing-separator fallback;
  WorkshopBrowser accessible tile description, PreviewModal progressbar/
  installed gating/scrollable description/guest publish keying;
  WallpaperCard removing-gated apply + star record clearing; modal-focus
  top-gated initial focus, flush-before-push escape layers, complete
  reading-flow keywords, mount-sequence disconnected ordering, iframe Tab wrap.
- **Backend/core/lib**: diverging startup exits verified; deferred
  distinct-window popover rebuild; final-path delete rebinding before row
  deletion with bounded retry-then-abort; switch-off authoritative
  under-lock re-read; override-marker clearing on rollback; counted
  pending-playlist-apply guards from apply entry; drawn-entry resurrection
  checks; shadowed fixup transition_secs storage; all-kind rollback
  existence via single checked persist choke point; backup refresh
  shutdown + under-lock live recheck; accurate hotkeys/autostart skipped
  reporting; `--args` relaunch forwarding verified; activity-proof stall
  extraction; limiter-routed catalog fetches with cooldown respect;
  quiet-filter clearing on blacklist; catalog title trim + status emission;
  canonical-head owner-token precedence; canonicalized-root marker rewrite.
- **Hosts**: size/cap-keyed scene/photo finish acceptance; bounded/tolerant
  revision walk (cap during enumeration, shallow-path visited, per-entry
  error tolerance); landed-stamp preservation (never copied without a
  runtime move); chain-wide descriptor refresh by scene identity; routed
  confirmation group checks; atomic mirror holds + drained-note retention;
  cloned-draw timeout enters draw phase; suspended recheck after hashing;
  wedger attribution by per-layer sync construction; effectvisible real
  booleans; origin port matching (Rust + JS guard); queued suspend seq
  rechecks; accent primary re-drive on secondary supersede; EXIF count-0
  guards; pause-first console connect; fresh-enumeration confirmations.
- **Platform/preload**: complete ISO alias audit (169 keys); moved-media
  playing-park + reattach rate sync; disconnected restore never plays;
  reset legs withdraw both parks regardless of pause state; detached
  playing media included in pause/volume/rate sweeps; NS attribute wraps;
  reveal latch only after successful reveal; DOS-device cache stems;
  U+02CD/U+203F fail-closed folds (not NFKC `_` mappings — verified).
- **Renderer**: parser-tolerant truncated-loca gvar charging; DICT
  length-aware resync retaining first offsets; CFF2 invalid-real tolerance;
  operand truncation-not-abort with charged runs; sfnt memo aggregate cap;
  per-char glyph/kern caching; per-execution expansion charging; streaming
  MDLA resync; particle budget + shared specs retained; list caps (256),
  vec3 memoization, worldspace centers, exact rescale propagation,
  lazy preallocation, first-only renderer lists, memoized distances,
  splitmix child seeds; shader_compat integral bitwise contexts,
  per-declarator varying splits (incl. precision/wrapped), scalar splat
  assignments/declarations, bool numeric wraps, case/default prefixes
  everywhere, parenthesised defines, precision qualifiers, uint int-workaround
  and assignment forms, array-const declaration (not macro), mixed-branch
  ternary bool conversion, indexed varying writes, `^` neighbour, grouped
  int sibling preservation, qualified `#undef` detection; preprocessor
  joined attributes/declared scans, main-detection injection, cold-include
  cap check, comment-tolerant chunking, `do` statement starts; effective
  FBO slot counting with pass_ctx combos; refract snapshot restore timing;
  translator-mirrored attribute/sample reflection; MP4 worst-case dims +
  capped fallback scans; `_rt_` particle slot binding; sprite fallback
  frame rect; nested raw_bound resolution; validated MDAT (incl. empty);
  case/slash-insensitive material prefixes; dest-dims refraction clamp.
- **Steam/photo/we-formats/audio**: NameIndex foreign stacks + stamped
  special-blocked cache (browse quadratic closed); prompt-shape 2FA with
  verb-led progress exclusion + later-colon tries; unique decimal
  `-loginid` per run; scheme-position workshop URLs; validated recovery
  dests (traversal deletion closed); short-read header loops; ZIP64
  extra-field ordering/last-wins; sticky cancel signal + biased selects;
  `DOWNLOAD_CANCELLED` quiesce mapping; zero-path bootstrap detection;
  deferred-outranks zero-requeue; growth-peak PNG charges pre-construction;
  partial VP8 partition sizes; MCU-padded coefficient geometry;
  colour-map charges; GIF capacity charges; dot-fold VFS segments;
  streaming/capped MDLS+MDLA search; bounded owned-package reads;
  zune-faithful JPEG walks + SOF02-only seen flags (both crates);
  counted-so-far iCCP inflate on error; conditional/plain binding
  usable-value fallbacks; symphonia-window recognition with ID3/junk
  chaining; streaming packet-capped decode; zero-rate rejection probing;
  AIFF/MP4 short-circuit removal (no registered readers); decoded-cache
  ABA validation; AIFF COMM offsets.
- **Scenescript**: drain-run stamp ghost attribution (plant-time creator,
  neutral unattributable); split ERR/TIMER_ERR with per-path clearing;
  finally-based registration rollback + raw guaranteed cleanup; Windows
  Date.parse/local-string shim correction; slow_off cleared on
  re-registration; async update promise values never stored (resolved
  value by stamped reaction); notify-once disable transitions.
- **Tests/scripts/config/CI**: Windows ARM64 native detection; stale-exe
  removal + appeared-this-attempt success in bundling; README pinned
  `cargo +1.94.0`; idempotent publish with `--draft=false`; slices
  91–98 legs (heading parks, ack flows, mock resets, trust promotion,
  GPU/fitMode/exhaustion pins, pager commit, import dismissal, concurrent
  flights, clipboard failures, clamp rects, caption copies, playback
  harnesses, omnibar gates, setup globals).

## Residuals carried (unchanged, documented)

All round-21 residuals carry, plus: tray compounds remain an explicit
verified list; generation wrapping at MAX is intentional; OGG ratio is a
gate only (streaming packet cap enforces); embedded charge models mirror
photo-api locally (constants must stay in sync); `autostartSkipped` is
optional in frontend types; the local `r22wip-check` stash remains as an
unapplied backup (tree supersedes it); Windows-target full-workspace
compilation remains unverifiable here.
