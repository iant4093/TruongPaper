# Code-review round 18 — ledger

Branch: `review/100-slices-round1` (PR #44), on top of round 17 (`d567ef4`).
Process: 100 fresh read-only slice reviews (batches of 25), nine parallel fix
agents with disjoint ownership, main-agent integration. Clean slices (37):
2 (App), 5 (updates), 6 (IPC types), 17 (PlaybackBar), 18
(WallpaperCard/VirtualGrid), 19 (SteamAuthModal), 26 (main.rs),
27 (lib setup — registry verified exact across lib/ipc/build/capabilities),
28 (state.rs), 29 (app models), 31 (tray gate), 32 (db.rs),
34 (core models), 40 (monitor trust/spawn), 45 (updater cmds),
47 (audio_bridge/controls), 48 (tray.rs), 49 (accent/photo_caption),
52 (runtime cmds), 53 (gpu_select/secrets), 54 (photo_preview.rs),
58 (photo client/limiter), 60 (photo lib/error), 61 (platform clock),
62 (windows platform), 64 (policy/cursor), 66 (memory.rs),
68 (renderer lib/diagnostics), 72 (particles), 75 (sprite/math/model3d),
77 (timeline/json), 80 (steam sidecar/commands), 83 (workshop id),
85 (account store), 87 (scene schema), 97 (feature tests),
100 (CI/README). The other 63 slices reported findings.

## Verification (at integration)

- `cargo test --workspace --locked` — 1361 passed, 0 failed, 1 ignored
  (round 17: 1317)
- `npm test` — 845 passed (25 files; round 17: 805)
- `npm run build` — clean (typecheck + Vite)
- `cargo fmt --all` applied; Windows-only bodies rustfmt-parsed and
  signature-audited (no MSVC toolchain here).
- `cargo clippy -p truongpaper-scenescript` — clean after removing a
  pre-existing soft hyphen (U+00AD) and ellipsis in the bootstrap string
  comment at lib.rs:67/72/1339 (`invisible_characters` deny).
- `Cargo.lock` changes intentional: keyring `crypto-rust` feature
  (+21 pkgs for encrypted Secret Service sessions) on top of round 17's
  Linux backend. `package-lock.json`: two dead Tauri plugin deps removed.
- No untracked scratch files in tree (sole new file:
  `tests/workshopBrowserFocus.test.tsx`, part of the fix — the focus legs
  cannot live in workshopBrowser.test.tsx because earlier fake-timer tests
  there permanently kill global rAF).

## Integration work (main agent)

- Removed the invisible characters tripping clippy's deny-by-default
  `invisible_characters` in scenescript's bootstrap string (U+2026 at
  :72, U+00AD inside "unattribute" at :1339) — comment-only.
- No test-pin rewrites needed: the tests agent aligned pins to the
  behavior the production agents landed (mock favorites counting, tray
  landed-check via fake refreshLive, playback harness fidelity). The
  views agent's one full-file `workshopBrowser` focus timeout is resolved
  by the dedicated focus test file (845/845 on the settled tree).

## Cluster outcomes (condensed)

- **Store/feedback/mock**: settings queue seq-compare + confirmed-write
  tracking (deferred vs direct payloads, double-failed intervening writes
  no longer drop queued backend changes); `wallpaper://changed` halves
  suppressed for tombstoned ids; scrub restricted to containing playlists;
  token-strict (WeakMap-only) feedback presence, version-rechecked ask
  allocation/publish/settle updaters, snapshot id preservation, toast
  shape validation + occupied-id skipping, guarded `toast.*`/`confirmAction`;
  mock parity (unconnected monitor accepted like Rust, per-target failure
  collection, playlist-delete source restore + error, stored `added_at`
  preservation, starred-only favorites count).
- **Views**: tray boot catch + fallback UI; ContextMenu number/email paste
  fallback; Feedback fully guarded selectors + retry-safe eviction +
  undo-flight focus clear + modal dismissal fallbacks + bannerFocusHeld
  clearing + relatedTarget Node guards; modal-focus composedPath() invoker
  caching, cycle-safe scopeParent, reading-order preservation, portaled/
  unassigned popover collection, tree-root-scoped id resolution, validated
  cached invokers; shared `rustTrim` (NEL/FEFF parity) across PlaylistsView/
  PresetBar; PhotosApiView backup gate extended to all photo mutations,
  settled-status verdict for Get-new-photos, counted cache-limit writes,
  refill-gated downloads dropdown, landed-source toast verification;
  SettingsView missing-workshop reconciliation; had-focus/away tracking in
  SteamWorkshop/AllWallpapers reviews; clone-to-all waits all picker
  flights; untrusted list refresh on global confirm; WorkshopPreview
  stale-completed/ guest-status/source-label fixes; CancelledError identity
  preservation; PropertyInspector dot tokenization + implicit defaults;
  SourceDetails null placeholders; DetailsDrawer apply/remove mutual gating.
