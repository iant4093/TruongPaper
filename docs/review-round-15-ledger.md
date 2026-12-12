# Code-review round 15 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 14 (`e545d10`,
including the scratch-file cleanup commit).
Process: 100 fresh read-only slice reviews (batches of 25), nine parallel fix
agents with disjoint file ownership, then main-agent integration. Clean
slices (23): 5 (updates), 6 (IPC types), 19 (SteamAuthModal),
26 (ColorPicker), 32 (db.rs), 34 (models.rs — clean fourteen rounds),
36 (desktop surfaces), 45 (updater), 47 (power.rs), 48 (tray.rs),
53 (gpu_select/secrets), 54 (photo_preview.rs), 57 (photo queue),
60 (display identity), 62 (windows desktop/video), 64 (policy/cursor),
66 (memory.rs), 77 (timeline/json), 78 (video/web/math),
83 (steam id parity), 84 (local sync/import), 85 (account store),
90 (build config), 100 (CI/README). The other 77 slices reported findings,
including a High on `args()` startup panic, Highs in feedback settlement
tokenization, modal-focus scope flattening, puppet scoring, text glyph
expansion, guest-download charging, the tray deadlock fixes verified clean
this round, and scenescript BigInt/RegExp bounds.

## Verification (at integration)

- `cargo test --workspace --locked` — 1272 passed, 0 failed, 1 ignored
- `npm test` — 767 passed (24 files)
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied; Windows-only bodies rustfmt-parsed and
  read-audited (no MSVC toolchain here); `node --check` clean.
- `Cargo.lock` unchanged; no untracked scratch files in tree.

## Integration work (main agent)

