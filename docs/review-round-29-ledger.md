# Code-review round 29 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 28 (`d20b5c7`).
Process: 100 fresh read-only slice reviews (batches of 25), ten parallel
fix agents with disjoint ownership, main-agent integration. Clean slices
(45): 1 (bootstrap), 5 (updates), 6 (IPC types), 10 (SettingsView),
18 (WallpaperCard/VirtualGrid), 19 (SteamAuthModal), 22 (PlaylistEditor/
PresetBar), 27 (lib setup), 28 (state.rs), 29 (app models),
30 (data_dir/protocol), 31 (tray gate), 32 (db.rs), 34 (core models),
36 (surfaces), 37 (render loop), 41 (monitor rest), 42 (photo cmds),
44 (lock_screen/steam cmds), 45 (updater cmds), 46 (power/pause),
48 (tray.rs), 49 (accent/caption), 52 (runtime cmds), 53 (gpu/secrets),
54 (photo_preview.rs), 55 (core lib), 57 (photo queue),
58 (photo client/limiter), 60 (photo lib/error), 61 (platform clock),
62 (Windows platform), 63 (macOS platform), 65 (app/discovery),
68 (renderer lib/diagnostics), 78 (shaders), 80 (steam sidecar),
81 (guest download), 85 (account store), 90 (build/config),
92 (views tests), 94 (round tests), 98 (test setup), 99 (scripts),
100 (CI/README). The other 55 slices reported findings.

## Verification (at integration)

- `cargo test --workspace --locked` — 1694 passed, 0 failed, 1 ignored
  (round 28: 1674)
- `npm test` — 1116 passed (28 files; round 28: 1104)
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied; platform windows-msvc check passes.
- No untracked scratch in tree. Local-only note: `stash@{0}`
  ("r22wip-check") remains unapplied and intact; tree supersedes it.

## Integration work (main agent)

- `tests/mockTauri.test.ts`: seed pins updated for the corrected mock
  fixtures (DISPLAY-2's seeded photo now sits in the previously-shown
  pool; `cachedBytes` is the present-rows sum) across the reset-history,
  pooled-eviction, multi-candidate, exact-budget, and refill-commit legs.
- `tests/contextMenu.test.tsx`: scroll/resize dismissal now expects
  close-and-restore focus (round-29 behavior change).
- `tests/round11.test.tsx`: playlist-export seeds now set `loaded: true`
  for the soft-fail export/import gate.

## Cluster outcomes (condensed)

- **Store/feedback/mock**: cache converge retries with backoff; mirror
  excluded from consumption staleness; migration per-slug rechecks;
  settled-favorite preservation on import; canonical slug matching;
  UTF-8 byte ordering; fresh-state rechecks before orphan-settling;
  settle-after-final-recheck flush; null-state settles nothing; mock
  seed-pool/bytes/video-filename/dotfile fixes.
- **Views (A)**: catalog-close settle records + inert exiting drawer;
  pointerdown had-focus minting (retry/sync); in-flight-only blocking;
  retry-aware cancel flight retention; rAF had-focus rechecks; delayed
  favorite cleanup with flight generations; per-partner volume writes.
- **Views (B)**: drawer-aware pending nav focus retention; soft-fail
  export/import gates; stash-aware dirty checks; string-safe tagCounts;
  bounded seenRef; cut-resurrection closing generation; verify-first for
  all field commands; selection-support table; restore-on-scroll/resize;
  disconnect-conclusive Next clearance; jump-draft resync; padding
  preventDefault + drag-off focus restore; first-match replace estimator
  with scan charging; post-row delete outcomes; keyed PlaylistDetails;
  walk-outcome inert resolution; inside-dialog previous exclusion;
  all-layer direct-push slotting; composedPath iframe boundary; dynamic
  subframe observation; flat-tree disconnected compare; inherited CSS
  order; delegatesFocus candidates.
- **Hosts/scheduler**: connected-filtered webview audio; slot-scoped
  deferred discards on forced-Next/Restore/timer supersede; Never-aware
  retries; pause-superseded timer restore; atomic live-reset groups;
  note_outcome-gated persists; superset-projecting bridge retries.
