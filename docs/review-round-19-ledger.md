# Code-review round 19 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 18 (`ffec504`).
Process: 100 fresh read-only slice reviews (batches of 25), nine parallel fix
agents with disjoint ownership, main-agent integration. Clean slices (37):
2 (App), 6 (IPC types), 11 (SteamWorkshopView), 17 (PlaybackBar),
18 (WallpaperCard/VirtualGrid), 21 (imports UI), 26 (main.rs),
27 (lib setup), 28 (state.rs), 29 (app models), 30 (data_dir/protocol),
32 (db.rs), 34 (core models), 37 (desktop render loop),
45 (updater cmds), 47 (audio_bridge/controls), 48 (tray.rs),
52 (runtime cmds), 53 (gpu_select/secrets), 54 (photo_preview.rs),
55 (core lib), 56 (core repo/error), 58 (photo client/limiter),
60 (photo lib/error), 62 (windows platform), 63 (macOS platform),
65 (application/discovery), 66 (memory.rs), 67 (wpe/preload),
68 (renderer lib/diagnostics), 75 (sprite/math/model3d/photo_overlay),
77 (timeline/json), 81 (guest download), 83 (workshop id),
87 (scene schema), 93 (views tests), 99 (scripts). The other 63 slices
reported findings.

## Verification (at integration)

- `cargo test --workspace --locked` — 1419 passed, 0 failed, 1 ignored
  (round 18: 1361)
- `npm test` — 876 passed (25 files; round 18: 845)
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied; Windows-only bodies rustfmt-parsed and
  signature-audited. The round-18 Windows compile break in
  `truongpaper-steam` (nightly-only `volume_serial_number`) was fixed with
  stable APIs and verified by compiling the identical snippet for
  `x86_64-pc-windows-msvc` in a scratch crate; the platform crate also
  passes a windows-msvc check directly.
- `Cargo.lock` changes intentional: keyring crypto deps already in,
  flate2 (photo-api/we-formats PNG ancillary bounds), steam `windows`
  feature for stable file-identity APIs; 16 dead deps removed across
  8 manifests; two dead npm plugin deps removed previously.
- No untracked scratch files in tree. New files are part of the fix:
  `LICENSE` (MIT text — the manifests claimed MIT with no license file),
  `tests/workshopBrowserFocus.test.tsx` (round 18).

## Integration work (main agent)

- `SteamAuthModal.tsx`: the tests agent's 2FA-autoFocus pin exposed a real
  production gap — the password→2FA form swap reuses the password input's
  DOM node, so React's mount-only `autoFocus` never fires on prompt
  arrival. Added an arrival effect focusing `twoFaInputRef` when
  `need2Fa` appears; the pin now passes (876/876).
- No other integration edits; cross-agent callsites (gated settings
  wrapper, bulk album upsert API, SteamAuthModal focus tracking vs the
  arrival effect) settled cleanly on the combined tree.

## Cluster outcomes (condensed)

- **Store/feedback/mock/updates**: trust occupant evicted on landings +
  superseded checked before recording trust; refreshLive photo-landing
  guard; authoritative sync merge; download re-list retry with surffaced
  failure; migration retry set + seq-guarded final list; token-strict
  `answer()` (WeakMap only) + allocation bail on unstable snapshots;
  mock parity (stored `addedAt`, playlist/none `transitionUsed`, Rust
  error texts, monitor-id validation order); guarded `onProgress` +
  synchronous single-flight reserve in updates.
- **Views**: tray `ErrorBoundary`; 2FA ack focus re-park; missing-workshop
  presence = in-library only; native-setter paste fallback + empty-clipboard
  no-op; bounded Get-new-photos wait; shared cancelling registry +
  touch/scroll away tracking + refilling-gated Retry + O(n) preview map;
  modal-focus popover Tab order, host-scope interleaving, `alertdialog`
  stops, sequential tabindex=-1 exit, contenteditable scroll-stop,
  `!important` reading-flow, exact-tree trigger passes; gated photo
  filter in SourceDetails + delete/draft/drawer focus fixes; fingerprint
  core stripping + settled-boolean busy state in Feedback; guest-probe
  publish-on-settle + originating-button refocus; trim-before-slice names;
  clone/trust label freshness in MonitorsView; PlaylistsView
  `playlistsLoaded` gating + rollback-key disclosure + heading focus
  fallback; PropertyInspector image source/fileType/scene-case/null-default/
  shortcut/split-bool fixes; surrogate-safe + dot-encoded album URLs.
- **Backend/core/lib**: tray desktop list pruned to verified
  StatusNotifierWatcher-shipping desktops (pantheon/lxde/mate/budgie/
  cinnamon/deepin/gnome excluded — irreversible stranding outweighs
  lost close-to-hide); Windows fingerprint bound to content (memo off,
  spawn re-hash of exe+companions) + script-host companion extensions;
  settings effects rechecked under lock with live values; import cleanup
  ownership/live-row checks; checked marker times + saturating generation;
  release-set union; sibling-aware cached-photo removal; PhotoApplyGuard
  on locked rotation; bounded blacklist clear; blurhash pairing; installed
  -attribution resurrection check; bulk album upsert (one pass, legacy
  merge); backup refresh shutdown gate + live-monitor filter; spanned
  volume default fix.
