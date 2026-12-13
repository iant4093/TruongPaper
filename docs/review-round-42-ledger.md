# Code-review round 42 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 41 (`bcf93f7`).
Process: 100 fresh read-only slice reviews, ten parallel fix agents with
disjoint ownership, main-agent integration.

## Verification (at integration)

- `cargo test --workspace --locked` — 2007 passed, 0 failed, 1 ignored
  (round 41: 1998)
- `npm test` — 1438 passed (31 files, incl. new `tests/writeQueue.test.ts`;
  round 41: 1358)
- `npm run build` — clean
- `stash@{0}` ("r22wip-check") intact/unapplied.

Clean slices (17): 6, 15, 21, 27, 28, 29, 31, 34, 35, 50, 51, 58, 60, 61,
74, 81, 82. All other slices reported findings; duplicates deduped at fix
time (e.g. preview-grace re-arm 36/37, App refreshLive 1/2, caption order
3/4/91).

## Integration work (main agent)

- `desktop_host.rs`: `upload_rgba_texture` now returns `Option` —
  None (extent/pixel mismatch) treated as a decode failure with paced
  retry instead of a panic.
- `tests/mockTauri.test.ts`: gated-command expectations split by text
  (updater-shutdown for generic commands, Steam-session for `steam_*`);
  caption-cap expectation updated to sorted-raw-key retention
  (MON-00..63) matching the backend BTreeMap merge.
- `README.md`: release-notes 60-commit cap qualification.
- `scene_schema.rs` `tolerant_list`: sole-element array entries unwrap
  (mirrors renderer raw parser; camera/objects Frankenstein fix).
- `scheduler.rs` test strengthened by integration: the round-41
  `.all()`-over-empty LAPTOP timer leg now probes the real 300 s photo
  minimum (t+301/t+302, exactly one plan) — the 60 s settings value is
  floored, so t+61 never fired.
- `scripts/bundle-depotdownloader.mjs`: JSDoc casts for the streaming
  download error path (node typecheck).

## Cluster outcomes (condensed)

- **Store/feedback/mock/App**: transition-duration f32-saturation
  mirroring; sorted-raw-key caption canonicalization (store + mock);
  migration toggle-on-before-baseline gate; single-read feedback
  snapshots (push id, toasts, captured iterator, settle snapshot);
  deep-cloned mock returns everywhere (catalog, queues, playlists,
  albums, presets, rotate/changed, tags) closing the aliasing High;
  Steam-session shutdown texts + signed-in progress parity; installer
  reset/clearMocks reinstall, tray label, convertFileSrc install;
  guarded navigator/module-eval, refreshLive normalization, timer/
  listener/focus guards; length-prefixed monitorKey; same-commit
  boundary reset suppression; method-less update rejection, falsy-error
  fallback, async callback swallow, monotonic saturation.
- **Views A**: guarded partner/span photo resolution; canonical album
  merge dedupe; downloadMissing busy recheck; canonical types in
  SteamWorkshop; hasOwn/shape/CSS-escape hardening in AllWallpapers
  (safe querySelector everywhere, flight registration survives lookup
  throws); canonical MonitorsView types, non-pinned span-group
  threshold, clone-replay existence recheck; drawn-keyed PlaybackBar
  pending + evidence equality gate + non-default group clause;
  sync-throw-safe SteamAuth attempts (synchronous start preserved);
  observer-invalidated modal cache; shared cancelling clear in preview
  finally.
- **Views B**: guarded playlist finds + remove existence recheck +
  export registry/duplicate/cap guards + settle heading fallback;
  ContextMenu preventDefault/stateBlocked/top-layer/fallback parity;
  PropertyInspector displayed-empty defaults, Unicode lookaheads,
  windowed markdown parity, non-string label fallback, streaming
  textinput cap; PlaylistEditor legacy transitions, synthetic-zero
  photos commit, canonical tile kinds; drawn-claimed SourceDetails Next
  + hasOwn/guarded/sync-safe fixes; Drawer canonical labels/diagnostics;
  useModalFocus safe dialog reads everywhere, media-aware rule
  signatures, disconnected-tracker clearing, latch-after-install.
- **Hosts**: preview grace records generation on expiry (bounded);
  generation-guarded retry forget; host-generation-validated photo
  drain; stash landing preserves target direct fields; album-title
  lock dropped across closure; forced-press aging pre-launch + tagged
  position queueing; tray CG-pick vs top-left placement split;
  media-key real-string classification; workshop watcher spawned in
  setup (token in AppState, drains into `sync_library`).
- **Backend**: quantifier output cap, `\pL` atoms, hex-content `\u{}`
  guard, quote-aware directive scan, per-start salvage, O(1) trim
  lookup, spaced quantifiers; crash-resume manifest preservation +
  byte-capped capture, done-recorded link remaps with restore,
  dangling-junction dir detection, normalized marker suffixes,
  drive-relative preservation; handle-derived Windows identity,
  savepoint playlist writes, trim-deduped playlist lists, symmetric
  trim deletes, settings-default preset fit; post-retain tombstone
  re-snapshot (×2), in-transaction live-row marker, preview pruning,
  `.avif` allowlist removal (image avif feature is encoder-only;
  decode-only split pulls unseen native dav1d — declined, documented);
  `conectix` VHD magic + `.vdi` and peer bindings; salvage-everywhere
  backup parsing, fitMode validation, uncapped favorite marking,
  pending-preset merge, skipped-source tallies; account re-reads,
  download shutdown refusal/drain; 204/object feed verdicts, timeout
  classification, unsupported-platform verdicts; guard-id retry token
  redesign, per-stage skip-mismatched reloads, legacy-spelling album
  preservation; confined fail-closed preview sweeps; canonical capped
  album titles, case-folded confinement, sanitized EXIF text; trimmed
  playlist-delete sources + fail-closed capture; verbatim-prefix path
  compare; blacklist-aware eviction totals; schema-version refusal +
  deserialize clamps + backup-temp directory healing.
