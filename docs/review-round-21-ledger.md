# Code-review round 21 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 20 (`835209e`).
Process: 100 fresh read-only slice reviews (batches of 25), nine parallel fix
agents with disjoint ownership, main-agent integration. Clean slices (37):
1 (bootstrap), 5 (updates), 6 (IPC types), 12 (AllWallpapersView),
17 (PlaybackBar), 19 (SteamAuthModal), 26 (main.rs), 28 (state.rs),
29 (app models), 30 (data_dir/protocol), 31 (tray gate), 32 (db.rs),
34 (core models), 35 (settings cmds), 36 (surfaces), 40 (monitor trust),
44 (lock_screen/steam cmds), 52 (runtime cmds), 53 (gpu_select/secrets),
54 (photo_preview.rs), 55 (core lib), 56 (core repo/error),
58 (photo client/limiter), 60 (photo lib/error), 62 (windows platform),
63 (macOS platform), 64 (policy/cursor), 65 (application/discovery),
66 (memory.rs), 67 (wpe/preload), 68 (renderer lib/diagnostics),
75 (sprite/math/model3d/photo_overlay), 76 (video/web runtime),
77 (timeline/json), 78 (shaders), 85 (account store), 87 (scene schema —
one Low since fixed in cluster). The other 63 slices reported findings.

## Verification (at integration)

- `cargo test --workspace --locked` — 1506 passed, 0 failed, 1 ignored
  (round 20: 1465)
- `npm test` — 959 passed (25 files; round 20: 913)
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied; Windows-only bodies rustfmt-parsed and
  signature-audited. Per-crate windows-msvc checks pass for
  truongpaper-platform (incl. `--tests`), truongpaper-we-formats, and
  truongpaper-audio; steam/photo-api remain blocked by C build scripts
  on this Mac (pre-existing).
- `Cargo.lock` changes intentional: symphonia direct dep (streaming
  capped decode) in truongpaper-audio. No untracked scratch in tree
  (new file `tests/setup.test.tsx` is part of the fix).

## Integration work (main agent)

- Surfaced the backend's new `autostartSkipped` backup-summary field in
  the frontend: optional field on `BackupSummary`/`BackupImportSummary`
  (`src/types/ipc.ts`), skipped-reason text in both SettingsView restore
  paths, `autostartSkipped: false` in mock summaries for parity.
- Updated eight stale mock/store test pins to the round's Rust-parity
  behavior: f32-rounded adjustment/playlist/slider values
  (`Math.fround(...)` expectations), per-orientation refill counts
  ({landscape:5, portrait:5}, length 10, +8 downloads/rate), and seeded
  `M1` monitors in the two `confirmApplicationTrust` tests so the new
  monitor-existence gate admits the intended restore/refresh paths.
  (One bulk edit briefly touched sibling orientation-OFF pins; restored
  by line-targeted correction and re-verified.)
- No other integration edits needed.

## Cluster outcomes (condensed)

- **Store/feedback/mock**: monitor-existence gate on trust restore +
  replay; canonical album slug merge on add; settled-tombstone retention
  through the publish notification; Rust-order `parseAlbumSlug`;
  raw-index playlist advance; NOCASE ordering for wallpapers/playlists;
  filter-scoped exhaustion reset; per-orientation refill tops; f32
  storage at all sanitize boundaries.
- **Views**: App Escape stack gating + stable preview boundary key;
  PhotosApiView load gating/zero-poses/plural/rustTrim scheme mode;
  SettingsView away-tracked settle focus + heading fallbacks + sign-out
  record lifecycle + GPU retry clearing; SteamWorkshop per-id away
  consultation + shared syncing registry; per-flight away records in
  AllWallpapers; MonitorsView focus-visible diagram, commit-time trust
  pending consumption, queue-order park inference; Feedback wheel-away +
  generation-tagged hold; ContextMenu detached-paste recheck, checked
  Cut/Copy with fallback, disabled-opener skipping, in-menu right-click
  keep-items; SteamAuthModal verified; LocalImport Escape guard failsafes;
  PresetBar others-only busy rechecks; WorkshopBrowser accessible
  description + progressbar semantics + installed gating + scrollable
  description; SourceDetails/Drawer focus-gate hardening; PropertyInspector
  balanced-paren links, markdown labels, emphasis parsing, color implicit
  default; WallpaperCard removing-registry apply gating; modal-focus
  repeat swallow, tree-ordered layer pushes, valid bowling reading-flow
  authority, iframe Tab wrap.
- **Backend/core/lib**: diverging `startup_fail` (clean exit, no Tauri
  panic); deferred distinct-window popover rebuild; delete path rebinding
  to final row path; per-monitor source re-read in switch-off; override
  marker clearing on rollback; pending-playlist-apply guard registry from
  apply entry; drawn-entry resurrection checks; routed fixup writes that
  cannot clobber span sources; Workshop rollback existence check;
  apply-time playlist existence rechecks (×3); accurate
  `hotkeysSkipped`/`autostartSkipped` reporting; macOS relaunch `--args`
  forwarding; stall-proof extraction; limiter-routed catalog fetches.
