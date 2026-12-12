# Code-review round 13 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 12 (`99180bd`).
Process: 100 fresh read-only slice reviews (batches of 25), nine parallel fix
agents with disjoint file ownership, then main-agent integration. Clean
slices (21): 5 (updates), 6 (IPC types), 9 (PhotosApiView), 15 (Feedback UI),
19 (SteamAuthModal), 26 (ColorPicker), 30 (TrayApp), 31 (lib tray gate),
32 (db.rs), 34 (models.rs — clean twelve rounds), 45 (updater),
47 (power.rs), 53 (gpu_select/secrets), 60 (display identity),
63 (application/macOS desktop), 64 (policy/cursor/macOS video),
66 (memory.rs), 77 (timeline/json), 83 (steam id parity),
90 (build config), 100 (CI/README). The other 79 slices reported findings,
including a Critical (`#base` backtrack in local_sync), a Windows-only
compile break in photo_preview, and Highs in trust fingerprint binding,
feedback-store resilience, host routed-entry semantics, scheduler routed
groups, preload delivery, puppet scoring, and guest-download selection.

## Verification (at integration)

- `cargo test --workspace --locked` — 1222 passed, 0 failed, 1 ignored
- `npm test` — 734 passed (24 files)
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied; Windows-only bodies rustfmt-parsed and audited
  by reading (no MSVC toolchain here); `node --check` clean.
- `Cargo.lock` unchanged.

## Integration work (main agent)

- Selection migration (backend-core follow-up): `initAppListeners` now emits
  the restored localStorage selection once after the initial load, so the
  backend listener persists it to `SETTING_SELECTED_MONITOR_ID` and
  hotkey/tray targeting matches Studio after restart for pre-existing users.
- Playback prune-climb SRC-BUG: the round-13 scan dedupe rewrite only
  enqueued a shadow root when wiring it, so already-wired roots were never
  descended into and pruned inner hosts under them never rewired on
  reinsertion through an ancestor. Scan now enqueues every shadow root
  (dedupe set still bounds the walk) while wiring only unwired roots.

## Cluster outcomes (condensed)

- **Store/trust/modal/mock**: feedback store is subscriber-throw-proof
  (`safeSet`/`safeResolve`, null-entry filtering everywhere); presets prune
  to the landed set on full load with recovery epoch alignment; diagnostics
  arrival guards on recovery too; `savePreset` seq/tombstone guards; apply
  seq rechecked before park/replay/invoke; occupied trust slot replaced only
  by same-monitor newer intent (different-monitor intents queue); scrub
  tombstones emptied playlists; settings rollback publishes last-confirmed
  values; `savePlaylist` suppression only on actually-landed newer saves;
  queued-settings consumption re-consumable after double-failures. Trust
  fingerprint is now the FULL string end-to-end (backend returns/stores it,
  frontend captures/compares it, mock mirrors; bare hex refused); probe
  parks distinguished from list-fetch failures. Modal focus: img-based area
  visibility, `display:contents`, strict tabindex parsing, flat-tree
  traversal incl. root/shadow/slots, direction-aware iframe boundaries,
  unconditional radio filtering. Mock: f32 rounding boundary in all
  sanitizers, execution-time shutdown rechecks, string-required everywhere,
  own-property lookups, `Math.fround` volume, caption pre-filter + seq form.
- **Views**: destination-view focus on navigate; drawer hide-any-path focus
  restore; clone verification via routed primaries with original errors and
  re-enumeration; restore holds the shared busy registry across
  rewrite→`savePreset` with quiescent drains and per-key rollback; draft
  resets keyed on content with dirty warnings; SourceDetails/Settings
  registry participation; Rust-trim adapter/hotkey matching; card star
  recovery mirroring Apply plus a shared module-level pending registry;
  evaluator precedence/literal/octal/lazy-skip correctness; responsive grid
  columns; the settle-refocus family (Remove, PageJump, modals, undo/next/
  delete/save); cancel-settle clearing by workshop id; LocalImport
  pointerId-tracked item-level drag-off with capture-phase coordinates;
  PlaylistEditor non-destructive mode caps; Dropdown hidden-trigger closing
  and change-detected placement; SegmentedControl selected no-op.