- **Backend**: empty-RUST_LOG default; discard-marked aside handling +
  validated-dest protection; explicit completed-delete seen marker;
  snapshot-gated quiet clears; `.pth`/`package.json`/`.cjs`/`.mjs`
  companions; photo-preserving playlist persist; pending backup
  customizations with reapply hooks; StillRegistered adoption; video-host
  CORS preflight; cwd-parent snapshot pruning.
- **Platform/preload**: sheet `disabled` neutralization for live opacity
  reads; per-episode stale-reset budgets; click-through/cloaked skip walk;
  generation-stamped empty-payload replay dedupe.
- **Renderer**: aggregate text budget (256 MiB); RIFF-guarded MP4 sniff;
  WE pipeline cache; atlas decode fallback; element-width indexed
  operands; same-line varying scans; BOM stripping; comment-aware main
  bounds; bracket recursion cap; balanced index closes; nested-index
  ternary pass; `gl_*` const denial; static-const patterns; bvecN
  recording/splats/returns; bool-function call wrapping; block-comment
  stripping; EventFollow capacity; `"None"` particle + condition dedupe;
  MDAT0001 exactness; per-face memoized advance precheck with glyph gate;
  scan-start-keyed resync memo; adopted depth-charge refund;
  border/scrollbar/affine iframe descent; unbounded BOM + separator
  handling; assembled-verdict salvage; NaN set_frame fallback.
- **Steam/photo/we/audio**: eviction totals exclude unconfined rows;
  tolerant pending-favorites salvage; favorite recheck on evict success;
  ascii-accumulating scans; iTXt UTF-8 validation; jpeg component/scratch
  charges; EOI/DAC/DNL prescan parity; stdout 2FA detection; template
  truncation at root depth; original-case attr decoding; DOCTYPE quote
  states; float-typed metadata gates fail closed; validity-first aside
  selection; parent-canonical sibling eviction; pkg length recheck;
  non-empty index requirement; wrapper unwraps across schema helpers;
  multi-key guard on value unwrap; integer-float i32 fallback; BOM in
  separators; validated text/eXIf-only charging in embedded PNG;
  overwritten-segment JPEG charges; symphonia-exact ID3 ext-header;
  unscored bare OggFLAC bodies; Unicode picture-key match; per-serial
  reassembly; STREAMINFO frame bounds; CRC work budget + span cache;
  ADPCM block_align guard.
- **Scenescript**: disjointness-gated fixed-delimiter exemption with
  precise character-set unions (severe bypass closed; safe delimiters
  retained).
- **Tests**: untouched-field re-list pin; mockClear fetch gates;
  concurrent confirm queue; near-exact toast timings; async Undo guard;
  span dedup; export invoke pin; picker confirm/catch legs; cross-id
  trust flights; partner volume; landing-driven caption reset; cover
  display restore; reduced-motion null-root; exactly-once install;
  sweep-only emptied; routed offline legs; shadow capture flags; SMIL
  sweep re-pause; didTimeout passthrough; focus leg moved to rAF file;
  negative steamapps boundaries; grounded download focus outcomes.

## Residuals carried (unchanged, documented)

All round-28 residuals carry, plus: cache converge retries with backoff
until converged or superseded (a permanently failing settings_get retries
at ≤1/s indefinitely in the background); startup dialog grace is 2s;
accent primary cache TTL adds up to 5s redesignation lag; absolute
`settingsBusy` registry resets in tests are wholesale (test-only);
JPEG scratch charge follows vendored allocation sizes (~2.75 MiB at
16384² 4:2:0 rather than the ticket's ~6.6 MiB estimate); ID3v2.3 ext
header follows vendored symphonia (fixed 10-byte consume) over the
ticket's phrasing; WE pipeline cache keys exclude file contents
(persists across same-renderer reloads, like composite caches); iframe
affine descent covers the iframe's own transform only (ancestor
transforms residual); the local `r22wip-check` stash remains as an
unapplied backup (tree supersedes it); Windows-target full-workspace
compilation remains unverifiable here.
