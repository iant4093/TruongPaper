# Code-review round 27 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 26 (`2acc6c1`).
Process: 100 fresh read-only slice reviews (batches of 25), ten parallel
fix agents with disjoint ownership, main-agent integration. Clean slices
(47): 1 (bootstrap), 5 (updates), 6 (IPC types), 10 (SettingsView),
11 (SteamWorkshopView), 18 (WallpaperCard/VirtualGrid), 19 (SteamAuthModal),
21 (imports UI), 22 (PlaylistEditor/PresetBar), 26 (main.rs),
27 (lib setup), 28 (state.rs), 29 (app models), 31 (tray gate),
32 (db.rs), 33 (library cmds), 34 (core models), 36 (surfaces),
41 (monitor rest), 43 (playlist/backup), 47 (audio_bridge/controls),
48 (tray.rs), 50 (scene/preview), 52 (runtime cmds), 53 (gpu/secrets),
54 (photo_preview.rs), 55 (core lib), 58 (photo client/limiter),
60 (photo lib/error), 61 (platform clock), 62 (Windows platform),
63 (macOS platform), 65 (app/discovery), 66 (memory.rs),
68 (renderer lib/diagnostics), 72 (particles), 73 (graph/camera),
75 (sprite/math), 80 (steam sidecar), 81 (guest download),
83 (workshop id), 85 (account store), 86 (we-formats decoders),
93 (feedback tests), 94 (round tests), 98 (test setup),
100 (CI/README). The other 53 slices reported findings.

## Verification (at integration)

- `cargo test --workspace --locked` — 1658 passed, 0 failed, 1 ignored
  (round 26: 1632)
- `npm test` — 1100 passed (28 files incl. new applicationTrust suite;
  round 26: 1061)
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied; platform-crate windows-msvc check passes.
- Local-only note: `stash@{0}` ("r22wip-check") remains unapplied and
  intact; tree supersedes it.

## Integration work (main agent)

- `steamLogout` now clears `authModalOpen` (the round-27 store test pin
  exposed that the modal stayed open after sign-out).
- `tests/photoLinks.test.ts`: shell-open regex pin updated to the widened
  packaged-build pattern, with scheme-based negative controls.
- `tests/mockTauri.test.ts`: pool-retire leg updated — `photo_add_album`
  now refills and draws like Rust, so the re-enabled album draws the queue
  head instead of leaving the runtime empty.

## Cluster outcomes (condensed)

- **Store/feedback/mock**: cache-limit mirror clamped + sequenced with
  merge-on-rollback + converge-on-eviction-error; dropped showList landing
  promotes trust queue; incomplete-snapshot token tracking (no ask can
  hang); version-rechecked promotion loops; mock album refill, shadowed
  playlist-delete skip, playlist transition emits, drawn-source blacklist
  reporting, map-form id type checks.
- **Views (A)**: albums failed banner in all modes; settle-key cleared on
  backup-gate throw; dismiss rAF away recheck; per-monitor picker seq;
  MonitorsView writes through the backup-import gate + saving counter.
- **Views (B)**: pendingNavFocus drawer guard; duplicate tag on rollback
  rethrow; already-saved albums disclosed; Feedback unknown-state trust
  eviction fixed, live-aware shownIds prune; ContextMenu window-level
  repeat swallower with blur/timeout cleanup, modifier/IME bails, field
  drift live-disable + verify-abort, editable-opener keyboard opens keep
  focus; PlaybackBar per-target retry gating, cross-display clearance
  subscription, aria-busy consistency; WorkshopBrowser preserved tag
  groups on error; PreviewModal Steam-default finish origin;
  PropertyInspector full string-materialization charging, capped linear
  markdownPlainText, image auxclick, stripped-label key fallback;
  SourceDetails stale-base park reseed, unmount claim release, token-
  guarded reject toast; useModalFocus ancestry-ordered batches, layer-
  stack topmost inert, scope-contained restore fallback, first-SUMMARY
  + verified prevUsable, seq-resolved disconnected anchors, descendant-
  scope focusin exclusion, computed reading-order inheritance.
