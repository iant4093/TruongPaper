# Code-review round 16 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 15 (`2527f4d`
plus the scratch-file cleanup commit `e545d10` was its base — round 15 fixes
landed in `2527f4d`).
Process: 100 fresh read-only slice reviews (batches of 25), nine parallel fix
agents with disjoint file ownership, then main-agent integration. Clean
slices (26): 5 (updates), 6 (IPC types), 19 (SteamAuthModal),
31 (lib tray gate), 32 (db.rs), 34 (models.rs — clean fifteen rounds),
36 (desktop surfaces), 45 (updater), 48 (tray.rs), 53 (gpu_select/secrets),
54 (photo_preview.rs), 57 (photo queue), 59 (photo decoder),
61 (platform clock), 62 (windows desktop/video), 64 (policy/cursor),
66 (memory.rs), 77 (timeline/json), 78 (video/web/math),
80 (steam sidecar), 83 (steam id parity), 85 (account store),
87 (scene schema), 88 (formats binary), 90 (build config), 100 (CI/README).
The other 74 slices reported findings, including Highs in feedback
settlement, modal-focus scope flattening, guest-download budget sentinels,
puppet scoring, text glyph expansion, shader passes, and trust-adjacent
store paths.

## Verification (at integration)

- `cargo test --workspace --locked` — 1293 passed, 0 failed, 1 ignored
- `npm test` — 791 passed (24 files)
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied; Windows-only bodies rustfmt-parsed and
  read-audited (no MSVC toolchain here); `node --check` clean.
- `Cargo.lock` unchanged; no untracked scratch files in tree.

## Integration work (main agent)

- `tests/libraryDownloads.test.tsx`: the retrying-state pin no longer expects
  `aria-busy` on Dismiss (round-16 slice 13 correctly moved busy solely to
  Retry; the views agent's rename of that attribute left the expectation
  stale — updated with an explanatory comment).
- The two settings-write serialization tests were rewritten to the global
  chain semantics (second invoke fires only after the first settles; reads
  are ordered; a gated read pins rollback suppression intermediately) —
  this also un-poisoned the module-level chain for the queued-event pins.
- Mock transition test updated: direct-call non-finite durations now reject
  whole saves (the wire-null leg already did).
- Reset-button label expectation updated to "Clear watch history".
- No other integration edits were needed: the steamAuthError clear and
  closed-root registry from round 15 already landed; scenescript's three
  transient failures during integration were concurrent-edit settling
  (all 71 pass on the settled tree).

## Cluster outcomes (condensed)

- **Store/trust/modal/mock**: token-object settlement (identity-keyed
  publishes, settled-checks before retries, exhaustion settles false,
  shape-validated visible confirms, partial-snapshot preservation);
  in-flight-at-start delete tracking through every at-start capture
  (tombstone+inflight = deleted-during-flight), changed-event re-add
  deferral, failed-delete in-flight held until re-list lands, corrected
  `provesPreRow`; seq-ordered confirmed settings under the global write
  chain; stale/gone occupant eviction in promotion; fetch-start-aware
  tombstone spends; preset tombstone suppression throws; confirm dedup by
  pending identity; GDI init-emit gating on the pre-repair id; listener
  garbage rejection mirroring backend. Modal focus: recursive scope
  flattening through empty intermediate scopes at anchor positions,
  slot-as-owner semantics, composed editing-host/visibility walks,
  sequential-position neighbour entry, topmost-modal inert stops,
  actual-invoker popover anchoring, Chrome scroll-container stops.
  Mock: playlist/source seq forms (serde-verified), seq arity rejects,
  login gates, shutdown cancellation with execution rechecks, gated delete
  fallbacks, index-based hole rejection, strict u32 event ids, transition
  non-finite rejection, own-property reads, JSON-drop semantics.