- Credentials/QR success transitions clear `steamAuthError` (the tests
  agent's SRC-BUG red from round 14, fixed this round).
- `windows_desktop.rs`: `RAISED` cache stores the HWND as a raw address —
  windows 0.62's `HWND` is not `Sync`, so the static did not compile on
  Windows (pre-existing at HEAD, found via the platform agent's out-of-tree
  MSVC-workaround check in round 14).
- Diagnostics suppression reconciled with the frontend's wallpaper-only
  keying: empty emissions (clears + empty stage-0 payloads) are suppressed
  while another monitor runs the same wallpaper (their live list would
  otherwise be wiped with no re-emit coming); non-empty payloads always
  emit. Round 15 caught stage-1/post-settle empties missing the guard —
  the hosts agent extended the same suppression there this round.
- Closed shadow roots now rewire on host reinsertion: a host→root registry
  (populated by the `attachShadow` wrap) lets the scan find closed roots
  (`host.shadowRoot` is null) after prune; prune deliberately keeps the
  mapping so reinsertion rewires. Fixes the tests agent's SRC-BUG red.
- `desktop_host.rs` supplies `local_offset_secs: None` explicitly (renderer
  falls back to `chrono::Local` for `g_Daytime`).
- Test pins updated to final serialized semantics: the two settings-write
  tests now release the held first invoke before awaiting the second
  (asserting serialization + intermediate optimistic state, which also
  un-poisoned the module-level settings chain for the queued-event pins);
  mock transition non-finite durations now reject whole saves; reset button
  label expectation updated to "Clear watch history".
- The accidental `false/rust_out-*` scratch files swept into the round-14
  commit by `git add -A` were removed in `e545d10` immediately after.

## Cluster outcomes (condensed)

- **Store/trust/modal/mock**: feedback settlement by per-ask token objects
  (raw-resolver map; published `resolve` settles+promotes; iterator-throw
  isolation; single-read ids; recompute-at-publish against reentrancy);
  tombstones spent on all authoritative re-add landings (incl. loadAll and
  changed-events) but never for in-flight deletes; local-miss landed-seq +
  at-start tombstone semantics; pre-row delete tombstone clearing on proven
  intact rows; global `settings_update` serialization with seq-ordered
  confirmed values; tombstoned confirm replay throws `CancelledError`;
  stale-occupant eviction in restore paths; pre-invoke tombstone rechecks;
  monitor-existence promotion gating; selection mint ordering
  (`max(now, own+1, applied+1)`) with backend-aligned equal-seq rule and
  garbage rejection; GDI-repair emit gating for unknown ids. Modal focus:
  recursive scope flattening at host position, slot-as-owner semantics,
  `delegatesFocus` exclusion, topmost-modal inert stops, composed-tree
  neighbour entry, popover/reading-flow owners, composed visibility walks,
  Chrome scroll-container stops. Mock: playlist seq form, seq arity
  rejects, login gates, shutdown cancellation with execution-time rechecks,
  gated delete fallbacks, index-based hole rejection, string-required event
  names, transition non-finite rejection, own-property caption reads,
  function/symbol JSON-drops.
- **Views**: navigate() focus landing everywhere (sidebar/settings/opener
  paths); clone verification over attempted sets with second-pass hotplugs,
  source-matched parked classification; honest reset wording (backend has
  no unblacklist — verified), caption/scheme null gating, pending-gated
  album mutations; PresetBar busy registration; generation-rechecked
  rollbacks; delete-aware draft resets with base-version save rechecks and
  normalized-save adoption; export/restore registry participation with
  settings-write gating; drawer/card per-action away refs, mutual
  had-focus clearing, keyed pending registries; evaluator octal-fraction
  fail-open, array ToPrimitive, precision clamping, numeric prop names,
  Dead/Unidentified guards; Feedback components fully guarded against
  malformed seeded state (finite-id/shape validation, index-based dismiss,
  away-aware recapture); stash-preserving editor commits with JSON
  signatures; conclusive-refresh loops in PlaybackBar; Dropdown enter-held
  closure, synthetic-click coord filtering, ancestor watching, value-identity
  active tracking; ui.tsx scroll-away reclaim cancellation + Thumb
  multi-URL failure memory; TrayApp init-retry error clearing + focus
  fallback; LocalImport busy-before-dialog, isolated callbacks,
  pointerId/item-accurate drag-off, Enter repeat guard; settle-refocus
  family completed (cancel successors, QR/password fallbacks, PageJump
  both-direction commits, zombie error clearing).
- **Backend core**: origin-aware deferred marks (manual/source requeues stay
  releasable, rollback-released advances keep marks); mark retained when
  rollback no longer applies; absent-sibling cleanup via drain-time routed
  groups incl. disconnected ids; per-monitor restart flags; cloned-draw
  post-draw supersession recheck; pinned-sibling group exclusion;
  `args_os()` startup; shared persisted+host pause decision; garbage
  selection payloads ignored; GDI migration selection moves; eviction
  continuation past failed removals within one call; `.fp` sidecar deletion
  with surfaced sibling failures; single-scan kept-bytes accounting;
  blacklist-guarded favorite restore.
- **Backend commands**: spawn always re-hashes (memo never authorizes spawn,
  ctime-augmented keys elsewhere); magic-byte companion classification +
  ADS fail-closed; bounded symlinked-dir descent with name binding;
  install-root walks; capped/blocking directory enumeration; dev/ino
  verification; global probe/hash budgets; sweep dest-exists tombstone
  discrimination; upsert-failure rollbacks; identity-snapshot actual-dest
  cleanup captured at copy start; per-destination restore outcomes; explicit
  `had_backup` verification; cancel-checkpoint verify/restore; marker
  retention until backup dirs are gone; post-lock orientation re-reads;
  host-union blacklist-affected monitors; quiet-filter clearing; canonical
  Workshop-ID validation, pre-save dedupes, per-entry tolerant backup
  parsing, set-based pending membership, BOM strip; `F_GETPATH_NOFIRMLINK`,
  capture-frozen confinement roots, handle-pinned placeholder creation.
- **Hosts**: seq-max chain-head helper everywhere; landed cleared on any
  rewrite; connected-only materialization; incoming-eligibility routing with
  accent attribution via route decision + drawn-entry verification;
  superseded-guard materialization; own-entry transition updates; tray
  deadlock closed in round 14 verified clean this round; pump
  visibility/alpha checks, generation+TTL cache returns, stable-run watcher
  backoff; panic-snapshot retention until emission; same-monitor+empty
  suppression per integration note; flush-loop `mark_current` before
  `fail_scene`; fault-expiry reloads; webview sequence-checked eval retries,
  atomic started/loaded insert recheck, unconditional streak clearing,
  full `destroy()` cleanup, bounded adoption loops; suffix-matched marker
  renames with canonical heads and suffix-merge lookups; identical-copy
  removal recording; playback suspend-symmetry (host suspends not recorded
  as page intent), subframe volume/adjustment propagation + insertion sync,
  OfflineAudioContext-safe sweeps, complete reset interception, sign-aware
  rate traps, batch-level scan dedupe, children-walk scans, SOF/SOS
  structural minimums; scene-runtime single-strike trap paths, text gating
  on preserve path, re-enable init pulls; sound signature replans recorded
  only when replans run; power RDP-seeding fix.
- **Renderer**: paren-aware truncating/scalar passes, statement-boundary
  chunk flushing, recursive two-sided widening, binary-before-swizzle
  widths, expression helper widths, per-function return typing, shadow-
  conflict width drops, chained-mod widths; nesting-aware comparison
  detection, bool-family locals, precision-qualified consts, compound
  negation typing, bracket-wide bool indices, int/uint ternary unwrapping,
  qualified function headers, uint loop bounds; estimator retained-peak
  charging with 256MiB retry heads, reserve-before-read with budget-capped
  stat reserves, cancellation skipping decode, saturation early-exits,
  atlas packing charges, iteration-capped MP4 walks with structural
  preference; additive output clamps + custom-effect wrapper (blend-unit
  accumulation residual documented), keyframed-tint direct-draw gating,
  overflow-safe refract lengths, local-time `g_Daytime`; Copy swap flags
  with passthrough-preserving failure rewrites, color-blend/copybackground
  skip exclusions, condition-aware FBO activation, warning forwarding;
  puppet wild-successor exemptions symmetrized (documented ambiguities
  preserved); current-transform camera composition, animated camera
  re-resolution, bidirectional normal rescaling, binding-default fov
  fallbacks, identity-offset depth keys; cycle-member-only rooting;
  saturating particle/tree math with resized instantaneous bursts; glyph
  expansion pre-checks, per-draw curve charges, byte+entry-capped caches,
  overlay short-circuits, sprite corner clamping.
- **Steam/photo crates**: BigInt result-bit caps + toString digit caps
  (operator pre-checks have no JS hook — documented residual, bounded by
  memory limit), regexp guards via captured prototype getter (shadow-proof),
  FR wrapper prototype concealment, stamp restoration in `finally`,
  wholesale `__layers` registry healing with wedger tracking, detach
  detection+recreation, ghost-slot clearing, caller-slot restoration,
  per-slot cursor strike forgiveness, ownerless unattributed sync,
  wedger-tracked merge attribution; diff-only sound plans with
  finished-Single tracking and occurrence-index matching; queue outcome
  ordering with candidate-skipping caps; strict Retry-After parsing;
  VP8 frame-dims validation, padded synthetic buffers, u64 chunk math;
  ProcBsdInfo layout verified correct vs SDK (static asserts added —
  round-15 High was a false positive as stated); guest zip-ordered sector
  charging, global budgets with pre-checks, offset-keyed caches, pair-fit
  local-offset modeling, fit→walk→cap ordering, stage-A disk modeling,
  last-field-wins offsets; browse namespace-actual stacks, encoding-first
  attributes, adjusted-node CDATA, HTML-only title RCDATA, breakout pops,
  implied end tags, frameset-ok spec logic, char-ref decoding, in-select
  mode; full-scan passwd evidence; slash/colon/tilde/space skeleton folds
  completed in the shared fold (reserved compare uses single-dot leaders);
  VP8 probe vendor-mirroring (partial chunk + synthetic byte), 11-bit
  color-cache and retained-vec charges; schema assembled-depth probes,
  decoded-key dup accounting, finite guards, trailing-garbage rejection.
- **Platform crate**: pre-recorded deliveries, fn-existence-gated catch
  records, assignment-time prototype-setter flags, replay guard parity,
  watcher liveness tokens, epoch-token audio registrations, live dispatch
  rechecks, descriptor/Map-based `__proto__` file lookup; CLDR 49 clock
  completion (110 languages enumerated from data, all 178 `und_<Script>`
  entries, script-crossing guards, legacy/grandfathered aliases, BCP47
  mixed separators, POSIX charset stripping); proven-classic tri-state +
  DefView pairing (verified clean); video size re-query loop;
  tri-state window ownership preserving HWNDs; attach `reattach_pending`
  on pid-query failures; adapter-seeded CONN hashes, clone ordinals,
  non-finite rect guards.
- **Tests/scripts/config**: ~21 new pins (diverged-selection equal-seq,
  sentinel version forwarding, deferred-close throws, shutdown refill
  suppression incl. rotation, reset history/requeue, >64cp hotkeys in
  window, caption seq/prefilter/atomicity + forged-lib fingerprint,
  direction-complete duplicates, exact queue ids, dot-slugs, per-element
  scroll measure sources, slot-derived layout, async landed legs, focus
  moves + real close paths, seeded QR residue, descendant activations,
  keyboard-active paths, exact-edge clips, body-focus dismiss, real drawer
  disarm, compositions, numeric octal, split-array members, raw/escaped
  terminators, late-resolve, platform gate, open-menu recounts, focused/
  menu-open pastes, realistic clipboardData with `.item()`, Animation-global
  execution, sign-flipping reverse, Media prototype resets, async emptied
  isolation, prototype resume, never-connected sweep, closed-root
  collection/prune+rewire after integration). `release.mjs`: exclusive
  per-dir cargo config, loud parse failures + include following with Cargo
  precedence and optional includes, sole-file base chain (JSON5-first),
  `[[array-of-tables]]` TOML support, host/explicit platform slug,
  string-aware JSON5 scanner with full escapes, token-aware
  debug/profile parsing, version+freshness archive filtering, `rustc -vV`
  host triple.

## Residuals deliberately carried (new/changed this round)

- Scenescript: BigInt operators (`**/*/%/<<`) have no JS pre-check hook —
  bounded only by the 64MiB memory limit + interrupt polling between
  operations (constructor/toString/asUintN are capped). Regexp differently-
  spelled backtracking and JSON accessor-depth remain as documented.
  Thenable assimilation jobs have no creator hook (neutral drain).
- Feedback `safeSet` residual: zustand applies state before notifying, so a
  throwing external subscriber still aborts that notification pass
  (documented; own transitions isolated).
- Diagnostics keyed by wallpaper alone in the frontend (backend suppresses
  empty cross-monitor emissions to compensate; per-monitor UI keying is a
  larger refactor).
- Scheduler cloned-draw brief stale show (success/deferred confirmation now
  correctly withheld); lock-screen span-source separate host lock.
- Additive blend-unit accumulation past 32752 (fragment clamps bound
  sources; final blit clamps). Direct-draw eligibility covers graph-known
  tint writers (keyframes/scripts/bindings); hypothetical external script
  objects writing other layers' tints are not rechecked per frame.
- `shader_compat` comparison-`mod()` covers guarded simple shapes.
- VFS square-block kana/digit+点 (3300–3370) unfolded (no ASCII fold).
- Scene-schema over-deep nesting inside a kept member drops that member.
- Windows-target compilation remains unverifiable here (no MSVC headers);
  the `RAISED` Sync fix and other hunks are rustfmt-parsed + read-audited.
- Modal-focus scroll-container stops verified by condition inspection
  (jsdom `focus()` no-ops on tabindex-less divs).
- Carried: tray pending trust at 60s popover destroy; macOS top-frame
  navigation frame-blind; per-origin grants bypass deny handler (Tauri
  limitation); playback token race only without backend injection; Timeline
  `play()` no production caller; preset whole-row snapshots; per-monitor
  refresh rates = primary's; VP8L meta-group bail-unknown for transformed/
  >1Mpx streams; Windows photo-preview hash cache always rehashes; preload
  own setter-only read-back residual; photo-preview FIFO residual.