- **Backend core**: routed groups via route decision (not installed-only);
  post-install manual-generation revalidation; sibling-note cleanup at note
  time; seed fallback for inapplicable positions; supervisor seeding incl.
  entry-ful deferred restarts; immediate revision-dropped replans; deferred
  mark restored on failed persists; selection persisted+seeded backend-side;
  atomic toggle read-decide-write; post-simulation shutdown recheck;
  equal-seq cross-window selection rule; EXIF-effective orientation
  classification; history reset unions live assignments; eviction preview
  bytes only for evictable rows.
- **Backend commands**: fingerprint binds canonical path + recursive
  companions + sibling executables, re-verified by name at hash time, caps
  during the walk, short-TTL memo; full-fingerprint return/equality;
  aside sweep checks row/tombstone/generation; owned deletes bump on all
  post-row outcomes; planned-destination delete checks; exact aside folder
  parsing; markerless backups restore absent proof of deletion; rollback
  removal propagation; pre-rename recovery rechecks; favorite routed-entry
  recheck; entryless-source rotation; cover URL filtering; monitor-id
  validation; blacklist-aware favorite availability; validate-before-cap
  backup imports with trimmed-id distinct counting; lock-still confinement
  via no-follow handle decode and early Linux platform rejection (atomic
  span+monitor snapshot remains a documented partial — needs a host helper).
- **Hosts**: `routed_entry_id` decision table (pinned own → own, eligible
  source → source, else own); direct `set_source` materialization;
  seq-max cascade predecessors; stash-locked application-process
  registration; publish-inside-lock connected set; accent verifies the
  source holds the installed photo; pump `WS_EX_LAYERED` + `GetParent` Err
  + clean-reattach verdict clearing; generation-stamped monitor cache;
  suppressed diag clears consumed at next emission; flush-loop
  `mark_current`; fault-expiry reload retrigger; snapshot pruning; webview
  redelivery on generation mismatch, universal Started watchdog, 12s grace,
  tokened Geometry Close, failure-navigation pacing, pinned files snapshot,
  single-lock eval; data-dir `completed_delete_gen:` renames,
  leftover-before-commit, real-dir-only recursion; photo-preview sync opens
  (overlapped removed, every `File` use is sync) with the :241 scope claim
  resolved as false-positive-as-stated/mooted, shared decode accounting;
  playback mark-on-enqueue dedupe (integration: descend wired roots),
  `new Animation()` wrapping, sign-aware reverse, deferred-play intent with
  src/srcObject resets, suspend-all + resume interception; preview
  exact-file freshness + SOF-required JPEG validation; scene-runtime
  disabled-owner sync marking, partial pulls, text gating, exchange-seq
  coverage, pull-before-`applied?`; tray seeding-aware pause label.
- **Renderer**: per-segment scalar conversion, type-family-aware wrapping,
  precision-skipping attributes, compound truncating assignments, first-
  bracket array lengths, swizzled/indexed LHS widths; compat kept-const
  rescan, known-type width scan, non-constant-ident const detection,
  comparison-`mod()` rewriting (guarded shapes; chained/multiplicative is a
  documented residual), target-typed negation, bool-param clearing,
  first-declarator for-init, bracket bool indices; estimator 256MiB probe
  retry + full-cap charge when no header found, per-format native bpp,
  cancellation-polling capped probes, skip-not-break reserve failures;
  additive fs output clamps + custom-effect output clamp wrapper (documented
  residual: hardware blend sums themselves can still accumulate past 32752
  toward f16 overflow — final blit clamps display); refract rotation UV;
  direct-draw gate on f64 products; `uvs` sub-rect applied to resolution;
  Copy-only compositions execute; puppet credible-peer-id checks on dist-2
  penalties/exemptions (documented ambiguities preserved); camera eye
  single-scaling, index-sequential cycle rooting parity, post-attachment
  `resolve_general`, binary-search centre distance, large-finite normal
  rescaling, f64 tint products; scene-graph cycle-member-only rooting,
  pseudo-layer visibility + script-state preservation, key→name→id slot
  precedence; text outline memoisation, overlay budgets/outside-skips, strip
  width cap; particles f64 anchors/positions/accumulators, saturating
  token parsing, checked capacities; `O_NOFOLLOW` constant corrected.
