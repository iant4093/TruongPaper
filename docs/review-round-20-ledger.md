# Code-review round 20 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 19 (`4292b38`).
Process: 100 fresh read-only slice reviews (batches of 25), nine parallel fix
agents with disjoint ownership, main-agent integration. Clean slices (36):
1 (bootstrap), 5 (updates), 6 (IPC types), 17 (PlaybackBar),
18 (WallpaperCard/VirtualGrid), 20 (WorkshopBrowser/PreviewModal),
21 (imports UI), 26 (main.rs), 27 (lib setup), 28 (state.rs),
29 (app models), 32 (db.rs), 35 (settings cmds), 36 (surfaces),
45 (updater cmds), 52 (runtime cmds), 53 (gpu_select/secrets),
54 (photo_preview.rs), 55 (core lib), 56 (core repo/error),
58 (photo client/limiter), 60 (photo lib/error), 62 (windows platform —
see cluster note), 63 (macOS platform), 64 (policy/cursor),
65 (application/discovery), 66 (memory.rs), 67 (wpe/preload),
68 (renderer lib/diagnostics), 75 (sprite/math/model3d/photo_overlay),
76 (video/web runtime), 81 (guest download), 83 (workshop id),
85 (account store), 87 (scene schema), 93 (views tests — one Low test pin
since fixed), 99 (scripts). The other 64 slices reported findings.

## Verification (at integration)

- `cargo test --workspace --locked` — 1465 passed, 0 failed, 1 ignored
  (round 19: 1419)
- `npm test` — 913 passed (25 files; round 19: 876)
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied; Windows-only bodies rustfmt-parsed and
  signature-audited. Per-crate windows-msvc checks pass for
  truongpaper-platform (incl. `--tests`), truongpaper-we-formats, and
  truongpaper-audio; steam/photo-api windows checks remain blocked by C
  build scripts (aws-lc-sys/libsqlite3-sys) on this Mac.
- `Cargo.lock` changes intentional: flate2 (photo-api/we-formats measured
  PNG inflation), steam `windows` feature (stable file identity), dead-dep
  removals. No untracked scratch files in tree.

## Integration work (main agent)

- `src/components/WindowControls.tsx`: `closeStudio` now async-wraps the
  `tray_is_reopenable` invoke (`Promise.resolve().then(...)`) so a
  synchronously-throwing invoke fails closed to `close()` like an async
  rejection, matching the mount query. Flipped the pinned expectation in
  `tests/windowsCaption.test.tsx` (close-called/hide-not-called) and
  removed the KNOWN DIVERGENCE comment.
- The views agent's SteamAuthModal arrival-focus guard (focus only from
  body/heading) supersedes the round-19 integration effect's unconditional
  focus — landed cleanly.
- No other integration edits needed; cross-agent pins (mock blank-path/
  blacklist/history texts, PlaylistsView export gate) were aligned by the
  tests agent to the production agents' landed behavior.

## Cluster outcomes (condensed)

- **Store/feedback/mock**: trust promotion on `showList` landings; best
  effort post-mutation photo refresh (no false rejections/double-advance);
  `answer()` settles `false` on allocation exhaustion instead of hanging;
  publish-updater version rechecks in push/dismiss; `Promise.resolve`
  wrapping in `confirmAction`; mock exhaustion auto-reset parity, read-time
  fitMode resolution + volume default 1.0, GPU ranking fallback, Rust error
  texts (workshop parse, blacklist-first favorite, rotation exhausted,
  backup blank-path, preset not-found).
- **Views**: App Retry heading park/refocus; PhotosApiView stale-status
  verdict removed (neutral toast on bound expiry), null-gated storage
  slider/clear, backup gate before album seq bumps; SettingsView settle
  focus recovery for its five buttons; cancelling registry cleared centrally
  + trackers gain touch/scroll + progressbar semantics; per-flight download
  away records; clone park inference re-derived per verify; PlaylistsView
  loaded gating for import/export + visible hard failures; SourceDetails
  dropdown settle refocus + DetailsDrawer cross-monitor current detection +
  Remove focus preservation; Feedback generation-tagged focus hold, id-based
  dismissal, id-preserving snapshots, wallpaper+monitor+source trust core;
  clipboard guards; SteamAuthModal focus guards + WKWebView tab/mouse parks;
  LocalImport away tracking + Escape repeat guard; non-destructive
  trim-cap name inputs; PropertyInspector coalesced-error dedupe, map-key
  authority, split-bool normalization, mailto query rejection, bounded
  markdown; modal-focus repeat guard, layout-effect layer push, top-of-tree
  shadow scope, contenteditable island root, iframe delegation, last-wins
  reading-flow parsing.
