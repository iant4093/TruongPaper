# Code-review round 52 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 51 (`a45439f`).
Process: 100 fresh read-only slice reviews, ten parallel fix agents with
disjoint ownership, main-agent integration.

## Verification (at integration)

- cargo per-crate: truongpaper lib 702 + bin 46, core 61, audio 62,
  platform 90, steam 163, we-formats 105, photo-api 115, scenescript
  185 (serial), renderer lib 457 (+ all integration suites agent-
  verified) — 0 failed.
- `npm test` — 2016 passed (33 files; round 51: 1953)
- `npm run build` — clean; `cargo fmt --all` applied
- `stash@{0}` ("r22wip-check") intact; no untracked scratch.

Clean slices: 1, 7, 8, 10, 18, 27, 28, 31, 33, 38? (1 Low — not clean),
40, 41, 48, 49, 51, 52, 53? (1 Medium — no), 55, 58? (findings — no),
60, 61, 62, 66, 74, 75, 76, 77? (2 Low — no), 81, 82, 84, 85, 88, 90,
100. Final clean list: 1, 7, 8, 10, 18, 27, 28, 31, 33, 40, 41, 48, 49,
51, 52, 55, 60, 61, 62, 66, 74, 75, 76, 81, 82, 84, 85, 88, 90, 100.

## Integration work (main agent)

- `useAppStore.ts` `downloadWorkshopItem`: remembered download source
  now also resolves through the exact `?id=` parameter (bare-id memory
  replays on URL-form retries and vice versa), closing the tests
  agent's kept prod-owned leg.

## Cluster outcomes (condensed)

- **Store/mock/App**: drawer latch only opens on inspectable
  selection after a throwing select; same-tab drawer navigation no
  longer arms heading focus; delete scrub tolerates hostile playlist
  items; TrayApp Promise-normalized init/run/retry/focus/escape
  paths (no stuck latches); updates captures method refs once and
  re-gates install after shutdown; format queue/entry guards;
  importLinks decode-then-strip guard segments.
- **Views A**: partial-restore decided from fresh slice flags vs
  pre-import snapshot; PhotosApi span evidence requires a routed
  source (null span source never marks a secondary as spanning),
  guarded catalog/queue/photo/scheme/name/displayName reads, Next
  snapshot id parity; SteamWorkshop guarded prev-ids effect,
  sanitized apply, strict audio filter, guarded opener; 
  AllWallpapers sanitized download snapshots in effects, hostile-
  playlist skipping, rendering-state empty gate, any-generation
  retry suppression, guarded focus helpers and first-render
  derivations; MonitorsView guarded pinned type reads, trust-gate
  plain snapshots, full geometry spelling preservation;
  PlaybackBar guarded changed payload; SteamAuth unconditional
  verifying park, heading-landed arming, rectangular QR matrices;
  Workshop acked-cancel mark clearing, deduped-snapshot tile ids.
- **Views B**: PlaylistsView stored-spelling queue ops, Key-mirrored
  non-numeric canonical values, guarded mode snapshot, seq export
  counts; PlaylistEditor explicit-zero commits + capture-phase
  Save-button text commit; SourceDetails/Drawer snapshot-only
  playlistId everywhere (remove/effects/cleanups/playingHere),
  selector-matched id fallback; LocalImport blur clears trigger
  press, generation-tokened drag-off arms; PropertyInspector
  index-loop combo options, wallpaper-switch shortcut disarm;
  ContextMenu inert rechecks, guarded Next timer with claim
  release, guarded layout reads, contentEditable editing support,
  guarded build/opener reads, null snap sentinel; Feedback
  single-read birth keys, birth-keyed host keys/dismissals/banner
  dismissals; focus inside-helper unification (tracker/scope/
  rescue/restore) with per-event tabbableIn caching and multi-
  IDREF tree-root resolution.
- **Hosts**: previous scene kept rendering through GPU stage on
  supersede (swap only after post-stage recheck); property dedupe
  by applied (key,value) pairs with drain-before-snapshot;
  blocked-after-GPU diagnostics cleared; host photo-defaults
  refresh landed-deferred entries on span-source currency with
  fixpoint pairing; scheduler multi-monitor-only global supersede,
  origin seqs on untagged entries, deferred-mark recomputation.
