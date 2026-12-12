# Code-review round 31 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 30 (`fad185d`).
Process: 100 fresh read-only slice reviews (batches of 25), ten parallel
fix agents with disjoint ownership, main-agent integration. Clean slices
(53): 1 (bootstrap), 2 (App shell), 5 (updates), 6 (IPC types),
8 (feedback store), 10 (SettingsView), 12 (AllWallpapersView),
15 (Feedback UI), 17 (PlaybackBar), 18 (WallpaperCard/VirtualGrid),
19 (SteamAuthModal), 21 (imports UI), 22 (PlaylistEditor/PresetBar),
27 (lib setup), 28 (state.rs), 29 (app models), 31 (tray gate),
32 (db.rs), 34 (core models), 36 (surfaces), 37 (render loop),
45 (updater cmds), 46 (power/pause), 47 (audio_bridge/controls),
48 (tray.rs), 49 (accent/caption), 50 (scene/preview), 52 (runtime cmds),
53 (gpu/secrets), 54 (photo_preview.rs), 57 (photo queue),
58 (photo client/limiter), 60 (photo lib/error), 61 (platform clock),
62 (Windows platform), 63 (macOS platform), 64 (policy/cursor),
65 (app/discovery), 68 (renderer lib/diagnostics), 72 (particles),
78 (shaders), 80 (steam sidecar), 81 (guest download), 83 (workshop id),
84 (local sync/import), 85 (account store), 86 (we-formats decoders),
90 (build/config), 93 (feedback tests), 94 (round tests), 98 (test setup),
99 (scripts), 100 (CI/README). The other 47 slices reported findings.

## Verification (at integration)

- `cargo test --workspace --locked` — 1713 passed, 0 failed, 1 ignored
  (round 30: 1705)
- `npm test` — 1138 passed (28 files; round 30: 1122)
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied; platform windows-msvc check passes.
- No untracked scratch in tree. Local-only note: `stash@{0}`
  ("r22wip-check") remains unapplied and intact; tree supersedes it.

## Integration work (main agent)

- `lock_screen.rs`: drain the stored `Notify` permit on the flag-skip
  branch (the backend agent correctly identified the finding's site was
  in this file, outside its ownership).

## Cluster outcomes (condensed)

- **Store/feedback/mock**: landed-write resolve on verify failure;
  tombstone occupant eviction; canonical legacy lookup; split
  started/committed mutation stamps with failed-op clearing; reload on
  retryable migration failure; remove-during-add cleanup; not-saved
  permanence; pinned-guard-before-rewrite; routed blacklist grouping;
  span-unsupported emissions; sorted preset keys.
- **Views (A)**: optimistic album checkbox; generation-guarded dismiss;
  module-level clone/picker flight registries; module-level trust
  derivation; catalog press-mint clearing; per-id settle snapshots;
  retry-aware flight retention; focusin-exempt installed tracker;
  partner volume writes; multi-park trust watches with exhaustion
  clearing.
- **Views (B)**: conjunctive loadFailed gate; export count caps; reached-
  only rollback recounts; inert field guards; maxLength-truncating paste
  fallbacks; own-scroll dismissal exemptions; repeat-extended swallower;
  start-record entry sources; cancel-aware handoff focus; linear BBCode
  strip; length-member step charges; tick-stamped save parks with
  recognition expiry; stash-aware delete settle; earliest-index slotting;
  deep-target fallbacks and boundary checks; computed-cascade order
  detection; first-valid duplicate declarations.
- **Hosts/scheduler**: FIFO revision walk; paired predecessor refresh;
  atomic drain+mirror manual notes; connected-filtered webview audio.
