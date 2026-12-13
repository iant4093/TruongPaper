# Code-review round 34 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 33 (`68b6bf4`).
Process: 100 fresh read-only slice reviews, ten parallel fix agents with
disjoint ownership, main-agent integration. Clean slices (50): 1, 2, 4, 5, 6,
10, 16, 17, 18, 19, 20, 21, 22, 24, 27, 28, 29, 31, 32, 33, 34, 35, 36, 39, 42,
44, 46, 47, 48, 49, 52, 53, 54, 58, 60, 61, 62, 64, 66, 68, 75, 80, 83, 84, 85,
90, 93, 98, 99, 100. The other 50 slices reported findings.

## Verification (at integration)

- `cargo test --workspace --locked` — 1801 passed, 0 failed, 1 ignored
  (round 33: 1764)
- `npm test` — 1188 passed (28 files; round 33: 1168)
- `npm run build` — clean
- No untracked scratch. `stash@{0}` ("r22wip-check") intact/unapplied.

## Integration work (main agent)

- `tests/updates.test.ts`: flipped 4 restore-branch expectations to the
  round-34 wedge fix (dialog instructs manual recovery, process exits via
  restart command, retries blocked); restored the download-failure
  no-restart assert the blanket flip touched.
- `scene_renderer.rs` puppet draw: index buffer now uploads the mdl
  `Vec<u32>` as Uint32 (format tracked per source: puppet Uint32 vs quad
  Uint16) and the buffer charge uses `size_of::<u32>()` — completes the
  we-formats u32-index widening (model3d already drew Uint32).

## Cluster outcomes (condensed)

- **Store/feedback/mock/updates**: synthesized-write seq gate for queued/
  deferred settings events; counters inside try; push/promotion identity
  verification; captured original feedback actions; mock span blacklist
  holder union, delete-fallback silent rollback, host-runtime empty
  keying, ASCII-only extension folding; macOS restore-failure exits with
  manual-recovery instructions and blocked retries.
- **Views**: span current-photo source/drawn gates on direct entries;
  any-card activation ground truth with this-card-scoped focused-id;
  reveal-scroll exemptions (focus-caused only in AllWallpapers); local
  imports excluded from Workshop Installed; live card resolution; park
  epoch jump-ahead classification; pre-load toggle guard; playlist
  create decoupling, export validity+size preflight, dirty-draft delete
  warning; Confirm fallback resolves occupant; trust run slot recheck;
  stable EMPTY_TOASTS; dismissed-id pruning; PropertyInspector
  length-charged scans + bounded ring caches; CSSOM-aware explicit
  order; popover short-circuit + guarded scans; light-child mutation
  gate + attribute observers; reading-flow validation; gathered-item
  iframe boundary exception.
- **Hosts**: paired-uniforms preservation under pending routed applies;
  level-order (BFS) revision walks; transition preserved on entry-less
  restore; missing root aborts; backoff-consumed display changes emit
  monitors-changed; restart poll in backoff; capped/deduped/truncated
  diagnostics with cheap emptiness peek.
- **Backend**: typed-bracket RUST_LOG salvage with field padding rules,
  escaped braces, bounded attempts; indexed marker merge + canonical-
  first rewrites; generation bumps on all post-deletion failures;
  IoStore/Ren'Py/zip/Godot/Qt/TS companion bindings + magics; pending
  blob byte cap, tolerant salvage parse, empty-preset guards, reapply
  drop tallies; quiet-clear generation + insert discard; unfiltered-pass
  tracking; preview FD drop + bounded negative cache.
- **Platform/preload**: dispatch-time listener re-read + instrumentation;
  audio strike token guard on success; always-dispatch macOS seek
  completion; probe requires 10 frames; Windows window plausibility
  (min area, tool-window exclusion, failed-rect last, stored revalidation).
- **Renderer**: `}`-segmented uniform/const collection; masked-line
  recognition; uint/bool vector aliases; single-pass texcoord
  truncation; dispatch-time depth threading; fn-header body recursion;
  inout varying localization; matrix type widths; struct-field rename
  skip; comment-stripped const regexes; ~50 float builtins; conditional
  name unwrap; float-string bools; never-match empty in-lists; true
  last-wins duplicates; null-as-absent fallbacks; unclamped f64 matrix
  intermediates; extended font hash keys + full directory fingerprints;
  weighted scan charging + bulk eviction; resync memo + work cap;
  capped MISSING set; failed-effect passthrough copy; DiagnosticsLog
  cap-first push; correct iframe inverse (bbox-min restored);
  project-path trim; fullwidth cache-name folding; lenient BOM strip.
- **Steam/photo/we/audio/core**: doubled-`=` marker decoy rejection;
  zip-9.5 device-name port; huge-number bool coercion; sole-`"value"`
  map preservation; array-table VP8L decode + early size rejects +
  text-CRC gating; u32 MDL indices (static + puppet) and multi-skin
  parsing; prescan zune validations + ExtXMP exact-prefix; partial deck
  sync on limiter trip + slug dedupe; confinement existence check;
  tolerant favorites salvage; **Ogg CRC little-endian fix** (all pre-probe
  gates were dead); residue type-2 channel cross-check; extensible-WAV
  mask popcount gate.
- **Scenescript**: all Array traversals capped; Map/Set/Array.from
  counting wrappers; String pattern-method caps; eval/Function source +
  declaration caps; first-transferrer audio attribution; per-slot timer
  cancellation capability.
- **Tests**: migration user-op races; apply pre-apply rechecks;
  absent-at-start tombstone twins (sync/recovery/import); fetched-found
  branch; save landing guards (preset/playlist); tray restore finally +
  act-wrapped stub restore; mid-flight Bravo assert; overlapping-load
  seq guards; light-load gates; sorted re-insertion; cancelled-download
  state gate; play-fingerprint positive; string-seeded Attr fakes;
  direct-callback interleave; stage throw/reentrancy legs; canonical
  scheme host; un-spanned partner readback; battery seed; enum-fallback
  distinct seeds; GPU host wiring; rAF freeze; pager settle.

## Residuals carried (unchanged, documented)

All round-33 residuals carry. New/changed: macOS restore-failure now
exits the process (relaunch attempt against missing bundle is the exit
mechanism; user manually restores + relaunches); renderer puppet draw
uses Uint32 indices (u16 puppet meshes widened at parse); truncate
texcoord pre-pass counts commas in trailing line comments (arity-only
edge); scenescript `eval` is necessarily indirect through the wrapper.
Windows-target full-workspace compilation remains unverifiable here.
