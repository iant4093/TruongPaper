# Code-review round 26 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 25 (`e2998be`).
Process: 100 fresh read-only slice reviews (batches of 25), ten parallel
fix agents with disjoint ownership, main-agent integration. Clean slices
(45): 1 (bootstrap), 2 (App shell), 5 (updates), 6 (IPC types),
10 (SettingsView), 18 (WallpaperCard/VirtualGrid), 21 (imports UI),
26 (main.rs), 28 (state.rs), 31 (tray gate), 32 (db.rs), 34 (core models),
35 (settings cmds), 36 (surfaces), 39 (scheduler), 41 (monitor rest),
44 (lock/steam cmds), 45 (updater cmds), 47 (audio_bridge/controls),
48 (tray.rs), 50 (scene/preview), 52 (runtime cmds), 53 (gpu/secrets),
54 (photo_preview.rs), 55 (core lib), 56 (core repo/error),
57 (photo queue), 58 (photo client/limiter), 60 (photo lib/error),
61 (platform clock), 63 (macOS platform), 64 (policy/cursor),
66 (memory.rs), 67 (wpe/preload), 73 (graph/camera), 75 (sprite/math),
81 (guest download), 83 (workshop id), 84 (local sync/import),
86 (we-formats decoders), 87 (scene schema), 90 (build/config),
93 (feedback tests), 94 (round tests), 100 (CI/README). The other 55
slices reported findings.

## Verification (at integration)

- `cargo test --workspace --locked` — 1632 passed, 0 failed, 1 ignored
  (round 25: 1627)
- `npm test` — 1061 passed (27 files; round 25: 1051)
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied; platform-crate windows-msvc check passes.
- No untracked scratch in tree. Local-only note: `stash@{0}`
  ("r22wip-check") remains unapplied and intact; tree supersedes it.

## Integration work (main agent)

- `scene_schema.rs`: unpaired-surrogate sanitization added to the typed
  salvage probe (`sanitize_unpaired_surrogates` on the clamped text,
  mirroring the renderer lenient parser) — the renderer agent's fix could
  not cross its ownership boundary.
- `desktop_host.rs`: `accent::topology_changed(app)` called in the render
  loop's topology pass beside `span_source_changed`, closing the backend
  agent's noted residual (pure primary redesignation).
- `tests/contextMenu.test.tsx`: two pins updated to the new mouse-open
  focus behavior (opener retains focus; list is focused only for
  keyboard-invoked opens).

## Cluster outcomes (condensed)

- **Store/feedback/mock**: external-overwrite rollback evidence; replay
  existence recheck; setCacheLimit local mirror + landed bump; migration
  merge respecting in-flight mutations; empty-on-throw array snapshots;
  mock caption-key IgnoredAny parity, playlist transition emits, terminal
  download-cancel progress.
- **Views (A)**: optimistic Featured-only; deduped albums error; settle-key
  clearing on all cancel paths; New-photos settle record; clear-cache
  amount re-read; pointerdown-card preference in SteamWorkshop; SVGElement
  card detection; pointerdown-only download return; observed-park seqs.
- **Views (B)**: getAttribute refocus; export settle focus; dropped-slug
  disclosure; first-real-failure toast; editor stash lifted into the
  SourceDetails park (with draft base compare/consume + mid-save park
  update); playlist-scoped limit hint; memoized id set; drawer Next claim
  held to item-change + failsafe; Feedback unknown-state fallbacks,
  isolated resolve read, pruned shownIds; ContextMenu repeat swallower,
  no-focus-on-mouse-open, shared-claim Next disable, opener anchoring;
  PlaybackBar shared-pending in all guards; SteamAuthModal tab-change-only
  error clear; PreviewModal origin clearing + installed-landing focus;
  WorkshopBrowser pagerTotalPages clamp + query-keyed lastGoodPager;
  PropertyInspector length-scaled step charges, strong-close parity,
  modified/middle-click handling; useModalFocus per-group flat positions,
  tree-positioned flush, inherited reading-order, slot-stop exclusion,
  focusable-restore acceptance, isolated fallback try.
- **Hosts/desktop_host**: landed-stamp live matching, audio grouping,
  connected checks in route/audio demand, photo-snapshot gating in
  clobbered refresh, standing-nonphoto guard in photo defaults; span-size
  + cap sync keys; video dispatch-failure retry tracking; frame recycling.
