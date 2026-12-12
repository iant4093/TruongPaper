# Code-review round 1 — ledger

Branch: `review/100-slices-round1` (from `main@8591207`). Process: 100 independent
read-only subagent reviews of different slices (batches of 25), findings deduplicated,
then fixed cluster-by-cluster (main agent, then seven parallel fix agents with disjoint
file ownership), then integrated and verified. This PR carries round-1 fixes only; the
next step is a fresh 100-slice review round on this branch, repeated until a full round
reports no issues.

## Verification (at integration)

- `npm test` — 346 passed (23 files)
- `npm run build` — typecheck (`tsc` root + `tsconfig.node.json`) and Vite build clean
- `cargo test --workspace --locked` — all 35 suites green, 0 failed
- `cargo fmt --all --check` — clean
- Windows-only Rust files parse-checked with `rustfmt` (no Windows SDK/MSVC toolchain
  on this Mac: `cargo check --target x86_64-pc-windows-msvc` fails in the
  `libsqlite3-sys` build script, so Windows code could not be compile-checked)

## Cluster outcomes

### Backend core (db/state/scheduler/controls/monitors/library)
Playlist interval-0 preserved as manual-only and clamped to 24 h maximum; name-length
limits counted in chars; playlist validation; transactional settings persistence,
wallpaper/playlist deletion and delete scrubbing; per-field settings-load fallback so one
corrupt field cannot wipe the rest; migrate-candidate persistence; scheduler retry
supersession, count-aware forced-next, position rollback on retry exhaustion, DB-save
requeue; hotkey rejection for bare/Shift-only and Windows Ctrl+Alt combos with atomic
replacement.

### Application-wallpaper trust (security)
Executable fingerprint recorded in the backend DB; trust is enforced in Rust at the
spawn choke point (`show_library_wallpaper` refuses untrusted executables), not just in
the UI. New commands `application_is_trusted` / `application_set_trusted`; the Studio
prompts before a direct apply, and the store parks untrusted applies
(`pendingUntrustedApplication` → `confirmApplicationTrust` replays after consent). The
tray popover mounts the same prompt.

### Photos (api core, queue, client, limiter, decoder, commands)
Albums-with-none-enabled is a distinct sentinel state (previously disabling every album
silently widened to "all albums"); `.part` download guard + sweep; commit ordering
rename→insert→evict; bounded fetch and decoding (dimension/byte caps); HTTP-date
`Retry-After` handling and 5xx throttling; redirect host policy; rotation revalidation
against current album enablement; blacklist clears assignment and host.

### Steam (app + crate)
Session ownership, awaited cancellation, single-flight bootstrap, account generation
guard; metadata/browsing fail-closed validation; sidecar password via stdin piping with
byte-based prompt search, 2FA re-prompt, kill-tree cleanup; guest download
cancellation threaded to the app layer; case-insensitive workshop-id boundary fixes;
QR padding; symlink-safe local sync sizing; account-store oversized-entry rejection.

### Scenescript sandbox & audio
Private slot accessor with tombstone disable verified in Rust; safe stringify and
console truncation; per-slot containment; timer/callAll failure reporting; job draining;
live master volume; sound-layer candidate/tick semantics (Loop/Random/Single with
min/max time) shared with scene sounds.

### Platform
Windows desktop attach verification with rollback, drift-aware `keep_over_monitor`,
replaceable lifecycle watcher with startup handshake; macOS video main-queue dispatch
with timeout fallback (deadlock-proof in tests), `preferredTransform` composition,
seek-completion looping; occlusion decided from one window snapshot per tick with
non-foreground fullscreen detection; cursor desktop detection via ancestor walk;
`wpe://` CORS preflight + method gating; accent pinning disables AutoColorization first
and propagates failure; process-tree snapshot failures are errors, not empty lists;
web preload buffers property dispatches until a listener attaches, audio listeners get
an unsubscribe and are pruned after repeated throws.

### Renderer (shaders, scenes, particles, text)
Grouped declarators handled in scalar conversion, uniform reflection, sampler splitting
and varying locations; modulo operand extraction keeps calls/parens/indices intact
(previously `f(x) % 32` compiled to `mod(float((x)), …)`); linked-varying compound
assignments widened, comparisons never rewritten as assignments; ivec/uvec widths
recorded and truncated; double-negation polarity preserved; localized varying globals
declared before helper functions; non-finite sanitizers across scene graph, particles,
puppet, model3d, text and timeline (incl. camera fov/near/far/zoom fallbacks and the
degenerate up-vector guard); O(n) memoized world matrices; scripted color/brightness/
size-only objects promoted to group layers so their scripts run; effect-chain unknown
copy source/target rollback; compositor cache-key sync so unkeyed draws can never poison
later keyed blur skips; image decode limits on the compositor path; sprite atlas layout
math widened to u64.

