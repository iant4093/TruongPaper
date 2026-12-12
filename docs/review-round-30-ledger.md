# Code-review round 30 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 29 (`cb4265c`).
Process: 100 fresh read-only slice reviews (batches of 25), ten parallel
fix agents with disjoint ownership (the round-30 platform agent's first
session never materialized and was relaunched), main-agent integration.
Clean slices (47): 1 (bootstrap), 2 (App shell), 3 (store settings),
5 (updates), 6 (IPC types), 10 (SettingsView), 15 (Feedback UI),
17 (PlaybackBar), 18 (WallpaperCard/VirtualGrid), 19 (SteamAuthModal),
22 (PlaylistEditor/PresetBar), 27 (lib setup), 28 (state.rs),
29 (app models), 31 (tray gate), 32 (db.rs), 34 (core models),
36 (surfaces), 42 (photo cmds), 48 (tray.rs), 49 (accent/caption),
52 (runtime cmds), 53 (gpu/secrets), 54 (photo_preview.rs),
57 (photo queue), 58 (photo client/limiter), 60 (photo lib/error),
61 (platform clock), 62 (Windows platform), 63 (macOS platform),
64 (policy/cursor), 65 (app/discovery), 66 (memory.rs), 67 (wpe/preload),
68 (renderer lib/diagnostics), 72 (particles), 78 (shaders),
80 (steam sidecar), 81 (guest download), 83 (workshop id),
84 (local sync/import), 85 (account store), 90 (build/config),
93 (feedback tests), 94 (round tests), 99 (scripts), 100 (CI/README).
The other 53 slices reported findings.

## Verification (at integration)

- `cargo test --workspace --locked` — 1705 passed, 0 failed, 1 ignored
  (round 29: 1694)
- `npm test` — 1122 passed (28 files; round 29: 1116)
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied; platform windows-msvc check passes.
- No untracked scratch in tree. Local-only note: `stash@{0}`
  ("r22wip-check") remains unapplied and intact; tree supersedes it.

## Integration work (main agent)

- `tests/round11.test.tsx`: export seeds set the new per-slice
  `savedAlbumsLoaded`/`presetsLoaded` store flags.
- `tests/webWallpaperPlayback.test.ts`: detached-park Leg B reseeded with
  a pre-park `src` attribute (absent-attribute `removeAttribute` is now
  correctly a no-op that must not withdraw the park).

## Cluster outcomes (condensed)

- **Store/feedback/mock**: per-slice load-state flags; load-start
  migration baseline; start-of-action mutation stamps; version-checked
  token settling; same-snapshot flush simulation; caller-outcome answer
  exhaustion; span clobber stash with drain-on-unspan; drawn-grouped
  library delete; carrier-first lock capture; recent-shown exclusions;
  trimmed browse search; leading-dot stems.
- **Views (A)**: catalog press mint clearing; settle snapshots per flight;
  retry-aware flight retention both directions; focusin-exempt installed
  tracker with initiation snapshots; per-id settle refs; away-return
  ref clearing; partner volume scheduling; multi-park trust watches with
  exhaustion clearing.
- **Views (B)**: conjunctive soft-fail gate; export count caps; detached
  highlight clearing; local-start-record entry sources; pointercancel/
  blur trigger restore; memoized numeric conversion; charged skip scans;
  sound singleFailFrom removal; stash-aware park dirtiness; always-repair
  save parks; context-checked remove settle; earliest-index slotting;
  deep-target iframe boundary; deep-element outside tracker.
- **Hosts/scheduler**: source-field photo qualification; skipped-photo
  previous refresh; detached/latest deferred discards on forced/Restore;
  pause-superseded cloned draws; note_outcome-gated persists; connected
  webview audio; integer-matrix packing; text budget input recording;
  pipeline cache borrow fix; load_failed clearing on finish; descriptor
  sync on live properties; reuse adoption loop.
- **Backend**: trimmed RUST_LOG segments; seen-marker rename/coverage;
  discard-marked aside retention; marker-file exclusion; stranded-aware
  cleanup; verbatim-prefix normalization; generation-tagged quiet clears;
  symlink-target companion classification; `.pyw`/`.ts` families + Wasm/
  Lua magic; atomic rollback persist; captured transition emits; pending
  customization union/live-apply/distinct caps/merge caps/combined caps/
  cross dedupe; quiesce slack; lock-before-spawn relaunch; raw dual-
  evidence occlusion derivation; orphan adoption coherence; host CORS
  preflight.
- **Platform/preload**: disabled-sheet neutralization; observer-opened
  reset episodes; presence-aware attribute resets; unified
  does-not-cover skip walk; generation-stable zero-key replay dedupe.
- **Renderer**: text-budget input recording; owned pipeline-cache lookup;
  element-width indexed operands; segment-aware varying joins; repeated
  BOM stripping incl. includes; masked main-head bounds; RHS recursion
  caps; call-interior rescans; vec return splats; scalar-expression
  splats; balanced index targets; comment-stripped scans; carried
  block-comment depth; content hash identities for gvar caches;
  start-keyed resync memo; adopted-charge marking; content-box+affine
  iframe descent; separator BOM handling; shown-frame recording.
- **Steam/photo/we/audio**: snapshot-first migration backup; is_file
  healing; fail-closed favorite rechecks with logged restores; CRC-gated
  seen marks; SOS-before-SOF rejection; stdout 2FA stdin shutdown;
  seq-bounded template truncation; presence-checked implied ends;
  DOCTYPE name states; iframe/button p-close specs; `--!>` exits;
  special-barrier auto-close; bounded MDLS memo; binding-shaped unwraps;
  wrapped user specs; ncomp∈{1,3,4} + SOF validation; iCCP error
  allowance; scratch charges; floor0 book bounds; fail-closed CRC
  budget; finished-layer replacement.
- **Scenescript**: dotAll-aware `.` modeling; mode-gated `\u{...}` in
  classes; surrogate-pair atoms; legacy octal in tokenizer and classes;
  `\c<digit/_>`; literal-brace atoms.
- **Tests**: astral ordering pins; honest span-slot semantics; full-load
  diagnostics leg; wholesale-merge brightness distinguisher; padded-id
  legs; backend-seeded DISPLAY-2; closed-drawer Current leg; exact tray
  labels; try/finally scroller; picker reopen/order pins; backend
  pre-click read; partner readback; cross-id trust flights; seq-present
  park legs; disabled-aware stage fake; parent-resolution legs; throwing
  play() thaw leg; Storage-instance identity pins.

## Residuals carried (unchanged, documented)

All round-29 residuals carry, plus: cache converge retries at ≤1/s
indefinitely on permanent settings_get failure (background only);
startup dialog grace is 2s; accent primary cache TTL lag stands;
quiet-clear generation semantics rely on refill-mutex serialization
(documented at insert site); span dedup is single-slot last-key
semantics (pinned as such); JPEG scratch charge follows vendored
allocations; WE pipeline cache persists across same-renderer reloads;
iframe affine covers the iframe's own transform (ancestors residual);
the local `r22wip-check` stash remains as an unapplied backup (tree
supersedes it); Windows-target full-workspace compilation remains
unverifiable here.