- **Platform/preload**: single-read owner pid; saturating rect spans;
  live-handle attach verification; fresh enumeration completeness;
  alias-first extlang promotion; touched-only accent broadcast;
  render-size plausibility bounds; unknown-vs-empty directory
  snapshots, tri-state delivery, advance-after-reconcile watcher,
  guarded dispatch entry; rAF rollback, shadow-observer latching,
  volume-trap guard, per-leg shadow prune.
- **Renderer**: branch-resumed declarations, sliced 450 prefixes,
  comment-masked conversions/declarators, octal literals,
  stack-keyed include memo, linear texcoord tracker; plain-vector
  index widths, split-header braces, matCxR widths, scope-aware
  const subtraction, callee boundaries, param inheritance resets,
  struct-body exclusion, vector-returning fn widths; written-back
  sound/ambient/copybackground bindings (planning consumes resolved
  objects; we-formats also preserves `playbackmode_raw`); visibility-
  filtered GIF fit; wrapper-aware conditions, named-form fallback,
  sole-array camera unwrap, empty-name MissingField; checked prewarm
  charge, charged-only refunds, banked-remainder persistence,
  alive-filtered rope/tree paths, death events for culls, unordered
  follow lookup; certified non-anchored successors, memo-hit charge
  bounds, memoized peer scoring, sentinel-preserving memo clear;
  two-pass resize allocation, unknown-`_rt_` transparency, sane text
  MVP, validated texture upload; MDAT validation + name caps, f64
  bind inverse; clamped color-burn, derivative-selected shake easing,
  zero-normal tangent fallback, divide-free perspective; DOS-stem
  U+0130/U+0131 fold; effect-routed direct-draw A/B, NaN-correct
  f16 helpers, named-format smoke composites.
- **Steam/we/audio**: depth-0 foreign stack in ordinary dispatch/
  auto-close (High), in-select hr reprocessing, singleton-element
  phantom prevention; marker-preserving import crashes, no-delete
  slot fallback, unknown-type sweep recursion; availability-cache
  eviction; peek-only post-IDAT charging, phantom-growth removal;
  canonical slug dedupe in queue refill; binding-shape preservation,
  scriptproperties `value` protection, string/bool condition cross-
  forms; separator-verified mdl candidates; declared-format TGA
  decode; blending endpoints + amount honoring; snapping-free
  sampling unchanged; Vorbis multiplier/range setup gate (High),
  chained-stream ResetRequired continuation, 1 MiB MP3 sync bound,
  O(1) cache/plan indexes; script pin-credit ordering, stream-error
  surfacing, streaming cache hash, endpoint trim, probe timeouts,
  sweep liveness/age guards.
- **Scenescript**: Math.hypot, String.fromCharCode/fromCodePoint, and
  numeric TypedArray ctor/from/set/of operand-byte budgets with
  single-read materialization (Highs); FinalizationRegistry
  plain-call TypeError; String(object→Symbol) TypeError; tautological
  lone-surrogate assert replaced with the real second-frame check.
- **Tests**: uppercase album marker, caption duplicate/cap semantics,
  cache-limit landing, fingerprint rustTrim, spanSourceId stamps,
  padded playlist ids, clone isolation; non-vacuous dialog-cancel and
  restore legs, double-click same-task + trust twins, registry resets,
  finally re-logins, act hygiene; stage fault-injection (createElement/
  textContent/append/observer/getters), clock-poison, mid-loop listener
  throws, shadow throws, native-request throw; PresetBar failure/
  recheck/touched/token legs, export caps/duplicates/gates; late-load
  Next, shared-cancel cross-surface, album merge/tombstone/featured
  legs, digit-led Unicode conditions, closed-update re-offer, appVersion
  sync-throw, focus-steal gate; updatesUi found/reject/progress/focus,
  gpuPicker non-array, omnibar rejection + link parity, download
  clamps, WriteQueue drain/coalesce/sync-throw (new file); installer
  reset/clearMocks/tray-label/convertFileSrc legs, stub WebIDL parity;
  Rust test strengthening (scheduler timer, repofa reads, euid/QR/DXT
  legs, scenescript assert); CI payload size checks, genuine describe
  failure hard-fail, notes-cap disclosure.

## Residuals carried (documented, unchanged)

All round-41 residuals carry, plus: macOS tray menu can show the prior
pause label on first open after a change (tray-icon snapshots menu
before Down handler; corrected next open); AVIF wallpaper previews
show placeholders (`image` has no decode-only AVIF without pulling
native dav1d/mp4parse unseen — allowlist entry removed so failure is
explicit); Steam libraries added after launch are watched from next
launch (spawn-time root snapshot). Windows-target full-workspace
compilation remains unverifiable here.
