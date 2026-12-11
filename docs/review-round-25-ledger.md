# Code-review round 25 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 24 (`f7f1bb4`).
Process: 100 fresh read-only slice reviews (batches of 25; batch 3 was
cancelled once after all 25 agents stalled on provider rate-limit retries
and relaunched cleanly), ten parallel fix agents with disjoint ownership,
main-agent integration. Clean slices (47): 1 (bootstrap), 2 (App shell),
5 (updates), 6 (IPC types), 17 (PlaybackBar), 18 (WallpaperCard/VirtualGrid),
21 (imports UI), 22 (PlaylistEditor/PresetBar), 26 (main.rs), 27 (lib setup),
28 (state.rs), 31 (tray gate), 32 (db.rs), 33 (library cmds), 34 (core models),
35 (settings cmds), 36 (surfaces), 37 (render loop), 44 (lock/steam cmds),
45 (updater cmds), 47 (audio_bridge/controls), 48 (tray.rs), 52 (runtime cmds),
53 (gpu/secrets), 54 (photo_preview.rs), 55 (core lib), 56 (core repo/error),
57 (photo queue), 58 (photo client/limiter), 60 (photo lib/error),
61 (platform clock), 63 (macOS platform), 64 (policy/cursor),
66 (memory.rs), 67 (wpe/preload), 68 (renderer lib/diagnostics),
72 (particles), 75 (sprite/math), 84 (local sync/import),
85 (account store), 86 (we-formats decoders), 90 (build/config),
93 (feedback tests), 94 (round tests), 98 (test setup), 99 (scripts),
100 (CI/README). The other 53 slices reported findings (slice 77's single
finding duplicates slice 87's).

## Verification (at integration)

- `cargo test --workspace --locked` — 1627 passed, 0 failed, 1 ignored
  (round 24: 1616)
- `npm test` — 1051 passed (27 files; round 24: 1043)
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied; platform-crate windows-msvc check passes.
- No untracked scratch in tree. Local-only note: `stash@{0}`
  ("r22wip-check") remains unapplied and intact; tree supersedes it.

## Integration work (main agent)

- `PlaybackBar.tsx`: wired into the shared per-monitor playback-Next
  registry (`tryBeginPlaybackNext`/`endPlaybackNext`/`usePlaybackNextPending`
  from `SourceDetails.tsx`) — claim on fire, release on item-change clear,
  catch clear, and failsafe; bar disables while another surface's Next is
  in flight for the same monitor.
- `bundled_effects_gpu.rs` tint test: expectation updated to the stock
  BLENDMODE-30 multiply result ([0.502, 0, 0]) now that the bundled tint
  default is corrected.

## Cluster outcomes (condensed)

- **Store/feedback/mock**: landed-vs-rejected rollback discrimination
  (updateLanded + supersession evidence, no value-only resolve); deferred
  changed-events drop on publishedSettingsSeq; consumption stillCurrent
  with landed seq + load publishes bump it; migration reload retry/merge;
  malformed displayName dropped; toggleAlbum refreshes status; foreign-head
  confirm promotion (token-strict); settle/dismiss exhaustion force-fallbacks;
  mock span assignment retire=requested monitor, drawn-own playlist fallback,
  drawn-entry refill gate, 5 MiB export cap, tombstoned-download error progress.
- **Views (A)**: settle keys for clear-history/refill-only disables/unmounting
  buttons; cache-drag discard toasts; album error cleared on edit; sanitized
  project tags; pointerdown-only download return in SteamWorkshop; per-flight
  focus guards in AllWallpapers (recover/unmount/begin/dismiss/favorite/
  offline-retry/block-tracker/wheel-touch return); MonitorsView full span-set
  volume updates, observed-park seeding, displayed-wallpaper trust badge.
- **Views (B)**: Playlists id-keyed refocus, canonical album slug port,
  non-array section counting, export in-flight flag, padded-key duplicate
  counting, CancelledError preservation; Feedback queue promotion in both
  fallbacks, null-slot trust fallthrough, banner unknown-state handling;
  ContextMenu pointer sync + Enter-repeat guard; WorkshopBrowser last-good
  pager on error; PreviewModal origin/token-sequenced refocus; PropertyInspector
  shell-open link routing, markdownPlainText fallthrough/image parity;
  SourceDetails draft parking across unmount, pre-confirm identity capture,
  shared Next registry; DetailsDrawer focus-record re-derivation;
  useModalFocus tabbable revalidation, rank-key batch ordering, reading-flow
  order, flush below same-batch direct layers, ARIA role set, source-order;
  importLinks scheme-position detection.
- **Hosts/scheduler**: landed-stamp keying in monitors_showing/merge;
  written-matches-live pending-photo classification; retry seq retagging of
  deferred entries (slot-scoped); failed-persist requeue untagged; seed
  fallback gated to seeded-this-tick; longest-prefix layer owner resolution;
  `#p` collision loop; scoped WINDOWS guard drop before macOS reveal
  (deadlock fix).
- **Backend**: overflow-literal nulling per-field; marker sync_all;
  normalize-first prefix rewrite; `.psrc/.manifest/.config/.msc` fingerprint
  companions; show_photo on-screen guard + installed transition reporting;
  snapshot-consistent monitors_list routing; confined-cache EXIF sweep;
  playlist resurrect DB recheck; macOS deliver-immediately lock observers;
  empty-tick backoff; Windows last-decision preservation; bounded JPEG
  segment-walk EXIF (16 MiB); exact-rational caption rounding.
- **Platform/preload**: prototype-chain timeline descriptor walk; SMIL
  dedupe; attr-map wraps via pauseMedia + source children; ended reattach
  activeMedia removal; true-parent (WS_CHILD) attach/rollback/rects; wide
  MF paths (no lossy); RESOURCELOST backoff retry; hidden-HWND replacement
  adoption; UID tail-hash discriminator; accent range rejection.
- **Renderer**: u16-wrapping CFF2 region index; cached advance/kern/ascent;
  bitmap-box single-dim growth; MDLA no-anchor range memoization; invisible
  composite clear; first-atlas-only sprite fallback; colorBlendMode bound
  keys; collision-free constant encoding; shared wrapped-decl joining;
  `;`-split sampler/metadata/combo scans; in-line remainder processing
  (texcoord truncation, varying localization); spacing-flexible layout
  drop; recursion caps (64) in negate/wrap; ternary else-branch typing;
  bvec recognition; `!`-inner splats; parameter/for-init main-var scan;
  interpolation qualifiers; paren/negated builtin detection; fullwidth
  separator/DOS folding in cache paths.
- **Steam/photo/we/audio**: linear foreign-root truncation (suffix-only
  counting); any-segment HTML-above block; scope-bound auto-close; template
  foreign-stack truncation; unified cross-stack scope checks via shared
  seqs; nested-template scope markers; ZIP64 sentinel pread budget (8192);
  depot-info latch scoped to downloads; auth/allocate failure patterns;
  finite-clamped percents; GIF prescan exhaustion fails closed; preview
  thumbnail retained-peak charge; ICC/GainMap/XMP retained-chunk charges
  with total caps; GIF growth-peak charges; RIFF-before-ftyp sniff;
  scene-schema full value-unwrap; WAV fmt consumption audit (incl.
  A-law/µ-law =18), odd-LIST double-pad mirroring, all-setup-packet Vorbis
  checks, Huffman LUT charges (17 B/entry), LRU decoded-cache eviction;
  tint BLENDMODE 30 default + full fallback blending/common headers.
- **Scenescript**: safeStr + try-wrapped collect logging; frozen defensive
  `__pendingReg` copies + independent rollback snapshot clone; null-prototype
  localStorage; NaN-coercing Vec fallbacks.
- **Tests**: empty-slot park gate leg; favorites Current/disabled asserts;
  FakeAnimation internal timeline slot + no-arg animate legs; native
  NodeNS fakes; per-leg prototype seek isolation; FakeDocumentTimeline
  remap legs; toggleAttribute/NamedNodeMap fakes + reset legs; stage
  observer capture, ready-handshake timing, reduced-motion + animate-arg
  asserts; trust fingerprint swap leg + unreadable abort; shortcuts
  persistence asserts; span/volume pre-flush check; Photos-page fit drive;
  `!dialog` frame-stepping leg; qrGenerated latch leg; captured favorite id.

## Residuals carried (unchanged, documented)

All round-24 residuals carry, plus: `monitors_list` span-source capture and
monitors snapshot remain two separate host reads (eligibility/pin checks
against the snapshot keep attribution consistent); `.config` fingerprint
binding is name-based (all sibling `.config` files hashed — over-inclusion
only); macOS lock delivery verified by SDK selector audit + compile, not
runtime (headless); Windows RESOURCELOST retry and owner/parent paths
compile-checked (windows-msvc) but not runtime-exercised; tint GPU test
skips without a GPU adapter; photo-api decoder keeps payload-only ICC
charging (we-formats charges retained chunks — parity gap noted);
the local `r22wip-check` stash remains as an unapplied backup (tree
supersedes it); Windows-target full-workspace compilation remains
unverifiable here.