- **Backend**: RUST_LOG `=` trimming; alias-variant grouping; canonical-
  parent verified deletes; HEAD body suppression; retained blocked
  asides; marker-file exclusions; fail-closed stale snapshot; both-copy
  discard on refused delete; emit-under-lock; generation-stamped quiet
  entries; post-read companion recheck; symlink-target classification;
  `.pyw`/TS families + Wasm/Lua magic; atomic rollback persist; captured
  transitions; pending union/live-apply/distinct caps/merge caps/combined
  caps/cross dedupe; DB-error-propagating reapply and drain with under-
  lock rechecks and peek-not-take queue; tolerant export reads; quiesce
  slack; lock-before-spawn relaunch; dual-evidence occlusion; orphan
  adoption coherence; host CORS preflight; file-existence resume;
  pending-id forward recheck; blacklist/propagating photo errors;
  logged cache restores; liveness rechecks; is_file sweep.
- **Platform/preload**: disabled-first sheet neutralization; source-legs-
  first observer ordering; detection-time generation keying; validated
  timer handlers; exactly-64 ancestor admission + cap-exercising test;
  presence-aware attribute resets; click-through/cloaked skip walk;
  generation-stable empty-payload dedupe; interned fallback records;
  always-snapshot pause handler; post-write broadcast deadlines.
- **Renderer**: interpolation qualifier preservation; segment-aware
  declarations/reflection; comment-aware modulo; int overload widths;
  comment-stripped paren scans; completed scalar builtins; nested-index
  localize; three recursion caps; condition normalization parity; range-
  preserving condition lists; float-string i32; squared-epsilon
  perspective; clamp64 rot_scale; bounded plausible_header; pre-early-
  return gvar charges; contents-hash memoization; allocation-free
  alignment matching; lookup-first model cache; grad-safe rotate parsing
  with documented 3D residual; trim-loop BOM handling; shown-frame
  recording with finite guard.
- **Steam/photo/we/audio**: snapshot-first migration backup with
  quick_check + file-type gate + directory healing; phantom-byte-free
  eviction totals; fail-closed favorite rechecks with logged restores;
  capacity-bound text charges; iCCP error allowance; prescan malformed
  exits; alpha-aware VP8L floor; stdout prompt draining + pending trim;
  seq-bounded template truncation; presence-checked implied ends;
  original-case attr decoding; PUBLIC/SYSTEM-gated DOCTYPE quotes;
  iframe/button p-close specs; spec-exact script-data escapes; special-
  barrier auto-close; bounded MDLS memo; binding-shaped unwraps; wrapped
  user specs; integer-string fallbacks; separator BOM skipping; CRC-gated
  seen marks; zero-dimension LZ4 rejection; ncomp validation; scratch
  charges; ID3 restrictions rejection; zero-entry codebook rejection;
  list-identity finished-layer suppression.
- **Scenescript**: total-capture-count octal/backreference resolution
  (QuickJS-verified); u-mode class surrogate-pair combination.
- **Tests**: differentiated adjustment fixtures; full trust-restore
  payload + retry confirm; mockClear fetch gates; backend-seeded tray
  resume; exact tray labels; drawer gate leg; backup rejection legs;
  download-missing completion pins; tab-persistent summary; backend
  re-login restores; rejection retry; cross-id same-title flights;
  partner readback; landing-driven caption reset; hotkey remount
  preservation; settings-rejection toast; presence-aware reset legs;
  observer-episode legs; hasAttribute fakes; stage observer absence;
  SMIL host-record condition; throwing remove/style/sync-play legs;
  toggleAlbum/cacheLimit store legs; scroll-container finally; export
  toast/flag-release legs; exact modal focus target; Storage identity
  pins.

## Residuals carried (unchanged, documented)

All round-30 residuals carry, plus: cache converge retries ≤1/s on
permanent settings_get failure; migration started-stamps defer (with
keys retained) while user ops are in flight; span dedup remains
single-slot last-key semantics; JPEG scratch charge follows vendored
allocations; ID3 ext-header follows vendored symphonia; WE pipeline
cache persists across same-renderer reloads; iframe affine covers the
iframe's own transform only; multi-target CARGO_BUILD_TARGET first-token
semantics follow Tauri CLI; the local `r22wip-check` stash remains as an
unapplied backup (tree supersedes it); Windows-target full-workspace
compilation remains unverifiable here.