- **Views**: navigate() landing everywhere, visibility-verified opener
  restore with focus-landing checks; clone parked classification by source
  match (queued inferred via seq gating — the store queue remains
  module-private, noted), bounded hotplug passes to stability; pending-gated
  album/cache/history actions, honest reset labeling, null-settings
  placeholders; quiescent rollbacks with generation rechecks, per-instance
  PresetBar claim tokens; delete-aware draft resets with snapshot-compared
  warnings and base resyncs; hotkey restore gating, retained-list
  `loadFailed`, first-other legacy selection; per-action away refs with
  keyboard/touch/scroll tracking, shared removing registry, mutual
  had-focus clearing; evaluator deferred lexical tokens (dead branches skip
  harmlessly), trailing-dot/octal/prop-name tokenization, `-0` preservation,
  pseudo-key capture guards; Feedback snapshot-at-validation, malformed
  confirm eviction, safe dismiss wrappers, shown-id sets; stash-aware
  editor commits from full lists with subsequence prefix tracking;
  conclusive target-tuple refresh loops in PlaybackBar; Dropdown
  enter/space held closures, escape-repeat swallowing, value-identity
  active tracking, synthetic-coord filtering; ui.tsx pointerdown/gesture
  reclaim cancellation + Thumb stale-error guards; TrayApp token-guarded
  init attempts with DOM fallback retry and reselection error clearing;
  LocalImport busy-before-dialog, isolated callbacks, any-origin drag-off,
  repeat guards; modal settle refocus family completed (token-guarded
  cancel settles, stable successors, retrying-registry participation,
  zombie clearing scoped to modal starts per the documented deviation).
- **Backend core**: manual-verdict `note_outcome` discards; positions-keyed
  routed groups; incoming-route pinned grouping; origin-cleaning discard
  helper everywhere; same-monitor-safe note eviction; strict seq parsing +
  padded-id rejection in controls; evictable-basis kept/preview/`.fp` byte
  accounting; locked evictor replanning past failures; sibling-failure
  restores gated on final existence; blacklist-purged pending favorites.
- **Backend commands**: spawn-path always re-hashes (memo carries ctime
  elsewhere, never authorizes spawn); magic-byte companion classification
  incl. symlink targets and ADS fail-closed; bounded symlinked-dir descent;
  install-root walks; cumulative enumeration/hash budgets charged by actual
  bytes; non-blocking magic probes; dev/ino-before-open verification;
  sweep identity discrimination (origin markers, override awareness);
  per-destination restore outcomes; captured cleanup folders; fail-closed
  pending reads; explicit `had_backup` verification; marker retention until
  backup dirs are gone; routed-aware own-entry checks; per-entry blacklist
  draws; post-await orientation/liveness re-reads; single-lock cache-limit
  persistence; union-grown lock sets; stored-slug album resolution;
  canonical-only missing-id validation with caps; pre-save dedupes;
  per-entry tolerant backup parsing; set-based pending membership;
  firmlink-spelling normalization + verbatim stripping for WinRT.
- **Hosts**: seq-max chain-head helper everywhere; landed cleared on any
  rewrite; connected-only materialization; successor transition propagation;
  chain-wide photo-default refreshes; accent attribution via route decision
  with drawn-entry kind verification and span-epoch re-drives; tray
  deadlock fix verified clean; pump visibility/alpha verification,
  generation+TTL cache returns, stable-run watcher backoff; empty-diagnostics
  suppression requiring a non-empty elsewhere copy; panic-snapshot retention
  until emission; flush-loop `mark_current`; fault-expiry reloads; webview
  sequence-checked eval retries with per-key retention, started/finished
  sequence tracking across insert, unconditional streak clearing, full
  `destroy()` bridge cleanup, bounded adoption with final re-read, tokened
  Place, key-merging eviction; canonical-head marker renames with
  normalized merge lookups and handle-verified removals; playback
  host-suspend token exemption, subframe volume/adjustment propagation +
  insertion sync, OfflineAudioContext-safe sweeps, complete reset
  interception (node-form Attr/source), sign-aware rate setter traps,
  batch-level scan dedupe, children-walk scans, SOF/SOS minimums; scene
  per-phase strike tokens, ownerless unattributed sync, text gating on
  preserve paths, re-enable init pulls; sound signature replans recorded
  only when replans run, error-path flushes, sound-bound dirty gating,
  property-first flush ordering, preserving owner-loss suspends; power
  console-session seeding + remote reseed-on-disconnect + GlassSessionId
  fallback + atomic pause-first seed ordering.
