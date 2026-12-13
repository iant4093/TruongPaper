# Code-review round 33 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 32 (`9c0ca40`).
Process: 100 fresh read-only slice reviews (batches of 25), ten parallel
fix agents with disjoint ownership, main-agent integration. Clean slices
(55): 1 (bootstrap), 2 (App shell), 5 (updates), 6 (IPC types),
10 (SettingsView), 15 (Feedback UI), 17 (PlaybackBar), 18 (WallpaperCard/
VirtualGrid), 19 (SteamAuthModal), 21 (imports UI), 22 (PlaylistEditor/
PresetBar), 24 (SourceDetails/DetailsDrawer), 27 (lib setup),
28 (state.rs), 29 (app models), 31 (tray gate), 32 (db.rs),
34 (core models), 35 (settings cmds), 36 (surfaces), 45 (updater cmds),
46 (power/pause), 47 (audio_bridge/controls), 48 (tray.rs),
49 (accent/caption), 50 (scene/preview), 52 (runtime cmds),
53 (gpu/secrets), 54 (photo_preview.rs), 56 (core repo/error),
57 (photo queue), 58 (photo client/limiter), 60 (photo lib/error),
61 (platform clock), 62 (Windows platform), 63 (macOS platform),
64 (policy/cursor), 65 (app/discovery), 66 (memory.rs), 68 (renderer
lib/diagnostics), 69 (scene render), 72 (particles), 75 (sprite/math),
77 (timeline/json), 80 (steam sidecar), 81 (guest download),
83 (workshop id), 84 (local sync/import), 85 (account store),
86 (we-formats decoders), 88 (formats binary), 90 (build/config),
92 (views tests), 93 (feedback tests), 98 (test setup), 99 (scripts),
100 (CI/README). The other 45 slices reported findings.

## Verification (at integration)

- `cargo test --workspace --locked` — 1764 passed, 0 failed, 1 ignored
  (round 32: 1730)
- `npm test` — 1168 passed (28 files; round 32: 1149)
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied; platform windows-msvc check passes.
- No untracked scratch in tree. Local-only note: `stash@{0}`
  ("r22wip-check") remains unapplied and intact; tree supersedes it.

## Integration work (main agent)

- `lib.rs`: startup migration now uses `choose_and_migrate_checked`
  (unreadable marker fails startup loudly instead of launching with
  stranded paths).
- `tests/store.test.ts`: `PhotoStatus` fixture gains
  `offline`/`showingCachedOnly` and a literal `filterMode` so the
  typecheck passes against the current IPC type.

## Cluster outcomes (condensed)

- **Store/feedback/mock**: synthesis no longer advances confirmed seq;
  landed-patch pruning on confirm; cache-mirror seq guards with converge;
  migration permanent-skip separation (started vs committed stamps) with
  toggle-off/remove-during-add repair and not-saved permanence; push/
  dismiss post-merge verification with replace-mode fallback; mock span
  loaded-per-display, none/empty loaded suppression, midnight download
  reset, gate-after-serde ordering, single-read captions; span clobber
  stash; pinned guards before rewrites with advance-path Ok; grouped
  blacklist carriers.
- **Views (A)**: span-gated current-photo fallback; optimistic album
  flip with rollback; submitAlbum global toast; catalog aria labels;
  single empty hint; dismiss generation guards; reveal-scroll exemptions;
  ground-truthed initiation captures; per-block retry snapshots;
  module-level clone/picker/trust registries; per-partner volume writes.
- **Views (B)**: conjunctive loadFailed gate; export caps (counts, items,
  properties, budget); reached-keys rollback recounts; slice-named soft
  alerts without draft suppression; password verify-first; inert guards;
  maxLength paste truncation; own-scroll dismissal exemptions; repeat-
  extended swallower; start-record external sources; cancel-aware handoff
  focus; linear memoized BBCode strip; length-charged member scans;
  numeric memoization; bool-word array normalization; dialog-error
  channel; shortcut disarm on pointer/blur; image CSS; per-monitor Next
  claim maps; stash-aware dirtiness; tick-stamped save parks with
  recognition expiry; open-gated delete onClose; shared featured-write
  pending registry; earliest-index slotting; deep-target focus tracking;
  composed boundary checks; cascade-correct order detection; first-valid
  declarations; initial -1 focus acceptance; mutation-gated iframe scans;
  all-trigger popover gathering; root-wide id fallback.
- **Hosts/scheduler**: per-root-complete revision walks; paired
  predecessor refresh; connected-filtered webview audio; atomic
  drain+mirror manual notes; unshown_show wake re-emission; current-group
  manual generation rechecks; target-class partial-retry keep; display-
  wake supervisor with cache invalidation; load_failed clearing;
  descriptor sync.
- **Backend**: per-directive RUST_LOG salvage with bracket-aware parsing
  and padding rules; unreadable-marker propagation to startup; alias-
  variant grouping with canonical rank; canonical-parent verified
  deletes; HEAD-safe early responses; retained blocked asides; marker
  exclusions; fail-closed stale snapshots; both-copy discard on refused
  delete; emit-under-lock; generation-stamped quiet entries with deferred
  scoped clears; post-read companion confirm pass; symlink-target
  classification; `.pyw`/TS families + Wasm/Lua magic; atomic rollback
  persist; captured transitions; pending union/live-apply/sanitization/
  caps/dedupe; error-propagating reapply and peek-queue drain with
  under-lock rechecks; tolerant export reads; quiesce slack; lock-before-
  spawn relaunch; dual-evidence occlusion; orphan adoption coherence;
  CORS preflight; playlist-edit recheck incl. mode; is_file resume;
  pending-id forward recheck; see-through photo error propagation and
  logged restores; liveness rechecks; missing-root confined deletes;
  ordered cache-limit commits; fail-closed tombstone recovery; bootstrap
  spawn-blocking + completion marking; incomplete-flagged walks;
  Notify permit drain; signature flip-back clearing.