- **Hosts**: vanish-path retry clearing; escalating photo decode backoff
  (2s→30s cap); landed-stamp preservation on materialize/carry; chain-wide
  descriptor refresh on merge; bounded/tolerant revision walk (cap during
  enumeration, shallow-path visited semantics, per-entry error tolerance);
  routed-group confirmation checks; atomic mirror sets + drained-note
  retention; cloned-draw timeout enters draw phase; wedger/victim sync
  acceptance; strict 2^63 seq bound; rollback classification fix; correct
  `kCGSSessionOnConsoleKey`; fresh-confirmation enumeration stamps;
  holds-false accent supersede; EXIF count-0 guards.
- **Platform/preload**: complete ISO 639-3 alias table (169 keys, all 140
  likely-region canonicals reachable); moved-media playing-park tracking;
  disconnected-restore play guard; RESOURCELOST recreation (round 20).
- **Renderer**: gvar tuple×point precheck charged pre-outline; CFF1 DICT
  length-aware resync retaining first offsets; CFF2 invalid-real tolerance;
  DICT operand truncation-not-abort; sfnt memo aggregate record cap;
  per-char glyph/kern caching; per-execution expansion charging; streaming
  MDLA resync; particle list caps (256), vec3 memoization/bounded scan,
  worldspace cursor centers, exact parent-scale rescale with grandchild
  propagation; shader_compat integral bitwise contexts, per-declarator
  varying localization, scalar splat assignments, bool numeric conversion,
  case-label prefixes, parenthesised defines, precision qualifiers,
  extended int workaround functions; shader_preprocessor effective-ref
  FBO counting, joined linked-varied/sampler/comment scans, whole-block
  sampler hoisting, sequential per-stage define tracking, remainder
  joining; group refract snapshot restore; translator-mirrored attribute
  locations; statement-split texture reflection; MP4 worst-case dims on
  cap; nested `raw_bound` resolution; validated MDAT candidates; fractional
  model-size rejection; dest-dims refraction clamp.
- **Steam/photo/we-formats/audio**: occurrence-counted foreign stacks +
  blocked-verdict cache (browse quadratic closed); case-sensitive entities;
  prompt-shape 2FA detection (later colons tried) + progress-line failure
  exclusion; scheme-position workshop URLs; validated `.previous` dests
  (traversal deletion closed); short-read header sniff loop; ZIP64
  prepended-offset fallback; zero-filled bootstrap detection; deferred
  outcome outranks zero-requeue quiet; metadata refresh on random dup arms;
  charged resize intermediates + baseline partial-scan coefficients;
  zune-faithful JPEG walks (both crates); PNG raw-buffer charges; TGA
  expansion prescan; GIF capacity charges; dot-fold segment dropping in
  VFS sanitize; streaming MDLS/MDLA section search + capped candidates;
  embedded GIF/JPEG/PNG charge parity; conditional-binding usable-value
  fallback; symphonia-probe-window container recognition (ID3 strip,
  junk-prefix bounds); streaming capped decode (packet loop charges
  pre-append); mp3 resync bound.
- **Scenescript**: uncapped ghost skip store + wholesale registry purge
  with persistent offender strikes and timer-stop at confirmation;
  raw cleanup-path calls (no drain); neutral unstamped timer bucket with
  strict-outweigh blame; per-frame error dedupe; `timersOff` cleared on
  (re)registration; identity-cached cursor handler probes.
- **Tests/scripts/config/CI**: 7-Zip→tar→Expand-Archive fallback chain;
  exact target-segment arch detection; Rosetta-aware host capability;
  idempotent publish with `--draft=false`; slices 91–98 legs (heading
  parks, settle guards, mock resets, trust promotion, GPU/fitMode/
  exhaustion pins, pager commit, import dismissal, concurrent flights,
  clipboard failures, clamp rects, token supersession, aria-selected,
  scrollIntoView, caption copies, playback rIC/isConnected harnesses,
  omnibar kind gates, clipboard/paste semantics, setup globals).

## Residuals carried (unchanged, documented)

All round-20 residuals carry, plus: tray compound allowlist remains
explicit/verified (`kde-plasma`, `plasmawayland`, `plasmax11`,
`ubuntu-wayland`); generation wrapping at MAX is intentional; OGG
pre-bound ratio is now only a gate (streaming packet cap is the true
enforcement); FLAC bound trusts only verified STREAMINFO totals or
scanned frame headers; embedded charges mirror photo-api models locally
(constants must stay in sync); `autostartSkipped` is optional in frontend
types (older backends/mock summaries may omit it); Windows-target
full-workspace compilation remains unverifiable here.
