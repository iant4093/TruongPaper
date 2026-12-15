# Code-review round 56 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 55 (`a035727`).
Process: 100 fresh read-only slice reviews (batches of 25, next slice
launched as each reported), ten parallel fix agents with disjoint
ownership, main-agent integration. Per user instruction this is the last
round for now: no round-57 reviews were launched after committing this.

## Verification (at integration)

- `npm test` — 2235 passed (35 files; round 55: 2187)
- cargo: truongpaper lib 757, bin 46; core 63; audio 66; photo-api 123;
  platform 93 (+ windows-msvc check clean); steam 177; we-formats 112;
  renderer 501 lib + integration suites; scenescript 190 serial —
  0 failed.
- `npm run build` — clean; `cargo fmt --all` applied; `tsc` clean;
  `node --check` on preload/playback/stage clean.
- `wallpaper_smoke` executed at integration: PASS (Apple M3 Max),
  covering the new fit-mode/LiquidGlass/keyed-cache/begin-frame/
  half-float checks.
- `stash@{0}` ("r22wip-check") intact (never touched).

Clean slices (final reports): 3, 8, 13, 19, 21, 22, 31, 32, 37, 38, 39,
41, 46, 47, 50, 51, 52, 55, 59, 60, 61, 62, 63, 66, 76, 77, 82, 83, 87,
88, 90, 100. Findings slices include 3 Highs (core backup-temp alias,
scenescript HTML-close snapshot, audio FLAC seek-back clamp) and
Mediums across store landings, views, backend, renderer, steam browse,
playback/preload, and test suites.

## Integration work (main agent)

- `commands/steam.rs` QR login: after a successful run with no reported
  account name, fall back to `sole_stored_login_account()` (spawn_blocking,
  fail-closed) instead of failing signed-out — the cross-scope remainder
  of the steam agent's crate-side work.
- `useAppStore.ts` `currentWallpaperForMonitor`: whitespace-only
  `activeWallpaperId` now reads as absent in BOTH halves (rustTrim
  parity) — the tests agent's kept blank-id twin leg. The claim
  snapshot/clearance already rustTrim-normalized; the resolved lookup
  treated `'   '` as a real id, suppressing the photo half and
  falsely releasing the Next claim.
- `tests/mockTauri.test.ts` round-51 canonical-resolver pin flipped to
  the intentional round-56 Rust parity (bare-digit and uppercase-prefix
  spellings now reject; zero-padded lowercase still resolves).
- Span index-mirror leg reworked at integration: the original
  both-entries-ORB expectation contradicts established scene-only span
  routing for web items (existing twin). The leg now uses a 4-item
  playlist where the secondary's stale index (1) genuinely differs from
  the mirrored index (0), and asserts the healed next from the secondary
  lands ORB on the secondary only. A probe confirmed the pre-rework
  scenario emptied the delete's via-playlist set (no advance/mirror ran).
- Smoke additions from the renderer agent were executed at integration
  (PASS) rather than left compile-only.

## Cluster outcomes (condensed)

- **Store/mock/App**: boot-error textContent fallback; hostile-iterator
  fallthrough in showing-current scans; slash-to-focus drawer guard;
  drawer revive re-attempts on heading mount; guarded delete scrub,
  recovery, applyPreset, changed-landing and optimistic-write copies;
  playlist snapshot publishing; guarded download-progress payload;
  updates post-notify revalidation, replay recheck, closed-re-offer
  revalidation, close-window dedupe; importLinks decoded-segment
  album exemption; mock canonical resolver exact Rust parity, dead-invoke
  ''-label parity, mockIPC registry readback; TrayApp own-property
  loadFailure + guarded pending-switch map ops.
- **Views A**: guarded caption patches with sanitized overrides,
  completeSavedAlbum snapshot merge, non-array albums soft-fail,
  useHere guarded verification, clearCache NaN-abort parity; hotkey
  input typeof guards, guarded usableList; SteamWorkshop outer array
  guards, loadFailed truthiness, verified focus recovery;
  AllWallpapers cancel-guard, proof-before-read ordering, fallback
  pairing, guarded select, boolean-exact favorites, snapshot previews;
  PlaybackBar conclusive-array clearance, guarded unlisten, busy
  causes, normalized gate keys; WallpaperCard/VirtualGrid guarded DOM
  reads/focus/blurs/cancelling loop/full Apply predicate;
  WorkshopBrowser/PreviewModal guarded activeElement everywhere,
  guarded rAF settles, PageJump total guard, full episode reset.
- **Views B**: f32-RTN duration clamp, post-rewrite item cap,
  terminated-key rollback quiescence, installed-spelling restore
  invokes; Feedback NaN-identity slot evictions; ContextMenu shared
  fieldset-disabled helper, CE build-host editability, contenteditable
  opener walk; PropertyInspector null-fallback safeNumber, f32::MAX
  combo band, single snapshot for picker+conditions; SourceDetails
  had-focus preserve + guarded subscription; useModalFocus full
  sibling signature on cache hits.