- **Platform/preload**: source-legs-first observer ordering; detection-
  generation episode keying with play-time fingerprints; presence-aware
  attribute/node/map removals; guarded sweep calls; validated timer
  handlers; exactly-64 ancestor admission; generation-stable zero-key
  dedupe; interned fallback records; always-snapshot pause handler;
  post-write broadcast deadlines; strike-only-if-current audio errors;
  sheet-disabled neutralization with independent setter guards; latch-
  after-success ready/reveal signals.
- **Renderer**: interpolation qualifier preservation; segment-aware
  declaration/attribute scans; comment-aware modulo; exponent token
  boundaries; int overload widths; comment-stripped paren scans;
  completed scalar builtins; nested-index localize; balanced index
  closes; recursive-descent caps (for-loops, casts, bool chains,
  statements); struct-field swizzle resolution; call-context ctor arg
  conversion; brace-initializer elements; struct/array truncation;
  scalar-from-call postfix splats; ivec/uvec returns; generalized
  unsized aliases; multiline scalar-fn anchors; condition parity with
  range-preserving dedupe and float-string i32; squared-epsilon
  perspective; clamp64 rot_scale; per-frame posed attachments with skin
  keyed by (rig,parent) and degenerate-bind fallback; duplicate-key
  condition unwrap; bounded plausible_header; pre-early-return gvar
  charges; directory+gvar hash keys with memoized dir hashes; certified
  resync ranges with streaming scores; allocation-free alignment;
  lookup-first model cache; grad-safe rotate with documented 3D residual;
  content-box affine iframe descent; trim-to-stable BOMs; shown-frame
  recording.
- **Steam/photo/we/audio**: snapshot-first migration backup with
  quick_check, user_version/table validation, file-type gate, and
  directory healing; phantom-free eviction totals; fail-closed favorite
  rechecks with logged restores; is_file healing; capacity-bound text
  charges; CRC-gated seen marks (both crates); alpha-aware VP8L floors;
  coeff-charged oversized shortcut; SOS ID validation; stdout prompt
  draining + pending trims + stdin shutdown; seq-bounded template
  truncation; presence-checked implied ends; original-case attr decoding;
  spec-exact script-data escapes (verified against WHATWG text);
  PUBLIC/SYSTEM-gated DOCTYPE quotes; iframe/button p-close specs;
  special-barrier auto-close; body/html/head pop-through exclusions;
  table-part start suppression; BOM/NUL frameset-ok semantics; PI
  first-`>` termination; CDATA frameset-ok; after-system quote handling;
  in-cell end tags; exact-decimal metadata gates with float fail-closed;
  validity-first aside selection incl. tmp slots; parent-canonical
  sibling eviction; pkg length recheck; non-empty index requirement;
  binding-shaped unwraps; wrapped user specs; integer-string fallbacks;
  separator BOM skipping; ncomp validation; iCCP error allowance;
  scratch charges; capacity-bound APP entries; zero-dim LZ4 rejection;
  restrictions-byte rejection; zero-entry codebook rejection; fail-closed
  CRC budgets; list-identity finished suppression; floor0 book bounds;
  ordered-length tracking; full mappings walk; floor1 duplicate/range
  validation; seektable monotonicity; ADPCM u16-fit guard; correct MP2
  coefficients.
- **Scenescript**: mandatory-consuming adjacency resets with per-frame
  tracking; species second-read pinning; null-prototype builder store;
  spec ToPrimitive order; total-capture octal resolution; u-mode class
  surrogate pairs; length-capped intrinsic Array wrappers; deferred
  registration rollback commit; transferToFixedLength attribution.
- **Tests**: differentiated adjustment fixtures; full trust-restore
  payloads with retry replay; mockClear fetch gates; backend-seeded tray
  resume; closed-drawer Current leg; exact tray labels; held-across-
  boundary undo; successor-dismiss banner; undo rejection + store-dismiss
  pins; grant counterparts (3 surfaces); backup rejection toasts;
  download-missing completion; tab-persistent summary; backend re-login
  restores; rejection retry; cross-id same-title flights; partner
  readback; landing-driven caption reset; hotkey remount; settings-reject
  toast; presence-aware reset legs; observer-episode legs; hasAttribute
  fakes; stage observer absence; SMIL host-record condition; throwing
  remove/style/sync-play legs; toggleAlbum/cacheLimit store legs;
  scroll-container finally; export toast/flag-release legs; exact modal
  focus target; Storage-instance identity pins; signal-ready throw legs;
  stale-budget spare leg; NodeNS/map absent legs; drain-ordering leg;
  query-throw sweep legs; span-photo fallback + playlist onPhotos legs;
  submitAlbum toast leg; catalog aria leg; migration race legs;
  DownloadsList guard-order leg; external source-tracking leg.

## Residuals carried (unchanged, documented)

All round-32 residuals carry, plus: cache converge retries ≤1/s on
permanent read failure; span dedup remains single-slot last-key
semantics; JPEG scratch follows vendored allocations; WE pipeline cache
persists across same-renderer reloads; iframe affine covers the iframe's
own transform only (3D rotate residual documented in code); attachment
posing has no end-to-end puppet fixture (unit-tested math); workshop
puppet skin cache keyed by (rig,parent); the local `r22wip-check` stash
remains as an unapplied backup (tree supersedes it); Windows-target
full-workspace compilation remains unverifiable here.