- **Backend**: threaded startup dialog (no main-thread park); warn-level
  autostart divergence; serde_json-oracle overflow scan; streaming
  identity compare; platform-gated marker case fold; preview-grant fast
  path; Unicode-folded companion names + `.sct/.wsc` + deps/runtimeconfig
  suffixes + post-exclusion cap; confined deletions at all three photo
  sites; installed-transition emits; blacklist changed event; bounded
  empty-display retry (8); quiet-filter clearing on album add/remove;
  span-shadowed skips in playlist delete + backup refresh; fail-closed
  pass-2 sources; pref-aware smart-pause replay; 0xFF-fill EXIF walk;
  primary-identity accent re-drive.
- **Platform/preload**: generation/budget-guarded async resets;
  activeMedia drop on pause; page-clock IdleDeadline (wrapped native +
  stamped fallback); wrapper-identity unwrap guard; SMIL record retained
  on throw; null-root reveal throws pre-latch; cover removed only after
  fallible reveal steps; RESOURCELOST applied_rate reset; OS-support trim.
- **Renderer**: diagnostics shrink-to-fit; live-size FBO re-bake;
  recursive invisible-group clearing; sorted re-parented members; EXIF
  orientation in compositor loads; mid-line uniform joining; postfix-aware
  texcoord width; comment-stripped attribute joining; joined const-int
  collection; comment-aware newline padding; int-vector-ctor `%`
  retention; interpolation qualifiers in width/decl scans; no truncation
  before `[`; compound assign ops; ternary boundary contexts; member-safe
  renaming; precision-stripped for-init; declarator-aware paren scan;
  prewarm burst skip/drain; BTreeMap resync memoization; shared glyph
  cache for kern; U+3002/FF61 DOS fold; surrogate-sanitized salvage
  (renderer side), depth 127, duplicate-frame last-wins, Option frozen
  TimeOfDay.
- **Steam/photo/we/audio**: indexed segment rposition; scope guards on
  foreign specific/heading/dd-dt truncations; filelist-load failure
  pattern; full manifest-only depot-info scoping; case-insensitive arg
  tokens; three new case folds; TGA 3-byte colour-map charge;
  colour-type-aware JPEG inspect precheck; capacity-bound iTXt charge;
  four added fallback headers; vhs smoothstep defined-form; filmgrain
  pow epsilon guard; Vorbis dimensions==0 all lookups + residue index
  validation; bounded FLAC frame/subframe walker; multiplicands+builder
  charges; pre-probe metadata-length gate; Layer I/II MP3 bounds; Ogg
  packet-floor charge.
- **Scenescript**: lookbehind-aware catastrophic checker; Jan+Jul Date
  shim probing.
- **Tests**: settled-during-flight import leg; flag-gate isolation;
  unlisten count pins; Studio Pause DISPLAY-2 pin; drawer fit/rotation/
  orientation backend pins; type-chip driving; source-map legs + fake
  children/queries; detached getAnimations/SMIL legs; sweep-only map
  legs; native fake setters; stage conceal/tag/CSS/null-callback/latch
  legs; order-independent uiFeatures legs + enabled waits + backend
  persistence pins; steamcommunity query case; lastGoodPager error leg;
  sanitizer field/caption-cap/no-event/non-string-trust pins;
  testTimeout 15000; sessionStorage comment correction.

## Residuals carried (unchanged, documented)

All round-25 residuals carry, plus: `monitors://changed` fires on geometry
changes only — pure in-place primary redesignation is now also covered by
the desktop_host topology-pass call, but a redesignation with no render
loop iteration pending relies on the next tick; `startup_fail` dialog
thread joins the setup thread (panic/spawn-failure falls back to exit);
photo-cache confinement treats a missing final file as unconfined
(row restored, retried next launch — same posture as the EXIF sweep);
`monitors_list` span-source capture remains a separate host read;
mock download terminal progress mirrors Rust's outer-handler emit shape
(the mock's scheduled-steps model has no command rejection to mirror);
FLAC frame walker mirrors symphonia Rice consumption for header
validation (residual divergence possible on exotic encodings — fail-closed
on detected violations only); the local `r22wip-check` stash remains as an
unapplied backup (tree supersedes it); Windows-target full-workspace
compilation remains unverifiable here.