- **Hosts/scheduler**: landed-keyed chain refresh; span-source transition
  propagation to chain previous; guarded targeting loop; atomic routed
  snapshot per drain (`routed_group_entries`); retain-on-empty-geometry;
  span_notified retain-current pruning; core evictor confinement.
- **Backend**: same-folder migration no-op; updater rechecks under lock;
  code-container fingerprint extensions; command-side eviction confinement
  exclusions; lock-screen pending-flag sync; steam rollback DB undo;
  macOS relaunch open-status handshake + direct-spawn fallback;
  caller-named quiesce warnings; last-real-decision pause replay; signed
  SRATIONAL; 5s-TTL accent primary cache; widened shell-open regex +
  `https:` img-src CSP.
- **Platform/preload**: pre-cover natural-opacity capture; onscreen-window
  filtering (CGWindow.h-verified); audio singleton replacement; shuffled-
  bag random files with boundary rule; `''` miss; async isolated random
  callbacks; all-component color validation.
- **Renderer**: brace-aware declarator splits; struct-field typing for
  bool targets; qualifier parity (static/flat/interpolation) across scans;
  bool-literal + signed splats; sign/paren/postfix-loop int-ctor unwrap;
  bare-keyword/brace uniform starters; reachable invisible descendant
  clearing; Model/Particle resize rebinding; depth sub-budget refresh;
  mode-20 subtract; span-aware fitted sample; streamed CFF offsets;
  axis-scaled gvar charges; blend-scalar charges; iframe-piercing cursor
  events; depth-accounted salvage probes.
- **Steam/photo/we/audio**: indexed below-depth rposition; spec scope
  lists (button/list-item/table) unified across stacks; `search` closers;
  any-other pop-through with special blocker; applet clauses; queue floor
  exemption; JPEG growth-peak charge + streaming SOF inspect for >64MiB +
  global segment cap; decoder-aligned iCCP prescan; stranded-aside-safe
  local import; Value wrapper unwrap + repeated BOM + depth-retry salvage;
  capacity+len iCCP inflate charge; correct blend modes 3/4/8/13/20 +
  guarded helpers (both header copies); WAV LIST, ID3v2 frame, and
  OggFLAC/OpusTags metadata-length gates; legacy FLAC offset 13.
- **Scenescript**: variable-width inner quantifier detection; persistent
  drain strikes with central counting + tombstone disable; guarded
  async-init deadline; delta-charged retained cap.
- **Tests**: gated relaunch leg; authModalOpen pin; drawer-visibility
  scoping; Library return from Photography; All≠Videos Neon; DISPLAY-2
  Next pin; stage cover-remove-after-throw legs; stale-emptied same-task
  legs; SMIL throw-retention legs; activeMedia volume pin; pause-
  replacement leg; rIC stamp/countdown legs; descendant shadow queries +
  legs; track-time source-map isolation; full Settings control driving;
  pause-shortcut editing; partial-restore variants; trust-decline legs
  (4 surfaces); settingsBusy gate pins; direct applicationTrust suite
  (dedup/shortcut/swap guard); JSON-drop patch legs; dialog-cancel legs;
  same-tab re-click pin; pager signature/beyond-last legs; installed-
  landing focus leg; failed-start origin leg.

## Residuals carried (unchanged, documented)

All round-26 residuals carry, plus: accent primary cache adds up to 5s
redesignation lag (TTL) in exchange for removing per-frame main-thread
hops; macOS relaunch final `open` exit code is only actionable by the
surviving helper (parent handshake covers readiness, helper falls back to
direct spawn); CSP `img-src https:` widens image loading to any https
host (scripts/connect-src unchanged); shell-open regex remains anchored
scheme-based validation (plugin-side); photo-cache confinement treats
missing files as unconfined at the command layer (row restore posture);
queue floor exemption can still spend limiter budget on floor downloads
after the daily cap by design; the local `r22wip-check` stash remains as
an unapplied backup (tree supersedes it); Windows-target full-workspace
compilation remains unverifiable here.