- **Backend**: main.rs \p general-category brace-free mapping,
  span-bracket reset/preservation, enclosing-verbose # judging,
  fields-frame '=' gating; data_dir rooted/drive-relative physical
  appends, lossless non-UTF8 marker, HashSet dedup + capture
  budget; db preset key ranking; monitor counted pending guards,
  spawn-after-persist-check, large companion extension/magic
  additions; backup favorites claim ordering, canonical charge
  lookup, trimmed playlist readiness, per-preset salvage, single-
  scan preset resolution, absent-service source queueing (+97
  snapshot-dir/O_EXCL negatives); library union lock acquisition
  with re-peek loop (deadlock fix), corrective-pass generation
  rechecks, positive-evidence swapped_in, canonical aside dir,
  mixed-separator UNC, unified Windows identity; steam recovery
  marker exclusion, first-own-tempdir guest claims, propagated
  marker renames; photo routed-entry pin check, claimed-only
  cache restore with under-lock reprobe, pre-save snapshot,
  cover/blurhash pairing; caption continue-past-empty APP1 +
  usable-entry IFD latch + control-stripped titles; protocol
  work-budgeted decode-to-stable; updater terminal first-
  manifest semantics, Accept header, grace-exit fallback launch,
  CFBundleExecutable resolution; core LAST-COLLATE wins, quote-
  attached collations/identifiers; scene_runtime scene-order
  group keys. Slice-97 legs landed across backend files.
- **Platform/playback**: factory-failure warning; own-process
  foreign-thread title reads skipped (no timed stack-buffer risk);
  preload recorded-fn file delivery, post-copy called recheck,
  stale snapshot token guard; playback guarded mediaFromEvent,
  AudioNode connect/disconnect fallthroughs, NS clear-after-native,
  finite SMIL times, split ended/paused reads.
- **Renderer**: sampler terminated+wrapped hoisting, qualifier-
  then-layout wrapped starters, grouped scope-ambiguous names,
  static const joins, comment-led widening, resumed-head spacing,
  nested-cast integer typing; compat struct array dims, decl-only
  paren-tail arms, full bool index operators, widest-operand width,
  split-header struct returns, first-header wins, struct-aware
  bool names; scene_graph placeholder-gated sole-entry unwrap,
  name-present bound refusal, sole-array user specs; scene_assets
  cross-candidate combos, empty-gated condition candidates,
  placeholder-gated root/entry/camera unwraps; compositor group
  tint applied once + passthrough tint check, safe object lookups,
  texture extent validation; particles scalar ring bool, string
  remap lanes, saturating index/flag reads; text per-face gvar
  memoization + dir-work charge, deduped fallback face mapping;
  shake friction unswap + continuous signed easing; smoke finite
  refract asserts, production compositor/overlay/video-upload/
  reload draws.
- **Steam/photo/we/audio**: browse template form-pointer threading,
  caption table scope, doctype junk force-quirks, after-head
  frameset latch, </br> body insertion, initial-mode skipping,
  template p-breakout foreign guard; local_import colon/ADS and
  unicode-digit dest rejection, temp-first rollback order; mdl
  correct 26-entry attribute table, v21 blob length word; schema
  presence-based bindings, sole-array scalar/entry unwraps,
  reserved-spelling normalization; decoder GIF doubling-capacity
  charges, SOF-aware scan caps, DC symbol validation; queue
  cache-dims refresh on adopt path (+97 parity legs); audio
  per-serial packet floors, EOF-extended MP3 header search with
  tail charge; scripts help clusters, quote-preserving TOML keys,
  depth-aware inheritance probe, fire-lick wrap, streaming
  verifier caps.
- **Scenescript**: lone-CR ASI pop, refined continuation exclusions
  (!/~/prefix++/digit-dot), comment-branch ASI pops, template-
  substitution decl frames, CRLF string continuations (scanner +
  prescan skip). Regression test added.
- **Tests/CI**: ~+60 npm tests (2016); one kept leg (bare→URL
  download-source alias) fixed at integration above. CI verified
  clean. Rust legs landed with prod agents.

## Residuals carried

Windows full-workspace compile unverifiable here (per-crate
windows-msvc checks used); GUI runtime audit-only; scenescript
round35 parallel-load flake (serial passes); particles boids/path
operators unimplemented (documented since R49); main.rs braced
\p{Script} names without brace-free equivalents remain verbatim
(upstream field parse limitation); all round-51 documented
residuals carry forward.
