# Code-review round 32 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 31 (`ae64938`).
Process: 100 fresh read-only slice reviews (batches of 25), ten parallel
fix agents with disjoint ownership, main-agent integration. Clean slices
(51): 1 (bootstrap), 2 (App shell), 3 (store settings), 6 (IPC types),
10 (SettingsView), 15 (Feedback UI), 17 (PlaybackBar), 19 (SteamAuthModal),
27 (lib setup), 28 (state.rs), 29 (app models), 30 (data_dir/protocol),
31 (tray gate), 32 (db.rs), 34 (core models), 36 (surfaces),
39 (scheduler), 45 (updater cmds), 46 (power/pause), 47 (audio_bridge/
controls), 48 (tray.rs), 49 (accent/caption), 52 (runtime cmds),
53 (gpu/secrets), 54 (photo_preview.rs), 57 (photo queue),
58 (photo client/limiter), 60 (photo lib/error), 61 (platform clock),
62 (Windows platform), 63 (macOS platform), 64 (policy/cursor),
65 (app/discovery), 68 (renderer lib/diagnostics), 69 (scene render),
72 (particles), 75 (sprite/math), 76 (video/web runtime), 78 (shaders),
80 (steam sidecar), 81 (guest download), 83 (workshop id),
84 (local sync/import), 85 (account store), 86 (we-formats decoders),
90 (build/config), 94 (round tests), 97 (steam/photo tests),
98 (test setup), 99 (scripts), 100 (CI/README). The other 49 slices
reported findings.

## Verification (at integration)

- `cargo test --workspace --locked` — 1730 passed, 0 failed, 1 ignored
  (round 31: 1713)
- `npm test` — 1149 passed (28 files; round 31: 1138). One
  workshopBrowserFocus timing leg flaked once under parallel load and
  passes standalone (documented flake, green on full rerun).
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied; platform windows-msvc check passes; the
  lock_screen Windows type error was fixed and stub-type-checked
  (full windows-msvc workspace check remains blocked by host C toolchain).
- No untracked scratch in tree. Local-only note: `stash@{0}`
  ("r22wip-check") remains unapplied and intact; tree supersedes it.

## Integration work (main agent)

- `playlist.rs`: failed-fallback persist guards now log DB read errors
  distinctly instead of silently skipping the safe PhotoApi persist
  (fail-closed semantics kept).
- (lock_screen Windows compile fix and Notify-permit drain were applied
  by the hosts agent this round.)

## Cluster outcomes (condensed)

- **Store/feedback/mock**: landed-patch synthesis merging; tombstone
  occupant eviction; canonical legacy lookup; split started/committed
  stamps with failure clearing; reload-on-retryable-failure; remove-
  during-add repair; not-saved permanence; version-checked token
  settling; same-snapshot flush remaining; caller-outcome answer
  exhaustion; committed-flag push loop; clobber stash drain; drawn-
  grouped deletes; carrier-first lock capture; recent-shown exclusions;
  trimmed browse; leading-dot stems; re-offered update close guard.
- **Views (A)**: press-mint clearing; generation-guarded dismiss;
  per-flight settle snapshots; retry-aware retention both directions;
  initiation-snapshot readers; reveal-scroll exemption; partner writes;
  multi-park watches with exhaustion clearing; optimistic album flip;
  span-routed current photo; submitAlbum toasts; catalog aria labels;
  single empty hint.
- **Views (B)**: conjunctive loadFailed gate; export count caps; reached-
  only rollback recounts; detached highlight clearing; local-start entry
  sources; cancel-aware handoff; linear BBCode strip; length charges;
  bool-word array normalization; tick-stamped save parks with recognition
  expiry; stash-aware delete settle; earliest-index slotting; deep
  boundary/target checks; cascade-correct order detection; first-valid
  declarations; per-monitor Next claims; drawer-open-gated onClose;
  featured-write shared pending.
- **Hosts/scheduler**: source-field photo qualification; paired
  predecessor refresh; atomic drain+mirror notes; detached/latest
  deferred discards; pause-superseded cloned draws; per-root-complete
  revision walks; partial-retry keep by target class; display-wake
  supervisor sleeps; load_failed clearing; descriptor sync; reuse
  adoption loops; connected webview audio.
- **Backend**: per-directive RUST_LOG salvage with bracket-aware
  trimming; alias-variant grouping with canonical rank; canonical-parent
  verified deletes; HEAD body suppression; retained blocked asides;
  fail-closed stale snapshots; generation-seed row skipping; marker
  removal only when gone; emit-under-lock; generation-stamped quiet
  entries; companion post-read double-pass confirm; symlink-target
  classification; atomic rollback persist; captured transitions; pending
  union/live-apply/sanitization/distinct+merge+combined caps/cross
  dedupe; error-propagating reapply/drain with peek queue and under-lock
  rechecks; tolerant export reads; quiesce slack; lock-before-spawn;
  dual-evidence occlusion; orphan adoption coherence; CORS preflight;
  missing-final parent gate; live-derived was_live; ordered cache-limit
  commits; blacklist/previous-photo error propagation; logged restores;
  liveness rechecks; is_file sweep; fail-closed tombstone recovery;
  bootstrap completion marking; incomplete-flagged walks; verbatim-prefix
  normalization; logging fallback persist guards.
