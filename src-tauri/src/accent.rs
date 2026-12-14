//! "Adjust Windows color" (Wallpaper Engine parity): the wallpaper on the primary display
//! sets the Windows accent color from its `schemecolor` property, on apply and whenever the
//! user changes that property. Photos have no scheme color: Photography > Windows color picks
//! one (a fixed color, or one matched to each photo). Settings > Windows color turns it off.
//! Other platforms have no settable accent color, so this does nothing there.

use crate::models::WallpaperItem;
use serde_json::Value;

/// `AppSettings::photo_scheme_color`: the accent color while the primary display shows photos.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhotoSchemeColor {
    /// `""`: photos leave the accent color alone.
    Unchanged,
    /// `"auto"`: the most common vivid color of each photo.
    Auto,
    /// `"#rrggbb"`.
    Fixed([u8; 3]),
}

impl PhotoSchemeColor {
    /// Anything unrecognized is [`PhotoSchemeColor::Unchanged`].
    pub fn parse(raw: &str) -> Self {
        let raw = raw.trim();
        if raw.eq_ignore_ascii_case("auto") {
            return Self::Auto;
        }
        let hex = raw.strip_prefix('#').unwrap_or(raw);
        if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let channel = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).unwrap_or(0);
            return Self::Fixed([channel(0), channel(2), channel(4)]);
        }
        Self::Unchanged
    }

    pub fn to_setting(self) -> String {
        match self {
            Self::Unchanged => String::new(),
            Self::Auto => "auto".into(),
            Self::Fixed([r, g, b]) => format!("#{r:02x}{g:02x}{b:02x}"),
        }
    }
}

/// Darkest brightest-channel value an accent picked from a photo keeps (a near-black accent
/// makes the taskbar and title bars unreadable).
const MIN_PHOTO_ACCENT_LEVEL: u32 = 96;

/// The accent color of a photo (tightly packed RGBA): the average of the most common color
/// group, where colorful pixels count more than grey ones, so a little vivid sky beats a
/// large grey rock. Very dark results are brightened, keeping the hue. `None` for no pixels.
pub fn photo_accent(width: u32, height: u32, rgba: &[u8]) -> Option<[u8; 3]> {
    let (w, h) = (width as usize, height as usize);
    // Checked: `w * h * 4` for maximal u32 dimensions overflows even a
    // 64-bit `usize` (and panics in debug), so an unchecked length gate
    // could wrap to a small bound and read out of the slice below.
    let needed = w.checked_mul(h).and_then(|n| n.checked_mul(4))?;
    if w == 0 || h == 0 || rgba.len() < needed {
        return None;
    }
    // About 64 x 64 samples, whatever the image size.
    let (step_x, step_y) = ((w / 64).max(1), (h / 64).max(1));
    // 8 levels per channel; [weight, r, g, b] per group.
    let mut groups = vec![[0u64; 4]; 512];
    for y in (0..h).step_by(step_y) {
        for x in (0..w).step_by(step_x) {
            let i = (y * w + x) * 4;
            // Mostly-transparent pixels carry no visible color (their
            // RGB is padding/premultiply residue): skip them outright
            // instead of letting a transparent region's stored RGB set
            // (or skew) the accent. A fully transparent photo samples
            // nothing and returns `None` below.
            if rgba[i + 3] < 128 {
                continue;
            }
            let (r, g, b) = (rgba[i] as u64, rgba[i + 1] as u64, rgba[i + 2] as u64);
            let chroma = r.max(g).max(b) - r.min(g).min(b);
            let weight = 1 + chroma;
            let group = &mut groups[((r >> 5) << 6 | (g >> 5) << 3 | (b >> 5)) as usize];
            group[0] += weight;
            group[1] += r * weight;
            group[2] += g * weight;
            group[3] += b * weight;
        }
    }
    let best = groups.iter().max_by_key(|g| g[0]).filter(|g| g[0] > 0)?;
    let mut rgb = [best[1] / best[0], best[2] / best[0], best[3] / best[0]].map(|c| c as u32);
    let top = rgb.iter().copied().max().unwrap_or(0);
    if top < MIN_PHOTO_ACCENT_LEVEL {
        rgb = if top == 0 {
            [MIN_PHOTO_ACCENT_LEVEL; 3]
        } else {
            rgb.map(|c| c * MIN_PHOTO_ACCENT_LEVEL / top)
        };
    }
    Some(rgb.map(|c| c.min(255) as u8))
}

/// User property Wallpaper Engine reads the scheme color from.
pub const SCHEME_COLOR_KEY: &str = "schemecolor";

