# Code-review round 17 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 16 (`5437b07`).
Process: 100 fresh read-only slice reviews (batches of 25), nine parallel fix
agents with disjoint file ownership, then main-agent integration. Confirmed
clean slices: 5 (updates), 6 (IPC types), 11, 16, 19 (SteamAuthModal),
31 (lib tray gate), 32 (db.rs), 34 (models.rs), 36 (desktop surfaces),
45 (updater), 48 (tray.rs), 53 (gpu_select/secrets), 54 (photo_preview.rs),
57 (photo queue), 60, 62 (windows desktop/video), 64 (policy/cursor),
66 (memory.rs), 77 (timeline/json), 86 (we-formats core), 87 (scene schema).
The remaining slices reported findings; several slices initially appeared to
be missing from batch 4 and were re-run fresh (77, 79, 84, 86, 87, 90, 92,
93, 95, 99, 100).

## Verification (at integration)

- `cargo test --workspace --locked` — 1317 passed, 0 failed, 1 ignored
  (round 16: 1293)
- `npm test` — 805 passed (24 files; round 16: 791)
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied (no further changes); Windows-only bodies
  rustfmt-parsed and signature-audited against vendored windows 0.62.2
  (no MSVC toolchain here); `node --check` clean on edited scripts via
  extraction tests.
- `Cargo.lock` changed intentionally and minimally: keyring
  `linux-native-sync-persistent` feature (+`dbus-secret-service`,
  +`linux-keyutils`, Linux-only) and scenescript `+rand 0.8.8` (existing
  workspace dependency). No version bumps.
- No untracked scratch files in tree (sole new file:
  `src/components/settingsBusy.ts`, part of the fix).

## Integration work (main agent)

- Verified the combined diff is confined to the nine agents' owned files
  (44 files + 1 new), reviewed the `Cargo.lock`/manifest/plist/CSP diffs
  above, and ran all gates on the settled tree — no test-pin rewrites were
  needed this round: the tests agent's pins aligned to the behavior the
  production agents landed (store trust-playback contract, landing-sentinel
  tombstone tests, view lazy-load expectations).
- No other integration edits: cross-cluster callsites (settings-busy gate,
  gated photo settings saves) were wired by the owning agents.

## Cluster outcomes (condensed)

- **Store/feedback/mock**: token-strict confirm settlement (single-pass
  snapshot reads, token+id matching, settled-checks inside the publish
  updater, token-presence orphan settling); `safeConfirmShape` now requires
  string `confirmLabel` and malformed queued confirms are dropped instead
  of blocking; per-id delete generation counters close every tombstone
  re-delete blind spot (re-deletes of already-tombstoned ids,
  `importLocalWallpaper` in-flight capture, changed-event flush only on
  proven row intactness, no unconditional recovery drops); settings
  serialization hardened with arrival/write-seq attribution (`loadAll`
  notes under read-start seq, stale payload fallbacks cannot overwrite
  later writes); mock serde parity (externally-tagged unit-enum map forms,
  Option JSON-drop semantics incl. blank/>256-byte monitor-id validation,
  full-fingerprint application trust recomputed at spawn).
- **Views**: slice-9 PhotosApiView fully fixed — settings writes routed
  through a gated wrapper honoring the backup-import gate (shared via the
  extracted `src/components/settingsBusy.ts` registry), pending gates on
  source/Featured-only controls, refill gates on catalog Add/album
  form/storage slider (debounce + unmount flush recheck), null-settings
  placeholders for `PhotoTransitionControls`/fit hint/downloads subtitle;
  Feedback UI hardened against malformed seeded entries (snapshot-once
  rendering, safe dispatch wrappers, guarded error text); modal-focus
  nested-popover invoker parenting (`scopeParent`) so empty intermediates
  pass through at anchor positions.
- **Backend commands/core**: legacy alias canonicalization moved into core
  `AppSettings::sanitize()` (idempotent with the app layer); last two
  non-test `expect`s removed; `featured_only_persisted` population,
  internal `photo_installed` wiring, and the trust fingerprint
  (spawn always re-hashes; raw-id lookups) verified already-correct.
- **Hosts**: span-resurrection hole closed (missing source eligible only
  when connected; same guard in `routed_entry_id`); diagnostics suppression
  unified into `suppress_empty_diagnostics` keyed on current (not
  last-sent) non-empty copies — the stranded-scene-list bug is fixed;
  sound-resume volume blip zeroed; connected-monitor set primed at setup;
  manual-rotation lock contract and `photo_preview.rs` verified intact.
- **Platform**: detached-releaser path now `removeObserver:`+pauses before
  dropping players; five OS-value panic sites hardened (class-name
  `.min(len)`, registry rollback slice match, display-config count bound,
  MF buffer null check); SDK-selector and store-before-dispatch invariants
  verified against local headers.