- **Renderer**: paren-aware truncating/scalar passes, statement-boundary
  chunk flushing, recursive two-sided widening, binary-before-swizzle
  widths, expression helper widths, per-function return typing, shadow-
  conflict drops, chained-mod widths; nesting-aware comparison detection,
  bool-family locals, precision consts, compound negation typing,
  bracket-wide bool indices, int/uint ternary unwrapping, qualified
  headers, uint loop bounds; estimator retained-peak charging with
  saturation pre-checks, reserve-before-read capped at budget, cancellation
  skipping decode, atlas packer charging, iteration-capped MP4 walks with
  structural preference; additive output clamps + custom-effect wrapper
  (blend-unit residual documented), keyframed-tint direct-draw gating,
  overflow-safe refract lengths + group-backdrop refract execution,
  local-time `g_Daytime`; Copy swap flags with passthrough-preserving
  failure rewrites, color-blend/copybackground skip exclusions,
  condition-aware FBO activation, warning forwarding; puppet
  absorption-signature guards symmetrized (documented ambiguities and the
  round-15 deviation preserved); mirrored-camera inverse-world view
  matrices, matrix-level normal bounds, binding-default fov fallbacks,
  collision-free depth keys; cycle-member-only rooting; saturating
  particle/tree math with spec-swap reconciliation; glyph expansion
  pre-checks (correct glyf argument consumption, point counting, last-wins
  duplicate tables, TTC face iteration, CFF expansion bounds), per-draw
  curve×row charges, byte+entry-capped caches, negative caching, sprite
  corner clamping, overlay budget drains.
- **Steam/photo crates**: BigInt digit pre-measurement for all input forms
  (operators remain a documented residual — no JS hook), regexp guards via
  captured prototype getter, fresh-prototype concealment for BigInt/FR,
  stamp restoration in `finally`, wholesale `__layers` healing, detach
  detection with writer attribution, ghost-slot clearing, caller-slot
  restoration; cursor-scoped strike forgiveness (per-slot), ownerless sync
  unattributed, wedger-tracked merge attribution with dedupe; diff-only
  sound plans with occurrence-indexed finished-Single suppression and
  preserving suspend; queue outcome ordering with candidate-skipping caps;
  strict Retry-After (saturating) + IMF-fixdate parsing; VP8 frame-dims
  validation, padded synthetic buffers, u64 chunk math; sidecar
  armed-through-drain kills (ProcBsdInfo verified correct + asserts);
  guest fail-closed budget sentinels on all paths, pre-scan reserves,
  pair-fit local offsets, fit→walk→cap ordering, stage-A disk modeling;
  browse namespace-actual stacks, encoding-first attributes, adjusted-node
  CDATA state machine, HTML-only title RCDATA, breakout pops, implied end
  tags, frameset-ok spec logic with implicit-body reset, char-ref decoding,
  in-select mode; full-scan passwd evidence; complete UTS#39 skeleton fold
  sets, folded-i combining-dot stripping, enclosed/regional letters,
  dot-collapsing reserved compare, default-ignorable deletion; VP8 probe
  vendor mirroring (partial chunk + synthetic byte), 11-bit color-cache and
  retained-vec charges; assembled-depth schema probes, decoded-key dup
  accounting, finite guards, trailing-garbage rejection.