- **Hosts**: lib watcher burst retry instead of drop + source-scanned
  EVENT registry test; desktop_host heap trims on all no-previous-scene
  discard paths incl. reaper post-drop; controls post-await currency
  recheck + pending_reset derivation tests; lock_screen bounded
  capture_source retry; host transition_secs_direct provenance tests.
- **Backend**: main.rs in_comment in unbalanced check; data_dir
  all-separator prefix rewrite + byte-preserving canonical rebuild;
  core lib temp-stale failure aborts copy, distinct rechecks before
  every tmp removal, tmp identity revalidation before rename; monitor
  fallback-skip suppresses false restored emit (DB rollback runs),
  playlist snapshot re-verified at persist, core-assets fallback gated
  on bootstrapped (+ best-effort bootstrap trigger); backup survivor
  blurhash + claim-after-store pins; library fail-closed aside evidence
  + leading-.. preservation; steam fail-closed restore-block, preview
  cancel race, guest tempdir creation claim, login cancel watermark;
  photo single-snapshot status, clear-cache recheck under lock,
  blacklist-guarded restore UPDATEs; playlist unconditional claim-check,
  drain errors surfaced, live fallback on rewrite; scene_runtime
  full name/id reservation + literal-#p retry guard; photo_caption
  memoized ExifIFD probes with offset cap. Slice-97 Rust legs landed
  across backend/hosts.
- **Platform/playback**: preload watcher-replay splice sequence guard,
  setPaused post-record recheck with in-flight records, post-clear
  adoption rechecks; playback stamp-checked animation/thaw removals,
  suspended-pending AudioContext tracking in the pause sweep, SMIL
  stamp-checked deletes, zero-rate preservation, guarded catch attach.
- **Renderer**: preprocessor directive-line stripping in declared
  scans, branch-activity-aware uniform collection, bare-name #if
  tri-state, bool-matrix std140 packing, generalized linked-varying
  widening; compat alias threading through vector-statement conversion,
  unsized-alias rewrite, alias for-loop bounds, alias #undef,
  matrix-bool cancellation; scene_graph camera-raw perspective
  resolution + gated sole-objects flatten; scene_assets/camera gated
  sole flattens + sane_scale parity; particles bounded vec3/bounds
  parsing + post-operator death recheck; text fingerprint
  head/middle/tail reserves; compositor retryable direct_base_pending,
  targets_retried re-set, cycle-safe ancestor memo; sprite
  clamped/antiparallel degenerate collapse; video checked row bytes;
  smoke fit modes, LiquidGlass draw, keyed cache variants, bounded
  tint assert, begin_frame depth lifecycle, half-float FBO draws.
- **Steam/photo/we/audio**: audio FLAC gate covers seek-back-clamped
  fragments (conservative), WASAPI Start() fall-through + stale-flag
  clear, decoded_sound negative cache, all-ones WAVE mask accepted;
  browse cross-stack select pops both stacks, form_pointer select
  gate, template colgroup/form handling; sidecar prefixed-progress
  buffering + email buffer-end colon; core-assets marker
  symlink_metadata check; QR crate-side sole-account helpers;
  decoder zTXt invalid-method charge; queue orientation-mismatch
  keeps young sole copies; binary UnfilteringBuffer + zTXt twins;
  scene_schema shared sole-flatten gate across effects/binds/lists +
  sole-value-map root rule; scripts multiline inline-table inheritance.
- **Scenescript**: `__isHtmlClose50` restores the pre-terminator
  snapshot on quote/backtick, `*/`, and BOF exits (not only `//`/`<!--`);
  payload `// don't /*x` + `let a=b/*r*/-->0,c0…` now caps in
  eval/Function. Serial suite 190 passing.
- **Tests/CI**: +48 npm tests (2235) incl. new `tests/trayStudio.test.tsx`.
  Slice-91/92/93/94/95/96 legs landed (loadFailed asserts, landed-epoch
  witnesses, flush twins, resolver matrices, identity hygiene, replay
  asserts, supersession legs, fieldset/CE variants, Tray Studio,
  landed-suppression true sides, sync-throw gpuPicker, scheduledSince
  fallback). Slice-98 harness: symbol wf-cf frozen backing for all
  shape changes, receiver-child defineProperty returns false.
  Kept legs resolved at integration (above). CI/README verified clean.

## Residuals carried

Windows full-workspace compile unverifiable here (per-crate
windows-msvc checks used); GUI runtime audit-only; scenescript
round35 parallel-load flake (serial passes); particles boids/path
operators unimplemented (documented since R49); main.rs braced
\p{two-letter} categories stay verbatim (upstream tokenizer
limitation, documented R52); WASAPI Start() fall-through is
Windows-only code not runtime-verified on this macOS host (helper
unit-tested); FLAC seek-back gate is intentionally conservative (a
valid stream with a <16-byte fragment after maximal packets may be
refused rather than risk the panic); renderer compositor retry fixes
are logic-verified only (no CPU harness for resize/rebind; GPU suites
and smoke pass); all round-55 documented residuals carry forward.