### Hosts (desktop host, webview, tray, data dir, smart pause, previews)
16 MiB stacks for the render and scene-load threads (scenescript deep-recursion
overflow); `display_native` fps cap and `monitors_list.refresh_rate_hz` now use the
measured OS refresh rate instead of a hardcoded 60; span eligibility enforced on both
render and host-record sides (two verified clobbering bugs fixed); failed surface setup
tears down its window (no orphans); wallpaper webviews deny permissions/downloads and
gate script evaluation to the `wpe://` origin with a token-carrying ready handshake;
tray uses physical-pixel monitor geometry, Down/Up click pairing, label refresh on
hotplug, and main-thread idle close; data-dir migration is checkpointed and resumable
(marker file + idempotent rewrite; a crash after the DB rename no longer orphans path
rewrites); shutdown checkpoints the WAL; preview cache keys carry a content fingerprint
with ETag/304 and size/eviction bounds; Smart Pause initial lock/asleep state seeded
silently, Windows RDP connect/disconnect mapped to lock pause, `MonitorInfo.policy_state`
seeds the frontend badge at load; audio bridge tick-rate lost-update race fixed;
Blur-Dissolve now precomputes its blur in every fit mode (was stale/black under
Fill/Stretch).

### Frontend (store, views, components, tests)
ErrorBoundary + boot fallback; selection invariants on delete/reload; sorted insertions
matching backend collations; generation-sequenced status refreshes; preset apply drains
pending writes first; WriteQueue serialization with awaitable `drain()`; updates
single-flight with install snapshot; toast host queue; key-based VirtualGrid focus;
Inspector conditions evaluated against defaults, combo numeric mapping, texture path
relativization, malformed-colour guards; `hslToHex` fixed to the CSS reference
algorithm; dead Settings controls removed (picture quality, battery switch-to-photo);
Retry buttons wired in Library/Workshop/Monitors load-failed states; playlist import
validation with overwrite confirmation. False-positive test suites rewritten to drive
real behaviour (out-of-order resolutions, real Retry clicks, real keyboard events,
filter changes); the honest tests exposed and pinned fixes for stale playlist selection
and the updates races above.

### Scripts, CI, packaging
DepotDownloader: shared pin module with per-platform zip + extracted-exe sha256,
verify-before-exec everywhere (fail-closed), tmp+rename writes. Caveat: on macOS the
packaged copy is re-signed by Tauri, which legitimately changes its bytes, so the
packaged check there is source-pin provenance + `codesign --verify` (exact hash is
enforced on the source sidecar and on Windows). `release.mjs`: nonzero exits on failure,
validated target/version/config, versioned archives with stale-artifact refusal, atomic
manifest. CI signing secrets gated off `pull_request`. Capabilities: `core:default`
removed from both windows in favour of explicit minimal sets verified against actual
invokes. `tsconfig.node.json` added (vite/vitest configs and scripts now typechecked).
Cargo: `rust-version.workspace = true` inherited by all crates, one unused workspace dep
removed. README corrected against code (update checks are manual-only; Steam account
name is a plain file).

## Intentionally left / deferred

- Windows-target compilation and all GUI/runtime behaviour (signing, tray popover,
  webview ready handshake, refresh-rate query) could not be exercised on this Mac;
  Windows code was signature-checked against vendored sources and rustfmt-parsed.
- Text shaping (scripts/complex text) remains as-is; only padding/fallback guards fixed.
- Per-monitor (non-primary) refresh rates: `monitors_list` reports the primary display's
  measured rate for every display until a per-display OS query is wired.
- Smart Pause badge race: a first-sighting transition landing between the
  `monitors_list` snapshot and listener registration can still leave the badge stale
  until the next transition.
- Rust runtime spawn of the DepotDownloader sidecar trusts the bundled file; digest
  enforcement is at bundle/packaging time.
- Fallible built-in pipeline construction and invisible-composition-group sampling
  semantics were reviewed and left unchanged (asset-driven shader compilation already
  validates with fallbacks; group visibility matches `effective_visible`).
