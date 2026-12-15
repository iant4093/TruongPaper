# Code-review round 55 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 54 (`801d481`).
Process: 100 fresh read-only slice reviews (batches of 25; duplicate
prelim/final reports deduped at fix time), ten parallel fix agents with
disjoint ownership, main-agent integration.

## Verification (at integration)

- `npm test` — 2187 passed (34 files; round 54: 2128)
- cargo: truongpaper lib 742, bin 46; core 62; audio 63; photo-api 121;
  platform 93; steam 174; we-formats 110; renderer 489 lib + 218
  integration-suite tests; scenescript 189 serial — 0 failed.
- `npm run build` — clean; `cargo fmt --all` applied; `tsc --noEmit` clean.
- `stash@{0}` ("r22wip-check") intact (never touched).

Clean slices (final reports): 1, 21, 27, 28, 31, 32, 35, 39, 46, 47, 48,
50, 51, 52, 55, 59, 60, 61, 62, 63, 66, 74, 76, 81, 82, 83, 85, 87, 88, 89,
90, 99. All other slices reported findings (1 High in scenescript, several
Mediums in store/views/backend/renderer/steam/tests); duplicate reports
for slices 5, 9, 10, 56, 65, 88, 91, 93, 95 deduped, finals superseding
prelims where stated.

## Integration work (main agent)

- `useAppStore.ts` tests-agent kept legs: `replaceWallpaper` guarded
  find (hostile/null `listed` degrades to no-fresh-entry);
  `setLocalWallpaperProperty`/`setLocalWallpaperAdjustments` optimistic
  maps use `wallpaperEntryMatchesId` per entry; download-completion
  landing uses guarded id reads throughout (tombstone-spend list,
  stale-branch finds + `.some`, `listedIds`/`localOnly`).
- `WindowControls.tsx`: both caption effect cleanups guard
  `unlisten?.()` in try/catch (throwing/non-function unlisten no longer
  escapes unmount) — the 2 kept windowsCaption legs.
- Test pins updated for intentional R55 behavior changes:
  `propertyWriteKey` terminated form (`prop:…:rain_speed:`);
  store wallpaper-half B photo lands the arrival snapshot copy (not the
  raw payload object); round12 settings-success leg returns a valid
  settings object (malformed `[]` now correctly soft-fails with
  `loadFailed`); contextMenu span-routed pending Next click is an inert
  no-op (disabled return precedes the pending check — no busy toast).
- Scenescript `probe_round55_diag` diagnostic was removed by the
  scenescript agent before its final serial run (verified absent).

## Cluster outcomes (condensed)

- **Store/mock/App**: drawer-hide restore re-attempts on
  dormant→visible; `isValidPlaylistList` requires string `name`;
  `currentWallpaperForMonitor` string-gated ids both halves;
  `wallpaper://changed` arrival snapshot copies (source + photo);
  per-update try in pendingDisplayUpdates flush; guarded
  delete-recovery row-gone reads; `updateSettings` publishes recheck
  `settingsLandedSeq`; malformed `settings_get` in `loadAll` sets
  `loadFailed`; TrayApp timer/focus/unmount guards; updates
  subscribe-replay + notify supersession recheck + publish-tail
  revalidation after close reentrancy; `propertyWriteKey`
  separator-terminated with store slicing sites updated. feedback,
  mockTauri, hooks, main verified clean for their R55 slices.
- **Views A**: SettingsView guarded fpsCap + setSummary clears on
  non-object; PhotosApiView drawn-next id normalization parity,
  guarded CaptionControls, guarded get-new-photos wait, plain-copy
  `guardedResolvedPhotoFor`, single-snapshot live rechecks;
  SteamWorkshopView guarded trackers + string workshopId gates +
  single `loadWorkshopTab` read; AllWallpapersView guarded count/find/
  trackers/clear-search/offline-retry rAF finally; MonitorsView
  backup-import gates (picker/clone/lock-screen, reactive disabled),
  `showsOptions` prefix-keep, `snapshotMonitors` id dedupe;
  PlaybackBar reactive `backupImportingNow` + drawn-disconnect token
  invalidation; WorkshopBrowser render-path positive page clamp (fetch
  guard, flushed-jump bound, label-before-dedupe verified R54);
  WallpaperCard/VirtualGrid guarded activeElement/computed-style/
  trackers. SteamAuthModal verified clean.