- **Hosts**: per-display span-size gating; stash carry-forward across span
  source changes; symlink-following content revision; caption LRU eviction;
  playlist-revision confirmation recheck + seeded restore index; announced
  power seeds on console connect; partial-enumeration preservation in
  smart pause; pull-before-error cursor dispatch; suspend outcome currency
  checks; structural load-script classification; accent drawn-entry
  verification; EXIF fill bytes; brand title-casing.
- **Platform/preload**: locale POSIX suffix/private-use/extlang promotion;
  transparent layered window exclusion; thi guarded thaw replay;
  detached-media pruning; rIC wrap; seek traps (currentTime/prototype/
  idle-finished); SMIL unpause wrap + paused-seek preservation; reveal
  once-guard per document.
- **Renderer**: CFF2 container precheck (fail-closed) + charset/loca/INDEX
  -work charging; puppet per-candidate NUL tracking; particle reconcile
  kind/scale; shader_compat 8 fixes (call-arg bools, bracket comparisons,
  ternary call/cast operands, scalar varying width, uint/bvec decls,
  struct-typed non-constants, vec texture truncation, shift/bitwise
  contexts); shader_preprocessor per-stage const-int merging before
  sizing, branch-varying const exclusion, statement splitting,
  remainder-preserving stripping, memoized includes, overflow-poisoned
  arithmetic; effect_chain fbo scan caching; compositor carrier charging;
  std140 packing parity; MP4 walk cap; object-count ancestor bounds;
  single-clone downscale; scene_graph read/scan/allocation trims;
  VFS-identical project-path folding; cursor buttons tracking; exact
  part-temp matching; shader fit/zoom/dest-space fixes (Blur-Dissolve,
  FitBlur, refraction, Liquid Glass displacement).
- **Steam/photo/we-formats/audio**: DepotDownloader 3.4.0 prompt/failure
  markers verified against the pinned binary's strings (2FA/email hang
  fixed); bootstrap completeness sentinel; pre-clear stderr failure scan;
  stable Windows file identity (compile break fixed); watched-root identity
  sentinel; marker cleanup on rename failure; dangling-symlink dest unlink;
  account-scan visited set; single-pass browse marker context;
  attempts-counted audio candidates + decoded pre-bounds + aggregate
  decoded cache; object-id live matching; mode-aware finished-Single
  clearing; queue empty-deck verdict; SOF2 coefficient + PNG ancillary
  (measured iCCP, compressed zTXt/iTXt, tEXt/eXIf) + JPEG APP header
  charges; linked-branch VFS fallthrough; remaining UTS#39 ignorables;
  VP8 dims any-inequality rejection + dual-interpretation partition charge
  (probe flag matched spec — charge max instead); embedded PNG/JPEG
  peak charging.
- **Scenescript**: staged collect snapshots commit-on-receipt; segmented
  ghost skip store (65536) + creator strikes; consecutive handler-strike
  clearing on success/re-enable; per-callback media-idle blame with
  continuation; per-slot-per-frame slow dedupe; ERR stringify-before-delete;
  ownerless collect slot clearing; cursor-world before timers.
- **Tests/scripts/config**: 16 dead deps removed; LICENSE added; release
  endpoint fail-fast; root version inherited; README signing text corrected;
  slices 91/92/94/95/96/97/98 legs (settle not-steal, disable-blur,
  retry timing/restart/dialog pins, restored-selection suppression,
  cancel-login settlement, guest-availability branches, CancelledError
  silence, probe preservation, stale-completed, pagination boundaries,
  clamp rects, reload-failure guard, placement flips, number-field paste,
  surrogate/dot slugs, caption copies, implicit defaults, spaced-dot,
  modifier loop, playback harness SMIL/null-documentElement/tagName/Attr/
  clipboard fidelity).

## Residuals carried (unchanged, documented)

All round-18 residuals carry, plus: settings post-lock effects now apply
under lock with live values except `accent::refresh` (re-reads live
settings itself; a recheck-then-apply window remains there by necessity);
smart_pause Windows partial-enumeration gating uses double-confirmation
(the platform crate's completeness snapshot is crate-private); core-assets
bootstrap marker writer is backend-owned (`steam.rs` caller adoption
pending — the completeness check covers it today); VP8 partition probe
charges the max of both flag interpretations (spec-verified nested read is
the primary); embedded-image PNG/JPEG charges mirror photo-api bounds
locally (constants must stay in sync); lone-surrogate slugs sanitize to
U+FFFD in URLs; Windows-target full-workspace compilation remains
unverifiable here (per-crate windows-msvc checks pass where build scripts
permit).
