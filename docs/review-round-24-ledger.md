# Code-review round 24 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 23 (`235108c`).
Process: 100 fresh read-only slice reviews (batches of 25; slice 33 was
re-launched after its first agent never reported), nine parallel fix agents
with disjoint ownership, main-agent integration. Clean slices (51):
1 (bootstrap), 5 (updates), 6 (IPC types), 15 (Feedback UI),
17 (PlaybackBar), 18 (WallpaperCard/VirtualGrid), 21 (imports UI),
24 (SourceDetails/DetailsDrawer), 26 (main.rs), 27 (lib setup),
28 (state.rs), 29 (app models), 30 (data_dir/protocol),
31 (tray gate), 32 (db.rs), 33 (library cmds), 34 (core models),
35 (settings cmds), 36 (surfaces), 37 (desktop render loop),
40 (monitor trust), 42 (photo cmds), 43 (playlist/backup),
44 (lock_screen/steam cmds), 45 (updater cmds), 46 (power/pause),
47 (audio_bridge/controls), 48 (tray.rs), 52 (runtime cmds),
53 (gpu_select/secrets), 54 (photo_preview.rs), 55 (core lib),
56 (core repo/error), 57 (photo queue), 58 (photo client/limiter),
60 (photo lib/error), 61 (platform clock), 62 (windows platform),
63 (macOS platform), 64 (policy/cursor), 66 (memory.rs),
67 (wpe/preload), 68 (renderer lib/diagnostics),
76 (video/web runtime), 77 (timeline/json), 78 (shaders),
80 (steam sidecar/commands), 81 (guest download), 83 (workshop id),
84 (local sync/import), 85 (account store), 87 (scene schema),
88 (formats binary), 91 (updates/auth tests), 99 (scripts),
100 (CI/README). The other 49 slices reported findings.

## Verification (at integration)

- `cargo test --workspace --locked` — 1616 passed, 0 failed, 1 ignored
  (round 23: 1588)
- `npm test` — 1043 passed (27 files; round 23: 1002)
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied; Windows-only bodies rustfmt-parsed and
  signature-audited. Per-crate windows-msvc checks pass for
  truongpaper-platform (incl. `--tests`), truongpaper-we-formats, and
  truongpaper-audio.
- No untracked scratch in tree. Local-only note: `stash@{0}`
  ("r22wip-check") remains unapplied and intact; tree supersedes it.

## Integration work (main agent)

- Preload slice-51 fixes (the platform agent's session completed its
  round-23 items; these round-24 items were still open):
  `toggleAttribute` wraps on media/`<source>` prototypes, NamedNodeMap
  instance wraps at `trackMedia` (best-effort own-property), detached
  parked elements included in `collectAnimations`/`collectSmilSvgs`,
  observer insertion pauses WAAPI while host-paused, and
  `document.timeline.currentTime` remapped through the page clock
  (mirroring the `Event.timeStamp` treatment).
- `WindowControls.tsx`: synchronous `getCurrentWindow()` calls in both
  layout effects are sync-throw guarded (async-wrapped `isMaximized`
  sync; try/catch around synchronous `onResized` registration), failing
  closed to the unknown "Toggle window size" state.
- Test pins updated to landed behavior: guest-probe settled-fail publish
  timing (3 assertions restored to in-flight `undefined` where the probe
  is pending), usershortcut aria-label regex queries, mock sign-in gate
  samples (ggnetwork source / signed-in singleton seeding), SHA-256
  local-import ids, per-orientation refill counts, f32 expectations,
  gone-monitor trust seeds, favorite-tile aria names, directory
  "Choose folder" queries, modal-close tile-restore retry-until-dialog-
  gone production fix in `WorkshopBrowser.tsx`.

## Cluster outcomes (condensed)

- **Store/feedback/mock**: landed applies/mutations resolve despite
  post-write refresh failures (best-effort refresh, canonicalized
  rollback compare incl. superseded-but-landed, f32 both-sides compare,
  Rust-trim canonicalizer); deferred changed-events consult confirmed
  seq; migration exact-shape exemptions (transient endpoint 404 retries,
  invalid slugs skip); pending-write merge on local import; cancelled
  preview cleanup; ASCII/BINARY comparators; publish token pinning;
  in-updater single-read toast allocation; mock span routing (drawn
  reporting, carrier-keyed photo assignment, rotate/favorite/playback
  routing, pinned guard, target-id changed events), read-resolved
  changed payloads, `policyState` seeding, cancelled-error omission,
  exact slugify + canonical-path hashing, ordered albums/favorites/
  presets, monotonic ids, f32 storage, exhaustion reset scoping +
  per-orientation refill, refill eviction.