- **Views B**: PlaylistsView export dup-presetId refusal, import
  duplicate-count disclosure in all mixes, canonical-null slug drops
  counted, draftDirty/draftExisted store-baseline parity, export
  raw-length pre-checks, rollback missing-count on fresh-read throw;
  PlaylistEditor accepts unknown transition types (backend fallback
  parity), length-bounded index loop; SourceDetails/Drawer
  post-confirm fingerprint+existence rechecks, non-empty string
  geometry ids, `drawnMonitorId` '' fallback, diagnostics matched-key
  cache, settle effects preserve had-focus while focused;
  PropertyInspector guarded options/isArray, snapshot-only picker,
  Infinity→10000 combo cap, >4096cp/non-finite-f32 sanitize drops,
  `safeString` localization; ContextMenu fieldset-`:disabled`,
  valid contenteditable fallback values, generation-tokened CE host
  cleanup, pending check after disabled return; Feedback
  birth-keyed dismiss/prune/selection/focus-held; useModalFocus
  flat-tree `isModalDialogStop` pending scan, nested `tabbableInInner`
  throw propagation, tracker-candidate focus-throw clearing.
- **Hosts**: desktop_host post-GPU blocked-arm heap release +
  success-arm replay currency/blocked recheck before swap; host
  `SpanSourceSnapshot.transition_secs_direct` provenance end-to-end;
  tray rebuilt-popover double-failure `close()` teardown; controls
  `next_on_monitor` recheck re-derives advanceability from fresh
  contents/reset/index; wallpaper_webview `ready_token_script`
  native-timer capture + scheduled latch cleared on exhaustion.
  scheduler/power/smart_pause/lib verified clean.
- **Backend**: main.rs `base_verbose` reset at depth-zero directive
  commas, `{` ends span name at any depth; data_dir byte-preserving
  mapped-link rebuild, wide-unit junction names, all-separator roots;
  monitor trimmed wallpaper_id at entry, Application rollback restores
  source + `current_photo_id` atomically, photo installs recheck
  routing after `accent::photo_shown` inside the routed lock,
  `monitors_list` single span capture; backup favorites seen-claim
  after charge, missing-workshop candidate workshopId skip; library
  canonical-spelling gone-sweep recognition + non-owned
  completed-delete persist retry; steam absent-target unreadable
  backup never installed/consumed, newest-readable-or-none stale
  selection everywhere, `.deleted-generation.tmp-*` excluded from
  recovery; photo_caption ExifIFD latch requires decoded known tag,
  Cf format/bidi chars stripped in `clean_title`/`ascii`; core lib
  kept-backup distinct-from-tmp at all three recheck sites; playlist
  delete drains queued successor refresh before return, later passes
  revisit resurrecting monitors, claim-check rewrites dangling
  sources to PhotoApi fail-closed; scene_runtime group-key seeding
  reserves layer keys + literal group names. Slice-97 Rust legs
  landed (monitor rollback, playlist deadlock/successor, steam
  consumed-gate/tmp-marker). photo verified R53/R54-present.
- **Platform/playback**: preload recordDelivery splice-before-read
  sequencing (captured seq), replacement delivered-set clear moved
  before final rechecks, Added identity-check staleness rechecks,
  fallback-wrapper generation recheck after final Since check,
  Removed-leg Added-handler replacement recheck; playback thaw
  resume stamp-checked removals, prototype-wrapped play rejection
  playGen guards (+reattach twins), `fireTimer` generation/handle
  check. windows_video RESOURCELOST ordering verified R54-present.