- **Platform crate**: getter+setter bridge-ownership, per-delivery payload
  copies, empty-descriptor box clearing, `__proto__`-safe merges; watcher
  liveness tokens and refcounts, audio epoch tokens + live dispatch
  rechecks, descriptor/Map `__proto__` file lookup; CLDR 49 clock completion
  (110 languages from data, all `und_<Script>` entries, script-crossing
  guards, alias canonicalization, mixed-separator extensions, POSIX
  charset stripping); proven-classic tri-state + DefView pairing (verified);
  video size re-query loop; tri-state window ownership; reattach-pending
  on every deferred-resume path; standardized preferred transforms;
  adapter-LUID CONN seeds (conditional), discriminator-sorted clone
  ordinals (reorder-stable, tested), finite geometry guards; `parent_pid`
  dead-code allowance documented.
- **Tests/scripts/config**: ~24 new pins (diverged-selection equal-seq,
  sentinel version, deferred async-reject close, shutdown refill/reset/
  hotkey/caption/fingerprint pins incl. forged `lib:` and exact queue ids,
  slot-derived layout with narrow-branch-distinguishing widths, async
  landed legs, real Rust strings + both regex arms in both components,
  real close paths, focus-drop simulation, seeded QR residue, descendant
  activations, keyboard-active paths, exact-edge clips, body-initiated
  guards, pointer/wheel away legs, false-valued nesting, real drawer
  disarm, shortcut compositions, numeric octal, split members, terminators,
  late-resolve, platform gate, open-menu recounts, focused pastes,
  realistic clipboardData with `.item()`, Animation-global execution,
  sign-flipping reverse, Media prototype resets, async emptied isolation,
  prototype resume/suspend, never-connected sweep, closed-root
  collection/prune/rewire). `release.mjs`: Tauri-CLI cargo-loader semantics
  for triples (first-file-wins, includes ignored, env-only `CARGO_HOME`)
  split from Cargo-metadata resolution, TOML array last-element descent,
  full JSON5 escape decoding, token-aware debug/profile scanning,
  workspace-aware version fallback, version+freshness archive filtering,
  `rustc -vV` host triple with `$RUSTC` support.

## Residuals deliberately carried (new/changed this round)

- Scenescript: BigInt operators (`**/*/%/<<`) have no JS pre-check hook —
  bounded only by the 64MiB memory limit + interrupt polling between
  operations (constructor/toString/asUintN/asIntN are pre-capped). Regexp
  differently-spelled backtracking, JSON accessor-depth, and thenable
  assimilation remain as documented.
- Feedback `safeSet` residual: zustand applies state before notifying, so a
  throwing external subscriber still aborts that notification pass
  (documented; own transitions isolated).
- Diagnostics keyed by wallpaper alone in the frontend (backend suppresses
  empty cross-monitor emissions when another copy is non-empty).
- Scheduler cloned-draw/concurrent brief stale shows (confirmation now
  correctly withheld; immediate replan replaces).
- Lock-screen span-source read remains a separate host lock.
- Additive blend-unit accumulation past 32752 (fragment clamps bound
  sources; final blit clamps). Direct-draw eligibility covers graph-known
  tint writers.
- `shader_compat` comparison-`mod()` covers guarded simple shapes.
- VFS square-block kana/digit+点 (3300–3370) unfolded (no ASCII fold).
- Scene-schema over-deep nesting inside a kept member drops that member.
- CFF CID per-FD local subroutines fail open in the glyph pre-check
  (glyph-length cap + global subroutines still apply).
- Windows-target compilation remains unverifiable here (no MSVC headers);
  windows hunks are rustfmt-parsed + read-audited (the platform agent's
  out-of-tree MSVC-workaround type-check reported no errors in its changes).
- Modal-focus scroll-container stops verified by condition inspection
  (jsdom `focus()` no-ops on tabindex-less divs).
- Carried: tray pending trust at 60s popover destroy; macOS top-frame
  navigation frame-blind; per-origin grants bypass deny handler (Tauri
  limitation); playback token race only without backend injection; Timeline
  `play()` no production caller; preset whole-row snapshots; per-monitor
  refresh rates = primary's; VP8L meta-group bail-unknown for transformed/
  >1Mpx streams; Windows photo-preview hash cache always rehashes; preload
  own setter-only read-back residual.