- **Views**: App drawer latch clearing + preview latch consumption;
  settle-focus records across PhotosApiView/SettingsView/workshop views
  with away tracking, per-photo aria labels, load gating, backend-ordered
  album merge; SteamWorkshop per-id away consultation + shared syncing
  registry + polite empty states; AllWallpapers live card-element
  resolution + per-flight away records + ASCII sort reversibility;
  MonitorsView queue-order park proof, monitors-landing trust recheck
  with seq guard, span-partner volume cache; Feedback malformed-occupant
  eviction, all-shown marking, hover resampling, subscribe-before-sync;
  ContextMenu snapshot-verified Cut/Copy/Paste, stable escape layer,
  gated activation keys, disabled-opener skipping, clipboard guards,
  highlight coordination; SteamAuthModal per-tab error scoping,
  session-keyed QR label (settle-gated), live-region QR readiness,
  primary-only backdrop, consecutive-prompt code clearing; LocalImport
  repeat-keyed Escape guard + menu arrow navigation; PlaylistsView loaded
  gating + bounded quiescence + exact-key rollback + accurate dropped
  counts + plural/bounded prompts + draft focus; PresetBar selection
  reconciliation; PropertyInspector bounded localize/plain scans,
  escape-aware closers, callable capture hardening, image alt/onError,
  plain-text labels incl. current values, slider-null display, 4096 cap;
  SourceDetails identity-gated refocus + onClose-by-captured-identity;
  WorkshopBrowser describedby metadata + stale-total clearing;
  PreviewModal progressbar semantics, installed gating, scrollable
  description; WallpaperCard removing-gated apply; modal-focus
  top-gated initial focus, tree-ordered flush insertion, transitive
  comparator, reading-order key, spec keyword set, role token parsing,
  layout-effect closeRef, nested close-restore into remaining scopes.
- **Backend/core/lib**: write-target locking for preset apply; atomic
  volume persist; drawn-source monitors_list reporting; checked-persist
  choke point for all rollbacks; drawn-attribution empty-display repair;
  authoritative cover re-reads; exact-canonical preservation; playlist
  export/import cap alignment (5 MiB); per-field settings-import degrade;
  UTF-8 snapshot path fallback; diverging startup exits with tracked
  hotkey failures + same-value retry; autostart persist-then-apply with
  two-way startup sync; settings registration only on hotkey patches;
  deleted-source rollback guards for all kinds; pending-apply guard
  registry from apply entry; import guard before preview fetch; sticky
  cancel signalling + biased selects + quiesce mapping; canonical-root
  marker matching; recovery of `.stale-` siblings; limiter-routed
  catalog fetches; quiet-filter clearing on blacklist; slug cut-then-search.
- **Hosts**: Restore/forced-Next suspension exemption (+ reconnect
  photo-draw retry); detached in-flight rollback-base protection;
  snapshot recomputation with routed-group revalidation; scoped deferred
  release by plan seq; size/cap-keyed finish acceptance; vanish-path retry
  clearing + escalating decode backoff; bounded/tolerant revision walk;
  landed-stamp preservation; chain-wide descriptor/uniform refresh;
  pending-photo defaults (Playlist/direct applies included); transition
  mode preservation in chain refresh; per-layer wedger attribution with
  victim acceptance; effectvisible real booleans; origin port matching;
  suspend seq invalidation on `Started` and at execution; accent
  entry-time seq allocation + primary re-drive; EXIF count-0 guards;
  pause-first console connect; fresh-stamp enumeration confirmations.
- **Platform/preload**: main-queue seek-completion rate dispatch with
  in-block rate re-read; unconditional detached-park withdrawal on all
  reset legs (+emptied listener ensured at park sites); detached-playing
  sweeps; reattach rate sync; NS wraps; reveal latch after success;
  fg-video visibility restoration; DOS-device cache stems; U+02CD/U+203F
  fail-closed folds.