- **Renderer**: text glyph pre-check mirrors the real composite parser
  (args consumed only with XY flag, truncated records dropped, stack
  bounded, endpoints confined to the glyph, `loca` bounded); sprite frame
  cap 65536; puppet t-1 phantom successor exemption closed (credible-id
  or nonzero-`unk` required) with documented residuals preserved;
  `cursor_event_js` pierces open shadow roots with `composed:true`;
  shader_compat cast/postfix RHS guard on comparison-mod rewrites.
- **Steam/photo**: `local_sync`/`local_import` symlink/TOCTOU hardening
  (no-follow regular-file opens with handle identity, canonical
  containment for previews, bounded 2s watcher join, `install_lock`
  serializing recovery vs install, marker `create_new`, finish validates
  before previous copy is deleted); guest-download CRC sample bounded by
  declared size. New regression tests for each.
- **Scenescript**: regexp zero-repeat atoms no longer reset adjacency
  tracking (catastrophic-backtracking chain rejected); timers capped at
  1024 and purged eagerly for disabled slots; ghost `__layers` tracked by
  a closure-private owner map and skipped per frame; host token is now
  32 bytes from `OsRng`; stamped continuations check creator tombstone;
  audio detach blame attributed to the transferring slot; layer-object
  wedger transitions tracked so the freezer (not the owner) is blamed;
  handler arguments deep-cloned (depth 16 / 2048 nodes, bounded).
- **Tests/scripts/config/CI**: keyring Linux persistent backend (mock-store
  credential loss fixed); CSP `base-uri 'self'` (`'unsafe-inline'` styles
  retained — load-bearing for ~160 inline style props); entitlements split
  documented infeasible (Tauri exposes one bundle-wide entitlements file;
  sidecar pin binds to this plist); `release.mjs` TOML int parser
  (all underscores stripped, `0o`/`0b` handled); CI `shell: bash` on
  fmt/clippy step, unsigned-build failure on missing signing secret,
  git-log failure no longer masked; README smoke snippet and test-gate
  docs corrected; store/views/download test gaps closed (trust
  park/confirm coverage, `playbackNext` contract row, fired
  `monitors://changed`/`photo-queue://updated` handlers, landing-sentinel
  absence waits, mock return-shape pins, vacuous Try-again/tray fixes,
  MonitorsView clone/lock-screen legs, GPU/context-menu/download legs).

## Residuals carried (unchanged, documented)

Scheduler in-flight tick/cloned-draw brief stale shows (confirmation
correctly withheld, immediate replan); tray pending trust lost if popover
webview destroyed at 60s idle; macOS top-frame navigation frame-blind;
persisted per-origin grants bypass deny handler (Tauri limitation);
playback token race only if backend injection absent (init script injects
first); Timeline `play()` has no production caller; preset creation
snapshots whole backend row (no subset IPC); per-monitor refresh rates
report primary's rate; Windows lock seeding best-available; scenescript
await-resume hangs stay neutral-attributed (QuickJS has no creator hook),
BigInt operators (`**/*/%/<<`) have no JS pre-check hook (bounded only by
64MiB memory limit + interrupt polling; constructor/toString/asUintN are
capped), regexp differently-spelled backtracking and JSON accessor-depth
remain beyond the pattern/subject/shape guards + depth pre-scans now in
place, thenable assimilation unstamped, unclonable exotics in handler args
shared but deep-frozen; puppet empty-first-name resync ambiguities
(documented id=256, id≤39-'x', and t-2 byte-identical cases); shader_compat
untyped-operand int modulo still rewrites to `mod()` and comparison-`mod()`
covers guarded simple shapes; additive blend saturation bounded by
fragment ±32752 clamps (hardware blend-unit accumulation past 32752 toward
f16 overflow remains; final blit clamps); VP8L meta-group counting bails to
unknown for transformed/>1Mpx entropy streams; Windows photo-preview hash
cache always rehashes (no ctime); animation objects refusing own-property
pause wrapping keep pre-fix playback behaviour; preload own setter-only
accessors cannot deliver read-back values (documented in code); memory
on-demand ancestor capture fails closed on uncapturable ancestors
(stricter than direct-parent path, by design); feedback `safeSet` residual
(zustand applies state before notifying, throwing external subscribers
abort that pass); diagnostics keyed by wallpaper alone in frontend
(backend suppresses empty cross-monitor emissions to compensate); VFS
square-block kana/digit+点 (3300–3370) unfolded (no ASCII fold);
scene-schema over-deep nesting inside a kept member drops that member;
CFF CID per-FD local subroutines fail open in glyph pre-check (length cap
+ globals still apply); lock-screen span-source read remains a separate
host lock; main-app entitlements necessarily carry the sidecar's
`allow-jit`/`disable-library-validation` (single bundle-wide plist, see
Entitlements.plist comment); Windows-target compilation remains
unverifiable here.