- **Renderer**: shader_preprocessor scalar bool/bvec std140 packing,
  provable-condition evaluation in define/const collection (shared
  tri-state activity evaluator), vector-index texcoord scalarization,
  multi-sign/comment-skipping left-operand signs; shader_compat
  typedef-alias resolution threaded through bools/decl_types/widths/
  fn-return scans, alias≡canonical in `record_sv`, alias declaration
  typing, bare-bool index resolution, member-`typeof` guard verified,
  comment-masked localize peek (budget 64); scene_graph live
  attachment-name + perspective eye/center/up re-resolution;
  scene_assets/camera bare-object `unwrap_objects`, complete
  `WRAPPER_DATA_KEYS`, authored-path sane scale→1, sole-array
  condition flattening, positive model dims, sole-`value` constants
  gate; compositor `fx.direct` clearing rebuilds the FboA base pass
  (`direct_base_pending`) before clearing, predecode `big` from
  header dims at fetch; particles filler defaults (Around speedmax 0,
  distancemax (256,256,0), directions (1,1,0)) with R54 items pinned
  (per-axis minima, mapsequence/Between/Around gates, colorrandom,
  angular speed, sphere radius); text key-tables fingerprint
  per-range budget shares, puppet `b_num` capped at `bones_num`;
  photo_overlay whitespace-only fields absent in layout; clouds
  drift wrap, reflection mirror clamp; smoke kawase progress-0.25
  distinguishing assert, posed puppet multi-pixel asserts, model
  materials over bright backdrop. Slice 88 (WGSL blending) final clean.
- **Steam/photo/we/audio**: browse foreign end-tag in-select-in-table
  bounded by innermost template; commands.rs core-assets marker
  writes via `write_bytes_no_follow`, guest last-mirror cancel
  labelled cancelled, unpack duplicate entries last-wins;
  scene_schema sole-root/sole-flatten placeholder gates (generic
  `sole_root_unwrapped`); we binary PNG keyword string peak twin +
  GIF 1.5× growth transient; decoder iTXt rejected-chunk string
  charges, extended-XMP assembly charge reset, H-ratio upsample_dest
  resize charge, `UnfilteringBuffer` prescan charge; photo-api queue
  orientation column rewritten from inspected dims; scripts
  help/version tokens not consumed as flag values at separate-value
  sites (bundle age guard + version escape-decode verified present);
  browse identity/local_import/guest folds verified R54-present.
- **Scenescript**: scanner consumes `<<`/`<<=` as one operator token
  before the HTML-open check (R55 slice-79 High payload
  `let a=16<<!--c54,…2000 names…` now caps in eval/Function, module
  prescan stays native-rejected); `__isHtmlClose50` backward search
  continues past fake `/*` in comment bodies to the real opener
  (LT snapshot, quote-stop, line/HTML-comment candidate discards);
  `__sawLTsinceToken48`/`__restrictedLT46` restored at block close
  for all consumers; `__declAsiPop52` genuine-keyword
  (`typeof`/`extends` + `!prevIsValue43`) test before the
  expression-complete gate. Serial suite 189 passing.
- **Tests/CI**: +59 npm tests (2187), new `tests/round55ce.test.tsx`
  (rendered CE verify-first/mutation legs). Slice-91/92/93/94/95/96
  legs landed (import epoch + tombstone witnesses, sync-throw
  refresh, span delete-scrub twin, index-restore witnesses, hostile
  captures/merges, spy identity hygiene, resume-retention twins,
  popover Tab-cycling gathered legs, pending-root scan legs, dedupe
  stage-ordering/global/NEL-FEFF/null-taxonomy legs, CE shadow
  retarget, page-0, blank-label tag legs, duplicate-null suppression,
  beyond-last+draft stepping, offlinePhotos sanitization, Tray Hide
  cancelled, gpuPicker modifier type-ahead). Slice-98 harness: stub
  wf-cf redefine throws before landing (shadow sync gated on define
  success), frozen-read check reordered before item-gone suppression,
  symbol set-only accessor reads return undefined; 5 new legs.
  CI predecessor-tag `git tag` failures now fail closed (captured
  output + exit check at both sites).

## Residuals carried

Windows full-workspace compile unverifiable here (per-crate
windows-msvc checks used); GUI runtime audit-only; scenescript
round35 parallel-load flake (serial passes); particles boids/path
operators unimplemented (documented since R49); main.rs braced
\p{two-letter} categories stay verbatim (upstream tokenizer
limitation, documented R52); updates `onUpdateChange` replays only
when a current/live or previously-notified value exists (a
never-notified fresh module does not replay an implicit null —
subscription-count semantics preserved, documented at integration);
all round-54 documented residuals carry forward.