- **Steam/photo crates**: `#base` unterminated-quote backtracking;
  scenescript unified owner resolution (enabled-prefix > last-wins identity,
  disabled skipped everywhere incl. `__layerStateOne`), last-running-slot
  restoration, `__sync` failure surfacing, installer-attributed
  merge/hierarchy with wholesale poisoned-holder replacement, unstamped
  timer drop+strike, remaining globals locked/frozen; scene-schema BOM
  strip, Value-first last-wins parsing, out-of-range clamp + per-member
  fallback (documented residual: over-deep nesting inside a kept member
  drops that member); VFS square-block/letterlike expansions,
  digit-dot preservation, circled 21–50, ligatures, enclosed words, LF/CR
  folds (partial: kana square-block 3300–3370 has no ASCII fold); binary
  RIFF reachable-limit bound, sequential ANMF registration, 118 KiB/group;
  decoder path-prioritized consumed-stream charging, VP8 retention,
  registered-range reads; queue history-reset-before-deferred, actual-unused
  target decisions, canonical orientation; client completable-prefix
  escapes; sidecar armed-through-reap kills + deadline rechecks; guest
  over-cap returns, pre-equality sector charges, global scan budget,
  position-free walk cache, checked local-offset additions; browse
  namespace-aware integration points, spec end-tag loops, per-root resets,
  `<image>` rename, adjusted-current-node CDATA; account unreadable/short
  passwd lines as mismatch evidence.
- **Platform crate**: exact-only general-payload delivery matching,
  fresh-bound in-dispatch suppression, live prototype-getter resolution,
  fallback deliveries recorded under the unwrapped fn; clock CLDR-49
  regions (AR/CL/PY/UY/ZM 24h), legacy aliases, BCP47 `-u-` extensions,
  `c12`/`c24`, `k` pattern symbol, script guards; failed EXSTYLE reads no
  longer cache as classic (NOREDIRECTIONBITMAP rechecked).
- **Tests/scripts/config**: gated second favorite invokes, distinct catalog
  restore pin, light-load/arrival diagnostics pins, %-slug encoding,
  per-orientation refill counts on all paths, pauseHotkey pins,
  post-shutdown reuse, layout-derived grid rect, stale-local tray leg,
  refreshLive-called assertion, credentials success, non-login Steam
  failures, error recovery clearing, tab-state assertions, focus
  restorations, keyboard-active flag, hidden/horizontal clips, descendant
  presses, App caption routing per OS (new suite), usershortcut pins,
  evaluator discriminating pins, searchbox counting, Animation-global
  sandbox, Media reset pins, closed-root fixtures. `release.mjs`: TOML
  header merge + proto guards, JSON5-first `.json`, Cargo precedence
  (extensionless first, ancestors, `$CARGO_HOME`, array targets), `dev`→
  `debug`, src-tauri-relative target dirs + config target-dir, stale
  `TAURI_ENV_TARGET_TRIPLE` scrubbed.

## Residuals deliberately carried (new/changed this round)

- Additive blend-unit accumulation can still exceed 32752 toward f16
  overflow across repeated draws (fragment clamps bound every write's
  *source*; hardware sums afterward — final blit clamps display).
- `shader_compat` comparison-next-to-`%` `mod()` rewriting covers guarded
  simple shapes only (chained/multiplicative fall back to int-wrap; the
  preprocessor scalar pass covers decl/plain contexts).
- Scene-schema over-deep nesting inside a kept member drops that top-level
  member (per-member fallback bound).
- VFS square-block kana/digit+点 (3300–3370) unfolded — no ASCII fold exists
  for reserved-name matching.
- Lock-screen route check is single-snapshot for monitors but the span
  source read remains a separate host lock (needs a combined host helper).
- Puppet documented ambiguities stand (empty-first id=256 vs phantom;
  id≤39 `x` probe).
- Photo-preview FIFO residual: sync opens can block only if a pipe/device
  reaches the path via reparse/device creation, both refused before open.
- Windows-target compilation remains unverifiable here (no MSVC headers);
  windows hunks are rustfmt-parsed + read-audited.
- Carried from round 12: scheduler stale-show brief window on revision
  drop (now immediately replaced); tray pending trust at 60s popover
  destroy; macOS top-frame navigation frame-blind; per-origin grants bypass
  deny handler (Tauri limitation); playback token race only without
  backend injection; Timeline `play()` no production caller; preset whole-row
  snapshots; per-monitor refresh rates = primary's; scenescript
  await-resume attribution now strikes unstamped timers at first fire;
  `shader_compat` untyped-int modulo → `mod()`; VP8L meta-group bail-unknown
  for transformed/>1Mpx streams; Windows photo-preview hash cache always
  rehashes; preload own setter-only read-back residual.