/// The wallpaper's scheme color (the user's value, else the `project.json` default).
pub fn scheme_color(item: &WallpaperItem) -> Option<[u8; 3]> {
    let props = crate::commands::monitor::effective_user_properties(
        &item.project_json,
        &item.user_properties,
    );
    match props.get(SCHEME_COLOR_KEY)? {
        Value::String(raw) => truongpaper_platform::accent::parse_we_color(raw),
        _ => None,
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use super::{photo_accent, scheme_color, PhotoSchemeColor};
    use crate::commands::monitor::live_monitors;
    use crate::host::ActiveRuntime;
    use crate::models::WallpaperItem;
    use crate::state::AppState;
    use parking_lot::Mutex;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tauri::{AppHandle, Manager};
    use truongpaper_renderer::RgbaImageData;

    /// Last color successfully written, so re-applying the same wallpaper does not
    /// rebroadcast. Recorded only after the broadcast succeeds (see [`apply`]).
    static LAST: Mutex<Option<[u8; 3]>> = Mutex::new(None);
    /// Bumped for every accent request: broadcast threads run unordered, so a thread only
    /// writes (and only records `LAST`) while its sequence is still the newest request.
    static APPLY_SEQ: AtomicU64 = AtomicU64::new(0);
    /// Bumped for every photo color request, so a slow background decode does not set the
    /// color of a photo that is no longer on screen.
    static PHOTO_SEQ: AtomicU64 = AtomicU64::new(0);
    /// Serializes the broadcast tail (sequence check + broadcast + `LAST` record): without
    /// it a stale thread could broadcast *after* a newer one succeeded, leaving the OS with
    /// the old color while `LAST` claimed the new one.
    static APPLY_TAIL: Mutex<()> = Mutex::new(());
    /// Primary display identity last driven (or observed) by a refresh: a
    /// topology change that redesignates the primary drives no apply (and no
    /// span-source change when span is off), so [`topology_changed`] compares
    /// against this to re-drive the accent from the new primary's wallpaper.
    static LAST_PRIMARY: Mutex<Option<String>> = Mutex::new(None);
    /// TTL-cached primary-display snapshot (resolved identity + when): the
    /// render loop calls `topology_changed` on every pass, and resolving the
    /// primary through a live `live_monitors` enumeration (OS enum + a
    /// main-thread hop) just to compare it against [`LAST_PRIMARY`] made
    /// every pass pay that cost. Within the TTL the snapshot is a lock +
    /// clone; on expiry the identity refreshes through the shared 5s
    /// `live_monitors_cached` cache (which `desktop_host` invalidates on a
    /// monitors-changed notification), and a fresh live enumeration in
    /// `refresh` re-seeds the snapshot so the two never disagree for a pass.
    static LAST_PRIMARY_MONITORS: Mutex<Option<(std::time::Instant, Option<String>)>> =
        Mutex::new(None);
    /// How long a resolved primary identity is trusted before re-resolution
    /// (mirrors `desktop_host`'s 5s live-monitors TTL).
    const PRIMARY_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

    /// Records `primary` (freshly enumerated by the caller) as the cached
    /// primary snapshot, restarting its TTL.
    fn cache_primary_snapshot(primary: Option<String>) {
        *LAST_PRIMARY_MONITORS.lock() = Some((std::time::Instant::now(), primary));
    }

    /// Drops the TTL-cached primary snapshot so the next resolution
    /// re-enumerates (through the shared cached monitor list, which the
    /// desktop host invalidates on a monitors-changed notification).
    fn invalidate_primary_snapshot() {
        *LAST_PRIMARY_MONITORS.lock() = None;
    }

    /// The current primary display's id, if one is enumerated. Within the
    /// snapshot TTL this is a map-lookup-grade cache hit; only on expiry does
    /// it re-resolve, through the shared cached monitor list rather than a
    /// fresh OS enumeration.
    fn current_primary_id(app: &AppHandle) -> Option<String> {
        {
            let cache = LAST_PRIMARY_MONITORS.lock();
            if let Some((at, primary)) = cache.as_ref() {
                if at.elapsed() < PRIMARY_CACHE_TTL {
                    return primary.clone();
                }
            }
        }
        let primary = crate::desktop_host::live_monitors_cached(app)
            .into_iter()
            .find(|m| m.is_primary)
            .map(|m| m.id);
        cache_primary_snapshot(primary.clone());
        primary
    }

    /// Records `primary` as the observed primary and reports whether it
    /// differs from the previously recorded identity.
    fn note_primary(primary: Option<String>) -> bool {
        let mut last = LAST_PRIMARY.lock();
        let changed = *last != primary;
        *last = primary;
        changed
    }

    fn enabled(state: &AppState) -> bool {
        state.settings.lock().adjust_windows_color
    }

    /// Supersedes any queued broadcast: bumps the apply sequence while holding the
    /// tail lock, so a broadcast thread that already passed its sequence check
    /// finishes (and records) before the bump, and a still-queued one then aborts at
    /// its check. Bumping without the tail let an in-flight broadcast land its color
    /// after the superseding state was already decided. With `expected_photo_seq`
    /// the bump is gated under the same tail on that sequence still being current,
    /// so a supersede decided against an older snapshot cannot kill a newer claim
    /// that landed in between (claims re-check the photo sequence under the tail).
    #[allow(dead_code)]
    fn supersede_queued_broadcasts() {
        supersede_queued_broadcasts_gated(None);
    }

    fn supersede_queued_broadcasts_gated(expected_photo_seq: Option<u64>) {
        let _tail = APPLY_TAIL.lock();
        if let Some(expected) = expected_photo_seq {
            if PHOTO_SEQ.load(Ordering::Acquire) != expected {
                return;
            }
        }
        APPLY_SEQ.fetch_add(1, Ordering::AcqRel);
    }

    /// Whether the accent setting is currently enabled, re-read through the app
    /// handle (the recheck a background claim can perform long after its caller
    /// last checked: a handle captured at decode start, queried live here).
    fn enabled_for_app(app: &AppHandle) -> bool {
        app.try_state::<AppState>()
            .is_some_and(|state| enabled(&state))
    }

    /// An apply with an expected photo sequence: the broadcast thread re-checks the photo
    /// generation *inside* the serialized tail (atomically with the apply-sequence claim),
    /// so a slow decode whose photo was superseded cannot land its color afterwards.
    /// When a photo sequence is expected and an app handle is given, the enabled
    /// setting is likewise rechecked under the tail — at the claim and again in
    /// the broadcast thread — so a disable landing while a decode was in flight
    /// (the old `None` claim on the Auto path) cannot broadcast its color.
    fn apply_tracked(rgb: [u8; 3], photo_seq: Option<u64>, app: Option<&AppHandle>) {
        if let Some(expected) = photo_seq {
            if PHOTO_SEQ.load(Ordering::Acquire) != expected {
                return;
            }
        }
        // Dedup check and sequence claim under the tail lock: `LAST` is only written
        // inside the tail, so reading it outside could act on a stale record while a
        // broadcast is in flight — and the supersede bump outside the tail could not
        // stop a thread that had already passed its check. Claiming under the tail
        // serializes both against in-flight broadcasts. The enabled setting is
        // rechecked at the claim under the tail, so a disable landing between the
        // caller's check and the claim is not broadcast over.
        let seq = {
            let _tail = APPLY_TAIL.lock();
            if photo_seq.is_some() {
                if let Some(app) = app {
                    if !enabled_for_app(app) {
                        return;
                    }
                }
            }
            if let Some(expected) = photo_seq {
                if PHOTO_SEQ.load(Ordering::Acquire) != expected {
                    return;
                }
            }
            if *LAST.lock() == Some(rgb) {
                // Supersede any queued broadcast for a different color: without the bump
                // its thread remains the newest sequence and would land its color after
                // this (already-on-screen) one, leaving the OS and `LAST` disagreeing.
                APPLY_SEQ.fetch_add(1, Ordering::AcqRel);
                return;
            }
            APPLY_SEQ.fetch_add(1, Ordering::AcqRel) + 1
        };
        // The broadcast can wait on slow windows: keep it off the async runtime.
        let app_handle = app.cloned();
        let spawned = std::thread::Builder::new()
            .name("truongpaper-accent".into())
            .spawn(move || {
                // Serialize the whole tail: check, broadcast and `LAST` record happen
                // under one lock, so a stale thread can never broadcast after (or record
                // over) a newer request that already landed.
                let _tail = APPLY_TAIL.lock();
                if APPLY_SEQ.load(Ordering::Acquire) != seq {
                    return;
                }
                if let Some(expected) = photo_seq {
                    if PHOTO_SEQ.load(Ordering::Acquire) != expected {
                        return;
                    }
                    // Last recheck before broadcasting: a disable landing between
                    // the claim and this thread acquiring the tail wins.
                    if let Some(app) = &app_handle {
                        if !enabled_for_app(app) {
                            return;
                        }
                    }
                }
                match truongpaper_platform::win_accent::set_accent_color(rgb) {
                    Ok(()) => {
                        // Record only while still the newest request: a newer request may
                        // have bumped the sequence during the broadcast (its own thread is
                        // blocked on the tail and will broadcast after us), and recording
                        // this older color would make a later re-apply skip wrongly.
                        if APPLY_SEQ.load(Ordering::Acquire) == seq {
                            *LAST.lock() = Some(rgb);
                        }
                    }
                    Err(err) => {
                        tracing::warn!("could not set the Windows accent color: {err}");
                        // Clear only our own record, and only while still current: a newer
                        // request must keep its `LAST` even if it is the same color.
                        if APPLY_SEQ.load(Ordering::Acquire) == seq {
                            let mut last = LAST.lock();
                            if *last == Some(rgb) {
                                *last = None;
                            }
                        }
                    }
                }
            });
        if let Err(err) = spawned {
            // Nothing was recorded for this request, so `LAST` still describes the color
            // actually on screen; the next apply of `rgb` retries the broadcast.
            tracing::warn!("accent color thread: {err}");
        }
    }

    fn is_primary(app: &AppHandle, monitor_id: &str) -> bool {
        live_monitors(app)
            .iter()
            .any(|m| m.is_primary && m.id == monitor_id)
    }

    /// Whether the entry `display_id` actually draws (the renderer's
    /// span/pin decision, [`crate::host::WallpaperHost::routed_entry_id`])
    /// currently holds `item`: the `wallpaper_id` field, the landed-runtime
    /// stamp, *and* an active runtime of the kind the item's type installs
    /// must match — a stale `wallpaper_id` left on a Photo/Webview entry by
    /// an earlier apply is not this wallpaper being drawn, and neither is a
    /// *pending* paired `set_source` that already overwrote `wallpaper_id`
    /// for the incoming wallpaper while the previous same-kind runtime is
    /// still installed (`runtime_wallpaper_id` still names the landed one
    /// until its paired runtime lands). Crediting the incoming scheme on
    /// id+kind alone broadcast it over the old runtime and recorded it as
    /// the on-screen color even when the apply then aborted.
    fn drawn_entry_holds_wallpaper(
        state: &AppState,
        display_id: &str,
        item: &WallpaperItem,
    ) -> bool {
        let drawn = state.host.routed_entry_id(display_id);
        state.host.monitor(&drawn).is_some_and(|rt| {
            if rt.wallpaper_id.as_deref() != Some(item.wallpaper_id.as_str()) {
                return false;
            }
            if rt.runtime_wallpaper_id.as_deref() != Some(item.wallpaper_id.as_str()) {
                return false;
            }
            use truongpaper_renderer::WallpaperRuntimeKind;
            match crate::host::runtime_kind_for(&item.wallpaper_type) {
                Ok(WallpaperRuntimeKind::Scene) => matches!(rt.active, ActiveRuntime::Scene(_)),
                Ok(WallpaperRuntimeKind::Web) => matches!(
                    &rt.active,
                    ActiveRuntime::Webview {
                        kind: crate::host::WebviewKind::Web,
                        ..
                    }
                ),
                Ok(WallpaperRuntimeKind::Video) => matches!(
                    &rt.active,
                    ActiveRuntime::Webview {
                        kind: crate::host::WebviewKind::Video,
                        ..
                    }
                ),
                Ok(WallpaperRuntimeKind::Application) => {
                    matches!(rt.active, ActiveRuntime::Application { .. })
                }
                Err(_) => false,
            }
        })
    }

    /// Whether the entry `display_id` actually draws currently holds the
    /// photo at `path`.
    fn drawn_entry_holds_photo(state: &AppState, display_id: &str, path: &Path) -> bool {
        let drawn = state.host.routed_entry_id(display_id);
        state.host.monitor(&drawn).is_some_and(|rt| {
            matches!(
                &rt.active,
                ActiveRuntime::Photo { path: Some(installed) }
                    if installed.as_path() == path
            )
        })
    }

    /// Snapshot of the primary display's drawn entry (entry id, active
    /// runtime, wallpaper id), for change rechecks across a sequence bump.
    fn primary_drawn_snapshot(
        app: &AppHandle,
        state: &AppState,
    ) -> Option<(String, ActiveRuntime, Option<String>)> {
        let primary = live_monitors(app).into_iter().find(|m| m.is_primary)?;
        let drawn = state.host.routed_entry_id(&primary.id);
        let rt = state.host.monitor(&drawn)?;
        Some((drawn, rt.active, rt.wallpaper_id))
    }

    /// The span source `item`'s apply actually landed on, when it routed
    /// there: the routed entry is a span-eligible runtime showing this
    /// wallpaper. `None` for per-display applies (Web/Video/Application) and
    /// for span-eligible applies whose routed entry shows something else.
    fn landed_span_source(
        state: &AppState,
        monitor_id: &str,
        item: &WallpaperItem,
    ) -> Option<String> {
        // Incoming-route attribution: the install routed on the *incoming*
        // runtime's eligibility (`route_apply` for a Scene runtime), not on
        // what the target happens to show now — `routed_entry_id`'s pin
        // check would report a pinned target's own entry even when this
        // apply's runtime landed on the span source. The landed entry is
        // then verified below to actually hold this wallpaper.
        let incoming_is_gpu = crate::host::runtime_kind_for(&item.wallpaper_type)
            == Ok(truongpaper_renderer::WallpaperRuntimeKind::Scene);
        if !incoming_is_gpu {
            return None;
        }
        let routed = state.host.route_apply(monitor_id, true);
        if routed == monitor_id {
            return None;
        }
        let rt = state.host.monitor(&routed)?;
        // The routed entry must actually be running this scene: a Photo
        // entry there is span-eligible too, but its stale `wallpaper_id`
        // field is not this Scene apply landing.
        (matches!(rt.active, ActiveRuntime::Scene(_))
            && rt.wallpaper_id.as_deref() == Some(item.wallpaper_id.as_str())
            && rt.runtime_wallpaper_id.as_deref() == Some(item.wallpaper_id.as_str()))
        .then_some(routed)
    }

    /// `item` was just applied to `monitor_id`.
    pub fn wallpaper_applied(app: &AppHandle, monitor_id: &str, item: &WallpaperItem) {
        let Some(state) = app.try_state::<AppState>() else {
            return;
        };
        // Allocate this apply's photo sequence at entry, before the
        // primary-drawn verification and the blocking `enabled()` lock read
        // below: allocating it only after those let a concurrent primary
        // apply complete and bump in between, after which this (now stale)
        // thread allocated the newest sequence and broadcast its scheme over
        // the newer apply's color. Captured here, a later primary allocation
        // supersedes this apply naturally at its tracked-broadcast checks.
        let seq = PHOTO_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
        // Primary-drawn check: the entry this apply landed on (the target,
        // or the span source it routed to) must be the entry the primary
        // display actually draws. That covers a scene applied *via* a
        // secondary display drawing on the primary when the span source is
        // primary, and the mirror case: the span source is a *secondary*
        // display which the primary draws through span, so the primary's
        // accent is this apply's even though neither the target nor the
        // landed entry is primary itself. A primary pinned to another
        // wallpaper draws its own entry, not the landed one, so it is not
        // credited (its drawn-entry check below would fail the kind/id
        // match for this item in any case).
        let landed =
            landed_span_source(&state, monitor_id, item).unwrap_or_else(|| monitor_id.to_string());
        let on_primary = live_monitors(app).iter().filter(|m| m.is_primary).any(|m| {
            state.host.routed_entry_id(&m.id) == landed
                && drawn_entry_holds_wallpaper(&state, &m.id, item)
        });
        if !on_primary {
            // The primary's drawn entry does not hold this item (a
            // secondary apply, a pinned primary drawing its own
            // wallpaper, or an unknown-type install that landed
            // nothing): supersede like `refresh`'s holds-false path,
            // or a queued claim for the pre-apply state broadcasts
            // afterward and tints from the blank/previous wallpaper.
            // But the bump also kills the PRIMARY's still-pending
            // claim (e.g. its Auto photo decode, tracked against the
            // old sequence, which aborts on completion with nothing
            // re-driving it — the accent then stayed stale until the
            // next refresh). Mirror `photo_installed`: after the
            // gated supersede, re-drive the accent from whatever the
            // primary now draws whenever a primary drawn entry
            // exists (or changed across the bump). `refresh` bumps
            // again, re-validates the drawn entry, and re-drives a
            // tracked claim (re-decoding an Auto photo as needed);
            // with no primary drawn entry the gated supersede above
            // is all that remains, exactly as before.
            let drawn_before = primary_drawn_snapshot(app, &state);
            supersede_queued_broadcasts_gated(Some(seq));
            let drawn_after = primary_drawn_snapshot(app, &state);
            if drawn_after.is_some() || drawn_after != drawn_before {
                refresh(app);
            }
            return;
        }
        if !enabled(&state) {
            return;
        }
        // A photo's color still being worked out must not land after this wallpaper's.
        // The apply is tracked against the entry-allocated sequence (a photo shown
        // meanwhile bumps it and aborts this broadcast at the tail), and the supersede
        // below is gated on it still being current.
        if let Some(rgb) = scheme_color(item) {
            apply_tracked(rgb, Some(seq), Some(app));
        } else {
            // No scheme color to apply: still supersede any queued (tracked) broadcast,
            // or a slow photo decode lands its color over this wallpaper afterwards.
            supersede_queued_broadcasts_gated(Some(seq));
        }
    }

    /// The photo at `path` is about to show on `monitor_id`; `decoded` is its display-sized
    /// image when the caller already has it.
    pub fn photo_shown(
        app: &AppHandle,
        monitor_id: &str,
        path: &Path,
        decoded: Option<&RgbaImageData>,
    ) {
        let Some(state) = app.try_state::<AppState>() else {
            return;
        };
        // Bump before the install, unconditionally: pre-install the drawn
        // entry cannot hold this photo yet, so the routed check below would
        // otherwise return without bumping and a `refresh` stable pair
        // captured across the install could land over the new photo. The
        // post-install `photo_installed` bump re-drives/supersedes again.
        // Allocate the sequence at entry and thread it through the routed
        // check below: allocating it only inside `photo_color` (after the
        // `enabled`/on-primary verification) let a concurrent primary apply
        // complete in between, after which this stale thread allocated the
        // newest sequence and broadcast over the newer apply's color. A
        // later allocation supersedes this claim at its tracked checks.
        let seq = PHOTO_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
        // Pre-install: the photo has not landed yet, so routing is the
        // apply-time decision for a span-eligible (photo) runtime.
        let routed = state.host.route_apply(monitor_id, true);
        photo_shown_routed(app, &state, monitor_id, &routed, path, decoded, seq);
    }

    fn photo_shown_routed(
        app: &AppHandle,
        state: &AppState,
        monitor_id: &str,
        routed: &str,
        path: &Path,
        decoded: Option<&RgbaImageData>,
        seq: u64,
    ) -> bool {
        // Photos are span-eligible: a photo shown via a secondary display
        // draws from the span source, so the routed entry counts for the
        // primary check exactly like in `wallpaper_applied`. Each candidate
        // is verified against the entry it actually draws: a primary
        // candidate whose drawn entry does not hold this photo (pinned to
        // another wallpaper, or pre-install via `photo_shown` — the
        // post-install `photo_installed` re-drives with verification) must
        // not credit this photo's color to the primary.
        let on_primary = (is_primary(app, monitor_id)
            && drawn_entry_holds_photo(state, monitor_id, path))
            || (routed != monitor_id
                && is_primary(app, routed)
                && drawn_entry_holds_photo(state, routed, path));
        if !enabled(state) || !on_primary {
            return false;
        }
        photo_color_tracked(app, state, path, decoded, seq);
        true
    }

    /// The photo at `path` has just been *installed* on `monitor_id` (the
    /// caller's `WallpaperHost::set_photo` returned). Call immediately after
    /// the install, in addition to the pre-install [`photo_shown`].
    ///
    /// Why: [`photo_shown`] bumps `PHOTO_SEQ` *before* the install, so a
    /// [`refresh`] stable `(runtime, PHOTO_SEQ)` pair captured between that
    /// bump and the install could stabilize on the pre-install runtime under
    /// the post-bump sequence and land its snapshot over the new photo. This
    /// bumps the sequence again at install time (unconditionally, even when
    /// accent is disabled or the monitor is not primary — the install is what
    /// the pair must not span), so any pair straddling the install re-reads,
    /// and then re-drives the photo's own color against a fresh sequence via
    /// [`photo_shown`]: the pre-install tracked claim is superseded by the
    /// bump, and an async decode from it aborts instead of landing over the
    /// installed runtime.
    ///
    /// Integration (commands-owned call sites, not edited here): call
    /// `photo_installed(app, monitor_id, &path, decoded.as_deref())`
    /// immediately after every `state.host.set_photo(...)` that follows a
    /// `photo_shown` — `commands/photo.rs` `show_prepared`,
    /// `commands/monitor.rs` photo-source apply and its rotate-fallback
    /// restore.
    #[allow(dead_code)] // commands integration call sites land separately
    pub fn photo_installed(
        app: &AppHandle,
        monitor_id: &str,
        path: &Path,
        decoded: Option<&RgbaImageData>,
    ) {
        // Snapshot the primary's drawn entry before the bump, for the
        // recheck below.
        let state_opt = app.try_state::<AppState>();
        let drawn_before = state_opt
            .as_ref()
            .and_then(|state| primary_drawn_snapshot(app, state));
        let bumped_seq = PHOTO_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
        // Install-time routing: resolved from the incoming photo runtime's
        // eligibility below and verified against the entry that holds this
        // exact photo — a span publish between show and install must not
        // re-attribute the accent to the wrong display.
        let Some(state) = state_opt else {
            return;
        };
        // Incoming-route attribution (like `landed_span_source`): the
        // install routed on the photo runtime's eligibility, so resolve
        // with `route_apply` — `routed_entry_id`'s pin check would report
        // a pinned target's own entry even when this photo landed on the
        // span source.
        let mut routed = state.host.route_apply(monitor_id, true);
        // Verify the routed-to source actually holds *this* photo (the
        // `landed_span_source` discipline for wallpapers): a span publish
        // or a concurrent apply landing on the source between `set_photo`
        // and this call can leave the source showing a different photo (or
        // a scene), and crediting it as this photo's primary would tint
        // the desktop from a wallpaper that is not on screen. When the
        // source does not hold this exact photo, fall back to this
        // display's own entry (its primary check then stands alone) — the
        // sequence bump above still supersedes any straddling claim.
        if routed != monitor_id {
            let holds_this_photo = state.host.monitor(&routed).is_some_and(|rt| {
                matches!(
                    &rt.active,
                    crate::host::ActiveRuntime::Photo { path: Some(installed) }
                        if installed.as_path() == path
                )
            });
            if !holds_this_photo {
                routed = monitor_id.to_string();
            }
        }
        if !photo_shown_routed(app, &state, monitor_id, &routed, path, decoded, bumped_seq) {
            // Not driven for this photo (not primary, or accent disabled):
            // the bump above still superseded any claim that landed between
            // `set_photo` and here — including one for whatever the primary
            // actually draws. Recheck the primary's drawn entry after the
            // bump: if it changed across the bump, or it is a different entry
            // than this photo's (the usual not-primary case, where its claim
            // in the window was just superseded), re-drive the accent from
            // the primary's drawn runtime instead of stranding the stale
            // color. With no primary drawn entry, a gated supersede is all
            // that remains.
            let drawn_after = primary_drawn_snapshot(app, &state);
            if drawn_after.is_some() || drawn_after != drawn_before {
                refresh(app);
            } else {
                supersede_queued_broadcasts_gated(Some(bumped_seq));
            }
        }
    }

    /// Against an already-allocated sequence (the caller bumped
    /// `PHOTO_SEQ` to `seq` and read its runtime snapshot after that bump): aborts
    /// at once when a newer claim has since bumped the sequence, and revalidates
    /// `adjust_windows_color` after the bump (the caller's check may predate a
    /// disable landing in between).
    fn photo_color_tracked(
        app: &AppHandle,
        state: &AppState,
        path: &Path,
        decoded: Option<&RgbaImageData>,
        seq: u64,
    ) {
        if PHOTO_SEQ.load(Ordering::Acquire) != seq || !enabled(state) {
            return;
        }
        let choice = PhotoSchemeColor::parse(&state.settings.lock().photo_scheme_color);
        match choice {
            PhotoSchemeColor::Unchanged => {
                // Supersede queued broadcasts like `wallpaper_applied`'s no-scheme path:
                // photos leave the accent alone, but a queued color must not land now.
                supersede_queued_broadcasts_gated(Some(seq));
            }
            PhotoSchemeColor::Fixed(rgb) => apply_tracked(rgb, Some(seq), Some(app)),
            PhotoSchemeColor::Auto => {
                if let Some(image) = decoded {
                    if let Some(rgb) = photo_accent(image.width, image.height, &image.pixels) {
                        apply_tracked(rgb, Some(seq), Some(app));
                    } else {
                        // No color from this photo: supersede queued broadcasts like
                        // the other no-color exits, gated on this claim still current.
                        supersede_queued_broadcasts_gated(Some(seq));
                    }
                    return;
                }
                // No decoded image at hand: a small decode, off the caller's thread.
                // The app handle is captured at decode start so the claim at the
                // end rechecks the *current* enabled setting under the tail (the
                // old claim passed no state and never rechecked: a disable during
                // the decode still broadcast the decoded color).
                let path = path.to_path_buf();
                let app = app.clone();
                let spawned = std::thread::Builder::new()
                    .name("truongpaper-photo-accent".into())
                    .spawn(move || {
                        let small = crate::commands::photo::decode_photo_for_display(
                            true,
                            &path,
                            Some((128, 128)),
                        );
                        let rgb = match small {
                            Ok(Some(image)) => {
                                photo_accent(image.width, image.height, &image.pixels)
                            }
                            Ok(None) => None,
                            Err(err) => {
                                tracing::debug!("photo accent: {err}");
                                None
                            }
                        };
                        if let Some(rgb) = rgb {
                            if PHOTO_SEQ.load(Ordering::Acquire) == seq {
                                // Recheck that the primary still draws this
                                // photo (like `refresh`'s drawn-holds check):
                                // a runtime landing during the decode that
                                // does not bump `PHOTO_SEQ` must not let this
                                // stale decode's color broadcast over it.
                                let still_draws_photo = app
                                    .try_state::<AppState>()
                                    .and_then(|state| {
                                        current_primary_id(&app).and_then(|primary| {
                                            drawn_entry_holds_photo(&state, &primary, &path)
                                                .then_some(())
                                        })
                                    })
                                    .is_some();
                                if still_draws_photo {
                                    apply_tracked(rgb, Some(seq), Some(&app));
                                } else {
                                    supersede_queued_broadcasts_gated(Some(seq));
                                }
                            }
                        } else {
                            // No color from this photo: supersede queued broadcasts
                            // (gated on this claim still being current).
                            supersede_queued_broadcasts_gated(Some(seq));
                        }
                    });
                if let Err(err) = spawned {
                    tracing::warn!("photo accent thread: {err}");
                    supersede_queued_broadcasts_gated(Some(seq));
                }
            }
        }
    }

    /// The span source changed (`WallpaperHost::set_span_source`): bump the photo
    /// sequence so any claim tracked against the old routing aborts, then re-drive
    /// the accent from whatever the primary now draws (the span toggle can change
    /// the primary's drawn entry with no apply involved). The refresh also
    /// records the current primary identity (see [`LAST_PRIMARY`]).
    pub fn span_source_changed(app: &AppHandle) {
        PHOTO_SEQ.fetch_add(1, Ordering::AcqRel);
        refresh(app);
    }

    /// The display topology changed (`monitors://changed`): when the primary
    /// display's identity moved — including a redesignation with span off,
    /// where no span-source change fires and no apply re-drives the accent —
    /// re-drive the accent from the new primary's drawn wallpaper. An
    /// unchanged primary is a no-op (the refresh also records the identity,
    /// so a change already driven by an apply/refresh does not re-fire).
    pub fn topology_changed(app: &AppHandle) {
        // This entry point is the `monitors://changed` listener's handler
        // (and the render loop's per-pass poll): invalidate the TTL
        // snapshot first, or a primary redesignation landing inside the
        // TTL window resolves to the stale cached identity, compares
        // equal in `note_primary`, and never re-drives the accent from
        // the new primary. Re-resolution goes through the shared cached
        // monitor list (invalidated by the desktop host on the same
        // notification), so this stays a cache lookup, not a fresh OS
        // enumeration. Idle render passes skip this call entirely, so
        // the event-driven call is what makes the invalidation timely.
        invalidate_primary_snapshot();
        if note_primary(current_primary_id(app)) {
            refresh(app);
        }
    }

    /// Re-reads the primary display's wallpaper (after a property or settings change).
    pub fn refresh(app: &AppHandle) {
        // Every refresh supersedes photo colors still being decoded, including the early
        // returns below (disabled, no primary, nothing showing): without this a slow decode
        // from before the change could land its color afterwards. Capture this refresh's
        // sequence *first*: the runtime snapshot below is read after the capture, and
        // every apply/supersede in this refresh is tracked/gated against it, so a runtime
        // snapshot taken before a newer claim landed cannot be applied over it.
        let seq = PHOTO_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
        let Some(state) = app.try_state::<AppState>() else {
            supersede_queued_broadcasts_gated(Some(seq));
            return;
        };
        if !enabled(&state) {
            // Invalidate any broadcast still in flight *under the tail lock*: bumping
            // the sequence while holding the tail makes the in-flight thread's check
            // (or its post-broadcast `LAST` record) fail atomically, so a color
            // requested before the disable can neither broadcast after it nor be
            // recorded as the on-screen color. (Releasing the tail first let a thread
            // that had already passed its check broadcast over the disable.)
            let _tail = APPLY_TAIL.lock();
            // Gated on this refresh's captured photo sequence, like the other
            // supersedes: a stale disabled refresh must not bump the apply
            // sequence (killing a newer claim's in-flight broadcast) or clear
            // `LAST` under a claim taken after the capture.
            if PHOTO_SEQ.load(Ordering::Acquire) == seq {
                APPLY_SEQ.fetch_add(1, Ordering::AcqRel);
                *LAST.lock() = None;
            }
            return;
        }
        let Some(primary) = live_monitors(app).into_iter().find(|m| m.is_primary) else {
            // Nothing to refresh from: still supersede queued broadcasts, or one
            // lands untracked over the state this refresh just invalidated.
            note_primary(None);
            cache_primary_snapshot(None);
            supersede_queued_broadcasts_gated(Some(seq));
            return;
        };
        // This refresh drives the accent from `primary`: record its identity
        // so a later `topology_changed` only re-drives on an actual change.
        // The TTL snapshot is seeded from this fresh enumeration too, so a
        // later per-pass topology check cannot disagree with it and re-drive
        // spuriously until the snapshot expires.
        note_primary(Some(primary.id.clone()));
        cache_primary_snapshot(Some(primary.id.clone()));
        // Capture a stable (runtime, PHOTO_SEQ) pair: read the runtime, capture
        // the sequence, then re-read the runtime; while the sequence moved
        // between the bracketing reads (a photo shown, a disable, a newer
        // refresh landed mid-capture), re-read until a pair is stable. The
        // claims below still revalidate `seq` (this refresh's own capture), so
        // a pair stabilized under a *newer* sequence aborts at the claim
        // instead of landing this snapshot over newer state — but the
        // snapshot itself is never the stale pre-change one. The runtime is
        // read from the primary's routed *drawn* entry (span/pin decision),
        // not the primary's own entry: a spanned primary draws the span
        // source's runtime, and refreshing from its own stale entry would
        // tint from a wallpaper that is not on screen.
        let runtime = loop {
            let first_drawn = state.host.routed_entry_id(&primary.id);
            let Some(first) = state.host.monitor(&first_drawn) else {
                supersede_queued_broadcasts_gated(Some(seq));
                return;
            };
            let seq_seen = PHOTO_SEQ.load(Ordering::Acquire);
            let second_drawn = state.host.routed_entry_id(&primary.id);
            let Some(second) = state.host.monitor(&second_drawn) else {
                supersede_queued_broadcasts_gated(Some(seq));
                return;
            };
            if PHOTO_SEQ.load(Ordering::Acquire) == seq_seen
                && first_drawn == second_drawn
                && first.active == second.active
                && first.wallpaper_id == second.wallpaper_id
                // The landed pairing must be stable too: a runtime landing
                // between the reads changes generation/stamp even when the
                // incoming id and same-kind active happen to compare equal.
                && first.generation == second.generation
                && first.runtime_wallpaper_id == second.runtime_wallpaper_id
            {
                break second;
            }
        };
        if let ActiveRuntime::Photo { path: Some(path) } = &runtime.active {
            // Drawn-holds recheck (the photo mirror of the wallpaper
            // check below): the stable snapshot paired the runtime at
            // capture time, but a runtime landing between the loop and
            // here (one that does not bump `PHOTO_SEQ`) must not let
            // this snapshot's photo drive the accent over whatever the
            // primary actually draws now.
            if drawn_entry_holds_photo(&state, &primary.id, path) {
                photo_color_tracked(app, &state, path, None, seq);
            } else {
                supersede_queued_broadcasts_gated(Some(seq));
            }
            return;
        }
        let photo_seq = seq;
        let Some(wallpaper_id) = runtime.wallpaper_id else {
            supersede_queued_broadcasts_gated(Some(seq));
            return;
        };
        let row = crate::db::get_wallpaper(&state.db.lock(), &wallpaper_id);
        let fit = crate::models::IpcFitMode::from_setting(&state.settings.lock().default_fit_mode);
        let Some(item) = row.ok().flatten().and_then(|row| row.to_item(fit)) else {
            supersede_queued_broadcasts_gated(Some(seq));
            return;
        };
        // The stable snapshot can pair the drawn runtime with an incoming
        // wallpaper id: a paired apply's `set_source` writes the incoming id
        // onto the span-source entry *before* its runtime lands, so the
        // snapshot's `wallpaper_id` alone does not prove the drawn runtime is
        // that wallpaper. Verify the drawn entry actually holds this item
        // (id + landed-runtime stamp + runtime kind) before broadcasting its
        // scheme and recording it as the on-screen color in `LAST` —
        // otherwise the wrong scheme is broadcast, recorded, and stranded
        // there when the real apply's early-return path declines to
        // supersede it.
        if !drawn_entry_holds_wallpaper(&state, &primary.id, &item) {
            supersede_queued_broadcasts_gated(Some(seq));
            return;
        }
        if let Some(rgb) = scheme_color(&item) {
            // Revalidate enabled + runtime under the fresh checks before applying: the
            // reads above are this refresh's, but a settings/runtime change landing
            // meanwhile is superseded via the tracked photo sequence at the tail.
            if enabled(&state) {
                apply_tracked(rgb, Some(photo_seq), Some(app));
            } else {
                supersede_queued_broadcasts_gated(Some(seq));
            }
        } else {
            // No scheme color on the refreshed wallpaper: supersede queued broadcasts
            // like `wallpaper_applied`'s no-scheme path instead of letting one land
            // untracked over this refresh.
            supersede_queued_broadcasts_gated(Some(seq));
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use crate::models::WallpaperItem;
    use std::path::Path;
    use tauri::AppHandle;
    use truongpaper_renderer::RgbaImageData;

    pub fn wallpaper_applied(_app: &AppHandle, _monitor_id: &str, _item: &WallpaperItem) {}

    pub fn photo_shown(
        _app: &AppHandle,
        _monitor_id: &str,
        _path: &Path,
        _decoded: Option<&RgbaImageData>,
    ) {
    }

    pub fn photo_installed(
        _app: &AppHandle,
        _monitor_id: &str,
        _path: &Path,
        _decoded: Option<&RgbaImageData>,
    ) {
    }

    pub fn refresh(_app: &AppHandle) {}

    pub fn span_source_changed(_app: &AppHandle) {}

    pub fn topology_changed(_app: &AppHandle) {}
}

pub use imp::{
    photo_installed, photo_shown, refresh, span_source_changed, topology_changed, wallpaper_applied,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::UniversalAdjustments;
    use serde_json::{json, Map};

    fn item(project: Value, user: Map<String, Value>) -> WallpaperItem {
        WallpaperItem {
            wallpaper_id: "w".into(),
            workshop_id: None,
            title: "t".into(),
            wallpaper_type: "scene".into(),
            preview_path: String::new(),
            install_dir: String::new(),
            bytes: 0,
            audio_reactive: false,
            windows_only: false,
            project_json: project,
            user_properties: user,
            adjustments: UniversalAdjustments::default(),
            is_favorite: false,
        }
    }

    #[test]
    fn scheme_color_prefers_the_user_value() {
        let project = json!({"general": {"properties": {
            "schemecolor": {"type": "color", "value": "0 0 1"}
        }}});
        assert_eq!(
            scheme_color(&item(project.clone(), Map::new())),
            Some([0, 0, 255])
        );
        let mut user = Map::new();
        user.insert("schemecolor".into(), json!("1 0 0"));
        assert_eq!(scheme_color(&item(project, user)), Some([255, 0, 0]));
        assert_eq!(scheme_color(&item(json!({}), Map::new())), None);
    }

    #[test]
    fn photo_scheme_color_setting_round_trips() {
        assert_eq!(PhotoSchemeColor::parse(""), PhotoSchemeColor::Unchanged);
        assert_eq!(PhotoSchemeColor::parse(" AUTO "), PhotoSchemeColor::Auto);
        assert_eq!(
            PhotoSchemeColor::parse("#1E90fF"),
            PhotoSchemeColor::Fixed([0x1e, 0x90, 0xff])
        );
        assert_eq!(
            PhotoSchemeColor::parse("#12345"),
            PhotoSchemeColor::Unchanged
        );
        assert_eq!(PhotoSchemeColor::parse("red"), PhotoSchemeColor::Unchanged);
        assert_eq!(
            PhotoSchemeColor::Fixed([0x1e, 0x90, 0xff]).to_setting(),
            "#1e90ff"
        );
        assert_eq!(PhotoSchemeColor::Auto.to_setting(), "auto");
        assert_eq!(PhotoSchemeColor::Unchanged.to_setting(), "");
    }

    fn solid(rgb: [u8; 3], width: u32, height: u32) -> Vec<u8> {
        (0..width * height)
            .flat_map(|_| [rgb[0], rgb[1], rgb[2], 255])
            .collect()
    }

    #[test]
    fn photo_accent_prefers_vivid_colors_and_avoids_black() {
        // Mostly grey with a quarter of strong blue: the blue wins.
        let mut px = solid([120, 120, 120], 100, 100);
        for p in px.chunks_mut(4).take(2500) {
            p[..3].copy_from_slice(&[20, 90, 230]);
        }
        let rgb = photo_accent(100, 100, &px).unwrap();
        assert!(rgb[2] > 200 && rgb[0] < 40, "{rgb:?}");
        // A near-black photo is brightened, keeping the hue.
        let rgb = photo_accent(10, 10, &solid([30, 10, 10], 10, 10)).unwrap();
        assert_eq!(u32::from(rgb[0]), MIN_PHOTO_ACCENT_LEVEL);
        assert!(rgb[0] > rgb[1]);
        assert_eq!(photo_accent(0, 0, &[]), None);
        assert_eq!(photo_accent(10, 10, &[0; 4]), None);
        // Transparent pixels never contribute: a vivid-but-transparent
        // photo is no accent at all, and transparent red over opaque
        // grey still picks the grey.
        let transparent_red: Vec<u8> = (0..100).flat_map(|_| [230u8, 20, 20, 0]).collect();
        assert_eq!(photo_accent(10, 10, &transparent_red), None);
        let mut mixed = solid([120, 120, 120], 10, 10);
        for p in mixed.chunks_mut(4).take(50) {
            p.copy_from_slice(&[230, 20, 20, 64]);
        }
        let rgb = photo_accent(10, 10, &mixed).unwrap();
        assert!(rgb[0] == rgb[1] && rgb[1] == rgb[2], "grey wins: {rgb:?}");
    }
}
