# Code-review round 28 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 27 (`bc7807b`).
Process: 100 fresh read-only slice reviews (batches of 25), ten parallel
fix agents with disjoint ownership, main-agent integration. Clean slices
(49): 1 (bootstrap), 2 (App shell), 4 (store library), 5 (updates),
6 (IPC types), 8 (feedback store), 10 (SettingsView), 12 (AllWallpapersView),
13 (MonitorsView), 14 (PlaylistsView), 17 (PlaybackBar), 18 (WallpaperCard/
VirtualGrid), 19 (SteamAuthModal), 20 (WorkshopBrowser/PreviewModal),
22 (PlaylistEditor/PresetBar), 26 (main.rs), 28 (state.rs), 29 (app models), 31 (tray gate),
34 (core models), 36 (surfaces), 42 (photo cmds), 44 (lock/steam cmds),
47 (audio_bridge/controls), 48 (tray.rs), 49 (accent/caption),
52 (runtime cmds), 53 (gpu/secrets), 54 (photo_preview.rs), 55 (core lib),
57 (photo queue), 58 (photo client/limiter), 60 (photo lib/error),
61 (platform clock), 62 (Windows platform), 63 (macOS platform),
65 (app/discovery), 66 (memory.rs), 68 (renderer lib/diagnostics),
72 (particles), 78 (shaders), 80 (steam sidecar), 85 (account store),
91 (store tests), 93 (feedback tests), 94 (round tests), 98 (test setup),
100 (CI/README). The other 51 slices reported findings.

## Verification (at integration)

- `cargo test --workspace --locked` — 1674 passed, 0 failed, 1 ignored
  (round 27: 1658)
- `npm test` — 1104 passed (28 files; round 27: 1100)
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied; platform windows-msvc check and a standalone
  windows-msvc snippet compile for the guest_download seek_read fix pass.
- No untracked scratch in tree. Local-only note: `stash@{0}`
  ("r22wip-check") remains unapplied and intact; tree supersedes it.

## Integration work (main agent)

- None required beyond agent work this round: all cross-scope items were
  covered by their owning agents (startup dialog, accent topology in
  desktop_host was round-27 integration; photoLinks pin was round-27).

## Cluster outcomes (condensed)

- **Store/mock**: serialized, clamp-aware cache-limit sequencing with
  settle-time converge retry and a dedicated cache seq domain; mock
  playlist-delete PhotoApi re-persist, carrier-retire favorite apply,
  primary-rate normalization.
- **Views (A)**: settle keys for all-displays buttons; ground-truthed
  download had-focus; in-flight-only recoverFocus blocking; structured
  Steam-path regex boundaries.
- **Views (B)**: captured-snapshot eviction/promotion; re-seedable evicted
  refs; single-snapshot banner verification; menu-element opener exclusion;
  selection revalidation (field + non-field); verify-first activation;
  padding-press dismissal; first-match replace estimator with bounded scan;
  memoized asBool; `[`-recovery plain text; post-row delete outcomes;
  keyed PlaylistDetails + park reseed; ancestry-ordered escape batches;
  layer-stack inert topmost; scope-contained restore; composed-ancestry
  comparisons; layout-effect previous capture; computed-0 reading-order
  walk; focusable details/scrollers; recursive iframe listeners.
- **Hosts/scheduler**: source-field photo guards; dead-deferred discard on
  slot fallback; Never-aware due retries; pause-superseded timer restore;
  atomic live-reset group; idle-gate video-sync term; indexed slot-owner
  prefixes; pushed pseudo-group transforms; load-handler script redelivery.
- **Backend**: detached startup-dialog thread (no join — show queued then
  grace-exit, setup returns into the event loop); cleared-owner precedence;
  junction physical-variant rewriting; single-row get_playlist; per-folder
  aside recovery decisions; sole-copy aside preservation; generation-tied
  quiet-filter clears (mutex-serialized); spawn identity re-stat;
  `.pck/.pak/.win/.pm/.luac` companions; photo-preserving playlist persist;
  cwd-parent snapshot pruning; helper-exit-aware relaunch poll + status
  cleanup; raw-occlusion pause replay; `http:` img-src.
- **Platform/preload**: live-opacity reveal under temporary neutralization;
  layered-alpha-0 desktop exemption; class-validated cached desktop
  handles; loadeddata backdrop snapshot; touched-only accent rollback.
- **Renderer**: struct-typed negation/member truncation/bool operands;
  `static` qualifier parity; whole-negation RHS check; main-scan
  qualifiers; brace-aware splits retained; fragment clamp depth fix;
  same-line statement splitting; matrix alias normalization + imat dims;
  indexed-operand width; block-comment stripping; post-rewrite depth
  guard; coherent model-depth accounting (live charges synced both ways);
  orientation copy charge; zero-axis boxrandom fix; `"None"` particle
  fallthrough; last-wins conditions; gvar precheck in advance();
  non-exact resync range cache; transform-scaled iframe cursor descent;
  unbounded BOM strip; assembled-verdict salvage probes.
- **Steam/photo/we/audio**: Windows seek_read argument order + pread loop
  (Critical compile fix); seq-based cross-stack truncation; same-name
  foreign blocker in ordinary pop-through; in-body end-tag algorithm;
  per-tag foreign scope stops; unified template markers; exact-decimal
  metadata gates; `.previous.new` recovery enumeration; parent-canonical
  sibling eviction; pkg length recheck; non-empty index requirement;
  top-level wrapper unwraps (binding/int/default fields); zune-mirroring
  oversized-JPEG EXIF/SOF; first-wins eXIf/text charging with validation;
  APP2 entry overheads; empty/duplicate iCCP alignment; ID3 footer
  mirroring; picture-comment length validation; Ogg junk-sync + CRC
  walks; codec-gated bare OggFLAC interpretation.
- **Scenescript**: flag-aware `\u{...}` atom parsing; fixed-delimiter
  refinement of variable-width rejection.
- **Tests**: photo_api-seeded DISPLAY-2 pin; isolated onPlay rate sync;
  stateful stage opacity fake; unmasked detached-remove leg; realistic
  pause events; second-node connect pin; post-write verification legs
  (re-read + verdict + rejection); distinct-instance dedup; afterEach
  registry/toast resets; clone trust seam asserts; exact restore counts;
  post-wait bytes baseline; ACK-leg isolation.

## Residuals carried (unchanged, documented)

All round-27 residuals carry, plus: startup dialog grace period is 2s
(dismissal then exit; a user who never dismisses still exits);
smart-pause raw snapshots now always collect non-foreground windows
(small per-tick cost); quiet-filter deferred clear serializes on the
refill mutex (documented at the insert site in photo.rs); scheduler
cloned-photo pause-drop still conflates supersede reasons (noted, not in
round-28 scope); `is_photo_snapshot` active-fallback in
`update_photo_defaults`' pending-photo loop left as-is (not cited);
Windows-target full-workspace compilation remains unverifiable here
(steam crate windows check substituted by standalone snippet compile);
the local `r22wip-check` stash remains as an unapplied backup (tree
supersedes it).