- **Backend/core**: canonical marker merge order + `create_new` marker
  writes; preview asset-scope grants on steam sync; import-error fallback
  skips all dot-prefixed asides; switch-off baseline sentinel + DB recheck;
  settings lock held across overlay, post-lock effects recheck currency;
  blacklist clear gated on actually-drawn entry; album re-add preserves
  stored fields/`added_at`/count; playlist-delete resurrection detection;
  backup refresh recheck under apply lock; saved-album import length caps;
  spanned-secondary volume routed to span source; stale-sibling preservation
  vs marker cleanup; age-guarded `.guest-*` staging sweep; core sanitize
  downloads/day cap; legacy slug dedupe on upsert/list/enable/remove;
  eviction unfree­ed-sibling accounting.
- **Hosts**: logical-space span canvas on macOS mixed-scale (Windows
  physical path unchanged); preview-retry pending in idle gate; paused-photo
  uniforms dirty repaint; pass-end frame deadline; empty-connected-set =
  unknown in `materialize_written`; photo-defaults rewrite only for updated
  sources; monotonic wrap-safe manual generations (eviction advances);
  documented NSWorkspace FUS notification names + loginwindow distributed
  names; pull_layers drains engine-disabled slots timer-active; suspend-gate
  sequence/outcome reset on load-finish.
- **Platform/preload**: singular-transform composition skip (no
  `setVideoComposition:` throw); saturating/i64 RECT math; `__proto__`
  payload recovery + deep delivery copies; observer target scans, deferred
  install on null documentElement, SMIL pause/rate stepper, batch-deduped
  subframe sync without per-node querySelectorAll.
- **Renderer**: CFF mirroring completed (loca-gated glyf→CFF/CFF2 fallback,
  DICT 29/30 numbers non-fatal, lazy per-item INDEX, hdrSize<4→4, contextual
  charstring execution with shared stack/masks/seac, reachable-only scans
  memoized + budget-charged before outline); puppet anchor scan made
  single-pass bounded; compositor WebP retained-peak charging; we-pass
  alpha/blend-bound clamping; shader_preprocessor multi-dim arrays,
  full bracket products, multiline uniform joining, const-int length
  re-emission, std140 matrix sizes; shader_compat 8 new-defect fixes
  (index brackets, ternary conditions, == negation, bitwise compounds,
  int2/3/4, varying spellings, negated for-bounds, struct-field `main`);
  nested binding-default carrying in raw_number/particle-overrides/fov_value;
  reserved-host dot-leader folding; pre-clamp NaN guards (bloom,
  particle_refract, embedded scene shaders); canvas_uv Liquid Glass.
- **Steam/photo/we-formats/audio**: CDFH-density prescan before
  `ZipArchive::new`; ZIP64 over-cap surfacing before walk fallback; lookup
  cancellation polls; canonical expected_parent for root copies; install
  lock held through `.previous` deletion; bounded stale-root tombstones;
  identity-before-watch; non-blocking video header open; queue
  `pending_retry_cap` on below-cap rejections; decoder retained-buffer
  charges (JPEG input, PNG iCCP, GIF subframe) + shrink-before-orientation;
  UTS#39 skeleton folds (+U+180F); ALPH/VP8-vs-ANMF dims rejection mirrored
  in photo prescan; audio plan caps/dedup/decode charge + identity-keyed
  finished-Single suppression.
- **Scenescript**: drain-stamp blame preference; layerIsWedged trial-write
  probe; ghost eviction/pruning + 1024 cap; per-slot timer caps (128) with
  flood strikes attributed to filler; array length clone fix; neutral
  unattributed audio-transfer marker; ownerless layer-state reads
  unattributed; separate apply slow-strike map. 8 regression tests.
- **Tests/scripts/config**: keyring `crypto-rust` (encrypted Secret Service
  sessions); dead plugin deps + root `thiserror` removed; release.mjs
  orphan-.sig/null-version guards; verifier cmdsize checks; slices
  91/92/93/94/95/96/98 legs (updates close/String(error) pins, SteamAuthModal
  focus/backdrop/tabs, trust settlements, PlaybackBar/tray retry catches,
  WKWebView pointerdown guard, pagination draft stepping, focus restores,
  GPU backoff timeline, caption routing, window-size pending states,
  playback harness fidelity).

## Residuals carried (unchanged, documented)

All round-17 residuals carry, plus: nested-default scene_graph cases now
mirror `fov_value` semantics (deeply cyclic bindings resolve innermost
convertible default); shader_preprocessor packs multi-dim scalar arrays
flat (naga nested-array dimension reversal is a pre-existing frontend
quirk); accent `refresh` still re-reads settings after the currency
recheck (lock held would deadlock — recheck-then-apply window remains,
effects are idempotent reads of current values); preload literal primitive
`__proto__` values are unrecoverable in JS (documented in code); SMIL rate
is a best-effort stepper (no native rate API); Windows-target compilation
remains unverifiable here.