- **Renderer**: parser-mirroring fractional truncation (subr/seac/vsindex/
  blend) and blend operand modification; f32 Fixed semantics; mask-overrun
  continuation; packed-points bound excluding header; gvar header/count
  charging; DICT truncation-not-abort with length-aware resync; sfnt memo
  aggregate cap; glyph cache eviction; per-execution expansion charging;
  streaming MDLA resync + non-anchored clips; particle caps (lists/
  operators/initializers/children), shared specs, budget refunds, lazy
  preallocation, distinct root/child seeds, indexed geometry gathering,
  exact rescale propagation; shader_compat function-header guards,
  comment-safe joins, ternary-depth bool scans, splat recognition
  (incl. float(flag) forms), grouped `main`, same-line headers, compound
  varying writes, mid-line varyings, case labels everywhere, parenthesised
  defines, precision qualifiers, uint workarounds, array-const declarations,
  mixed-branch ternary conversion, indexed varying writes, `^` neighbours,
  exponent/variable splats, per-declarator int splits, qualified `#undef`;
  preprocessor joined attributes/declared scans, main-injection ordering,
  whole-block sampler hoisting, sequential per-stage defines, remainder
  joining, comment-tolerant chunking, `do` starts, directive whitespace;
  effective-slot FBO counting with pass_ctx combos; refract snapshot
  restore immediacy; translator-mirrored attribute/sample reflection;
  MP4 worst-case dims + capped fallback scans; `_rt_` particle binding;
  sprite fallback frame rect; nested bound resolution; validated empty
  MDAT; case/slash-insensitive prefixes; dest-dims refraction clamp.
- **Steam/photo/we-formats/audio**: NameIndex foreign/ancestor stacks +
  stamped special-blocked cache; in-body pop-through with scope stops on
  both stacks; auto-close modelling; template-bounded truncations;
  prompt-shape 2FA (later colons) + verb-led progress exclusion;
  unique decimal `-loginid`; scheme-position workshop URLs; zero-filled
  bootstrap detection; validated recovery dests + adopted asides; dir-safe
  marker removal; orphan retention; sweep depth accounting; fail-closed
  activity walks; OrdinalIgnoreCase account matching (full simple-fold
  table); leading-`./` acceptance; ZIP64 extra ordering/last-wins;
  deferred-outranks zero-requeue verdicts; metadata refresh on dup arms;
  charged resize intermediates + baseline partial-scan coefficients;
  zune-faithful JPEG walks with inter-scan APP charging (both crates);
  growth-peak PNG charges + pre-construction gates (incl. GIF inspect);
  partial VP8 size arrays; MCU-padded blocks (both crates); TGA colour-map
  + format-hint decode; GIF capacity charges; dot-fold VFS segments;
  streaming/capped MDLS+MDLA searches; embedded charge parity; usable-value
  binding fallbacks (plain/conditional/Value/nested); bool combos;
  symphonia-window recognition with ID3/junk chaining; streaming packet
  capped decode; zero-rate rejection (any STREAMINFO/fmt chunk incl.
  ADPCM remainders, OGG/OggFLAC, extensible bits=0); bounded Vorbis setup
  validation (dimensions/entries pre-checks); decoded-cache ABA validation.
- **Scenescript**: drain-run stamp ghost attribution; split ERR/TIMER_ERR;
  finally-based registration rollback + drain holder noting; Windows Date
  shim for parse/local strings; slow_off lifecycle; async update/init
  settlement without storing Promises; notify-once disables; longest-prefix
  owners with thisLayer priority; ASYNC incarnation invalidation; canonical
  retained accounting; RegExp constructor pre-check with identity
  preservation; single-conversion BigInt/RegExp guards.
- **Tests/scripts/config/CI**: macOS config unignored; Windows ARM64
  native detection; stale-exe removal + appeared-this-attempt success;
  combined semver; idempotent publish with `--draft=false`; slices
  91–98 legs (heading parks, settle guards, mock resets, trust promotion,
  GPU/fitMode/exhaustion pins, pager commit, import dismissal, concurrent
  flights, clipboard failures, clamp rects, caption copies, playback
  harnesses, omnibar gates, setup globals).

## Residuals carried (unchanged, documented)

All round-23 residuals carry, plus: tray compounds remain an explicit
verified list; generation wrapping at MAX is intentional; OGG ratio is a
gate only (streaming packet cap enforces); embedded/PNG/GIF/JPEG charge
models mirror photo-api locally (constants must stay in sync);
`autostartSkipped` is optional in frontend types; the local
`r22wip-check` stash remains as an unapplied backup (tree supersedes it);
Windows-target full-workspace compilation remains unverifiable here.