- **Backend/core/lib**: tray suffix rule replaced by exact tokens +
  verified compounds only; `POPOVER_SHOWN` bumped before placement with
  show-failure rebuild; marker-rename consumed-row skipping; wrapping
  generation (change detection survives MAX); import cleanup under
  importing cover with per-retry rechecks; JoinError aside recovery;
  `.psm1/.psd1/.ps1xml/.psc1` companions bound; spawn-time shutdown
  recheck; no-follow opens for companion listing; single primary;
  directory-property root mapping; per-entry transition preservation;
  restored-item emission on unshow/favorite failure; favorite liveness
  recheck; deleted-playlist rollback/second-pass/live-filter fixes;
  backup album `added_at`/blurhash round-trip + subset-degrading settings
  retry; leftover recovery in `sync_library`; capped-walk activity flag;
  slug cut-then-search + empty-album rejection.
- **Hosts**: empty-display teardown/rebuild; decode-failure loaded gating
  with paced retry; post-pass diagnostics suppression; caption eviction
  snapshot under lock; bounded/contained revision walk; manual-supersede
  retry discard; supervisor restart write-back; simulation manual-revert
  index; fresh-stamp enumeration confirmations; self-freeze wedger strikes
  without readback forgiveness; stable load-state snapshots; landed-stamp
  accent verification.
- **Platform/preload**: complete ISO 639-2/B + 639-3 alias table;
  `sShortTime` required-size retry; RESOURCELOST device recreation with
  kept reset token (windows-msvc check passes); never-connected media kept
  tracked + parked resume intent for detached DOM media; SMIL
  pause/unpause wraps + stepper resync; rIC real deadlines + timeout
  honoring.
- **Renderer**: global live-particle budget (262144/tree) + shared child
  specs + 64-children cap + operator/initializer caps (128); orphan-gate
  and cursor-space fixes; NaN-safe scale reconcile; group draw depth cap
  32; centered FitBlur mirror; swap-parity ping-pong; indexed `build_groups`;
  declared-size texture existence probe; FOV filter alignment;
  allocation-free pseudo-layer lookup; CFF2 blend underflow fail-closed;
  DICT operand caps + charging; sfnt directory memoization + TTC dedup;
  i32 offset conversion; BOM strip + lenient member-drop salvage;
  shader_compat comparison-guard, bool-index rescan, grouped varyings,
  array consts, struct-field `main` scoping, define token class,
  word-boundary varying match, loop declaration forms; shader_preprocessor
  same-line remainders, joined sampler/comment scans, dead-pass FBO
  exclusion, `unique` spelling check, inactive-`#if` location skipping;
  refraction dest-dims clamp.
- **Steam/photo/we-formats/audio**: zero-filled bootstrap detection;
  prompt-shape 2FA detection vs incorrect-code warning; single-pass
  foreign-HTML stack; case-sensitive `&Tab;`; dest-validated recovery;
  non-dir aside unlinking; Windows dir-link marker removal; dangling-dest
  orphan retention; sweep depth accounting; queue zero-requeue verdict;
  GIF converter/XMP/ICC charges; JPEG APP-inclusive peak + pre-construction
  guard; streaming iCCP measurement; dot-fold segment dropping; structured
  MDLS candidates; embedded GIF/SOF2/APP/PNG charges; FLAC verified-total +
  frame-header bound; OGG ratio floor; mvhd checked boxes; decoded-cache
  ABA validation; AIFF COMM offsets.
- **Scenescript**: per-path handler strike counters (read-back never
  forgives sync freezes); identity-keyed pruned snapshots; ownerless
  collect/sync leave current cleared; full key-set ghost fingerprint.
- **Tests/scripts/config/CI**: orphaned workspace dep removed,
  `license.workspace` on root, lockfile license synced; cross-arch
  fail-fast sidecar guard; combined prerelease+build semver; idempotent
  CI publish (reuse existing release, exclude current tag from previous);
  legs for slices 91–98 (throwing progress, sync re-entry, ack focus,
  password type, migration retry, re-list failure, trust eviction,
  supersede-before-record, landed-retry await pins, Apply-Now positives,
  pager commit, import-menu dismissal, GG login guard, clamp rects,
  reload-failure guard, placement, React-tracker paste, caption copies,
  implicit defaults, spaced-dot, SMIL wraps, currentTime traps).

## Residuals carried (unchanged, documented)

All round-19 residuals carry, plus: tray compounds are an explicit
verified list (`kde-plasma`, `plasmawayland`, `plasmax11`,
`ubuntu-wayland`) — new sessions default fail-closed; generation wrapping
at `u64::MAX` is intentional (preserved change detection supersedes the
round-19 saturating fix); OGG ratio floor rejects legitimate >~2.7 MiB
encoded OGGs whose ratio charge alone busts the cap (prescribed model);
FLAC bound is max(verified total, scanned frame headers) — frame-header
scan mirrors symphonia; embedded PNG/JPEG/GIF charges mirror photo-api
models locally (constants must stay in sync); `build_groups` has no
cancellation context to poll (indexing bounds the work); Windows-target
full-workspace compilation remains unverifiable here.