- **Platform/preload**: disabled-first neutralization; source-legs-first
  drain ordering; detection-generation episode keying with drain
  baselines; presence-aware attribute/map removals; guarded sweep calls;
  validated timer handlers; exactly-64 ancestor admission; generation-
  stable zero-key dedupe; interned fallback records; always-snapshot
  pause handler; post-write broadcast deadlines; strike-only-if-current
  audio errors.
- **Renderer**: aggregate text budget with post-gate input recording;
  RIFF-guarded MP4 sniff; owned pipeline-cache lookup; atlas decode
  fallback; element-width indexed operands; segment-aware varying and
  attribute scans; repeated BOM stripping; masked main-head bounds;
  exponent-token boundaries; comment-aware statement ends; texture2D
  spellings; block-comment declaration stripping; forward-scan trailing
  comments; capped includes; capped RHS/bool/cast/statement recursions;
  int overload widths; comment-stripped paren scans; completed scalar
  builtins; nested-index localize; balanced index targets; ivec/uvec
  returns; generalized unsized aliases; multiline scalar-fn anchors;
  condition parity with range-preserving dedupe; float-string i32;
  squared-epsilon perspective; clamp64 rot_scale; per-frame posed
  attachments; duplicate-key condition unwrap; bounded plausible_header;
  pre-early-return gvar charges; directory+content hash keys; memoized
  dir hashes; streaming resync scores with certified ranges; allocation-
  free alignment matching; lookup-first model cache; grad-safe rotate
  parsing; trim-to-stable BOMs; shown-frame recording.
- **Steam/photo/we/audio**: snapshot-first migration backup with
  user_version/table checks, file-type gate, and directory healing;
  phantom-free eviction totals; fail-closed favorite rechecks with logged
  restores; capacity-bound text charges; CRC-gated seen marks; spec-valid
  SOS fixtures with component-ID validation; alpha-aware VP8L floors;
  coeff-charged oversized shortcut; stdout prompt draining + pending
  trims; stdin shutdown on closed code channel; seq-bounded template
  truncation; presence-checked implied ends; original-case attr decoding;
  PUBLIC/SYSTEM-gated DOCTYPE quotes; iframe/button p-close specs;
  spec-exact script-data escapes; special-barrier auto-close; bounded
  MDLS memo; binding-shaped unwraps; wrapped user specs; integer-string
  fallbacks; separator BOM skipping; CRC-gated embedded seen marks;
  zero-dimension LZ4 rejection; capacity-bound APP charges; scratch
  charges; restrictions-byte rejection; zero-entry codebook rejection;
  fail-closed CRC budgets; list-identity finished suppression; floor0
  book bounds.
- **Scenescript**: per-frame prevQuant with mandatory-consuming resets;
  species second-read checks with wrapper forcing; null-prototype
  builder store; spec ToPrimitive ordering.
- **Tests**: saturation distinguishers; full trust-restore payloads with
  retry replay; mockClear fetch gates; backend-seeded tray resume;
  closed-drawer Current leg; exact tray labels; held-across-boundary
  undo; successor-dismiss banner; undo rejection + store-dismiss pins;
  grant counterparts (3 surfaces); backup rejection toasts; download-
  missing completion; tab-persistent summary; backend re-login restores;
  rejection retry; cross-id same-title flights; partner readback;
  landing-driven caption reset; hotkey remount; settings-reject toast;
  presence-aware reset legs; observer-episode legs; hasAttribute fakes;
  stage observer absence; SMIL host-record condition; throwing
  remove/style/sync-play legs; toggleAlbum/cacheLimit store legs;
  scroll-container finally; export toast/flag-release legs; exact modal
  focus target; Storage-instance identity pins.

## Residuals carried (unchanged, documented)

All round-31 residuals carry, plus: cache converge retries ≤1/s on
permanent read failure; span dedup remains single-slot last-key
semantics; JPEG scratch follows vendored allocations; WE pipeline cache
persists across same-renderer reloads; iframe affine covers the iframe's
own transform only; multi-target CARGO_BUILD_TARGET first-token
semantics follow Tauri CLI; the workshopBrowserFocus modal-close timing
leg flakes under full parallel load (passes standalone); the local
`r22wip-check` stash remains as an unapplied backup (tree supersedes it);
Windows-target full-workspace compilation remains unverifiable here.
