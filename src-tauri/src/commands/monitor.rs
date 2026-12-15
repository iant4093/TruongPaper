//! Monitor, playback & property customization commands:
//! `monitors_list`, `monitor_apply_wallpaper`, `monitor_update_property`,
//! `monitor_update_adjustments`, `playback_set_paused`.

use crate::commands::photo::{rotate_photo_for_locked_monitor, PhotoServiceState};
use crate::db;
use crate::host::{ActiveRuntime, RenderEvent, SceneDescriptor, WebviewKind};
use crate::models::{
    validate_property_update, IpcFitMode, IpcTransitionType, MonitorInfo, PlaybackPauseChanged,
    Playlist, PlaylistItem, PlaylistMode, UniversalAdjustments, WallpaperChangedPayload,
    WallpaperItem, WallpaperSource, EVENT_PLAYBACK_PAUSE_CHANGED, EVENT_WALLPAPER_CHANGED,
};
use crate::state::AppState;
use crate::wallpaper_webview::{self, WebviewSpec};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use tauri::{AppHandle, Emitter, State};
use truongpaper_platform::is_wallpaper_type_supported_on_this_os;
use truongpaper_renderer::WallpaperRuntimeKind;
use truongpaper_we_formats::WeVirtualFileSystem;

/// Fallback when the OS does not report a refresh rate through Tauri's monitor API.
pub const DEFAULT_REFRESH_RATE_HZ: f64 = 60.0;

/// A connected display as reported by Tauri, with a stable TruongPaper monitor id.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveMonitor {
    pub id: String,
    pub name: String,
    /// Physical pixels.
    pub width: u32,
    pub height: u32,
    /// Physical top-left in the virtual screen.
    pub x: i32,
    pub y: i32,
    pub scale_factor: f64,
    pub is_primary: bool,
}

impl LiveMonitor {
    pub fn is_portrait(&self) -> bool {
        self.height > self.width
    }

    /// `(x, y, w, h)` in logical points (Quartz global space on macOS).
    pub fn logical_rect(&self) -> (f64, f64, f64, f64) {
        let s = if self.scale_factor > 0.0 {
            self.scale_factor
        } else {
            1.0
        };
        (
            self.x as f64 / s,
            self.y as f64 / s,
            self.width as f64 / s,
            self.height as f64 / s,
        )
    }
}

/// Monitor ids from id bases (the OS display name on macOS, the connected monitor's device path
/// on Windows): `DISPLAY-<n>` when unnamed, and a `#<k>` suffix for duplicates (two identical
/// external panels on macOS).
pub fn assign_monitor_ids(names: &[Option<String>]) -> Vec<String> {
    let mut emitted: std::collections::HashSet<String> = std::collections::HashSet::new();
    names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let base = name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("DISPLAY-{}", i + 1));
            // Keep incrementing until the candidate is actually unused: a literal base that
            // collides with an earlier suffixed id (`A`, `A`, `A #2`) must not merge displays.
            let mut candidate = base.clone();
            let mut n = 1;
            while emitted.contains(&candidate) {
                n += 1;
                candidate = format!("{base} #{n}");
            }
            emitted.insert(candidate.clone());
            candidate
        })
        .collect()
}

/// Geometry of one OS display (physical pixels plus scale, as Tauri
/// reports them), for stable-id derivation.
#[derive(Debug, Clone, Copy, PartialEq)]
struct DisplayGeom {
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    scale_factor: f64,
}

impl DisplayGeom {
    fn logical_rect(&self) -> (f64, f64, f64, f64) {
        let s = if self.scale_factor > 0.0 {
            self.scale_factor
        } else {
            1.0
        };
        (
            self.x as f64 / s,
            self.y as f64 / s,
            self.width as f64 / s,
            self.height as f64 / s,
        )
    }
}

/// Fallback macOS id bases when per-display UUIDs cannot be matched:
/// name + physical resolution + position per display, so two identical
/// models are told apart by where they sit rather than by enumeration
/// order (which renamed the survivor when its twin was unplugged).
/// Unnamed displays get a position-based `DISPLAY#…` base from the same
/// geometry instead of `None` — a `None` fell through to
/// `assign_monitor_ids`' enumeration-based `DISPLAY-<n>`, reintroducing
/// exactly that rename-on-unplug for unnamed panels.
/// Limitation: rearranging displays (position change) renames them —
/// the UUID path above is the stable identity; this only covers
/// configurations where UUID matching is unavailable/ambiguous
/// (mirrored displays, a display-list mismatch).
#[cfg(any(target_os = "macos", test))]
fn macos_fallback_id_bases(
    os_names: &[Option<String>],
    geom: &[DisplayGeom],
) -> Vec<Option<String>> {
    os_names
        .iter()
        .zip(geom.iter())
        .map(|(name, g)| {
            let name = name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("DISPLAY");
            Some(format!("{}#{}x{}@{},{}", name, g.width, g.height, g.x, g.y))
        })
        .collect()
}

/// The unique perfect matching between Tauri logical rects
/// `(x, y, w, h)` and CoreGraphics bounds rects, or `None` when there
/// is not exactly one (count mismatch, mirrored/ambiguous placements).
/// Either Y convention is accepted per edge (Quartz bounds are
/// top-left-origin; Tauri/NSScreen logical rects may be
/// bottom-left-origin, hence the `main_height - cy - ch` flip) — the
/// uniqueness requirement keeps a wrong-convention guess from ever
/// silently renaming a display.
#[cfg(any(target_os = "macos", test))]
fn match_displays_to_cg(
    logical: &[(f64, f64, f64, f64)],
    cg_bounds: &[(f64, f64, f64, f64)],
    main_height: f64,
) -> Option<Vec<usize>> {
    if logical.is_empty() || logical.len() != cg_bounds.len() {
        return None;
    }
    let edges: Vec<Vec<usize>> = logical
        .iter()
        .map(|&(x, y, w, h)| {
            cg_bounds
                .iter()
                .enumerate()
                .filter(|(_, &(cx, cy, cw, ch))| {
                    (w - cw).abs() <= 1.0
                        && (h - ch).abs() <= 1.0
                        && (x - cx).abs() <= 1.0
                        && ((y - cy).abs() <= 1.0 || (y - (main_height - cy - ch)).abs() <= 1.0)
                })
                .map(|(j, _)| j)
                .collect()
        })
        .collect();
    fn backtrack(
        idx: usize,
        edges: &[Vec<usize>],
        used: &mut [bool],
        cur: &mut Vec<usize>,
        solutions: &mut Vec<Vec<usize>>,
    ) {
        if solutions.len() >= 2 {
            return;
        }
        if idx == edges.len() {
            solutions.push(cur.clone());
            return;
        }
        for &j in &edges[idx] {
            if !used[j] {
                used[j] = true;
                cur.push(j);
                backtrack(idx + 1, edges, used, cur, solutions);
                cur.pop();
                used[j] = false;
                if solutions.len() >= 2 {
                    return;
                }
            }
        }
    }
    let mut solutions = Vec::new();
    backtrack(
        0,
        &edges,
        &mut vec![false; cg_bounds.len()],
        &mut Vec::new(),
        &mut solutions,
    );
    (solutions.len() == 1).then(|| solutions.pop().expect("one solution checked"))
}

/// Stable per-display UUID bases on macOS: `CGDisplayCreateUUIDFromDisplayID`
/// for the `CGDirectDisplayID` whose bounds uniquely match each Tauri
/// monitor (see [`match_displays_to_cg`]). CoreGraphics display calls
/// are thread-safe, so — unlike an NSScreen walk — this works from any
/// thread `live_monitors` runs on and yields the same id everywhere.
/// `None` (the caller falls back to [`macos_fallback_id_bases`]) when
/// the display list does not biject with the monitors, the matching is
/// not unique, or any UUID cannot be read.
#[cfg(target_os = "macos")]
fn macos_display_uuid_bases(geom: &[DisplayGeom]) -> Option<Vec<String>> {
    use std::ffi::c_void;
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CgPoint {
        x: f64,
        y: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CgSize {
        width: f64,
        height: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CgRect {
        origin: CgPoint,
        size: CgSize,
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGGetActiveDisplayList(
            max_displays: u32,
            active_displays: *mut u32,
            display_count: *mut u32,
        ) -> u32;
        fn CGDisplayBounds(display: u32) -> CgRect;
        fn CGDisplayCreateUUIDFromDisplayID(display: u32) -> *const c_void;
        fn CGMainDisplayID() -> u32;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFUUIDCreateString(alloc: *const c_void, uuid: *const c_void) -> *const c_void;
        fn CFStringGetCString(
            string: *const c_void,
            buffer: *mut std::ffi::c_char,
            max_size: isize,
            encoding: u32,
        ) -> bool;
        fn CFRelease(cf: *const c_void);
    }
    const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    // SAFETY: plain CoreGraphics/CoreFoundation calls on display ids
    // from CGGetActiveDisplayList; every created CF object is released,
    // and null returns fail the whole lookup (fallback) rather than
    // guessing an identity.
    unsafe {
        let mut count: u32 = 0;
        if CGGetActiveDisplayList(0, std::ptr::null_mut(), &mut count) != 0
            || count == 0
            || count as usize != geom.len()
        {
            return None;
        }
        let mut ids = vec![0u32; count as usize];
        let mut filled: u32 = 0;
        if CGGetActiveDisplayList(count, ids.as_mut_ptr(), &mut filled) != 0 || filled != count {
            return None;
        }
        let bounds: Vec<(f64, f64, f64, f64)> = ids
            .iter()
            .map(|&id| {
                let r = CGDisplayBounds(id);
                (r.origin.x, r.origin.y, r.size.width, r.size.height)
            })
            .collect();
        let main_height = CGDisplayBounds(CGMainDisplayID()).size.height;
        let logical: Vec<(f64, f64, f64, f64)> = geom.iter().map(|g| g.logical_rect()).collect();
        let mapping = match_displays_to_cg(&logical, &bounds, main_height)?;
        let mut out = Vec::with_capacity(ids.len());
        for &cg_idx in &mapping {
            let uuid = CGDisplayCreateUUIDFromDisplayID(ids[cg_idx]);
            if uuid.is_null() {
                return None;
            }
            let string = CFUUIDCreateString(std::ptr::null(), uuid);
            CFRelease(uuid);
            if string.is_null() {
                return None;
            }
            let mut buf = [0 as std::ffi::c_char; 64];
            let ok = CFStringGetCString(
                string,
                buf.as_mut_ptr(),
                buf.len() as isize,
                CF_STRING_ENCODING_UTF8,
            );
            CFRelease(string);
            if !ok {
                return None;
            }
            let text = std::ffi::CStr::from_ptr(buf.as_ptr())
                .to_string_lossy()
                .into_owned();
            if text.is_empty() {
                return None;
            }
            out.push(text);
        }
        Some(out)
    }
}

/// `(id bases, user-facing names)` for the OS display names Tauri reports.
///
/// Windows reports GDI names (`\\.\DISPLAY5`) that grow as monitors reconnect, so ids come from
/// the connected monitor ([`truongpaper_platform::display_identity`]) and names from its EDID
/// ("DELL U2720Q", else "Display <n>"). Elsewhere the OS name is stable and readable.
fn monitor_ids_and_names(
    os_names: &[Option<String>],
    geom: &[DisplayGeom],
) -> (Vec<Option<String>>, Vec<String>) {
    #[allow(unused_imports)]
    use truongpaper_platform::display_identity::{display_identities, display_names};
    #[cfg(target_os = "windows")]
    {
        let identities = display_identities();
        // Clone targets share one GDI name but carry different stable ids and
        // friendly names. Id and friendly name must come from the *same*
        // chosen entry — the smallest stable id among the matches, the
        // platform's deterministic GDI-name resolution
        // (`stable_id_for_gdi_name`, which returns only the id) — never a
        // first-enumerated match for one and the minimum for the other:
        // enumeration order must not rename a display, and the name must
        // describe the panel the id names.
        let chosen: Vec<_> = os_names
            .iter()
            .map(|name| {
                name.as_deref().and_then(|n| {
                    identities
                        .iter()
                        .filter(|d| d.gdi_name.eq_ignore_ascii_case(n))
                        .min_by(|a, b| a.stable_id.cmp(&b.stable_id))
                })
            })
            .collect();
        let ids = chosen
            .iter()
            .zip(os_names.iter())
            .map(|(entry, name)| entry.map(|d| d.stable_id.clone()).or_else(|| name.clone()))
            .collect();
        let friendly: Vec<Option<String>> = chosen
            .iter()
            .map(|d| d.and_then(|d| d.friendly_name.clone()))
            .collect();
        (ids, display_names(&friendly))
    }
    #[cfg(target_os = "macos")]
    {
        // macOS display names are model names, not per-panel identities:
        // two identical panels share one name and were told apart only
        // by enumeration order, so unplugging one renamed the survivor
        // (and reordering swapped both). The per-display CoreGraphics
        // UUID is the stable, panel-owned identity; geometry values in
        // `geom` only *match* a Tauri monitor to its UUID here. When
        // the UUID match is unavailable/ambiguous, the name+resolution+
        // position fallback at least keeps twins distinct.
        if let Some(uuids) = macos_display_uuid_bases(geom) {
            let ids: Vec<Option<String>> = uuids.into_iter().map(Some).collect();
            (ids, display_names(os_names))
        } else {
            (
                macos_fallback_id_bases(os_names, geom),
                display_names(os_names),
            )
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        // Same trimmed/deduplicated naming as Windows: two identical panels must not share
        // one user-facing (and screen-reader) name.
        let _ = geom;
        (os_names.to_vec(), display_names(os_names))
    }
}

pub fn live_monitors(app: &AppHandle) -> Vec<LiveMonitor> {
    let monitors = app.available_monitors().unwrap_or_default();
    let primary = app.primary_monitor().ok().flatten();
    let os_names: Vec<Option<String>> = monitors.iter().map(|m| m.name().cloned()).collect();
    let geom: Vec<DisplayGeom> = monitors
        .iter()
        .map(|m| DisplayGeom {
            width: m.size().width,
            height: m.size().height,
            x: m.position().x,
            y: m.position().y,
            scale_factor: m.scale_factor(),
        })
        .collect();
    let (id_bases, names) = monitor_ids_and_names(&os_names, &geom);
    let ids = assign_monitor_ids(&id_bases);
    let mut out: Vec<LiveMonitor> = monitors
        .iter()
        .zip(ids.into_iter().zip(names))
        .map(|(m, (id, name))| LiveMonitor {
            name,
            id,
            width: m.size().width,
            height: m.size().height,
            x: m.position().x,
            y: m.position().y,
            scale_factor: m.scale_factor(),
            is_primary: primary
                .as_ref()
                .is_some_and(|p| p.position() == m.position() && p.size() == m.size()),
        })
        .collect();
    // Exactly one primary: mirrored displays share position+size, so every
    // match would otherwise be flagged primary (duplicate badge, ambiguous
    // primary lookups). First match in enumeration order wins; when no
    // monitor matches the OS primary, the first entry is the fallback.
    let mut primary_assigned = false;
    for monitor in &mut out {
        if monitor.is_primary && !primary_assigned {
            primary_assigned = true;
        } else {
            monitor.is_primary = false;
        }
    }
    if !out.is_empty() && !primary_assigned {
        out[0].is_primary = true;
    }
    out
}

/// `(monitor_id, is_portrait)` for every connected display.
pub fn live_monitor_orientations(app: &AppHandle) -> Vec<(String, bool)> {
    live_monitors(app)
        .into_iter()
        .map(|m| {
            let portrait = m.is_portrait();
            (m.id, portrait)
        })
        .collect()
}

pub fn validate_monitor_id(monitor_id: &str) -> Result<(), String> {
    if monitor_id.trim().is_empty() || monitor_id.len() > 256 {
        Err("Invalid monitor id".into())
    } else {
        Ok(())
    }
}

static APPLY_LOCKS: LazyLock<parking_lot::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Default::default);

/// Serializes everything that changes what `monitor_id` shows (`monitor_apply_wallpaper` and
/// the rotation scheduler), so a scheduled rotation can neither overwrite a concurrent user
/// apply nor open a second wallpaper window with the same label. Hold the guard for the whole
/// apply; the helpers below never take it themselves (no re-entrancy).
pub(crate) async fn lock_monitor_apply(monitor_id: &str) -> tokio::sync::OwnedMutexGuard<()> {
    let lock = Arc::clone(
        APPLY_LOCKS
            .lock()
            .entry(monitor_id.to_string())
            .or_default(),
    );
    lock.lock_owned().await
}

/// Newest user apply request per monitor. When several clicks queue behind a slow apply,
/// only the newest one runs; the ones in between are skipped instead of each loading in turn.
static APPLY_TICKETS: LazyLock<parking_lot::Mutex<HashMap<String, u64>>> =
    LazyLock::new(Default::default);

fn take_apply_ticket(monitor_id: &str) -> u64 {
    let mut tickets = APPLY_TICKETS.lock();
    let ticket = tickets.entry(monitor_id.to_string()).or_default();
    *ticket += 1;
    *ticket
}

fn is_latest_apply(monitor_id: &str, ticket: u64) -> bool {
    APPLY_TICKETS.lock().get(monitor_id).copied() == Some(ticket)
}

/// The newest user-apply ticket issued for `monitor_id` (`0` when none). Lets a delayed
/// restore (e.g. [`crate::commands::library::reapply_wallpaper`]) tell "the user clicked
/// something meanwhile" apart from "still in the state the release left behind" even when
/// the manual change landed on the *same* source the release had switched to.
pub(crate) fn apply_ticket(monitor_id: &str) -> u64 {
    APPLY_TICKETS.lock().get(monitor_id).copied().unwrap_or(0)
}

/// Multi-monitor applies always lock sorted, unique IDs to avoid opposing clone deadlocks.
pub(crate) async fn lock_monitor_applies<'a>(
    monitor_ids: impl IntoIterator<Item = &'a str>,
) -> Vec<tokio::sync::OwnedMutexGuard<()>> {
    let ids: std::collections::BTreeSet<_> = monitor_ids.into_iter().collect();
    let mut guards = Vec::with_capacity(ids.len());
    for id in ids {
        guards.push(lock_monitor_apply(id).await);
    }
    guards
}

/// Library-wallpaper applies currently in flight, by monitor. Registered by
/// [`show_library_wallpaper`] for its whole snapshot→install span, so property/adjustment
/// writers know which monitors to serialize against even before the wallpaper is showing.
static PENDING_WALLPAPER_APPLIES: LazyLock<parking_lot::Mutex<HashMap<(String, String), usize>>> =
    LazyLock::new(Default::default);

struct PendingApplyGuard {
    monitor_id: String,
    wallpaper_id: String,
}

impl PendingApplyGuard {
    fn register(monitor_id: &str, wallpaper_id: &str) -> Self {
        // Counted per (monitor, wallpaper): nested/concurrent guards
        // for the same monitor (even different wallpapers) coexist —
        // a single-slot insert overwrote the earlier guard, whose
        // drop then no-opped (or whose removal erased the survivor).
        *PENDING_WALLPAPER_APPLIES
            .lock()
            .entry((monitor_id.to_string(), wallpaper_id.to_string()))
            .or_default() += 1;
        Self {
            monitor_id: monitor_id.to_string(),
            wallpaper_id: wallpaper_id.to_string(),
        }
    }
}

impl Drop for PendingApplyGuard {
    fn drop(&mut self) {
        let mut pending = PENDING_WALLPAPER_APPLIES.lock();
        let key = (self.monitor_id.clone(), self.wallpaper_id.clone());
        if let Some(count) = pending.get_mut(&key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                pending.remove(&key);
            }
        }
    }
}

fn pending_apply_monitors(wallpaper_id: &str) -> Vec<String> {
    let mut monitors: Vec<String> = PENDING_WALLPAPER_APPLIES
        .lock()
        .iter()
        .filter(|((_, id), count)| id.as_str() == wallpaper_id && **count > 0)
        .map(|((monitor, _), _)| monitor.clone())
        .collect();
    monitors.sort();
    monitors.dedup();
    monitors
}

/// Monitors with an apply in flight for any of `wallpaper_ids` (deduped,
/// sorted). Used by playlist deletion's second pass to visit displays
/// whose first-time playlist apply registered a pending entry but had not
/// yet persisted/installed the playlist source when the delete snapshot
/// was taken — locking that monitor waits the apply out, after which the
/// under-lock recheck sees the resurrected deleted source.
pub(crate) fn pending_apply_monitors_for_wallpapers(wallpaper_ids: &[String]) -> Vec<String> {
    let mut monitors: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for wallpaper_id in wallpaper_ids {
        monitors.extend(pending_apply_monitors(wallpaper_id));
    }
    monitors.into_iter().collect()
}

/// Playlist applies currently in flight, counted per `(monitor, playlist_id)`.
/// Registered by [`apply_source`]/[`show_playlist_item`] at apply *start* — before the
/// first-playable scan and for every item kind, including `PhotoApiDraw`, which never
/// registers a workshop pending guard — so a playlist delete's second pass
/// (`pending_apply_monitors_for_playlist`) can see a first-time apply that has read the
/// playlist but persisted/installed nothing yet. The count lets the nested
/// `apply_source` -> `show_playlist_item` registrations for one apply coexist.
static PENDING_PLAYLIST_APPLIES: LazyLock<parking_lot::Mutex<HashMap<(String, String), usize>>> =
    LazyLock::new(Default::default);

struct PendingPlaylistApplyGuard {
    monitor_id: String,
    playlist_id: String,
}

impl PendingPlaylistApplyGuard {
    fn register(monitor_id: &str, playlist_id: &str) -> Self {
        // Counted per (monitor, playlist): overwriting the single
        // per-monitor slot's id leaked the earlier guard's count
        // forever (its drop saw an id mismatch and never decremented,
        // and the survivor's drop stopped at the leaked count).
        *PENDING_PLAYLIST_APPLIES
            .lock()
            .entry((monitor_id.to_string(), playlist_id.to_string()))
            .or_default() += 1;
        Self {
            monitor_id: monitor_id.to_string(),
            playlist_id: playlist_id.to_string(),
        }
    }
}

impl Drop for PendingPlaylistApplyGuard {
    fn drop(&mut self) {
        let mut pending = PENDING_PLAYLIST_APPLIES.lock();
        let key = (self.monitor_id.clone(), self.playlist_id.clone());
        if let Some(count) = pending.get_mut(&key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                pending.remove(&key);
            }
        }
    }
}

/// Monitors with a playlist apply for `playlist_id` in flight right now (deduped,
/// sorted). Used by playlist deletion's second pass alongside
/// [`pending_apply_monitors_for_wallpapers`]: locking such a monitor waits the
/// apply out, after which the under-lock recheck sees any resurrecting
/// `Playlist{deleted}` source (and the apply's own recheck bails instead).
pub(crate) fn pending_apply_monitors_for_playlist(playlist_id: &str) -> Vec<String> {
    let pending = PENDING_PLAYLIST_APPLIES.lock();
    let mut monitors: Vec<String> = pending
        .iter()
        .filter(|((_, id), count)| id == playlist_id && **count > 0)
        .map(|((monitor, _), _)| monitor.clone())
        .collect();
    monitors.sort();
    monitors.dedup();
    monitors
}

/// Every monitor a `wallpaper_id` write must serialize with right now: the ones already
/// showing it *and* the ones with an apply for it in flight.
pub(crate) fn wallpaper_write_targets(
    state: &AppState,
    wallpaper_id: &str,
) -> std::collections::BTreeSet<String> {
    state
        .host
        .monitors_showing(wallpaper_id)
        .into_iter()
        .map(|(id, _)| id)
        .chain(pending_apply_monitors(wallpaper_id))
        .collect()
}

/// Locks every monitor a property/adjustment write for `wallpaper_id` must serialize with.
/// The target set is re-snapshotted after locking; if a new target appeared while waiting,
/// release and retry with the expanded set (locking the extra monitor while holding the
/// others could deadlock against an apply acquiring in sorted order). Returns the locked
/// target set together with the guards, so callers can re-snapshot *after* their DB write
/// (see [`lock_new_wallpaper_write_targets`]): the snapshot taken here is not atomic with
/// that later write, and an apply that registered between the two must still be waited out
/// before the update is forwarded to the live runtimes.
pub(crate) async fn lock_wallpaper_write_targets(
    state: &AppState,
    wallpaper_id: &str,
) -> (
    std::collections::BTreeSet<String>,
    Vec<tokio::sync::OwnedMutexGuard<()>>,
) {
    let mut targets = wallpaper_write_targets(state, wallpaper_id);
    loop {
        let guards = lock_monitor_applies(targets.iter().map(|s| s.as_str())).await;
        let refreshed = wallpaper_write_targets(state, wallpaper_id);
        if refreshed.iter().all(|id| targets.contains(id)) {
            return (targets, guards);
        }
        targets.extend(refreshed);
        drop(guards);
    }
}

/// Locks every write target that appeared after `known` was locked (e.g. during the DB
/// write itself), re-snapshotting until the set is stable under the held locks.
///
/// The guards for `known` are already held by the caller, but locking only the newly
/// appeared monitors while holding them can deadlock: a new target that sorts *before* a
/// held one may be held by another apply that is itself waiting for the held monitor
/// (out-of-order acquisition). So when the target set grew, the known guards are dropped
/// and the *full* union is re-acquired in sorted order (`lock_monitor_applies`); the
/// caller adopts the returned guards (they cover `known` plus any newcomers). The returned
/// flag is `true` when such a release-and-reacquire happened: during the brief release a
/// concurrent writer for the same wallpaper can write a *newer* DB value and forward it
/// before this caller forwards its own (older) one. Callers must therefore re-validate
/// after a `true` return that the DB still holds *their* value before forwarding, and
/// skip the forward when it does not (the newer writer owns it).
pub(crate) async fn lock_new_wallpaper_write_targets(
    state: &AppState,
    wallpaper_id: &str,
    known: std::collections::BTreeSet<String>,
    known_guards: Vec<tokio::sync::OwnedMutexGuard<()>>,
) -> (Vec<tokio::sync::OwnedMutexGuard<()>>, bool) {
    let mut targets = known;
    let mut guards = known_guards;
    let mut reacquired = false;
    loop {
        let refreshed = wallpaper_write_targets(state, wallpaper_id);
        if refreshed.iter().all(|id| targets.contains(id)) {
            return (guards, reacquired);
        }
        targets.extend(refreshed);
        // Release everything and re-acquire the full union in sorted order (see above).
        drop(guards);
        reacquired = true;
        guards = lock_monitor_applies(targets.iter().map(|s| s.as_str())).await;
    }
}

/// The persisted `(user_paused, volume)` for one monitor over an already-locked
/// connection (per-monitor pause override or the global flag; stored volume when
/// present and valid): callers hold the DB lock across the read *and* the host
/// setters that follow it (see [`seed_persisted_pause_volume`]) — pause/volume
/// writers persist under the same lock and apply to the host while still holding
/// it, so a value read here is either already fully applied to the host or the
/// writer is still blocked, never a half-landed stale one.
fn persisted_pause_volume_locked(
    conn: &rusqlite::Connection,
    monitor_id: &str,
) -> (bool, Option<f32>) {
    let pause = crate::controls::load_pause(conn);
    let paused = pause
        .monitors
        .get(monitor_id)
        .copied()
        .unwrap_or(pause.global);
    let volume = crate::controls::load_monitor_volumes(conn)
        .get(monitor_id)
        .copied()
        .filter(|v| v.is_finite() && (0.0..=1.0).contains(v));
    (paused, volume)
}

/// Seeds a not-yet-created (or generation-0) host entry for `monitor_id` — and, in span
/// mode, for the routed span-source entry the install will land on — from the persisted
/// pause/volume, so a runtime installed *before* any `monitors_list` call (e.g. a
/// reconnected display restored runtime-first) inherits them instead of host defaults.
/// The host creates entries with defaults (`user_paused` = global, volume 1.0) at first
/// touch, so seeding must happen at install/creation time, not only in `monitors_list`.
/// Entries that already carry an installed runtime (generation > 0) are left alone: their
/// in-memory values are newer than any persisted snapshot.
fn seed_persisted_pause_volume(state: &AppState, monitor_id: &str) {
    let mut targets = vec![monitor_id.to_string()];
    let routed = state.host.route_apply(monitor_id, true);
    if routed != monitor_id {
        targets.push(routed);
    }
    for id in targets {
        // Hold the DB lock across the read, the generation re-checks and both host
        // setters: pause/volume writers (`apply_user_pause` / `monitor_set_volume`)
        // persist-then-set under this same lock, so no fresher writer can land between
        // the read and the setters and then be overwritten with the stale snapshot
        // (which would diverge host/DB permanently once generation > 0, where the
        // generation guard here no longer protects the entry). The generation is
        // re-checked immediately before each setter for the remaining install race.
        let conn = state.db.lock();
        if state.host.monitor(&id).is_some_and(|rt| rt.generation != 0) {
            continue;
        }
        let (paused, volume) = persisted_pause_volume_locked(&conn, &id);
        // Re-check right before the write: a runtime installed since the check above
        // must not have its (newer) pause clobbered by these persisted values.
        if state.host.monitor(&id).is_some_and(|rt| rt.generation != 0) {
            continue;
        }
        state.host.set_user_paused(Some(&id), paused);
        if let Some(volume) = volume {
            if state.host.monitor(&id).is_some_and(|rt| rt.generation != 0) {
                continue;
            }
            state.host.set_monitor_volume(&id, volume);
        }
    }
}

/// Transition for what `source` shows: a playlist's own effect and length, otherwise the global
/// (Photography) setting with no length override.
pub(crate) fn transition_for(
    state: &AppState,
    source: &WallpaperSource,
) -> (IpcTransitionType, Option<f32>) {
    if let WallpaperSource::Playlist { playlist_id } = source {
        if let Ok(Some(playlist)) = db::get_playlist(&state.db.lock(), playlist_id) {
            if let Some(t) = playlist.transition {
                return (
                    IpcTransitionType::from_setting(&t.transition_type),
                    Some(t.duration_seconds),
                );
            }
        }
    }
    (settings_modes(state).1, None)
}

/// Whether `source`'s backing row still exists: a playlist row for a
/// `Playlist` source, a wallpaper row for a `Workshop` source (every
/// Scene/Web/Video/Application wallpaper is row-backed this way, whatever
/// runtime kind it installs). `PhotoApi`/`None` have no backing row and
/// always exist. Row-backed kinds whose row is gone must never be
/// persisted as a monitor source again — no apply can resolve them.
#[allow(dead_code)] // superseded by `persist_monitor_source_checked_with_photo` at the rollback site
pub(crate) fn source_still_exists(
    state: &AppState,
    source: &WallpaperSource,
) -> Result<bool, String> {
    match source {
        WallpaperSource::Playlist { playlist_id } => {
            Ok(db::get_playlist(&state.db.lock(), playlist_id)?.is_some())
        }
        WallpaperSource::Workshop { wallpaper_id } => {
            Ok(db::get_wallpaper(&state.db.lock(), wallpaper_id)?.is_some())
        }
        WallpaperSource::PhotoApi | WallpaperSource::None => Ok(true),
    }
}

/// Error prefix for a compare-at-persist abort: the persisted source
/// changed since the candidate was read (see
/// [`persist_monitor_source_checked_expected`]). The photo-fallback
/// re-apply loop matches on it to re-read the newest source instead
/// of surfacing a failure.
pub(crate) const PERSIST_SOURCE_CHANGED: &str =
    "persisted monitor source changed since it was read";

/// Playlist items/mode snapshot a playlist apply scanned against: the
/// persist points reachable from a Workshop item re-verify it under
/// their own DB-lock hold, so an edit landing during the Workshop
/// awaits (playability scan, runtime startup) cannot be persisted /
/// shown from the stale snapshot the scan recheck already passed.
#[derive(Debug, Clone, PartialEq)]
struct PlaylistApplySnapshot {
    items: Vec<PlaylistItem>,
    mode: PlaylistMode,
}

/// The edited-while-applying abort shared by the scan recheck and the
/// persist-point rechecks.
fn playlist_edited_while_applying(playlist_id: &str) -> String {
    format!("Playlist '{playlist_id}' was edited while it was being applied; please try again")
}

/// Persists `source` for `monitor_id`, rechecking its backing row exists
/// under the same DB-lock hold (the single choke point for the
/// playlist/workshop persist paths: a row deleted while this apply was
/// being prepared — snapshot-then-show across awaits — must not be
/// persisted as a dangling source). Fails closed: a DB read error aborts
/// rather than persisting unverified.
#[allow(dead_code)] // kept wrapper; the _expected form carries the persist points
pub(crate) fn persist_monitor_source_checked(
    state: &AppState,
    monitor_id: &str,
    source: &WallpaperSource,
) -> Result<(), String> {
    persist_monitor_source_checked_expected(state, monitor_id, source, None)
}

/// [`persist_monitor_source_checked`] with a compare-at-persist guard:
/// when `expected` is `Some`, the persist aborts (nothing written)
/// unless the DB still holds exactly that source for `monitor_id`
/// under the same lock hold. This closes the window in the photo
/// fallback's superseding re-apply: the candidate is read, then a
/// long startup runs before the persist point (`activate`) — a newer
/// choice landing in that window must win, not be overwritten by the
/// stale candidate's persist.
pub(crate) fn persist_monitor_source_checked_expected(
    state: &AppState,
    monitor_id: &str,
    source: &WallpaperSource,
    expected: Option<&WallpaperSource>,
) -> Result<(), String> {
    persist_monitor_source_checked_expected_snapshot(state, monitor_id, source, expected, None)
}

/// [`persist_monitor_source_checked_expected`] with a playlist
/// edit-snapshot guard: when `snapshot` is present (a Playlist-source
/// apply), the persist aborts unless the live playlist row still has
/// exactly the snapshotted items/mode — checked inside this persist's
/// own DB-lock hold, so an edit landing during the Workshop awaits
/// before this persist point is caught here, not only at the earlier
/// post-scan recheck.
fn persist_monitor_source_checked_expected_snapshot(
    state: &AppState,
    monitor_id: &str,
    source: &WallpaperSource,
    expected: Option<&WallpaperSource>,
    snapshot: Option<&PlaylistApplySnapshot>,
) -> Result<(), String> {
    let conn = state.db.lock();
    if let Some(expected) = expected {
        let current = db::monitor_sources(&conn)?
            .get(monitor_id)
            .cloned()
            .unwrap_or_default();
        if current != *expected {
            return Err(format!(
                "{PERSIST_SOURCE_CHANGED}: expected {expected:?}, found {current:?}"
            ));
        }
    }
    match source {
        WallpaperSource::Playlist { playlist_id } => {
            let current = db::get_playlist(&conn, playlist_id)?;
            if current.is_none() {
                return Err(format!("Playlist '{playlist_id}' not found"));
            }
            if let Some(snapshot) = snapshot {
                if current.as_ref().is_some_and(|current| {
                    current.items != snapshot.items || current.mode != snapshot.mode
                }) {
                    return Err(playlist_edited_while_applying(playlist_id));
                }
            }
        }
        WallpaperSource::Workshop { wallpaper_id } => {
            if db::get_wallpaper(&conn, wallpaper_id)?.is_none() {
                return Err(format!("Wallpaper '{wallpaper_id}' is not in the library"));
            }
        }
        WallpaperSource::PhotoApi | WallpaperSource::None => {}
    }
    db::set_monitor_source(&conn, monitor_id, source)?;
    Ok(())
}

/// Persists a rollback source for `monitor_id` plus its previous
/// `current_photo_id`, under ONE DB-lock hold and ONE transaction: the
/// backing-row existence check for `preferred`, the source write, and the
/// photo-assignment restore all land together or not at all. Checking
/// existence in one lock scope and persisting in another let a playlist /
/// wallpaper delete between the two scopes leave a dangling persisted
/// source (and a `current_photo_id` restored separately could resurrect an
/// assignment for a source that was already gone). When the preferred
/// source's backing row is gone (or it never had one to lose), the
/// `PhotoApi` fallback — which needs no backing row — is persisted in the
/// same transaction instead. A DB read/write error aborts fail-closed:
/// nothing is persisted and the caller keeps the source it committed
/// before the failed show. Returns the source actually persisted.
pub(crate) fn persist_monitor_source_checked_with_photo(
    state: &AppState,
    monitor_id: &str,
    preferred: &WallpaperSource,
    current_photo_id: Option<&str>,
) -> Result<WallpaperSource, String> {
    let mut conn = state.db.lock();
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let preferred_exists = match preferred {
        WallpaperSource::Playlist { playlist_id } => db::get_playlist(&tx, playlist_id)?.is_some(),
        WallpaperSource::Workshop { wallpaper_id } => {
            db::get_wallpaper(&tx, wallpaper_id)?.is_some()
        }
        WallpaperSource::PhotoApi | WallpaperSource::None => true,
    };
    let chosen = if preferred_exists {
        preferred.clone()
    } else {
        WallpaperSource::PhotoApi
    };
    db::set_monitor_source(&tx, monitor_id, &chosen)?;
    if let Some(photo_id) = current_photo_id {
        tx.execute(
            "UPDATE monitor_assignments SET current_photo_id = ?1 WHERE monitor_id = ?2",
            rusqlite::params![photo_id, monitor_id],
        )
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(chosen)
}

/// Rolls back a just-persisted monitor source after a failed activation
/// step that ran AFTER the compare-at-persist succeeded (the Application
/// arm's deferred spawn / teardown rechecks): if the DB still holds
/// exactly `installed` (this apply's source), restore `rollback` — the
/// backing-row-checked predecessor, falling back to `PhotoApi` when
/// its row is gone in the SAME lock hold — so the persisted source
/// never names a wallpaper that is not running. A newer choice that
/// landed after our persist (DB no longer holds `installed`) is left
/// untouched. Best-effort by design (the caller is already failing):
/// a rollback error is logged, never masks the activation error.
#[allow(dead_code)] // the Application arm that calls it is Windows-only
pub(crate) fn rollback_persisted_monitor_source(
    state: &AppState,
    monitor_id: &str,
    installed: &WallpaperSource,
    rollback: &WallpaperSource,
    rollback_photo_id: Option<&str>,
) {
    let mut conn = state.db.lock();
    let current = match db::monitor_sources(&conn) {
        Ok(sources) => sources.get(monitor_id).cloned().unwrap_or_default(),
        Err(err) => {
            tracing::warn!(
                "could not read the persisted source for {monitor_id} to roll back \
                 {installed:?} to {rollback:?}: {err}"
            );
            return;
        }
    };
    if current != *installed {
        return;
    }
    let rollback_exists = match rollback {
        WallpaperSource::Playlist { playlist_id } => {
            db::get_playlist(&conn, playlist_id).is_ok_and(|p| p.is_some())
        }
        WallpaperSource::Workshop { wallpaper_id } => {
            db::get_wallpaper(&conn, wallpaper_id).is_ok_and(|p| p.is_some())
        }
        WallpaperSource::PhotoApi | WallpaperSource::None => true,
    };
    let chosen = if rollback_exists {
        rollback
    } else {
        &WallpaperSource::PhotoApi
    };
    // Source AND the predecessor's `current_photo_id` land in ONE
    // transaction: the installed persist cleared the photo assignment
    // (`set_monitor_source` clears it for every non-PhotoApi source),
    // so a source-only rollback stranded the assignment the rollback
    // was protecting (a Playlist predecessor preserving its drawn
    // photo, or PhotoApi resuming it). Restoring the captured id
    // alongside the chosen source mirrors the photo-fallback rollback
    // in `show_photo_with_fallback`.
    let rollback_result: Result<(), String> = (|| {
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        db::set_monitor_source(&tx, monitor_id, chosen)?;
        tx.execute(
            "UPDATE monitor_assignments SET current_photo_id = ?1 WHERE monitor_id = ?2",
            rusqlite::params![rollback_photo_id, monitor_id],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())
    })();
    if let Err(err) = rollback_result {
        tracing::warn!(
            "could not roll the persisted source for {monitor_id} back from \
             {installed:?} to {chosen:?}: {err}"
        );
    }
}

/// Persists the `Playlist` source for a PhotoApiDraw show while preserving
/// the monitor's current photo assignment, in ONE DB-lock hold / transaction
/// (playlist-existence check, source write, and photo restore together or
/// not at all). `set_monitor_source` clears `current_photo_id` for every
/// non-PhotoApi source, so the plain checked persist before
/// `show_photo(draw_new = false)` erased the very photo the resume was about
/// to re-show (it then drew fresh instead). Reordering show-before-persist
/// is not safe either: `set_photo_host_source` inside `show_photo` reads the
/// persisted source to install the host source/transition, so the Playlist
/// source must already be persisted when the show runs. Preserving the
/// assignment across this persist is the sound order. A missing playlist
/// fails closed (nothing persisted), matching
/// [`persist_monitor_source_checked`].
#[allow(dead_code)] // kept wrapper; the _expected form carries the persist points
fn persist_playlist_source_preserving_photo(
    state: &AppState,
    monitor_id: &str,
    playlist_id: &str,
) -> Result<(), String> {
    persist_playlist_source_preserving_photo_expected(state, monitor_id, playlist_id, None)
}

/// [`persist_playlist_source_preserving_photo`] with the same
/// compare-at-persist guard as
/// [`persist_monitor_source_checked_expected`]: when `expected` is
/// `Some`, abort (nothing written) unless the DB still holds exactly
/// that source — checked inside this persist's own transaction.
fn persist_playlist_source_preserving_photo_expected(
    state: &AppState,
    monitor_id: &str,
    playlist_id: &str,
    expected: Option<&WallpaperSource>,
) -> Result<(), String> {
    persist_playlist_source_preserving_photo_snapshot(
        state,
        monitor_id,
        playlist_id,
        expected,
        None,
    )
}

/// [`persist_playlist_source_preserving_photo_expected`] with the same
/// playlist edit-snapshot guard as
/// [`persist_monitor_source_checked_expected_snapshot`], checked
/// inside this persist's own transaction.
fn persist_playlist_source_preserving_photo_snapshot(
    state: &AppState,
    monitor_id: &str,
    playlist_id: &str,
    expected: Option<&WallpaperSource>,
    snapshot: Option<&PlaylistApplySnapshot>,
) -> Result<(), String> {
    use rusqlite::OptionalExtension as _;
    let source = WallpaperSource::Playlist {
        playlist_id: playlist_id.to_string(),
    };
    let mut conn = state.db.lock();
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    if let Some(expected) = expected {
        let current = db::monitor_sources(&tx)?
            .get(monitor_id)
            .cloned()
            .unwrap_or_default();
        if current != *expected {
            return Err(format!(
                "{PERSIST_SOURCE_CHANGED}: expected {expected:?}, found {current:?}"
            ));
        }
    }
    let current_playlist = db::get_playlist(&tx, playlist_id)?;
    if current_playlist.is_none() {
        return Err(format!("Playlist '{playlist_id}' not found"));
    }
    if let Some(snapshot) = snapshot {
        if current_playlist
            .as_ref()
            .is_some_and(|current| current.items != snapshot.items || current.mode != snapshot.mode)
        {
            return Err(playlist_edited_while_applying(playlist_id));
        }
    }
    let previous_photo_id: Option<String> = tx
        .query_row(
            "SELECT current_photo_id FROM monitor_assignments WHERE monitor_id = ?1",
            rusqlite::params![monitor_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|e| e.to_string())?
        .flatten();
    db::set_monitor_source(&tx, monitor_id, &source)?;
    if let Some(photo_id) = previous_photo_id {
        tx.execute(
            "UPDATE monitor_assignments SET current_photo_id = ?1 WHERE monitor_id = ?2",
            rusqlite::params![photo_id, monitor_id],
        )
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(())
}

/// Persists one monitor volume (and its routed span-source entry, when it
/// draws through a different entry) in ONE transaction, so a failure of
/// the routed write cannot leave the target persisted while the routed
/// entry keeps its old value (the two persisted values — and, after a
/// restart, the target/routed volumes — would diverge). The caller runs
/// the host setters only after this commits.
fn persist_monitor_volumes_atomic(
    conn: &mut rusqlite::Connection,
    monitor_id: &str,
    routed: &str,
    volume: f32,
) -> Result<(), String> {
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    crate::controls::persist_monitor_volume(&tx, monitor_id, volume)?;
    if routed != monitor_id {
        crate::controls::persist_monitor_volume(&tx, routed, volume)?;
    }
    tx.commit().map_err(|e| e.to_string())
}

fn settings_modes(state: &AppState) -> (IpcFitMode, IpcTransitionType) {
    let s = state.settings.lock();
    (
        IpcFitMode::from_setting(&s.default_fit_mode),
        IpcTransitionType::from_setting(&s.transition_type),
    )
}

/// Every user property of a wallpaper as `{ key: value }`: the `project.json`
/// `general.properties.<key>.value` defaults overlaid with the stored user overrides.
pub fn effective_user_properties(
    project_json: &Value,
    user: &Map<String, Value>,
) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(props) = project_json
        .pointer("/general/properties")
        .and_then(Value::as_object)
    {
        for (key, prop) in props {
            if let Some(v) = prop.get("value") {
                out.insert(key.clone(), v.clone());
            }
        }
    }
    for (key, v) in user {
        out.insert(key.clone(), v.clone());
    }
    out
}

/// `window.__truongpaper_dispatch_properties({"key":{"value":v},...}, null);` for Web pages.
pub fn web_properties_js(props: &Map<String, Value>) -> Result<String, String> {
    let pairs: Vec<(String, String)> = props
        .iter()
        .map(|(k, v)| (k.clone(), v.to_string()))
        .collect();
    truongpaper_renderer::properties_dispatch_js(
        &truongpaper_renderer::we_property_payload(&pairs)?,
        None,
    )
}

/// `<install_dir>/<project.json file>` for an Application wallpaper, which must resolve to an
/// existing file strictly inside the install directory (no `..` / symlink escapes).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn application_exe_path(
    install_dir: &Path,
    project_file: &str,
) -> Result<PathBuf, String> {
    let rel = project_file.trim();
    if rel.is_empty() {
        return Err("project.json has no executable 'file'".into());
    }
    // Windows ADS pattern (`file.exe:stream`): the spawned path must name
    // the file itself, never a named stream of it that the default-data
    // hash/containment checks cannot see.
    #[cfg(windows)]
    if rel.contains(':') {
        return Err("Application executable 'file' must not name an alternate data stream".into());
    }
    let exe = install_dir.join(rel);
    if !exe.is_file() || !crate::commands::library::is_strictly_within(&exe, install_dir) {
        return Err(format!(
            "Application executable '{rel}' is not inside the wallpaper folder"
        ));
    }
    Ok(exe)
}

/// Settings-table key under which the user's trust for an Application wallpaper's executable
/// is recorded. The value is a fingerprint of the executable (resolved path + a streaming
/// SHA-256 of its *contents*), so replacing the program — even preserving size and mtime —
/// invalidates earlier consent.
fn application_trust_key(wallpaper_id: &str) -> String {
    format!("trusted_application:{wallpaper_id}")
}

/// Minimal streaming SHA-256 (FIPS 180-4). `sha2` is only a transitive dependency (via
/// Tauri), not a direct one, and this change is scoped to `commands/**`, so the digest is
/// implemented here rather than pulling a new dependency in `Cargo.toml`.
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total: u64,
}

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total: 0,
        }
    }

    fn compress(&mut self, block: &[u8]) {
        debug_assert_eq!(block.len(), 64);
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h) = (
            self.state[0],
            self.state[1],
            self.state[2],
            self.state[3],
            self.state[4],
            self.state[5],
            self.state[6],
            self.state[7],
        );
        for i in 0..64 {
            let sum1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(sum1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let sum0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = sum0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, value) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total = self.total.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            self.compress(&data[..64]);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self.total.wrapping_mul(8);
        self.update(&[0x80]);
        while self.buf_len != 56 {
            self.update(&[0]);
        }
        // `update` counted the padding in `total`; write the length directly.
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);
        let mut out = String::with_capacity(64);
        for word in self.state {
            out.push_str(&format!("{word:08x}"));
        }
        out
    }
}

/// Largest executable whose SHA-256 trust fingerprint is computed (512 MiB): hashing is
/// synchronous file I/O, so async callers run it via `spawn_blocking` and the size is capped
/// (and re-checked while reading, for a file that grows after the stat) instead of being
/// unbounded.
const MAX_APPLICATION_HASH_BYTES: u64 = 512 * 1024 * 1024;

/// Aggregate cap on the total bytes hashed for one fingerprint (the
/// executable plus every companion): the per-file cap alone would allow
/// 512 companions just under it each, turning one trust check/spawn into
/// hundreds of GiB of hashing. Beyond this total the fingerprint is
/// refused (fail closed) instead of hashing unbounded volume.
const MAX_TOTAL_HASH_BYTES: u64 = 512 * 1024 * 1024;

/// Streaming SHA-256 of `reader`, hex-encoded, refusing more than
/// [`MAX_APPLICATION_HASH_BYTES`].
fn sha256_reader<R: std::io::Read>(mut reader: R) -> Result<String, String> {
    let mut hasher = Sha256::new();
    let mut chunk = [0u8; 8192];
    let mut total: u64 = 0;
    loop {
        let read = reader.read(&mut chunk).map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > MAX_APPLICATION_HASH_BYTES {
            return Err(format!(
                "Executable is larger than {} MiB; refusing to fingerprint it",
                MAX_APPLICATION_HASH_BYTES / (1024 * 1024)
            ));
        }
        hasher.update(&chunk[..read]);
    }
    Ok(hasher.finalize_hex())
}

/// Streaming SHA-256 of a file's contents, hex-encoded (size-capped; see
/// [`MAX_APPLICATION_HASH_BYTES`]). Retained for tests; production fingerprinting
/// goes through [`hash_open_exe`] so the exe segment is never trusted alone.
#[allow(dead_code)]
fn sha256_file_hex(path: &Path) -> Result<String, String> {
    let file = open_exe_no_follow(path)?;
    if file.metadata().map_err(|e| e.to_string())?.len() > MAX_APPLICATION_HASH_BYTES {
        return Err(format!(
            "Executable is larger than {} MiB; refusing to fingerprint it",
            MAX_APPLICATION_HASH_BYTES / (1024 * 1024)
        ));
    }
    sha256_reader(file)
}

/// Identity of one opened file (size + mtime everywhere, device/inode on Unix, volume
/// serial + file index on Windows), used to prove the path about to be spawned is still
/// the file that was hashed. Size+mtime alone would pass a same-size/mtime rename or
/// hard-link swap on Windows, so the index is read from the opened handle
/// (`GetFileInformationByHandle`'s `nFileIndex` + `dwVolumeSerialNumber`).
#[derive(PartialEq, Eq)]
struct FileIdentity {
    len: u64,
    modified: Option<std::time::SystemTime>,
    /// ctime (change time) on Unix: an in-place content rewrite updates it
    /// even when mtime is restored afterwards (`utimensat` cannot set
    /// ctime), so the memo key below changes on a timestamp-restored
    /// rewrite instead of serving the stale fingerprint.
    #[cfg(unix)]
    ctime_nsec: i128,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(windows)]
    volume_serial: u32,
    #[cfg(windows)]
    file_index: u64,
}

impl FileIdentity {
    /// Stable string form of this identity (size + mtime + device/inode or
    /// volume/file-index), for the short-TTL fingerprint memo key.
    fn fingerprint_key(&self) -> String {
        let nanos = self
            .modified
            .and_then(|t| t.duration_since(std::time::SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut key = format!("{}:{nanos}:", self.len);
        #[cfg(unix)]
        key.push_str(&format!("{}:{}:{}:", self.dev, self.ino, self.ctime_nsec));
        #[cfg(windows)]
        key.push_str(&format!("{}:{}:", self.volume_serial, self.file_index));
        key
    }
}

/// `(volume serial, file index)` of an opened file on Windows, from its handle.
#[cfg(windows)]
fn windows_file_index(file: &std::fs::File) -> Result<(u32, u64), String> {
    use std::os::windows::io::AsRawHandle as _;
    // Declared directly (kernel32) rather than via the `windows` crate: the
    // `Win32_Storage_FileSystem` feature is not enabled for this crate, and
    // `MetadataExt::file_index` is still unstable (`windows_by_handle`).
    // The real 52-byte `BY_HANDLE_FILE_INFORMATION`: omitting the size/link
    // fields shifted `file_index_high/low` onto `nFileSizeHigh/Low`, so the
    // identity compared file sizes instead of file indexes.
    #[repr(C)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        creation_time: [u32; 2],
        last_access_time: [u32; 2],
        last_write_time: [u32; 2],
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }
    extern "system" {
        fn GetFileInformationByHandle(
            file: *mut std::ffi::c_void,
            information: *mut ByHandleFileInformation,
        ) -> i32;
    }
    let mut info = ByHandleFileInformation {
        file_attributes: 0,
        creation_time: [0; 2],
        last_access_time: [0; 2],
        last_write_time: [0; 2],
        volume_serial_number: 0,
        file_size_high: 0,
        file_size_low: 0,
        number_of_links: 0,
        file_index_high: 0,
        file_index_low: 0,
    };
    // SAFETY: `file` is a live opened handle; `info` is a valid out-pointer for the call.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let index = ((u64::from(info.file_index_high)) << 32) | u64::from(info.file_index_low);
    Ok((info.volume_serial_number, index))
}

/// Identity of an already-opened file, read from that handle.
fn file_identity_for_handle(file: &std::fs::File) -> Result<FileIdentity, String> {
    let meta = file.metadata().map_err(|e| e.to_string())?;
    #[cfg(windows)]
    let (volume_serial, file_index) = windows_file_index(file)?;
    Ok(FileIdentity {
        len: meta.len(),
        modified: meta.modified().ok(),
        #[cfg(unix)]
        ctime_nsec: {
            use std::os::unix::fs::MetadataExt as _;
            i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec())
        },
        #[cfg(unix)]
        dev: {
            use std::os::unix::fs::MetadataExt as _;
            meta.dev()
        },
        #[cfg(unix)]
        ino: {
            use std::os::unix::fs::MetadataExt as _;
            meta.ino()
        },
        #[cfg(windows)]
        volume_serial,
        #[cfg(windows)]
        file_index,
    })
}

/// Identity of the file `path` currently resolves to, read from a freshly opened handle
/// (so Windows compares the volume/file index of the file behind the path, not just
/// size+mtime from a path stat).
fn file_identity_for_path(path: &Path) -> Result<FileIdentity, String> {
    let file = open_exe_no_follow(path)?;
    file_identity_for_handle(&file)
}

/// Opens an executable without following symlinks and without ever blocking on
/// a FIFO/device in place of the file: `path` is canonicalized first (the
/// `photo_preview` walk requires a canonical path and refuses symlink
/// components), then opened via `crate::photo_preview::open_no_follow_sync`
/// (`O_NOFOLLOW | O_NONBLOCK` component walk on Unix; reparse/device-refusing
/// `CreateFileW` on Windows). A non-regular open result (a FIFO swapped in
/// after the caller's checks) is refused from its metadata before any read.
fn open_exe_no_follow(path: &Path) -> Result<std::fs::File, String> {
    let canon = path.canonicalize().map_err(|e| e.to_string())?;
    let file = crate::photo_preview::open_no_follow_sync(&canon).map_err(|e| e.to_string())?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err(format!(
            "{} is not a regular file; refusing to open it",
            path.display()
        ));
    }
    Ok(file)
}

/// Short-TTL memo for [`hash_open_exe_inner`]: trust, playability and prompt
/// checks for the same executable can land milliseconds apart, and re-hashing
/// up to 512 MiB several times per apply is wasteful. Keyed by (canonical
/// path, exe identity incl. Unix ctime, companion listing hash of rel-path +
/// per-file size/mtime/inode) and expiring after [`FINGERPRINT_CACHE_TTL`].
/// Honest residual: the key is metadata, not content proof — on Unix a
/// same-size in-place rewrite that also restores mtime still moves ctime, so
/// the key changes; on Windows there is no ctime in the identity (len +
/// mtime + volume/file index only) and a metadata-preserving rewrite cannot
/// be distinguished by the key at all. The memo is therefore never consulted
/// or populated on Windows (`allow_memo` is forced off there in
/// `hash_open_exe_inner`), and it is never consulted on the spawn path on
/// any platform: spawning always re-hashes the executable and companions
/// from content (`allow_memo = false` in `start_wallpaper_runtime`). On
/// Windows every fingerprint additionally re-hashes exe + companions after
/// the first pass and requires the two content fingerprints to agree (see
/// the Windows verify pass in `hash_open_exe_inner`), so no metadata-only
/// check can authorize launching different bytes than the ones hashed.
const FINGERPRINT_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(5);
static FINGERPRINT_CACHE: LazyLock<
    parking_lot::Mutex<HashMap<PathBuf, (std::time::Instant, String, String)>>,
> = LazyLock::new(Default::default);

fn fingerprint_cache_get(canon: &Path, key: &str) -> Option<String> {
    let cache = FINGERPRINT_CACHE.lock();
    let (expires, cached_key, fingerprint) = cache.get(canon)?;
    (cached_key == key && *expires > std::time::Instant::now()).then(|| fingerprint.clone())
}

fn fingerprint_cache_put(canon: &Path, key: &str, fingerprint: &str) {
    let mut cache = FINGERPRINT_CACHE.lock();
    if cache.len() >= 64 {
        cache.clear();
    }
    cache.insert(
        canon.to_path_buf(),
        (
            std::time::Instant::now() + FINGERPRINT_CACHE_TTL,
            key.to_string(),
            fingerprint.to_string(),
        ),
    );
}

/// Opens `exe` once, hashes it *from that handle*, and verifies the handle still describes
/// the same file afterwards (and that `exe` still resolves to it). Returns the trust
/// fingerprint and the handle's identity, so a spawner can re-verify the path immediately
/// before launching. Residual window: the OS spawn API takes a path, not our handle, so a
/// symlink swap between the final stat and the exec itself cannot be fully excluded on every
/// platform (on Unix a `/dev/fd` exec would close it, but is not portable); the identity +
/// hash recheck makes the window a bare stat-to-exec race instead of a whole hash duration.
#[allow(dead_code)] // test-only wrapper (production uses the inner fn)
fn hash_open_exe(exe: &Path) -> Result<(String, FileIdentity), String> {
    hash_open_exe_inner(exe, None, true)
}

/// `install_root` (when given) bounds the companion walk: ancestors of the
/// exe's folder up to the install root are walked too (see
/// [`companion_candidates`]). `allow_memo = false` always re-hashes from
/// content and neither reads nor populates the memo — the spawn path.
fn hash_open_exe_inner(
    exe: &Path,
    install_root: Option<&Path>,
    allow_memo: bool,
) -> Result<(String, FileIdentity), String> {
    // Windows has no ctime to bind the memo key to content changes: a
    // same-size in-place rewrite with restored mtime keeps the metadata key
    // (len + mtime + volume/file index) identical, so a memo hit could
    // return a stale fingerprint for different bytes. Never consult or
    // populate the memo on Windows — hash from content regardless (the
    // Windows verify pass below then binds the result to a second content
    // pass). Runtime `cfg!` (not `#[cfg]`) so the block below type-checks
    // on every platform.
    let allow_memo = allow_memo && !cfg!(windows);
    // Bind the fingerprint to the *canonical* executable path (symlinks and
    // swapped path components resolved), never the caller's spelling: two
    // spellings of different files must not share a fingerprint, and the
    // same file reached through a symlink must not mint a second one.
    let canon = exe.canonicalize().map_err(|e| e.to_string())?;
    // Two passes at most: a cache hit whose identity/listing recheck moved, or
    // a post-hash re-enumeration that disagrees with the key the hashing used,
    // recomputes once from a fresh enumeration instead of trusting either.
    for _attempt in 0..2 {
        // Enumerate companions (bounded walk, no canonicalization per entry) and stat
        // the exe *before* the memo lookup, so a cache hit still costs a fresh
        // identity + listing pass — only the content hashing is memoized.
        let candidates = companion_candidates(&canon, install_root)?;
        let key_identity = file_identity_for_path(&canon)?;
        let listing_key = companion_listing_key(&candidates);
        let cache_key = format!("{}|{}", key_identity.fingerprint_key(), listing_key);
        if allow_memo {
            if let Some(cached) = fingerprint_cache_get(&canon, &cache_key) {
                // Cache-hit identity compared to the key identity (and the listing
                // rechecked by re-enumeration): any mismatch recomputes below.
                let identity = file_identity_for_path(&canon)?;
                let listing_now =
                    companion_listing_key(&companion_candidates(&canon, install_root)?);
                if identity == key_identity && listing_now == listing_key {
                    return Ok((cached, identity));
                }
                continue;
            }
        }
        let mut file = open_exe_no_follow(&canon)?;
        let identity = file_identity_for_handle(&file)?;
        if identity.len > MAX_APPLICATION_HASH_BYTES {
            return Err(format!(
                "Executable is larger than {} MiB; refusing to fingerprint it",
                MAX_APPLICATION_HASH_BYTES / (1024 * 1024)
            ));
        }
        let hex = sha256_reader(&mut file)?;
        if file_identity_for_handle(&file)? != identity {
            return Err("Application executable changed while it was being checked".into());
        }
        if file_identity_for_path(&canon)? != identity {
            return Err("Application executable changed while it was being checked".into());
        }
        // An Application executable can load companion libraries from its own
        // folder (recursively, e.g. Unity `<stem>_Data/Plugins`) and launch sibling
        // executables, so hashing only the executable would leave the trusted code
        // incomplete: a swapped DLL beside a trusted exe would still spawn. Bind
        // the relative paths + content hashes of every loadable companion
        // (.dll/.dylib/.so) and sibling executable (.exe, or an executable-bit
        // binary on Unix such as a Mach-O helper) under the exe's folder. The
        // exe's own `sha256:` segment stays last (the frontend extracts the exe
        // hex after the final `sha256:` for display compare only; trust storage
        // compares the *full* fingerprint — see `application_set_trusted`).
        let companions = companion_library_fingerprints(&canon, &candidates, identity.len)?;
        let companions_segment = companions
            .iter()
            .map(|(name, hash)| format!("{}={hash}", escape_fingerprint_name(name)))
            .collect::<Vec<_>>()
            .join(",");
        let fingerprint = format!("{}|lib:{companions_segment}|sha256:{hex}", canon.display());
        // Post-hash re-enumeration: the listing key (and the exe identity in
        // the cache key) must still be the ones the hashing above used. A
        // companion appearing, vanishing or changing after its own hash would
        // otherwise return — and cache — a fingerprint for a folder that no
        // longer matches it. One recompute, then refuse.
        let key_now = format!(
            "{}|{}",
            file_identity_for_path(&canon)?.fingerprint_key(),
            companion_listing_key(&companion_candidates(&canon, install_root)?)
        );
        if key_now != cache_key {
            continue;
        }
        if cfg!(windows) {
            // Windows identity is metadata-only (len + mtime + volume/file
            // index — no ctime an in-place rewrite would move), so the
            // metadata rechecks above cannot detect a same-size,
            // mtime-restored rewrite landing after the exe hash but
            // before/during the companion hashes, or a companion rewrite
            // landing after its own hash. Bind the identity to content:
            // re-enumerate, re-hash every companion, then re-hash the exe
            // from a fresh handle (exe last, so a rewrite during the
            // companion pass is caught by the exe comparison), and require
            // the recomputed fingerprint to equal the first pass. The
            // content fingerprint is the identity key here, not metadata.
            // A mismatch retries once from a fresh enumeration, then the
            // loop exhausts and refuses closed. Residual: a rewrite landing
            // after the final exe read but before the OS spawn (which takes
            // a path, not the handle) is the documented stat-to-exec gap;
            // the spawn site re-hashes once more immediately before spawn.
            let verify_candidates = companion_candidates(&canon, install_root)?;
            let verify_companions =
                companion_library_fingerprints(&canon, &verify_candidates, identity.len)?;
            let verify_segment = verify_companions
                .iter()
                .map(|(name, hash)| format!("{}={hash}", escape_fingerprint_name(name)))
                .collect::<Vec<_>>()
                .join(",");
            let mut verify_file = open_exe_no_follow(&canon)?;
            let verify_hex = sha256_reader(&mut verify_file)?;
            let verify_fingerprint = format!(
                "{}|lib:{verify_segment}|sha256:{verify_hex}",
                canon.display()
            );
            if verify_fingerprint != fingerprint {
                continue;
            }
            // Final pass after the exe re-read: companions hashed *before*
            // the exe could have been rewritten (same size, restored
            // mtime) between their hash and the exe read, and the exe
            // comparison above would still match the first pass. Re-
            // enumerate and re-hash the companions now — after the exe —
            // and require the same set (relative paths) and segment.
            let final_candidates = companion_candidates(&canon, install_root)?;
            let final_companions =
                companion_library_fingerprints(&canon, &final_candidates, identity.len)?;
            let final_segment = final_companions
                .iter()
                .map(|(name, hash)| format!("{}={hash}", escape_fingerprint_name(name)))
                .collect::<Vec<_>>()
                .join(",");
            if final_segment != verify_segment
                || companion_listing_key(&final_candidates)
                    != companion_listing_key(&verify_candidates)
            {
                continue;
            }
            // Confirm pass: the final companion pass above ran *after*
            // the exe re-read, so a same-size/mtime-restored exe rewrite
            // landing during that companion pass would go unseen (the
            // exe comparison happened before it). Re-read the exe
            // content hash once more, after the companions, and require
            // it to equal the first pass (the final companion pass
            // after this one, below, closes the other order).
            let mut confirm_file = open_exe_no_follow(&canon)?;
            let confirm_hex = sha256_reader(&mut confirm_file)?;
            if confirm_hex != hex {
                continue;
            }
            // Final companion pass after the final exe re-read: a
            // companion swapped during the long confirm exe hash above
            // would otherwise return a trusted fingerprint while the
            // spawn loads the replacement. Re-enumerate and re-hash the
            // companions once more — after the exe — and require the
            // same set and segment, closing the exe↔companions double
            // equality on both orders (exe→companions→exe→companions).
            let confirm_candidates = companion_candidates(&canon, install_root)?;
            let confirm_companions =
                companion_library_fingerprints(&canon, &confirm_candidates, identity.len)?;
            let confirm_segment = confirm_companions
                .iter()
                .map(|(name, hash)| format!("{}={hash}", escape_fingerprint_name(name)))
                .collect::<Vec<_>>()
                .join(",");
            if confirm_segment != verify_segment
                || companion_listing_key(&confirm_candidates)
                    != companion_listing_key(&verify_candidates)
            {
                continue;
            }
        }
        if allow_memo {
            fingerprint_cache_put(&canon, &cache_key, &fingerprint);
        }
        return Ok((fingerprint, identity));
    }
    Err("Application executable or companion changed while it was being checked".into())
}

/// Escapes the fingerprint separators in a companion file name so the
/// segment cannot be forged by a crafted name.
fn escape_fingerprint_name(name: &str) -> String {
    name.replace('%', "%25")
        .replace('|', "%7C")
        .replace(',', "%2C")
        .replace('=', "%3D")
}

/// One companion file bound into the fingerprint: `rel` is its `/`-joined path
/// relative to the canonical exe dir (stable across spellings), `path` is
/// `<canon exe dir>/<rel>` built from real directory entries — never a stored
/// canonical target, so a symlinked companion cannot smuggle outside content
/// under a trusted name (re-verified at hash time).
struct CompanionCandidate {
    rel: String,
    path: PathBuf,
    /// Canonical target hashed for this candidate: identical to `path`
    /// for ordinary files, but for a candidate reached through a
    /// symlinked directory it is the resolved target path. The `rel`
    /// name stays bound in the fingerprint, and hash time re-verifies
    /// that `path` still canonicalizes to exactly this target.
    hash_path: PathBuf,
}

/// Folds `name` for extension comparison against the ASCII companion
/// suffixes: ASCII chars lowercase directly, other chars go through
/// `char::to_lowercase`, and the two letters whose Unicode lowercase is
/// themselves but whose Windows/NTFS uppercase is ASCII — `ſ` (U+017F,
/// upcases to `S`) and `ı` (U+0131, upcases to `I`) — map explicitly to
/// `s`/`i`. An ASCII-only fold misses those, so `helper.pſ1` or
/// `app.exe.confıg` would evade classification while NTFS resolves the
/// canonical ASCII name (`.ps1`/`.config`) and the loader still loads it.
fn fold_companion_name(name: &str) -> String {
    let mut folded = String::with_capacity(name.len());
    for c in name.chars() {
        match c {
            'ſ' => folded.push('s'),
            'ı' => folded.push('i'),
            _ if c.is_ascii() => folded.push(c.to_ascii_lowercase()),
            _ => folded.extend(c.to_lowercase()),
        }
    }
    folded
}

/// Whether `name` names loadable code (.dll/.dylib/.so, incl. versioned .so).
fn is_loadable_companion_name(name: &str) -> bool {
    let lower = fold_companion_name(name);
    lower.ends_with(".dll")
        || lower.ends_with(".dylib")
        || lower.ends_with(".so")
        || lower.contains(".so.")
}

/// Whether `name` names a sibling executable by extension (Windows
/// .exe/.com helpers and the script extensions a main process can hand to a
/// script host: .bat/.cmd batch, .ps1 PowerShell scripts plus the module
/// system around them — .psm1 module scripts, .psd1 module manifests (whose
/// `RootModule` key can redirect loading to a module script/binary, so the
/// manifest text itself is fingerprint-bound), .ps1xml type/format data and
/// .psc1 script catalogs, .cdxml command-discovery documents and .pssc
/// session-configuration files (both can redirect a PowerShell host to
/// script/binary entry points), .psrc PowerShell role-capability files
/// (FunctionDefinitions/ScriptsToProcess/VisibleExternalCommands can each
/// name script/binary entry points a host loads) — .vbs/.vbe and .js/.jse
/// Windows Script Host, .wsf/.wsh WSH files plus .sct/.wsc (the WSH
/// scriptlet/component files a bound .wsf/.hta loads as plain-text script),
/// and .hta HTML applications —
/// plus the loader-redirect text files: .manifest external assembly
/// manifests (the loader reads the manifest beside the exe, and its
/// contents can redirect loading), .config (subsumes the `<exe>.config`
/// form: .NET binder redirects — assembly binding redirects and file/http
/// `codeBase` entries in `<exe>.config` name the assemblies the binder
/// loads, so the config text is fingerprint-bound; this classifier is
/// name-only and cannot compare stems against the exe, so any sibling
/// `.config` is bound — over-inclusion only hashes a file, never executes
/// it), .msc MMC console files (a PATHEXT executable extension: the
/// console XML names snap-ins a host loads), and the .NET apphost
/// companions .deps.json/.runtimeconfig.json/.runtimeconfig.dev.json (the
/// host reads them beside the exe automatically; deps probing paths and
/// runtimeconfig redirects can point loading elsewhere, so the text is
/// fingerprint-bound like .config).
/// Non-native code containers and interpreter scripts are bound too: .asar
/// Electron archives and .jar Java archives (both can carry/extract code a
/// host loads), .wasm WebAssembly modules, .pyc Python bytecode, and the
/// text script formats an interpreter or script host can be handed by path —
/// .py/.lua plus the other obvious interpreter scripts .rb/.pl/.php and the
/// shells .sh/.bash/.zsh, plus the game/interpreter containers .pck (Godot
/// packs), .pak/.win (game archives/data bundles) and .pm/.luac (Perl
/// modules and compiled Lua chunks — both loadable by path), CPython's
/// startup-executed .pth companions (and their `._pth` AppleDouble form),
/// Node's .cjs/.mjs script extensions, and loose Electron/NW.js
/// `package.json` manifests whose `main`/`exports` redirect the host's
/// entry point. Magic-byte probing cannot see these (text and
/// archive payloads have no loadable-image signature), so the name-based
/// fingerprint binding is the enforcement for them.
/// Later bindings follow the same rule for other game/engine runtimes:
/// Unreal IoStore (`.ucas`/`.utoc`), Ren'Py (`.rpy`/`.rpyc`), ZIP
/// archives, Godot (`.gdextension`), Qt (`.qml`/`.qmlc`/`.jsc` plus an
/// exact `qt.conf`), and the TypeScript `.mtsx`/`.ctsx` suffixes.
/// Every name classified here is both hashed into the fingerprint by the
/// companion walk and fail-closed when found under a skipped folder by the
/// skipped-dir probe — the two call sites share this one classification.
fn is_executable_companion_name(name: &str) -> bool {
    let lower = fold_companion_name(name);
    lower.ends_with(".exe")
        || lower.ends_with(".com")
        || lower.ends_with(".bat")
        || lower.ends_with(".cmd")
        || lower.ends_with(".ps1")
        || lower.ends_with(".psm1")
        || lower.ends_with(".psd1")
        || lower.ends_with(".ps1xml")
        || lower.ends_with(".psc1")
        || lower.ends_with(".cdxml")
        || lower.ends_with(".pssc")
        || lower.ends_with(".psrc")
        || lower.ends_with(".manifest")
        || lower.ends_with(".config")
        || lower.ends_with(".vbs")
        || lower.ends_with(".vbe")
        // VBScript / VBA sources a script host loads by path (`.vb`
        // Visual Basic, `.bas` VBA/BASIC modules) alongside `.vbs` above.
        || lower.ends_with(".vb")
        || lower.ends_with(".bas")
        // PowerShell type/session configuration data (`.ps2xml` type
        // files, `.psc2` session-state cache): a PowerShell host loads
        // them by path from the companion folder (`$PSHOME`/module dir),
        // so their text is fingerprint-bound like `.ps1xml` above.
        || lower.ends_with(".ps2xml")
        || lower.ends_with(".psc2")
        || lower.ends_with(".js")
        || lower.ends_with(".jsx")
        || lower.ends_with(".jse")
        || lower.ends_with(".wsf")
        || lower.ends_with(".wsh")
        || lower.ends_with(".sct")
        || lower.ends_with(".wsc")
        || lower.ends_with(".hta")
        || lower.ends_with(".msc")
        // HTML-family documents a browser/WebView host loads by path and
        // can script from: `.html`/`.htm` pages, `.xhtml`/`.shtml`
        // variants, `.mht`/`.mhtml` web archives, and scriptable `.svg`
        // images (an SVG opened as an image document runs its embedded
        // script) — their text is fingerprint-bound like `.hta`.
        || lower.ends_with(".html")
        || lower.ends_with(".htm")
        || lower.ends_with(".xhtml")
        || lower.ends_with(".shtml")
        || lower.ends_with(".shtm")
        || lower.ends_with(".mht")
        || lower.ends_with(".mhtml")
        || lower.ends_with(".mhtm")
        || lower.ends_with(".svg")
        // Server-page templates a web host compiles/executes by path:
        // ASP classic/ASP.NET (`.asp`/`.aspx`/`.ascx`/`.ashx`/`.asax`),
        // Razor (`.cshtml`/`.razor`) and JSP (`.jsp`/`.jspx`) pages.
        || lower.ends_with(".asp")
        || lower.ends_with(".aspx")
        || lower.ends_with(".ascx")
        || lower.ends_with(".ashx")
        || lower.ends_with(".asax")
        // ASP.NET web-service/handler/master-page and classic-ASP global
        // files (`.asmx`/`.svc` handlers a web host compiles/executes by
        // path, `.master` master pages, `.asa` global.asa application
        // files), ColdFusion (`.cfm`/`.cfc`) and JSP fragments/tags
        // (`.jspf`/`.tag`) — the server-page template family above.
        || lower.ends_with(".asmx")
        || lower.ends_with(".svc")
        || lower.ends_with(".master")
        || lower.ends_with(".asa")
        || lower.ends_with(".cfm")
        || lower.ends_with(".cfc")
        || lower.ends_with(".jspf")
        || lower.ends_with(".tag")
        // XSLT stylesheets (`.xsl`/`.xslt`): a host transforms/loads by
        // path and can include further transforms/documents by URI.
        || lower.ends_with(".xsl")
        || lower.ends_with(".xslt")
        || lower.ends_with(".cshtml")
        || lower.ends_with(".razor")
        || lower.ends_with(".jsp")
        || lower.ends_with(".jspx")
        // Freedesktop/metatheme indexes (`.theme`): a theme host reads
        // the sibling index by path and it names/loads the theme's
        // component files, so its text is fingerprint-bound.
        || lower.ends_with(".theme")
        // Freedesktop desktop-entry files (`.desktop`): a desktop host
        // launches the `Exec=` command one names by path, so its text
        // is fingerprint-bound like the `.theme` index above.
        || lower.ends_with(".desktop")
        // Windows shell/launch artefacts a sibling process can hand to
        // the shell by path: shortcuts (`.lnk`), URL files (`.url`),
        // registry scripts (`.reg`), installer/setup descriptions
        // (`.inf`), Explorer search connectors (`.scf`), DOS programs
        // (`.pif`) and ClickOnce deployment manifests
        // (`.application`/`.appref-ms`) — each names a target the shell
        // then launches, so the file text itself is fingerprint-bound.
        || lower.ends_with(".lnk")
        || lower.ends_with(".url")
        || lower.ends_with(".reg")
        || lower.ends_with(".inf")
        || lower.ends_with(".scf")
        || lower.ends_with(".pif")
        || lower.ends_with(".application")
        || lower.ends_with(".appref-ms")
        // Windows Settings/App launch artefacts (`.settingcontent-ms`,
        // `.appcontent-ms`: XML the shell launches a Settings page/app
        // from by path) and Windows Sandbox configurations (`.wsb`:
        // names the sandbox image, mapped folders and logon command a
        // host runs) — each names code/content to launch, so its text
        // is fingerprint-bound like the artefacts above.
        || lower.ends_with(".settingcontent-ms")
        || lower.ends_with(".appcontent-ms")
        // Windows Library files (`.library-ms`): a shell/open-dialog
        // host loads one by path and it names folders whose contents
        // it exposes — bound like the other shell artefacts above.
        || lower.ends_with(".library-ms")
        || lower.ends_with(".wsb")
        // Remote Desktop connection files (`.rdp`): an `mstsc` host
        // loads one by path and it names the target/credentials/
        // gateways to connect with — bound like the launch artefacts
        // above.
        || lower.ends_with(".rdp")
        // ClickOnce / XBAP deployment manifests a shell/host launches by
        // path (`.xbap` browser applications, `.vsto` Office/VSTO
        // deployment manifests, `.appinstaller` ClickOnce installer
        // manifests): their text names the executable/code to launch.
        || lower.ends_with(".xbap")
        || lower.ends_with(".vsto")
        || lower.ends_with(".appinstaller")
        // Loose XAML markup and its compiled form (`.xaml` text a WPF
        // host loads by path — converters/event handlers in markup can
        // reach code — and `.baml` compiled XAML): bound like the
        // ClickOnce/XBAP deployment forms above.
        || lower.ends_with(".xaml")
        || lower.ends_with(".baml")
        // Avalonia XAML markup (`.axaml`, bound like `.xaml` above), Qt
        // Designer forms (`.ui` XML a Qt host builds UI/code from by
        // path) and Qt compiled resources (`.rcc`, binary resource
        // bundles mounted by path).
        || lower.ends_with(".axaml")
        || lower.ends_with(".ui")
        || lower.ends_with(".rcc")
        || lower.ends_with(".deps.json")
        || lower.ends_with(".runtimeconfig.json")
        || lower.ends_with(".runtimeconfig.dev.json")
        || lower.ends_with(".asar")
        || lower.ends_with(".jar")
        // Java Web Start launch files (`.jnlp`): a JNLP document names
        // the codebase/JARs a Java host downloads and runs by path,
        // like the `.jar` archive beside it.
        || lower.ends_with(".jnlp")
        || lower.ends_with(".wasm")
        // WebAssembly text modules (`.wat`): a Wasm host assembles/loads
        // the text form by path, like the binary `.wasm` above.
        || lower.ends_with(".wat")
        || lower.ends_with(".pyc")
        // Legacy CPython optimized bytecode (`.pyo`, the pre-3.5
        // spelling of `.pyc`): loadable by path like `.pyc` above.
        || lower.ends_with(".pyo")
        || lower.ends_with(".py")
        || lower.ends_with(".pyw")
        || lower.ends_with(".tcl")
        // Tcl module files (`.tm`, loaded by path via `package require`
        // module paths) alongside plain `.tcl` scripts above.
        || lower.ends_with(".tm")
        || lower.ends_with(".lua")
        // Scheme-family scripts (`.scm`/`.ss`/`.rkt` — Scheme/Racket
        // interpreters load these by path), Emacs Lisp (`.el`, loaded
        // by an Emacs host), Common Lisp sources (`.lisp`/`.lsp`, loaded
        // by a Lisp host by path), OCaml/Standard ML sources
        // (`.ml`/`.sml`, compiled/loaded by path) and sed scripts
        // (`.sed`, executed by path) — text, so magic probing cannot
        // see them.
        || lower.ends_with(".scm")
        || lower.ends_with(".ss")
        || lower.ends_with(".rkt")
        || lower.ends_with(".el")
        || lower.ends_with(".lisp")
        || lower.ends_with(".lsp")
        || lower.ends_with(".ml")
        || lower.ends_with(".sml")
        || lower.ends_with(".sed")
        // Luau scripts (`.luau`, the Roblox Lua dialect a Luau host
        // loads by path, alongside plain `.lua` above).
        || lower.ends_with(".luau")
        || lower.ends_with(".rb")
        // Ruby windowed entry points (`.rbw`): a Ruby host loads
        // them by path like `.rb`.
        || lower.ends_with(".rbw")
        // Microsoft Access database/application containers (`.mdb`/
        // `.mde` legacy, `.accdb`/`.accde` modern): an Access host
        // loads them by path and they carry executable macros/forms,
        // so their bytes are fingerprint-bound like `.jar` above.
        || lower.ends_with(".mdb")
        || lower.ends_with(".mde")
        || lower.ends_with(".accdb")
        || lower.ends_with(".accde")
        || lower.ends_with(".pl")
        || lower.ends_with(".php")
        // Legacy PHP spellings (`.php3`/`.php4`/`.php5`) and PHP-template
        // HTML (`.phtml`): a PHP host executes these by path like `.php`.
        || lower.ends_with(".php3")
        || lower.ends_with(".php4")
        || lower.ends_with(".php5")
        || lower.ends_with(".phtml")
        // PHP Archives (`.phar`): an executable PHP archive a PHP host
        // loads/runs by path, like a script.
        || lower.ends_with(".phar")
        // Julia (`.jl`) and R (`.r`) interpreter scripts a host runs by
        // path.
        || lower.ends_with(".jl")
        || lower.ends_with(".r")
        || lower.ends_with(".sh")
        || lower.ends_with(".bash")
        || lower.ends_with(".zsh")
        // The other shells a host can be handed by path.
        || lower.ends_with(".ksh")
        || lower.ends_with(".csh")
        || lower.ends_with(".tcsh")
        || lower.ends_with(".fish")
        // AutoHotkey / AutoIt scripts an interpreter host loads by path.
        || lower.ends_with(".ahk")
        || lower.ends_with(".au3")
        // AWK programs (`.awk`, plus the gawk spelling `.gawk`) a host
        // runs by path with awk/gawk.
        || lower.ends_with(".awk")
        || lower.ends_with(".gawk")
        // JVM scripting languages a host runs by path: Kotlin scripts
        // (`.kts`) and Kotlin sources (`.kt`, which a `kotlin`/JS/Native
        // host loads by path like `.kts`), Groovy (`.groovy`, also the
        // Grape/`@Grab` loader
        // form), Clojure (`.clj`, plus ClojureScript `.cljs` and shared
        // `.cljc` sources a JVM/JS host loads by path), Scala scripts
        // (`.sc`) and BeanShell (`.bsh`), plus plain JVM sources
        // (`.java`/`.scala`) a `java` single-file-source launcher
        // compiles/runs by path.
        || lower.ends_with(".kts")
        || lower.ends_with(".kt")
        || lower.ends_with(".groovy")
        || lower.ends_with(".clj")
        || lower.ends_with(".cljs")
        || lower.ends_with(".cljc")
        || lower.ends_with(".sc")
        || lower.ends_with(".scala")
        || lower.ends_with(".java")
        || lower.ends_with(".bsh")
        // Squirrel (`.nut`, embedded scripting hosts) and
        // AngelScript/ActionScript (`.as`) a host loads by path.
        || lower.ends_with(".nut")
        || lower.ends_with(".as")
        || lower.ends_with(".pck")
        || lower.ends_with(".pak")
        || lower.ends_with(".win")
        // Doom/Heretic/Hexen WAD containers (`.wad`, `IWAD`/`PWAD`
        // magics — also probed in `bytes_have_loadable_magic`, along
        // with the Quake `WAD2`/`WAD3` forms): an engine loads the
        // packaged levels/lumps beside the executable by path.
        || lower.ends_with(".wad")
        || lower.ends_with(".pm")
        || lower.ends_with(".luac")
        // CPython startup companions: `.pth` files in a site-packages
        // directory are processed at interpreter startup, and any line
        // starting with `import` is executed — a sibling `.pth` (and its
        // macOS AppleDouble `._` form) is code, not data, so its text is
        // fingerprint-bound like a script.
        || lower.ends_with(".pth")
        || lower.ends_with("._pth")
        // Node-family script extensions an Electron/NW.js (or Node) host
        // loads by path: CommonJS `.cjs` and ES-module `.mjs` companions
        // (`.js` above does not subsume either spelling), plus the JSX/TSX
        // spellings (`.jsx`/`.tsx` are not subsumed by `.js`/`.ts`).
        || lower.ends_with(".cjs")
        || lower.ends_with(".mjs")
        || lower.ends_with(".ts")
        || lower.ends_with(".tsx")
        || lower.ends_with(".mts")
        || lower.ends_with(".cts")
        // TypeScript module-mode suffixes (`.mts`/`.cts` above do not
        // subsume the JSX-carrying spellings).
        || lower.ends_with(".mtsx")
        || lower.ends_with(".ctsx")
        // C# (`.csx`) and F# (`.fsx`) script files a script host loads
        // by path.
        || lower.ends_with(".csx")
        || lower.ends_with(".fsx")
        // Unreal Engine IoStore containers (`.ucas` payload + `.utoc`
        // table of contents): the engine memory-maps/loads these beside
        // the executable, so their bytes are fingerprint-bound.
        || lower.ends_with(".ucas")
        || lower.ends_with(".utoc")
        // Ren'Py scripts, their compiled form and their packaged
        // archives: `.rpy` source the engine runs by path, `.rpyc`
        // compiled bytecode (the v2 `RENPY RPC2` magic is also probed
        // in `bytes_have_loadable_magic`), and `.rpa` archives
        // (the `RPA-3.0` magic is likewise probed there).
        || lower.ends_with(".rpy")
        || lower.ends_with(".rpyc")
        || lower.ends_with(".rpa")
        // Ren'Py translated-message sources (`.rpym`) and their compiled
        // form (`.rpymc`): the engine loads these by path likewise.
        || lower.ends_with(".rpym")
        || lower.ends_with(".rpymc")
        // ZIP archives: a host handed a sibling archive by path can
        // load/extract code from it, and renamed archives still carry
        // the `PK` magic probed in `bytes_have_loadable_magic`.
        || lower.ends_with(".zip")
        // Chrome extension packages (`.crx`, `Cr24` magic — also probed
        // in `bytes_have_loadable_magic`): packaged extension code a
        // browser host installs/loads by path.
        || lower.ends_with(".crx")
        // Unix archive (`ar`) formats a toolchain/link host loads by
        // path: static libraries (`.a`), Debian packages (`.deb`,
        // themselves `ar` containers) and Windows import/static
        // libraries (`.lib`) — the `!<arch>`/`!<thin>` magics are
        // also probed in `bytes_have_loadable_magic`.
        || lower.ends_with(".a")
        || lower.ends_with(".deb")
        || lower.ends_with(".lib")
        // RPM packages (`.rpm`, `ED AB EE DB` magic also probed in
        // `bytes_have_loadable_magic`) and macOS installer packages
        // (`.pkg`, `xar!` magic likewise): a package host installs
        // these by path.
        || lower.ends_with(".rpm")
        || lower.ends_with(".pkg")
        // C-family sources and object files a toolchain compiles/loads
        // by path: C/C++ (`.c`/`.cc`/`.cpp`/`.cxx`), headers
        // (`.h`/`.hpp`, pulled in by a sibling translation unit),
        // Objective-C/C++ (`.m`/`.mm`) and relocatable objects
        // (`.obj`) — text/relocatable, so magic probing cannot
        // reliably see the sources.
        || lower.ends_with(".c")
        || lower.ends_with(".cc")
        || lower.ends_with(".cpp")
        || lower.ends_with(".cxx")
        || lower.ends_with(".h")
        || lower.ends_with(".hpp")
        || lower.ends_with(".m")
        || lower.ends_with(".mm")
        || lower.ends_with(".obj")
        // Other archive containers a host/tool can extract and load code
        // from by path (their magics are probed in
        // `bytes_have_loadable_magic`; `.tgz` is also subsumed by `.gz`
        // but listed for completeness).
        || lower.ends_with(".rar")
        || lower.ends_with(".tar")
        || lower.ends_with(".tgz")
        || lower.ends_with(".gz")
        || lower.ends_with(".xz")
        || lower.ends_with(".bz2")
        // Brotli (`.br`) and raw LZMA (`.lzma`) compressed streams: a
        // host/tool handed one by path decompresses it to code/data,
        // like the `.gz`/`.xz` family above.
        || lower.ends_with(".br")
        || lower.ends_with(".lzma")
        || lower.ends_with(".zst")
        || lower.ends_with(".lz4")
        || lower.ends_with(".wim")
        || lower.ends_with(".esd")
        // Game archives: Valve Pak (`.vpk`, `PACK` magic) and Bethesda
        // Softworks archives (`.bsa`, `BSA` magic) — the engine loads
        // packaged code/data from these beside the executable.
        || lower.ends_with(".vpk")
        || lower.ends_with(".bsa")
        // Bethesda plugin/resource payloads: BA2 archives (`.ba2`),
        // plugin files (`.esp`/`.esm`/`.esl`, `TES4` magic) and compiled
        // Papyrus scripts/sources (`.pex`/`.psc`) the engine loads by path.
        || lower.ends_with(".ba2")
        || lower.ends_with(".esp")
        || lower.ends_with(".esm")
        || lower.ends_with(".esl")
        || lower.ends_with(".pex")
        || lower.ends_with(".psc")
        // Disk images a host can mount/boot/attach by path: ISO images
        // (`.iso`), VHD/VHDX virtual disks (`.vhd`/`.vhdx`), raw images
        // (`.img`), qcow2 (`.qcow2`) and VMDK (`.vmdk`) — bound by
        // extension (their start magics are also probed in
        // `bytes_have_loadable_magic` for renamed copies; the ISO
        // `CD001` signature sits at offset 32769, outside the 512-byte
        // probe window, so extension binding is its enforcement).
        || lower.ends_with(".iso")
        || lower.ends_with(".vhd")
        || lower.ends_with(".vhdx")
        || lower.ends_with(".img")
        || lower.ends_with(".qcow2")
        || lower.ends_with(".vmdk")
        || lower.ends_with(".vdi")
        // 7z / CAB installer archives (their magics are probed in
        // `bytes_have_loadable_magic`) and MSI packages. MSI binds by
        // extension only: its OLE compound magic (`D0CF11E0`) is
        // shared by countless unrelated compound files, so probing
        // it by magic would bind everything OLE-shaped.
        || lower.ends_with(".7z")
        || lower.ends_with(".cab")
        || lower.ends_with(".msi")
        // Windows installer companions a host can hand to the installer
        // by path: `.ins`/`.isp` Internet-access/installer description
        // files and `.msp` MSI patch packages.
        || lower.ends_with(".ins")
        || lower.ends_with(".isp")
        || lower.ends_with(".msp")
        // Windows Installer transforms (`.mst`): a transform applied by
        // an MSI install by path modifies the package's install/code
        // actions, so its bytes are fingerprint-bound like `.msi`/`.msp`.
        || lower.ends_with(".mst")
        // Unreal plugin descriptors: the engine loads the modules a
        // sibling `.uplugin` manifest names, so the manifest text
        // itself is fingerprint-bound. `.uproject` project descriptors
        // likewise name the modules/plugins a project loads.
        || lower.ends_with(".uplugin")
        || lower.ends_with(".uproject")
        // Unreal Engine package/map/export payloads (`.uasset` asset
        // packages, `.umap` maps, `.uexp` export payloads): the engine
        // loads these cooked packages by path (their package-tag magic
        // is also probed in `bytes_have_loadable_magic`).
        || lower.ends_with(".uasset")
        || lower.ends_with(".umap")
        || lower.ends_with(".uexp")
        // Godot extension manifests: the engine loads the native
        // libraries `.gdextension` files name, so the manifest text
        // itself is fingerprint-bound. Godot scripts (`.gd`) and
        // their compiled form (`.gdc`) load by path likewise.
        || lower.ends_with(".gdextension")
        || lower.ends_with(".gd")
        || lower.ends_with(".gdc")
        // Shader sources a shader host compiles/loads by path:
        // Godot shaders (`.gdshader`) and HLSL/GLSL sources
        // (`.hlsl`/`.glsl`) — text, so magic probing cannot see them.
        // The same text-compiled family: WebGPU shading language
        // (`.wgsl`), OpenCL C (`.cl`), NVIDIA PTX assembly (`.ptx`)
        // and DirectX effect files (`.fx`, which can embed/import
        // further shader code by path).
        || lower.ends_with(".gdshader")
        || lower.ends_with(".hlsl")
        || lower.ends_with(".glsl")
        || lower.ends_with(".wgsl")
        || lower.ends_with(".cl")
        || lower.ends_with(".ptx")
        || lower.ends_with(".fx")
        // Per-stage GLSL/Vulkan shader sources a host compiles by path
        // (vertex `.vert`/`.glslv`, fragment `.frag`/`.glslf`,
        // geometry `.geom`, compute `.comp`, tessellation control
        // `.tcs`, tessellation evaluation `.tes`, mesh `.mesh`, task
        // `.task`, and the ray-tracing stages `.rgen`/`.rint`/`.rahit`/
        // `.rchit`/`.rmiss`/`.rcall`) — text, so magic probing cannot
        // see them, like `.glsl` above.
        || lower.ends_with(".vert")
        || lower.ends_with(".frag")
        || lower.ends_with(".geom")
        || lower.ends_with(".comp")
        || lower.ends_with(".tcs")
        || lower.ends_with(".tes")
        || lower.ends_with(".mesh")
        || lower.ends_with(".task")
        || lower.ends_with(".rgen")
        || lower.ends_with(".rint")
        || lower.ends_with(".rahit")
        || lower.ends_with(".rchit")
        || lower.ends_with(".rmiss")
        || lower.ends_with(".rcall")
        || lower.ends_with(".glslv")
        || lower.ends_with(".glslf")
        // Unity shader sources/includes (`.shader`/`.cginc`) and Unreal
        // shader sources (`.usf`/`.ush`) a host compiles by path, plus
        // Godot shader includes (`.gdshaderinc`, pulled in by
        // `.gdshader` files) — the same text-compiled family.
        || lower.ends_with(".shader")
        || lower.ends_with(".cginc")
        || lower.ends_with(".usf")
        || lower.ends_with(".ush")
        || lower.ends_with(".gdshaderinc")
        // Godot scene/resource files: text scenes/resources (`.tscn`/
        // `.tres`, `[gd_scene`/`[gd_resource` magics) and their binary
        // forms (`.scn`/`.res`, `RSCC`/`RSRC` magics) — the engine loads
        // these by path, scripts included.
        || lower.ends_with(".tscn")
        || lower.ends_with(".tres")
        || lower.ends_with(".scn")
        || lower.ends_with(".res")
        // Qt QML sources, their qmlcache compiled form (`.qmlc`,
        // `.jsc` QML bytecode cache), loaded by the Qt runtime by path.
        || lower.ends_with(".qml")
        || lower.ends_with(".qmlc")
        || lower.ends_with(".jsc")
        // Loose Electron/NW.js `package.json` manifests: the host resolves
        // the entry point through `main`/`exports` in a sibling manifest,
        // so the manifest text itself redirects loading and is bound.
        // Exact basename only — an arbitrary `.json` (or a name merely
        // ending in it) stays data.
        || lower == "package.json"
        // Qt runtime configuration: `qt.conf` beside the executable
        // redirects Qt plugin/import paths, so its text is bound.
        // Exact basename only, like `package.json` above.
        || lower == "qt.conf"
        // Python virtualenv configuration: `pyvenv.cfg` beside the
        // executable can point a Python host at a different home/lib
        // tree (its `home` key), redirecting imports — exact basename
        // only, like `package.json`/`qt.conf` above.
        || lower == "pyvenv.cfg"
        // Qt QML module directory listings: a sibling `qmldir` file
        // names the QML types/modules (and their files) a Qt runtime
        // loads from that directory, so its text redirects loading —
        // exact basename only, like `package.json`/`qt.conf` above.
        || lower == "qmldir"
        // Server configuration files a web host applies by exact name
        // beside the code it serves: Apache `.htaccess` (per-directory
        // handler/config overrides) and PHP `php.ini`/`.user.ini`
        // (interpreter configuration, including `auto_prepend_file`
        // style redirects) — exact basename only, like `package.json`.
        || lower == ".htaccess"
        || lower == "php.ini"
        || lower == ".user.ini"
        // Disk/source formats a host can mount, open or compile by path
        // (hashing only — binding never executes anything): Apple disk
        // images (`.dmg`), gadget/search connector descriptions
        // (`.osdx` gadget, `.search-ms` search connector — XML that a
        // shell handler can be made to load by path), and source files
        // a toolchain compiles/loads by path (`.cs` C#, `.go`, `.rs`,
        // `.swift`, `.cg` Cg shader).
        || lower.ends_with(".dmg")
        || lower.ends_with(".osdx")
        || lower.ends_with(".search-ms")
        || lower.ends_with(".cs")
        || lower.ends_with(".go")
        || lower.ends_with(".rs")
        || lower.ends_with(".swift")
        || lower.ends_with(".cg")
        // Interpreter script sources a host runs by path: Dart (`.dart`),
        // Elixir scripts (`.exs`), CoffeeScript (`.coffee`), Haskell
        // (`.hs`), Nim (`.nim`), Zig (`.zig`) and Crystal (`.cr`) —
        // text, so magic probing cannot see them, like `.py` above.
        || lower.ends_with(".dart")
        || lower.ends_with(".exs")
        || lower.ends_with(".coffee")
        || lower.ends_with(".hs")
        || lower.ends_with(".nim")
        || lower.ends_with(".zig")
        || lower.ends_with(".cr")
        // Server-page templates a web host executes by path: EJS
        // (`.ejs`), ERB (`.erb`) and Twig (`.twig`) pages.
        || lower.ends_with(".ejs")
        || lower.ends_with(".erb")
        || lower.ends_with(".twig")
        // Erlang BEAM bytecode (`.beam`, `FOR1..BEAM` magic also probed
        // in `bytes_have_loadable_magic`) and Android DEX bytecode
        // (`.dex`, `dex\n` magic likewise): loadable by path under any
        // name, bound by extension as well as magic.
        || lower.ends_with(".beam")
        || lower.ends_with(".dex")
        // Android optimized/verified DEX files (`.odex`, `dey\n`
        // magic, and `.vdex`, `vdex` magic — both also probed in
        // `bytes_have_loadable_magic`): loadable by ART by path.
        || lower.ends_with(".odex")
        || lower.ends_with(".vdex")
        // Elixir/Erlang sources a VM host loads by path: Elixir
        // (`.ex`, beside `.exs` above), Erlang (`.erl`) and Erlang
        // escripts (`.es`) — text, so magic probing cannot see them.
        || lower.ends_with(".ex")
        || lower.ends_with(".erl")
        || lower.ends_with(".es")
        // AppleScript sources (`.scpt` compiled, `.applescript` text) a
        // script host loads/runs by path — the compiled form's magic
        // is also probed in `bytes_have_loadable_magic`.
        || lower.ends_with(".scpt")
        || lower.ends_with(".applescript")
        // SquashFS filesystem images (`.snap` Snap packages, `.sqsh`/
        // `.squashfs`): a host can mount/load one by path — the
        // `hsqs`/`sqsh` magics are also probed in
        // `bytes_have_loadable_magic`.
        || lower.ends_with(".snap")
        || lower.ends_with(".sqsh")
        || lower.ends_with(".squashfs")
        // Compiled-language sources a toolchain compiles/loads by path:
        // Pascal/Delphi (`.pas`/`.dpr`), D (`.d`), F# (`.fs`, beside
        // `.fsx` above), assembly (`.asm`/`.s`), Ada (`.adb`),
        // Fortran (`.f90`), Solidity (`.sol`), Odin (`.odin`) and
        // V (`.v`) — text, so magic probing cannot see them.
        || lower.ends_with(".pas")
        || lower.ends_with(".dpr")
        || lower.ends_with(".d")
        || lower.ends_with(".fs")
        || lower.ends_with(".asm")
        || lower.ends_with(".s")
        || lower.ends_with(".adb")
        || lower.ends_with(".f90")
        || lower.ends_with(".sol")
        || lower.ends_with(".odin")
        || lower.ends_with(".v")
        // Niche interpreter scripts a host runs by path: Nushell
        // (`.nu`), Xonsh (`.xsh`), Raku (`.raku`/`.rakumod`/`.pm6`),
        // Wolfram Language (`.wl`/`.wls`), LiveScript (`.ls`), MoonScript
        // (`.moon`), Groovy variants (`.gvy`/`.gy`/`.gsh`), Forth
        // (`.fth`), J (`.ijs`), q/kdb+ (`.q`), Smalltalk (`.st`), Red
        // (`.red`) and BQN (`.bqn`) — all text, like `.py` above.
        || lower.ends_with(".nu")
        || lower.ends_with(".xsh")
        || lower.ends_with(".raku")
        || lower.ends_with(".rakumod")
        || lower.ends_with(".pm6")
        || lower.ends_with(".wl")
        || lower.ends_with(".wls")
        || lower.ends_with(".ls")
        || lower.ends_with(".moon")
        || lower.ends_with(".gvy")
        || lower.ends_with(".gy")
        || lower.ends_with(".gsh")
        || lower.ends_with(".fth")
        || lower.ends_with(".ijs")
        || lower.ends_with(".q")
        || lower.ends_with(".st")
        || lower.ends_with(".red")
        || lower.ends_with(".bqn")
        // Component-framework template sources a web host compiles by
        // path: Vue (`.vue`), MDX (`.mdx`), Svelte (`.svelte`), Astro
        // (`.astro`) and the templating families Jinja (`.jinja2`/`.j2`),
        // Nunjucks (`.njk`), Handlebars/Mustache (`.hbs`/`.mustache`),
        // Liquid (`.liquid`), Haml/Slim (`.haml`/`.slim`) and EEx/HEEx
        // (`.eex`/`.heex`) — text templates, like `.ejs` above.
        || lower.ends_with(".vue")
        || lower.ends_with(".mdx")
        || lower.ends_with(".svelte")
        || lower.ends_with(".astro")
        || lower.ends_with(".jinja2")
        || lower.ends_with(".j2")
        || lower.ends_with(".njk")
        || lower.ends_with(".hbs")
        || lower.ends_with(".mustache")
        || lower.ends_with(".liquid")
        || lower.ends_with(".haml")
        || lower.ends_with(".slim")
        || lower.ends_with(".eex")
        || lower.ends_with(".heex")
        // Header/interface sources pulled in by a sibling translation
        // unit: C++ headers/impl (`.hh`/`.hxx`/`.inl`/`.tpp`), CUDA
        // headers (`.cuh`), OCaml interfaces (`.mli`, beside `.ml`
        // above), Erlang headers (`.hrl`), F# signatures (`.fsi`),
        // D interfaces (`.di`) and ReScript interfaces (`.resi`).
        || lower.ends_with(".hh")
        || lower.ends_with(".hxx")
        || lower.ends_with(".inl")
        || lower.ends_with(".tpp")
        || lower.ends_with(".cuh")
        || lower.ends_with(".mli")
        || lower.ends_with(".hrl")
        || lower.ends_with(".fsi")
        || lower.ends_with(".di")
        || lower.ends_with(".resi")
        // Legacy Office documents (`.doc`/`.xls`/`.ppt` and their
        // template forms `.dot`/`.xlt`/`.pot`): an Office host opens
        // these by path and macros ride along — bound by extension
        // only (their shared OLE magic is deliberately not probed,
        // like `.msi` above).
        || lower.ends_with(".doc")
        || lower.ends_with(".xls")
        || lower.ends_with(".ppt")
        || lower.ends_with(".dot")
        || lower.ends_with(".xlt")
        || lower.ends_with(".pot")
        // Build/tool definition files a toolchain reads by exact name
        // beside the code it builds: Ruby (Gemfile/Rakefile), CocoaPods
        // (Podfile), Homebrew (Brewfile), Vagrant (Vagrantfile), Fastlane
        // (Fastfile) and Deno (deno.json/deno.jsonc) — exact basename
        // only, like `package.json` above; each can redirect a host to
        // scripts/dependencies it then loads.
        || lower == "gemfile"
        || lower == "rakefile"
        || lower == "podfile"
        || lower == "brewfile"
        || lower == "vagrantfile"
        || lower == "fastfile"
        || lower == "deno.json"
        || lower == "deno.jsonc"
}

/// The file name a symlink at `path` resolves to (its canonical target's
/// name), for companion classification: a link named innocuously
/// (`data.txt`) pointing at a script/library target (`run.py`, `lib.so`)
/// is loaded *by its target's* type through the link name, so the target
/// name must classify exactly like the link name would.
fn symlink_target_name(path: &Path) -> Option<String> {
    path.canonicalize()
        .ok()?
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

/// Whether a companion candidate is loadable by name: the walked name
/// itself, or (for a symlink) the name of the file it resolves to.
fn companion_name_loadable(name: &str, target_name: Option<&str>) -> bool {
    is_loadable_companion_name(name)
        || is_executable_companion_name(name)
        || target_name.is_some_and(|target| {
            is_loadable_companion_name(target) || is_executable_companion_name(target)
        })
}

/// Whether leading `bytes` identify loadable code by magic, regardless of
/// file name/extension: ELF, Mach-O (incl. fat/fat64), or a PE/DOS image
/// (`MZ` — the PE signature offset check is deliberately not required:
/// over-including a file that merely starts with `MZ` only hashes it,
/// never executes it). Name-based classification alone cannot be trusted:
/// a library renamed to an innocuous name is still loaded by path.
fn bytes_have_loadable_magic(bytes: &[u8]) -> bool {
    if bytes.starts_with(&[0x7f, b'E', b'L', b'F']) {
        return true;
    }
    const MACHO_MAGICS: [&[u8]; 6] = [
        &[0xfe, 0xed, 0xfa, 0xce],
        &[0xce, 0xfa, 0xed, 0xfe],
        &[0xfe, 0xed, 0xfa, 0xcf],
        &[0xcf, 0xfa, 0xed, 0xfe],
        &[0xca, 0xfe, 0xba, 0xbe],
        &[0xca, 0xfe, 0xba, 0xbf],
    ];
    if MACHO_MAGICS.iter().any(|magic| bytes.starts_with(magic)) {
        return true;
    }
    // SquashFS filesystem images (little-endian `hsqs`, big-endian
    // `sqsh`): mountable/loadable by path under any name (`.snap`
    // packages are SquashFS), like the disk images probed below.
    if bytes.starts_with(b"hsqs") || bytes.starts_with(b"sqsh") {
        return true;
    }
    // Compiled AppleScript (`.scpt`): the compiled-script header
    // (`\0Fndr…`) a script host loads by path regardless of name.
    if bytes.starts_with(&[0x00, b'F', b'n', b'd', b'r']) {
        return true;
    }
    // WebAssembly modules (`\0asm`) and Lua chunks (`\x1bLua`) are loadable
    // by path regardless of name, like the native images above. LuaJIT
    // bytecode (`\x1bLJ`, ESC 'L' 'J') is the same loadable-by-path family
    // under a renamed file.
    if bytes.starts_with(&[0x00, b'a', b's', b'm'])
        || bytes.starts_with(&[0x1b, b'L', b'u', b'a'])
        || bytes.starts_with(&[0x1b, b'L', b'J'])
    {
        return true;
    }
    // Erlang BEAM bytecode (`.beam`): an IFF-style container whose
    // header is `FOR1` + a 4-byte length + the `BEAM` form type at
    // offset 8 — loadable by the Erlang VM under any name. Android DEX
    // bytecode (`.dex`): the `dex\n` magic plus a 3-digit version and
    // a NUL — executable by ART under any name.
    if (bytes.starts_with(b"FOR1") && bytes.get(8..12).is_some_and(|magic| magic == b"BEAM"))
        || bytes.starts_with(b"dex\n")
    {
        return true;
    }
    // Android optimized DEX (`.odex`, `dey\n` magic) and VDEX files
    // (`.vdex`, `vdex` magic): loadable by ART under any name, like
    // the `.dex` above.
    if bytes.starts_with(b"dey\n") || bytes.starts_with(b"vdex") {
        return true;
    }
    // RPM packages (`ED AB EE DB` lead magic) and XAR-wrapped macOS
    // installer packages (`.pkg`, `xar!` magic): installable by a
    // package host under any name.
    if bytes.starts_with(&[0xED, 0xAB, 0xEE, 0xDB]) || bytes.starts_with(b"xar!") {
        return true;
    }
    // ZIP archives (`PK\x03\x04` local-file header, `PK\x05\x06` empty
    // archive, `PK\x07\x08` spanned): a renamed archive is still
    // extractable/loadable by path, like the native images above.
    const ZIP_MAGICS: [&[u8]; 3] = [b"PK\x03\x04", b"PK\x05\x06", b"PK\x07\x08"];
    if ZIP_MAGICS.iter().any(|magic| bytes.starts_with(magic)) {
        return true;
    }
    // Ren'Py compiled scripts (v2 `.rpyc` header `RENPY RPC2`): the
    // engine unpickles/loads these by path regardless of name. (The
    // legacy v1 form is a bare zlib stream with no magic — the `.rpyc`
    // extension binding covers it, like `.py`.)
    if bytes.starts_with(b"RENPY RPC2") {
        return true;
    }
    // Ren'Py archives (`.rpa`, `RPA-3.0` header): packaged script/data
    // the engine loads by path regardless of name.
    if bytes.starts_with(b"RPA-3.0") {
        return true;
    }
    // 7z archives (`7z\xBC\xAF'\x1C`) and CAB archives (`MSCF`):
    // extractable/loadable by path regardless of name. MSI packages
    // are deliberately *not* magic-bound: they share the OLE
    // compound magic (`D0CF11E0`) with countless unrelated files, so
    // `.msi` binds by extension only (see
    // `is_executable_companion_name`).
    if bytes.starts_with(&[0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c]) || bytes.starts_with(b"MSCF") {
        return true;
    }
    // Unix `ar` archives (`!<arch>\n`; thin archives `!<thin>\n`:
    // `.a` static libraries, `.deb` packages, `.lib` libraries) are
    // linkable/loadable by path regardless of name.
    if bytes.starts_with(b"!<arch>\n") || bytes.starts_with(b"!<thin>\n") {
        return true;
    }
    // Archive containers extractable/loadable by path regardless of
    // name: RAR (`Rar!\x1a\x07`, v4/v5), gzip (`\x1f\x8b`, also `.tgz`),
    // xz (`\xfd7zXZ\0`), bzip2 (`BZh[1-9]`), zstd, LZ4 frame, and
    // WIM/ESD (`MSWIM\0\0\0`).
    if bytes.starts_with(b"Rar!\x1a\x07")
        || bytes.starts_with(&[0x1f, 0x8b])
        || bytes.starts_with(&[0xfd, b'7', b'z', b'X', b'Z', 0x00])
        || (bytes.len() >= 4 && bytes.starts_with(b"BZh") && matches!(bytes[3], b'1'..=b'9'))
        || bytes.starts_with(&[0x28, 0xb5, 0x2f, 0xfd])
        || bytes.starts_with(&[0x04, 0x22, 0x4d, 0x18])
        || bytes.starts_with(b"MSWIM\0\0\0")
    {
        return true;
    }
    // tar (ustar): the `ustar` magic sits at offset 257 in the 512-byte
    // header block — the caller's probe window is widened to a full
    // header block for this check (see `file_has_loadable_magic`).
    if bytes.get(257..262).is_some_and(|magic| magic == b"ustar") {
        return true;
    }
    // Game archives regardless of name: Quake Pak (`PACK`), Valve Pak
    // (`0x55AA1234` little-endian on disk: `34 12 AA 55` — `PACK` is
    // *not* the Valve signature, despite the near-identical name) and
    // Bethesda archives/plugins (`BSA`, BA2 `BTDX`, plugin `TES4`).
    if bytes.starts_with(b"PACK")
        || bytes.starts_with(&[0x34, 0x12, 0xaa, 0x55])
        || bytes.starts_with(b"BSA")
        || bytes.starts_with(b"BTDX")
        || bytes.starts_with(b"TES4")
    {
        return true;
    }
    // Doom-engine WAD containers (`IWAD`/`PWAD`) and Quake texture
    // WADs (`WAD2`/`WAD3`): packaged game data an engine loads by
    // path regardless of name, like the Quake Pak above.
    if bytes.starts_with(b"IWAD")
        || bytes.starts_with(b"PWAD")
        || bytes.starts_with(b"WAD2")
        || bytes.starts_with(b"WAD3")
    {
        return true;
    }
    // Disk images regardless of name, by their start-of-file magics:
    // VHDX (`vhdxfile` file-type identifier), VHD (`conectix` hard-disk
    // footer cookie — the VHD signature, NOT `QFB`, which is not a VHD
    // start-of-file magic), qcow2 (`QFI\xfb`), VMDK (`KDMV`) and VDI
    // (signature `0x7F10DABE` at offset 64 in the VDI header). ISO's
    // `CD001` signature sits at offset 32769 — outside the 512-byte
    // probe window — so renamed ISOs are not magic-bound here; the
    // `.iso` extension binding in `is_executable_companion_name` is
    // its enforcement.
    if bytes.starts_with(b"vhdxfile")
        || bytes.starts_with(b"conectix")
        || bytes.starts_with(&[b'Q', b'F', b'I', 0xfb])
        || bytes.starts_with(b"KDMV")
        || bytes
            .get(64..68)
            .is_some_and(|magic| *magic == [0x7f, 0x10, 0xda, 0xbe])
    {
        return true;
    }
    // Godot binary scenes/resources (`RSCC` compressed / `RSRC` plain
    // resource headers) regardless of name; the text forms
    // (`[gd_scene`/`[gd_resource`) likewise.
    if bytes.starts_with(b"RSCC")
        || bytes.starts_with(b"RSRC")
        || bytes.starts_with(b"[gd_scene")
        || bytes.starts_with(b"[gd_resource")
    {
        return true;
    }
    // Godot resource packs (`GDPC` pack header — the renamed-`.pck`
    // case the `.pck` extension binding cannot see) and Unity asset
    // bundles (`UnityFS` header): packaged code/data a host loads by
    // path regardless of name.
    if bytes.starts_with(b"GDPC") || bytes.starts_with(b"UnityFS") {
        return true;
    }
    // Chrome extension packages (`Cr24` header): packaged extension
    // code loadable by path regardless of name.
    if bytes.starts_with(b"Cr24") {
        return true;
    }
    // Unreal Engine packages (`.uasset`/`.umap`; package-file magic
    // `0x9E2A83C1`, little-endian on disk `C1 83 2A 9E` — the
    // `PACKAGE_FILE_TAG` every UE package reader checks first):
    // cooked package payloads loadable by path regardless of name.
    if bytes.starts_with(&[0xC1, 0x83, 0x2A, 0x9E]) {
        return true;
    }
    // SPIR-V shader modules (magic `0x07230203`, in either byte order:
    // little-endian `03 02 23 07`, big-endian `07 23 02 03`) and
    // Direct3D shader blobs (`DXBC`): loadable by path regardless of
    // name, like the native images above.
    if bytes.starts_with(&[0x03, 0x02, 0x23, 0x07])
        || bytes.starts_with(&[0x07, 0x23, 0x02, 0x03])
        || bytes.starts_with(b"DXBC")
    {
        return true;
    }
    // Flash SWF movies (`FWS` uncompressed / `CWS` zlib / `ZWS` LZMA
    // signatures): a Flash-capable host loads/runs one by path
    // regardless of name, like the native images above.
    if bytes.starts_with(b"FWS") || bytes.starts_with(b"CWS") || bytes.starts_with(b"ZWS") {
        return true;
    }
    // cpio archives (ASCII newc/newc-CRC/odc magics `070701`/`070702`/
    // `070707`), Unix compress (`.Z`, `\x1f\x9d`) and compiled HTML
    // help (`.chm`, `ITSF`): extractable/loadable by path regardless
    // of name.
    if bytes.starts_with(b"070701")
        || bytes.starts_with(b"070702")
        || bytes.starts_with(b"070707")
        || bytes.starts_with(&[0x1f, 0x9d])
        || bytes.starts_with(b"ITSF")
    {
        return true;
    }
    bytes.starts_with(b"MZ")
}

/// Reads just enough of `path` to classify it by magic bytes (a 512-byte
/// probe window — a full tar header block, so the `ustar` magic at
/// offset 257 is in window; smaller files just EOF early). Only regular
/// files (per a fresh metadata stat, so a FIFO/device swapped onto the
/// path cannot block the probe) are opened, and classification failure
/// (unreadable, vanished) reads as "not loadable": hash time binds any
/// candidate that *is* included, and an unreadable innocuous file cannot
/// be loaded by the executable either.
fn file_has_loadable_magic(path: &Path) -> bool {
    use std::io::Read as _;
    // Never a plain `File::open` on this path: a FIFO/device swapped in
    // between the metadata stat and the open would block forever on a
    // synchronous open. Unix opens `O_NOFOLLOW | O_NONBLOCK` (the caller
    // passes a canonical target for symlinks, so the no-follow final
    // component is safe) and refuses anything that is not a regular file
    // from the opened handle; Windows uses the crate's no-follow helper
    // (`open_no_follow_sync`: reparse/device attributes refused pre- and
    // post-open, final path verified) on the canonical target, so no plain
    // sync open on unverified attributes remains anywhere in the probe.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        #[cfg(target_os = "macos")]
        const MAGIC_OPEN_FLAGS: i32 = 0x0100 | 0x0004 | 0x0100_0000; // NOFOLLOW|NONBLOCK|CLOEXEC
        #[cfg(target_os = "linux")]
        const MAGIC_OPEN_FLAGS: i32 = 0x2_0000 | 0x0800 | 0x8_0000;
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        const MAGIC_OPEN_FLAGS: i32 = 0;
        let Ok(mut file) = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(MAGIC_OPEN_FLAGS)
            .open(path)
        else {
            return false;
        };
        let Ok(meta) = file.metadata() else {
            return false;
        };
        if !meta.is_file() || meta.len() == 0 {
            return false;
        }
        let mut buf = [0u8; 512];
        let mut filled = 0usize;
        while filled < buf.len() {
            match file.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(_) => return false,
            }
        }
        return bytes_have_loadable_magic(&buf[..filled]);
    }
    #[cfg(windows)]
    {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return false;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() == 0 {
            return false;
        }
        // No plain `File::open` (and no probe-drop-then-reopen either): a
        // pipe/device swapped onto the path between any check and a sync
        // open would block the fingerprint/spawn indefinitely. Use the
        // crate's no-follow helper on the canonical target: it refuses
        // reparse-point/device attributes before opening, opens with
        // `FILE_FLAG_OPEN_REPARSE_POINT` so a swapped-in symlink opens as
        // itself (then refused), rechecks the handle attributes, and
        // verifies the handle's final path — a non-regular swap never
        // reaches a blocking read.
        let Ok(canon) = path.canonicalize() else {
            return false;
        };
        let Ok(mut file) = crate::photo_preview::open_no_follow_sync(&canon) else {
            return false;
        };
        if !file.metadata().is_ok_and(|m| m.is_file() && m.len() > 0) {
            return false;
        }
        let mut buf = [0u8; 512];
        let mut filled = 0usize;
        while filled < buf.len() {
            match file.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(_) => return false,
            }
        }
        return bytes_have_loadable_magic(&buf[..filled]);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        if !meta.is_file() || meta.len() == 0 {
            return false;
        }
        let Ok(mut file) = std::fs::File::open(path) else {
            return false;
        };
        let mut buf = [0u8; 512];
        let mut filled = 0usize;
        while filled < buf.len() {
            match file.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(_) => return false,
            }
        }
        bytes_have_loadable_magic(&buf[..filled])
    }
}

/// Windows: whether the file at `path` carries any named alternate data
/// streams (anything besides the default `:$DATA`). ADS content is
/// loadable by path (`helper.txt:evil`) while invisible to a directory
/// listing and to the main file's hash, so presence of a named stream
/// fails the fingerprint closed at the call sites below.
#[cfg(windows)]
fn windows_has_named_alternate_stream(path: &Path) -> Result<bool, String> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt as _;

    #[repr(C)]
    struct Win32FindStreamData {
        stream_size: i64,
        c_stream_name: [u16; 296],
    }
    extern "system" {
        fn FindFirstStreamW(
            file_name: *const u16,
            info_level: u32,
            find_stream_data: *mut Win32FindStreamData,
            flags: u32,
        ) -> *mut c_void;
        fn FindNextStreamW(
            find_handle: *mut c_void,
            find_stream_data: *mut Win32FindStreamData,
        ) -> i32;
        fn FindClose(find_handle: *mut c_void) -> i32;
    }
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut data = Win32FindStreamData {
        stream_size: 0,
        c_stream_name: [0; 296],
    };
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 path and `data` a
    // valid out-buffer for the query; the returned handle (when valid)
    // is closed before returning.
    let handle = unsafe { FindFirstStreamW(wide.as_ptr(), 0, &mut data, 0) };
    if handle.is_null() || handle as isize == -1 {
        // Fail closed: an enumeration error must never read as "no named
        // streams" (the call sites turn this into a fingerprint refusal).
        return Err(format!(
            "could not enumerate alternate data streams of {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    let mut found = false;
    loop {
        let end = data
            .c_stream_name
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(data.c_stream_name.len());
        let name = String::from_utf16_lossy(&data.c_stream_name[..end]);
        if name != ":$DATA" {
            found = true;
            break;
        }
        // SAFETY: `handle` is the live stream-enumeration handle and
        // `data` a valid out-buffer for the next record.
        if unsafe { FindNextStreamW(handle, &mut data) } == 0 {
            let err = std::io::Error::last_os_error();
            // `ERROR_HANDLE_EOF` (1717) is the documented end-of-streams
            // result; anything else is a failed enumeration, fail closed.
            if err.raw_os_error() == Some(1717) {
                break;
            }
            // SAFETY: `handle` came from `FindFirstStreamW` above and is
            // closed once on this path.
            unsafe { FindClose(handle) };
            return Err(format!(
                "could not enumerate alternate data streams of {}: {err}",
                path.display()
            ));
        }
    }
    // SAFETY: `handle` came from `FindFirstStreamW` above and is closed once.
    unsafe { FindClose(handle) };
    Ok(found)
}

/// Whether a skipped subtree (a dot-directory, or a directory past the walk
/// depth cap) holds any loadable/sibling-executable file. Bounded like the
/// main walk: a subtree too large to prove clean fails closed (the caller
/// turns the error into a fingerprint refusal) instead of being silently
/// omitted from the fingerprint. Symlinked directories are descended here
/// too (bounded by the shared budget below and a visited set, so a link
/// loop terminates in the budget error, never a hang). `probe_total` is
/// the caller's cumulative entry budget across *all* skipped dirs in one
/// walk: many skipped folders each just under a per-dir cap must not add
/// up to unbounded probing work.
fn skipped_dir_contains_loadable(dir: &Path, probe_total: &mut usize) -> Result<bool, String> {
    const MAX_PROBE_ENTRIES: usize = 16_384;
    let mut stack: Vec<PathBuf> = vec![dir.to_path_buf()];
    let mut visited: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    if let Ok(canon) = dir.canonicalize() {
        visited.insert(canon);
    }
    while let Some(cur) = stack.pop() {
        for entry in std::fs::read_dir(&cur).map_err(|e| e.to_string())? {
            *probe_total += 1;
            if *probe_total > MAX_PROBE_ENTRIES {
                return Err(format!(
                    "Executable folder has more than {MAX_PROBE_ENTRIES} entries under skipped folders; refusing to fingerprint it"
                ));
            }
            let entry = entry.map_err(|e| e.to_string())?;
            let kind = entry.file_type().map_err(|e| e.to_string())?;
            if kind.is_dir() {
                stack.push(entry.path());
                continue;
            }
            if kind.is_symlink() {
                // A symlinked directory inside the skipped subtree is
                // descended (bounded): its loadables are just as skipped
                // from the fingerprint as real-subdir ones. An
                // already-visited target continues the walk outright:
                // falling through would classify the *directory* link
                // as a file candidate (its exec bits read loadable).
                if let Ok(resolved) = entry.path().canonicalize() {
                    if std::fs::metadata(&resolved).is_ok_and(|m| m.is_dir()) {
                        if visited.insert(resolved) {
                            stack.push(entry.path());
                        }
                        continue;
                    }
                }
            }
            if !(kind.is_file() || kind.is_symlink()) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            // Exec-bit and target-name classification follow symlinks: a
            // link to an executable/script target is loadable through the
            // link name even when the link name itself looks innocuous
            // (`DirEntry::metadata` follows the link to the target).
            #[cfg(unix)]
            let exec_bit = (kind.is_file() || kind.is_symlink())
                && entry
                    .metadata()
                    .map(|m| {
                        use std::os::unix::fs::PermissionsExt as _;
                        m.permissions().mode() & 0o111 != 0
                    })
                    .unwrap_or(false);
            #[cfg(not(unix))]
            let exec_bit = false;
            let target_name = if kind.is_symlink() {
                symlink_target_name(&entry.path())
            } else {
                None
            };
            if companion_name_loadable(&name, target_name.as_deref()) || exec_bit {
                return Ok(true);
            }
            #[cfg(windows)]
            {
                // All companions, symlinks included: a symlink's ADS live
                // on its resolved target, so probe that path (regular
                // files only — a resolved directory has no file streams
                // to smuggle and is handled by the dir walk above).
                let ads_path =
                    if kind.is_symlink() {
                        entry.path().canonicalize().ok().filter(|resolved| {
                            std::fs::metadata(resolved).is_ok_and(|m| m.is_file())
                        })
                    } else if kind.is_file() {
                        Some(entry.path())
                    } else {
                        None
                    };
                if let Some(ads_path) = ads_path {
                    if windows_has_named_alternate_stream(&ads_path)? {
                        return Ok(true);
                    }
                }
            }
            // Magic-byte classification (regular files by their own
            // bytes; a symlink by its canonical target's bytes).
            let magic_probe_path = if kind.is_symlink() {
                entry.path().canonicalize().ok()
            } else {
                Some(entry.path())
            };
            if magic_probe_path.is_some_and(|probe| file_has_loadable_magic(&probe)) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Companion candidates for the canonical exe: loadable libraries and
/// sibling executables, found by a bounded recursive walk (depth and total
/// entries capped *during* the walk, so a huge folder aborts early).
/// Classification is by name *or* exec-bit *or* magic bytes
/// ([`file_has_loadable_magic`]) regardless of name, and on Windows a
/// regular file carrying a named alternate data stream fails closed
/// (see [`windows_has_named_alternate_stream`]).
///
/// The walk root is the exe's folder, extended to `install_root` when the
/// caller provides one and the exe sits inside it: ancestors of the exe
/// folder up to the install root are walked too (an exe in `bin/` can
/// load from a sibling `lib/`), with relative paths taken from the root
/// and the depth cap grown by the exe's depth below the root. Without a
/// usable install root the walk stays at the exe folder (the historical
/// behavior). Symlinked directories are descended bounded (visited
/// canonical targets + the same depth/entry caps; candidates under them
/// are hashed by canonical target with their walked name bound — see
/// [`CompanionCandidate::hash_path`]). Dot-directories are skipped —
/// unless a skipped subtree (dot-directory or past the depth cap)
/// contains loadable code, which fails closed instead of silently
/// omitting it (see [`skipped_dir_contains_loadable`]); dot-directories
/// on the path from the walk root down to the exe folder itself are
/// descended, never skipped. Sorted by relative path for a stable
/// fingerprint. A symlinked *file* candidate fails closed (its content
/// would live outside the trusted folder under this name), except a
/// symlink alias of the main executable itself, which the exe hash
/// already binds.
fn companion_candidates(
    canon: &Path,
    install_root: Option<&Path>,
) -> Result<Vec<CompanionCandidate>, String> {
    const MAX_COMPANION_LIBRARIES: usize = 512;
    const MAX_WALK_ENTRIES: usize = 16_384;
    const MAX_WALK_DEPTH: usize = 6;
    let Some(exe_dir) = canon.parent() else {
        return Ok(Vec::new());
    };
    // Walk root + exe-relative prefix: with a usable install root the
    // walk starts there (ancestors of the exe folder included); the
    // exe folder's own relative prefix exempts its ancestor chain from
    // the dot-directory/depth skips below.
    let (walk_root, max_depth, exe_rel_dir) = match install_root
        .and_then(|root| root.canonicalize().ok())
        .filter(|root| exe_dir == root.as_path() || exe_dir.starts_with(root))
    {
        Some(root) => {
            let rel = exe_dir
                .strip_prefix(&root)
                .unwrap_or_else(|_| Path::new(""))
                .components()
                .filter_map(|c| match c {
                    std::path::Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("/");
            let depth_below = rel.split('/').filter(|part| !part.is_empty()).count();
            (root, depth_below + MAX_WALK_DEPTH, rel)
        }
        None => (exe_dir.to_path_buf(), MAX_WALK_DEPTH, String::new()),
    };
    let mut candidates: Vec<CompanionCandidate> = Vec::new();
    let mut total_entries = 0usize;
    // Cumulative skipped-subtree probe entries across every skipped dir.
    let mut probe_total = 0usize;
    // Canonical directories already descended through a symlink (loops).
    let mut visited_symlink_dirs: std::collections::HashSet<PathBuf> =
        std::collections::HashSet::new();
    if let Ok(canon_root) = walk_root.canonicalize() {
        visited_symlink_dirs.insert(canon_root);
    }
    // (directory, relative prefix, depth of this directory below the walk root)
    let mut stack: Vec<(PathBuf, String, usize)> =
        vec![(walk_root.to_path_buf(), String::new(), 0)];
    while let Some((cur, prefix, depth)) = stack.pop() {
        // Stream the directory: count (and abort over the cap) *during* the
        // walk, before collecting anything — a huge folder must not be fully
        // materialized and sorted first. Candidate order needs no per-directory
        // sort: the final list is sorted by relative path below.
        for entry in std::fs::read_dir(&cur).map_err(|e| e.to_string())? {
            total_entries += 1;
            if total_entries > MAX_WALK_ENTRIES {
                return Err(format!(
                    "Executable folder has more than {MAX_WALK_ENTRIES} entries; refusing to fingerprint it"
                ));
            }
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            let kind = entry.file_type().map_err(|e| e.to_string())?;
            // On the walk-root → exe-folder chain, descend regardless of
            // dot-name/depth (the exe itself lives under there).
            let on_exe_path = !exe_rel_dir.is_empty()
                && (exe_rel_dir == rel || exe_rel_dir.starts_with(&format!("{rel}/")));
            if kind.is_dir() {
                if on_exe_path || (!name.starts_with('.') && depth < max_depth) {
                    stack.push((entry.path(), rel, depth + 1));
                } else if skipped_dir_contains_loadable(&entry.path(), &mut probe_total)? {
                    // A skipped subtree (dot-directory / past the depth cap)
                    // holding loadable code must fail closed: silently omitting
                    // it would bind a fingerprint that does not cover code the
                    // executable can actually load.
                    return Err(format!(
                        "Executable folder contains loadable companions under skipped folder {rel}; refusing to fingerprint it"
                    ));
                }
                continue;
            }
            if kind.is_symlink() {
                // A symlinked directory is descended bounded (canonical
                // target visited-set + the global depth/entry caps):
                // code it points at is loadable through the link name
                // exactly like a real subfolder's. Candidates under it
                // keep their walked relative name and are hashed by
                // canonical target (see `hash_path` at push time).
                if let Ok(resolved) = entry.path().canonicalize() {
                    if std::fs::metadata(&resolved).is_ok_and(|m| m.is_dir()) {
                        if visited_symlink_dirs.contains(&resolved) {
                            continue;
                        }
                        if on_exe_path || (!name.starts_with('.') && depth < max_depth) {
                            visited_symlink_dirs.insert(resolved);
                            stack.push((entry.path(), rel, depth + 1));
                        } else if skipped_dir_contains_loadable(&entry.path(), &mut probe_total)? {
                            return Err(format!(
                                "Executable folder contains loadable companions under skipped folder {rel}; refusing to fingerprint it"
                            ));
                        }
                        continue;
                    }
                }
            }
            if !(kind.is_file() || kind.is_symlink()) {
                continue;
            }
            #[cfg(windows)]
            {
                // All companions, symlinks included: a symlink's ADS live
                // on its resolved target, so probe that path (regular
                // files only). Checking only `kind.is_file()` would let
                // a symlinked companion (e.g. an exe alias) smuggle a
                // named stream past the fingerprint.
                let ads_path =
                    if kind.is_symlink() {
                        entry.path().canonicalize().ok().filter(|resolved| {
                            std::fs::metadata(resolved).is_ok_and(|m| m.is_file())
                        })
                    } else if kind.is_file() {
                        Some(entry.path())
                    } else {
                        None
                    };
                if let Some(ads_path) = ads_path {
                    if windows_has_named_alternate_stream(&ads_path)? {
                        return Err(format!(
                            "Companion {rel} carries a named alternate data stream; refusing to fingerprint it"
                        ));
                    }
                }
            }
            // Executable-bit binaries (Mach-O helpers on Unix) count as sibling
            // executables alongside .exe files; both are launchable by the main
            // process, so both belong in the fingerprint.
            // Exec-bit follows symlinks (`DirEntry::metadata` reports the
            // target): a link to an executable target is launchable through
            // the link name even when the name itself is innocuous.
            #[cfg(unix)]
            let exec_bit = (kind.is_file() || kind.is_symlink())
                && entry
                    .metadata()
                    .map(|m| {
                        use std::os::unix::fs::PermissionsExt as _;
                        m.permissions().mode() & 0o111 != 0
                    })
                    .unwrap_or(false);
            #[cfg(not(unix))]
            let exec_bit = false;
            let target_name = if kind.is_symlink() {
                symlink_target_name(&entry.path())
            } else {
                None
            };
            // Magic-byte classification regardless of name: a regular
            // file by its own bytes, a symlink by its canonical target's
            // bytes (a symlinked *file* classified this way is then
            // refused below unless it aliases the exe itself).
            let magic = if kind.is_file() {
                file_has_loadable_magic(&entry.path())
            } else {
                entry
                    .path()
                    .canonicalize()
                    .is_ok_and(|resolved| file_has_loadable_magic(&resolved))
            };
            if !(companion_name_loadable(&name, target_name.as_deref()) || exec_bit || magic) {
                continue;
            }
            let path = entry.path();
            if kind.is_symlink() {
                // Only an alias of the main exe itself is benign (the exe hash
                // already binds that file under its canonical name).
                match path.canonicalize() {
                    Ok(resolved) if resolved == canon => continue,
                    _ => {
                        return Err(format!(
                            "Companion {rel} is a symbolic link; refusing to fingerprint it"
                        ))
                    }
                }
            }
            if path == canon {
                continue;
            }
            // The companion cap is checked only after every exclusion above
            // (the main exe itself and its symlink aliases): counting those
            // would falsely refuse a folder with exactly the cap's worth of
            // real companions whenever the exe enumerated after them.
            if candidates.len() >= MAX_COMPANION_LIBRARIES {
                return Err(format!(
                    "Executable folder has more than {MAX_COMPANION_LIBRARIES} companion libraries; refusing to fingerprint it"
                ));
            }
            // Canonical target for hashing (see `hash_path`): under a
            // symlinked directory this resolves outside the walked
            // lexical path; ordinary files resolve to themselves. A
            // canonicalize failure keeps the lexical path and hash time
            // refuses the candidate closed.
            let hash_path = path.canonicalize().unwrap_or_else(|_| path.clone());
            candidates.push(CompanionCandidate {
                rel,
                path,
                hash_path,
            });
        }
    }
    candidates.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(candidates)
}

/// Listing key for the fingerprint memo: a hash over each candidate's relative
/// path plus its (size, mtime, device/inode) identity, so any companion
/// appearing, vanishing or being replaced changes the key (and a metadata
/// failure folds in as a marker rather than silently matching). On Windows
/// the identity is (volume serial, file index, size, mtime) read through the
/// candidate's handle (`BY_HANDLE_FILE_INFORMATION`): size+mtime alone would
/// pass a same-size/mtime replace and serve a stale memo hit.
fn companion_listing_key(candidates: &[CompanionCandidate]) -> String {
    let mut hasher = Sha256::new();
    for candidate in candidates {
        let identity = match std::fs::symlink_metadata(&candidate.path) {
            Ok(meta) => {
                let nanos = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::SystemTime::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt as _;
                    // ctime included: a rewrite with restored mtime still
                    // moves ctime (and usually the inode), changing the key.
                    let ctime =
                        i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec());
                    format!(
                        "{}:{}:{}:{}:{ctime}",
                        meta.len(),
                        nanos,
                        meta.dev(),
                        meta.ino()
                    )
                }
                #[cfg(windows)]
                {
                    // (volume serial, file index, size, mtime) via the opened
                    // candidate's handle. Candidates are regular files (symlink
                    // companions were refused/skipped at enumeration); an open
                    // or info failure folds its error into the key so it cannot
                    // match a key computed from a readable file. Never a plain
                    // `File::open`: a named-pipe/device symlink swapped onto
                    // the candidate path would block the fingerprint
                    // indefinitely on a sync open. The no-follow helper on
                    // the canonical hash path refuses reparse/device
                    // attributes and non-regular handles instead; a symlink
                    // already swapped in at `path` fails closed here too.
                    let opened = if meta.file_type().is_symlink() || !meta.is_file() {
                        Err("not a regular file".to_string())
                    } else {
                        crate::photo_preview::open_no_follow_sync(&candidate.hash_path)
                            .map_err(|e| e.to_string())
                            .and_then(|file| {
                                if !file.metadata().is_ok_and(|m| m.is_file()) {
                                    return Err("not a regular file".to_string());
                                }
                                windows_file_index(&file).map(|(volume_serial, file_index)| {
                                    format!("{}:{nanos}:{volume_serial}:{file_index}", meta.len())
                                })
                            })
                    };
                    match opened {
                        Ok(identity) => identity,
                        Err(err) => format!("{}:{nanos}:err:{err}", meta.len()),
                    }
                }
                #[cfg(not(any(unix, windows)))]
                {
                    format!("{}:{nanos}:", meta.len())
                }
            }
            Err(_) => "missing".to_string(),
        };
        hasher.update(format!("{}={identity};", candidate.rel).as_bytes());
    }
    hasher.finalize_hex()
}

/// Reader charging the aggregate hash budget by *actual* bytes read: each
/// successful read adds to the shared total and the read that pushes it
/// past [`MAX_TOTAL_HASH_BYTES`] fails, aborting the hash mid-file instead
/// of charging an identity-stat length (a file that grows between the
/// stat and the read would otherwise slip past the aggregate cap).
struct AggregateCountingReader<'a> {
    inner: &'a mut std::fs::File,
    total: &'a mut u64,
}

impl std::io::Read for AggregateCountingReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buf)?;
        *self.total = self.total.saturating_add(read as u64);
        if *self.total > MAX_TOTAL_HASH_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "Executable and companion libraries exceed {} MiB in total; refusing to fingerprint them",
                    MAX_TOTAL_HASH_BYTES / (1024 * 1024)
                ),
            ));
        }
        Ok(read)
    }
}

/// `(relative path, sha256)` for each companion candidate, sorted by relative
/// path. Each file is re-verified *by name* at hash time: the candidate's
/// walked path must still canonicalize to exactly the canonical target
/// captured at enumeration (`hash_path` — itself for ordinary files, the
/// resolved target under a symlinked directory), so a symlink swapped in
/// after enumeration is never hashed by (new) target alone: the walked
/// name binds the target, and any retargeting fails closed. Hashing is
/// from a no-follow handle on that canonical target with the same
/// per-file size cap and identity recheck as the executable, plus the
/// aggregate volume cap across exe + companions (`already_hashed` is the
/// exe's length) charged by actual bytes read; any change or resolution
/// mismatch fails the whole fingerprint closed.
fn companion_library_fingerprints(
    _canon: &Path,
    candidates: &[CompanionCandidate],
    already_hashed: u64,
) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::with_capacity(candidates.len());
    let mut total_hashed = already_hashed;
    if total_hashed > MAX_TOTAL_HASH_BYTES {
        return Err(format!(
            "Executable and companion libraries exceed {} MiB in total; refusing to fingerprint them",
            MAX_TOTAL_HASH_BYTES / (1024 * 1024)
        ));
    }
    for candidate in candidates {
        let path = &candidate.path;
        if path.canonicalize().map_err(|e| e.to_string())? != candidate.hash_path {
            return Err(format!(
                "Companion {} no longer resolves to its enumerated target; refusing to fingerprint it",
                candidate.rel
            ));
        }
        let mut file = open_exe_no_follow(&candidate.hash_path)?;
        let identity = file_identity_for_handle(&file)?;
        if identity.len > MAX_APPLICATION_HASH_BYTES {
            return Err(format!(
                "Companion library is larger than {} MiB; refusing to fingerprint it",
                MAX_APPLICATION_HASH_BYTES / (1024 * 1024)
            ));
        }
        // Charged by actual bytes read (see `AggregateCountingReader`),
        // aborting mid-hash once the aggregate cap is passed.
        let hash = sha256_reader(AggregateCountingReader {
            inner: &mut file,
            total: &mut total_hashed,
        })?;
        if file_identity_for_handle(&file)? != identity
            || file_identity_for_path(&candidate.hash_path)? != identity
            || path.canonicalize().map_err(|e| e.to_string())? != candidate.hash_path
        {
            return Err("Application companion library changed while it was being checked".into());
        }
        out.push((candidate.rel.clone(), hash));
    }
    Ok(out)
}

/// Trust fingerprint for one concrete executable path: resolved path + content hash.
/// The companion walk is rooted at the exe's own folder (no install root
/// known to this caller — tests and ad-hoc checks).
#[allow(dead_code)] // test-only wrapper (production passes the install root)
fn application_fingerprint_for_exe(exe: &Path) -> Result<String, String> {
    hash_open_exe(exe).map(|(fingerprint, _)| fingerprint)
}

/// Same, with the wallpaper's install root bounding the companion walk
/// (ancestors of the exe folder up to the root included).
fn application_fingerprint_for_exe_with_root(
    exe: &Path,
    install_root: &Path,
) -> Result<String, String> {
    hash_open_exe_inner(exe, Some(install_root), true).map(|(fingerprint, _)| fingerprint)
}

/// Whether a stored wallpaper type names an Application wallpaper, under
/// the canonical classifier's spelling rules (`WallpaperRuntimeKind::
/// from_project_type` / `is_wallpaper_type_supported_on_this_os`: trim +
/// case-insensitive). An exact `"application"` match let a row stored as
/// `" Application "` classify as an Application runtime at spawn while
/// the trust/playability checks here read it as some other type — the
/// consent gate was skipped for exactly the rows it exists to gate.
fn is_application_wallpaper_type(wallpaper_type: &str) -> bool {
    wallpaper_type.trim().eq_ignore_ascii_case("application")
}

/// The executable an Application wallpaper would run, from its library row and `project.json`
/// file entry (a fresh read), together with the row's install dir (the
/// companion-walk root for fingerprinting).
fn application_exe_for_db(
    db: &Arc<parking_lot::Mutex<rusqlite::Connection>>,
    wallpaper_id: &str,
) -> Result<(PathBuf, PathBuf), String> {
    let row = db::get_wallpaper(&db.lock(), wallpaper_id)?
        .ok_or_else(|| format!("Wallpaper '{wallpaper_id}' is not in the library"))?;
    if !is_application_wallpaper_type(&row.wallpaper_type) {
        return Err(format!(
            "Wallpaper '{wallpaper_id}' is not an Application wallpaper"
        ));
    }
    let install_dir = PathBuf::from(&row.install_dir);
    let project = db::read_project_json(&install_dir)
        .ok_or_else(|| format!("Wallpaper '{wallpaper_id}' has no readable project.json"))?;
    let file = project
        .get("file")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let exe = application_exe_path(&install_dir, file)?;
    Ok((exe, install_dir))
}

/// Full trust fingerprint (path + content hash) of the executable an Application wallpaper
/// would run right now. Synchronous (hashing); async callers use `spawn_blocking`.
fn application_fingerprint_for_db(
    db: &Arc<parking_lot::Mutex<rusqlite::Connection>>,
    wallpaper_id: &str,
) -> Result<String, String> {
    let (exe, install_dir) = application_exe_for_db(db, wallpaper_id)?;
    application_fingerprint_for_exe_with_root(&exe, &install_dir)
}

fn stored_application_fingerprint_for_db(
    db: &Arc<parking_lot::Mutex<rusqlite::Connection>>,
    wallpaper_id: &str,
) -> Option<String> {
    truongpaper_core::get_setting::<String>(&db.lock(), &application_trust_key(wallpaper_id))
        .ok()
        .flatten()
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn stored_application_fingerprint(state: &AppState, wallpaper_id: &str) -> Option<String> {
    stored_application_fingerprint_for_db(&state.db, wallpaper_id)
}

/// Whether the *specific executable* `exe` (from the single `project.json` snapshot the
/// caller is about to spawn from) is the one the user trusted. Synchronous (hashing).
fn application_trust_current_for_exe_for_db(
    db: &Arc<parking_lot::Mutex<rusqlite::Connection>>,
    wallpaper_id: &str,
    exe: &Path,
    install_dir: &Path,
) -> bool {
    // Read the stored trust BEFORE hashing: with no stored fingerprint
    // the answer is false regardless, and hashing the exe + companions
    // first would pay that (blocking, on the caller's thread) for
    // nothing.
    let Some(stored) = stored_application_fingerprint_for_db(db, wallpaper_id) else {
        return false;
    };
    let Ok(fingerprint) = application_fingerprint_for_exe_with_root(exe, install_dir) else {
        return false;
    };
    stored == fingerprint
}

/// Whether the user has trusted the current executable of an Application wallpaper.
/// Synchronous (hashing); async callers use `spawn_blocking`.
fn application_trust_current_for_db(
    db: &Arc<parking_lot::Mutex<rusqlite::Connection>>,
    wallpaper_id: &str,
) -> bool {
    // Stored-trust read first (see `application_trust_current_for_exe_for_db`):
    // no stored fingerprint means not trusted, no hashing needed.
    let Some(stored) = stored_application_fingerprint_for_db(db, wallpaper_id) else {
        return false;
    };
    let Ok(fingerprint) = application_fingerprint_for_db(db, wallpaper_id) else {
        return false;
    };
    stored == fingerprint
}

/// Whether the user has trusted the current executable of an Application wallpaper.
/// Synchronous (hashing happens on the calling thread; see
/// [`application_trust_current_for_db`]).
#[allow(dead_code)]
pub(crate) fn application_trust_current(state: &AppState, wallpaper_id: &str) -> bool {
    application_trust_current_for_db(&state.db, wallpaper_id)
}

/// `application_is_trusted` for the Studio (drives the consent prompt before a direct apply).
/// The fingerprint hash runs on a blocking worker, not the async runtime.
#[tauri::command]
pub async fn application_is_trusted(
    state: State<'_, AppState>,
    wallpaper_id: String,
) -> Result<bool, String> {
    if wallpaper_id.trim().is_empty() {
        return Err("Invalid wallpaper id".into());
    }
    let db = Arc::clone(&state.db);
    tokio::task::spawn_blocking(move || application_trust_current_for_db(&db, &wallpaper_id))
        .await
        .map_err(|e| e.to_string())
}

/// The current *full* trust fingerprint of an Application wallpaper's executable
/// (canonical path + companion/sibling-executable hashes + exe SHA-256, size-capped),
/// for the consent prompt: the UI passes this exact value back as
/// `expectedFingerprint` to `application_set_trusted`, binding the recorded trust to
/// the code the user actually reviewed — exe bytes alone would leave a swapped
/// companion library or sibling helper outside the consent. Runs on a blocking worker.
#[tauri::command]
pub async fn application_fingerprint(
    state: State<'_, AppState>,
    wallpaper_id: String,
) -> Result<String, String> {
    if wallpaper_id.trim().is_empty() {
        return Err("Invalid wallpaper id".into());
    }
    let db = Arc::clone(&state.db);
    tokio::task::spawn_blocking(move || application_fingerprint_for_db(&db, &wallpaper_id))
        .await
        .map_err(|e| e.to_string())?
}

/// Records trust for the Application wallpaper's current executable, but only when it still
/// matches the *full* fingerprint the user reviewed (`expected_fingerprint`, from
/// [`application_fingerprint`]: canonical path + companions + exe hash). An exe-hex-only
/// expectation is refused: the consent must cover the whole trusted code set, not just
/// the main executable. The hash and the comparison run inside the same blocking task
/// as the write, so the executable cannot change between the check and recording trust.
/// Called by the Studio only after the user confirms the prompt; every other path
/// (playlist, scheduler, backup import, startup restore) reaches the spawn point
/// without this and is refused there.
#[tauri::command]
pub async fn application_set_trusted(
    state: State<'_, AppState>,
    wallpaper_id: String,
    expected_fingerprint: String,
) -> Result<(), String> {
    if wallpaper_id.trim().is_empty() {
        return Err("Invalid wallpaper id".into());
    }
    let expected = expected_fingerprint.trim().to_string();
    if expected.is_empty() {
        return Err("Missing expected executable fingerprint".into());
    }
    let db = Arc::clone(&state.db);
    tokio::task::spawn_blocking(move || {
        let current = application_fingerprint_for_db(&db, &wallpaper_id)?;
        if expected != current {
            return Err(
                "The Application executable changed since it was reviewed; refusing to trust it"
                    .into(),
            );
        }
        truongpaper_core::set_setting(&db.lock(), &application_trust_key(&wallpaper_id), &current)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Whether a Workshop playlist item can actually be shown right now: installed, readable
/// `project.json`, supported on this OS, and — for Application wallpapers — trusted.
/// Off the async runtime: the check (which hashes Application executables, size-capped)
/// runs on a blocking worker and yields `false` if that worker fails. Every caller is
/// async (scheduler tick, controls Next, playlist applies), so there is deliberately no
/// synchronous variant left to accidentally block a runtime thread with a hash.
pub(crate) async fn workshop_playable_async(state: &AppState, wallpaper_id: &str) -> bool {
    let db = Arc::clone(&state.db);
    let settings = Arc::clone(&state.settings);
    let wallpaper_id = wallpaper_id.to_string();
    tokio::task::spawn_blocking(move || workshop_playable_db(&db, &settings, &wallpaper_id))
        .await
        .unwrap_or(false)
}

/// The synchronous core of [`workshop_playable_async`], over owned handles so it can
/// run on a blocking worker (it hashes Application executables).
fn workshop_playable_db(
    db: &Arc<parking_lot::Mutex<rusqlite::Connection>>,
    settings: &Arc<parking_lot::Mutex<truongpaper_core::AppSettings>>,
    wallpaper_id: &str,
) -> bool {
    let fit = IpcFitMode::from_setting(&settings.lock().default_fit_mode);
    let row = match db::get_wallpaper(&db.lock(), wallpaper_id) {
        Ok(Some(row)) => row,
        _ => return false,
    };
    if !is_wallpaper_type_supported_on_this_os(&row.wallpaper_type) {
        return false;
    }
    if row.to_item(fit).is_none() {
        return false;
    }
    !is_application_wallpaper_type(&row.wallpaper_type)
        || application_trust_current_for_db(db, wallpaper_id)
}

/// Opens `canon_dir` (a canonical, contained directory) without following a final
/// symlink, for enumeration through the held handle. Unix reuses the photo_preview
/// no-follow walk; Windows needs a *local* helper because
/// `photo_preview::open_windows_no_follow` lacks `FILE_FLAG_BACKUP_SEMANTICS`, so
/// `CreateFileW` on a directory fails there (the hosts-side helper is for regular
/// files and out of this change's scope).
fn open_directory_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(windows)]
    {
        open_windows_directory_no_follow(path)
    }
    #[cfg(not(windows))]
    {
        crate::photo_preview::open_no_follow_sync(path)
    }
}

/// Windows directory open without following the final symlink: reparse/device
/// attributes are refused, then `CreateFileW` with
/// `FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS` (the latter is what
/// makes opening a *directory* handle succeed), and the handle's final path is
/// verified to name exactly the canonical `path`.
#[cfg(windows)]
fn open_windows_directory_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;

    extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;
        fn GetFileAttributesW(lp_file_name: *const u16) -> u32;
    }
    const INVALID_FILE_ATTRIBUTES: u32 = 0xFFFF_FFFF;
    const FILE_ATTRIBUTE_DEVICE: u32 = 0x0000_0040;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 path for both calls; the
    // returned handle is owned by the `File` constructed from it.
    let file = unsafe {
        let attrs = GetFileAttributesW(wide.as_ptr());
        if attrs == INVALID_FILE_ATTRIBUTES {
            return Err(std::io::Error::last_os_error());
        }
        if attrs & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DEVICE) != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "refusing to open a reparse point or device",
            ));
        }
        let handle = CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        );
        if handle.is_null() || handle as isize == -1 {
            return Err(std::io::Error::last_os_error());
        }
        std::fs::File::from_raw_handle(handle as std::os::windows::io::RawHandle)
    };
    if windows_final_path(&file).as_deref() != Some(normalize_windows_path(&path.to_string_lossy()))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "opened directory is not at the expected path",
        ));
    }
    Ok(file)
}

#[cfg(windows)]
fn normalize_windows_path(p: &str) -> String {
    let stripped = p
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .unwrap_or_else(|| p.strip_prefix(r"\\?\").unwrap_or(p).to_string());
    stripped.replace('/', "\\").to_lowercase()
}

/// Raw final path of an open Windows handle (`None` on query failure), with
/// any `\\?\` verbatim prefix *intact* as returned. That prefix is load-bearing
/// for paths longer than `MAX_PATH`: stripping it (see
/// [`windows_final_path`]) is only safe for comparisons, never for handing the
/// path back to a Win32 path API, which would then truncate/refuse it.
#[cfg(windows)]
fn windows_final_path_raw(file: &std::fs::File) -> Option<String> {
    use std::os::windows::io::AsRawHandle;

    extern "system" {
        fn GetFinalPathNameByHandleW(
            h_file: *mut std::ffi::c_void,
            lpsz_file_path: *mut u16,
            cch_file_path: u32,
            dw_flags: u32,
        ) -> u32;
    }
    let mut buf = vec![0u16; 1024];
    let len = loop {
        // SAFETY: `buf` is a valid writable UTF-16 buffer of `buf.len()` units.
        let n = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle() as *mut std::ffi::c_void,
                buf.as_mut_ptr(),
                buf.len() as u32,
                0x0000_0000, // VOLUME_NAME_DOS (2 would be VOLUME_NAME_NT: a \Device\… path)
            )
        };
        if n == 0 {
            return None;
        }
        if (n as usize) < buf.len() {
            break n as usize;
        }
        buf.resize(n as usize + 1, 0);
    };
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// Normalized final path of an open Windows handle (`None` on query failure):
/// the raw final path ([`windows_final_path_raw`]) with any verbatim prefix
/// stripped and case/slashes folded, for *comparison* against a canonical
/// path only — never for reuse as a Win32 path argument (long paths would
/// lose the `\\?\` prefix they need).
#[cfg(windows)]
fn windows_final_path(file: &std::fs::File) -> Option<String> {
    windows_final_path_raw(file).map(|raw| normalize_windows_path(&raw))
}

/// Cap on entries enumerated for one apply across *all* `directory`-typed
/// property folders (cumulative, threaded through
/// [`list_directory_file_names`] via the shared budget): past this the
/// listing is discarded (`None`) instead of materializing an unbounded
/// name list (and JS snapshot) for a pathological folder — a per-folder
/// cap alone would let many properties each enumerate up to the cap.
const MAX_DIRECTORY_PROPERTY_FILES: usize = 16_384;

/// File names inside the directory `handle` was opened on, enumerated *through the
/// held handle* (never by re-resolving the path while a swap could redirect it):
/// Unix via `fdopendir`/`readdir` on a dup of the dir fd (std has no fd-based
/// `read_dir`, and `/dev/fd/N` cannot reopen a directory on macOS), Windows via
/// `NtQueryDirectoryFile` on the held handle only — there is no path-based
/// fallback, whose re-resolution between identity verifies a
/// swap-and-restore during enumeration could slip past both verifies).
/// `None` when the directory cannot be enumerated as the verified one.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn list_directory_file_names(
    handle: &std::fs::File,
    canon_dir: &Path,
    expected_dir_identity: Option<(u64, u64)>,
    entry_budget: &mut usize,
) -> Option<Vec<String>> {
    use std::ffi::{c_char, c_void, CStr};
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::io::{AsRawFd, FromRawFd};

    // Verify the held handle *is* `canon_dir` by dev/inode (not merely
    // that it is some directory): a handle opened on a different
    // directory than the canonical one the caller checked must never be
    // enumerated as if it were. Re-verified after the listing, like the
    // Windows final-path/index checks. `None` on any mismatch/failure.
    let dir_identity = |path: &Path| {
        std::fs::metadata(path)
            .ok()
            .map(|meta| (meta.dev(), meta.ino()))
    };
    let handle_identity =
        |file: &std::fs::File| file.metadata().ok().map(|meta| (meta.dev(), meta.ino()));
    // Expected identity captured from `canon_dir` *before* the caller
    // opened the handle (never re-stat the path here: a component swapped
    // between capture and open would move a fresh stat along with the
    // handle and pass, whereas the pre-open identity fails closed).
    let expected = expected_dir_identity?;
    if handle_identity(handle) != Some(expected) {
        return None;
    }

    extern "C" {
        fn dup(oldfd: i32) -> i32;
        fn fdopendir(fd: i32) -> *mut c_void;
        fn readdir(dir: *mut c_void) -> *mut u8;
        fn closedir(dir: *mut c_void) -> i32;
        fn openat(dirfd: i32, pathname: *const c_char, flags: i32, ...) -> i32;
        // Errno location, to tell a `readdir` error (NULL with errno set) from
        // EOF (NULL with errno untouched): Darwin exports `__error`, glibc and
        // musl export `__errno_location`.
        #[cfg(target_os = "macos")]
        fn __error() -> *mut i32;
        #[cfg(target_os = "linux")]
        fn __errno_location() -> *mut i32;
    }
    fn errno_ptr() -> *mut i32 {
        #[cfg(target_os = "macos")]
        {
            unsafe { __error() }
        }
        #[cfg(target_os = "linux")]
        {
            unsafe { __errno_location() }
        }
    }
    // `struct dirent` field offsets: `d_type` then `d_name` (macOS today:
    // ino(8) seekoff(8) reclen(2) namlen(2) type(1) name@21; Linux dirent64:
    // ino(8) off(8) reclen(2) type(1) name@19).
    #[cfg(target_os = "macos")]
    const TYPE_OFF: usize = 20;
    #[cfg(target_os = "macos")]
    const NAME_OFF: usize = 21;
    #[cfg(target_os = "linux")]
    const TYPE_OFF: usize = 18;
    #[cfg(target_os = "linux")]
    const NAME_OFF: usize = 19;
    const DT_UNKNOWN: u8 = 0;
    const DT_REG: u8 = 8;
    const O_RDONLY: i32 = 0;
    #[cfg(target_os = "macos")]
    const O_NOFOLLOW: i32 = 0x0100;
    #[cfg(target_os = "macos")]
    const O_NONBLOCK: i32 = 0x0004;
    #[cfg(target_os = "macos")]
    const O_CLOEXEC: i32 = 0x0100_0000;
    #[cfg(target_os = "linux")]
    const O_NOFOLLOW: i32 = 0x2_0000;
    #[cfg(target_os = "linux")]
    const O_NONBLOCK: i32 = 0x0800;
    #[cfg(target_os = "linux")]
    const O_CLOEXEC: i32 = 0x8_0000;

    let dirfd = handle.as_raw_fd();
    // SAFETY: plain dup/fdopendir/readdir/closedir on a live dir fd; the DIR owns
    // the dup'd fd (closed by `closedir`), each name is copied out before the next
    // `readdir`, and any `openat` fd is wrapped in a `File` immediately.
    unsafe {
        let dupfd = dup(dirfd);
        if dupfd < 0 {
            return None;
        }
        let dir = fdopendir(dupfd);
        if dir.is_null() {
            drop(std::fs::File::from_raw_fd(dupfd));
            return None;
        }
        let mut names = Vec::new();
        loop {
            // POSIX: `readdir` returns NULL at EOF *and* on error, with errno
            // set only on error. Clear errno before each call: EOF (errno
            // still 0) ends the listing normally, an error discards the
            // partial listing (`None`) instead of returning it as complete.
            *errno_ptr() = 0;
            let entry = readdir(dir);
            if entry.is_null() {
                if *errno_ptr() != 0 {
                    closedir(dir);
                    return None;
                }
                break;
            }
            let type_byte = *entry.add(TYPE_OFF);
            let name_ptr = entry.add(NAME_OFF) as *const c_char;
            let name_bytes = CStr::from_ptr(name_ptr).to_bytes();
            if name_bytes == b"." || name_bytes == b".." {
                continue;
            }
            *entry_budget += 1;
            if *entry_budget > MAX_DIRECTORY_PROPERTY_FILES {
                closedir(dir);
                return None;
            }
            let is_file = match type_byte {
                DT_REG => true,
                DT_UNKNOWN => {
                    let fd = openat(
                        dirfd,
                        name_ptr,
                        O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC,
                    );
                    if fd < 0 {
                        false
                    } else {
                        std::fs::File::from_raw_fd(fd)
                            .metadata()
                            .is_ok_and(|meta| meta.is_file())
                    }
                }
                _ => false,
            };
            if is_file {
                names.push(
                    std::ffi::OsString::from_vec(name_bytes.to_vec())
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
        closedir(dir);
        // Post-listing identity re-verify (dev/inode vs `canon_dir`):
        // the directory the listing came from must still be the
        // canonical one the caller checked.
        if handle_identity(handle) != Some(expected) || dir_identity(canon_dir) != Some(expected) {
            return None;
        }
        Some(names)
    }
}

/// Regular-file names inside the directory `handle` was opened on, via
/// `NtQueryDirectoryFile` (ntdll) *on the held handle* with
/// `FileDirectoryInformation` (class 1): genuinely handle-relative — no path
/// is re-resolved at any point, so a component swapped after the handle was
/// opened/verified cannot redirect the listing. This is the *only* Windows
/// enumeration (no path-based `FindFirstFileExW` fallback: re-resolving the
/// path between pre/post identity verifies would still trust a directory
/// swapped in — and restored — *during* the enumeration). `None` when the NT
/// query is unavailable or errors; an empty directory is `Some(vec![])`
/// (`STATUS_NO_MORE_FILES` with no entries on the first call). Directories
/// and reparse points are excluded, matching the other listings.
#[cfg(windows)]
fn enumerate_windows_dir_file_names_nt(
    handle: &std::fs::File,
    entry_budget: &mut usize,
) -> Option<Vec<String>> {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    struct IoStatusBlock {
        status: isize,
        information: usize,
    }
    // `FILE_DIRECTORY_INFORMATION` (class `FileDirectoryInformation`): only
    // `NextEntryOffset`, `FileAttributes`, `FileNameLength` and `FileName`
    // are read; the fixed fields are laid out exactly as the kernel fills
    // them (`FileName` WCHARs begin at offset 64).
    #[repr(C)]
    struct FileDirectoryInformation {
        next_entry_offset: u32,
        file_index: u32,
        creation_time: i64,
        last_access_time: i64,
        last_write_time: i64,
        change_time: i64,
        end_of_file: i64,
        allocation_size: i64,
        file_attributes: u32,
        file_name_length: u32,
        file_name: [u16; 1],
    }
    const _: () = assert!(std::mem::offset_of!(FileDirectoryInformation, file_name) == 64);
    #[link(name = "ntdll")]
    extern "system" {
        fn NtQueryDirectoryFile(
            file_handle: *mut c_void,
            event: *mut c_void,
            apc_routine: *mut c_void,
            apc_context: *mut c_void,
            io_status_block: *mut IoStatusBlock,
            file_information: *mut c_void,
            length: u32,
            file_information_class: u32,
            return_single_entry: u8,
            file_name: *mut c_void,
            restart_scan: u8,
        ) -> i32;
    }
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    const STATUS_SUCCESS: i32 = 0;
    const STATUS_BUFFER_OVERFLOW: i32 = 0x8000_0005u32 as i32;
    const STATUS_NO_MORE_FILES: i32 = 0x8000_0006u32 as i32;

    let mut names = Vec::new();
    // Word-allocated so the buffer base is 8-aligned for the entry casts
    // below (a `Vec<u8>` carries no such guarantee).
    let mut buffer = vec![0u64; 64 * 1024 / 8];
    let buffer_bytes = buffer.len() * 8;
    let mut restart_scan: u8 = 1;
    loop {
        let mut io_status = IoStatusBlock {
            status: 0,
            information: 0,
        };
        // SAFETY: `buffer` is a valid writable output region of its length,
        // `io_status` a valid query-result block, and the handle is the live
        // directory handle the caller holds open for the whole listing. The
        // call is synchronous (no event/APC), so it completes inline.
        let status = unsafe {
            NtQueryDirectoryFile(
                handle.as_raw_handle() as *mut c_void,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut io_status,
                buffer.as_mut_ptr() as *mut c_void,
                buffer_bytes as u32,
                1, // FileDirectoryInformation
                0, // ReturnSingleEntry = FALSE
                std::ptr::null_mut(),
                restart_scan,
            )
        };
        restart_scan = 0;
        let info = io_status.information;
        if info > buffer_bytes {
            return None;
        }
        if info > 0 {
            // Entries are `FILE_DIRECTORY_INFORMATION` records chained by
            // `NextEntryOffset` (0 = last in this buffer), each at least the
            // 64-byte fixed part plus its `FileNameLength` name bytes.
            let mut offset = 0usize;
            while offset + 64 <= info {
                // SAFETY: `offset` is bounds-checked against `info` (itself
                // checked against the buffer length) and the record's fixed
                // 64-byte prefix lies within it.
                let entry = unsafe {
                    &*((buffer.as_ptr() as *const u8).add(offset)
                        as *const FileDirectoryInformation)
                };
                let name_units = entry.file_name_length as usize / 2;
                let name_start = offset + 64;
                let name_end = name_start.checked_add(entry.file_name_length as usize)?;
                if name_end > info {
                    return None;
                }
                *entry_budget += 1;
                if *entry_budget > MAX_DIRECTORY_PROPERTY_FILES {
                    return None;
                }
                if entry.file_attributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
                    == 0
                {
                    // SAFETY: `name_start..name_end` lies within the returned
                    // bytes and holds `name_units` UTF-16 code units.
                    let units = unsafe {
                        std::slice::from_raw_parts(
                            (buffer.as_ptr() as *const u8).add(name_start) as *const u16,
                            name_units,
                        )
                    };
                    let name = String::from_utf16_lossy(units);
                    if name != "." && name != ".." {
                        names.push(name);
                    }
                }
                if entry.next_entry_offset == 0 {
                    break;
                }
                offset = offset.checked_add(entry.next_entry_offset as usize)?;
            }
            if offset > info {
                return None;
            }
        }
        match status {
            STATUS_NO_MORE_FILES => break,
            STATUS_SUCCESS | STATUS_BUFFER_OVERFLOW => {
                if info == 0 {
                    // Success with no entries and more expected would spin
                    // forever; treat it as the query being unavailable.
                    return None;
                }
            }
            _ => return None,
        }
    }
    Some(names)
}

#[cfg(windows)]
fn list_directory_file_names(
    handle: &std::fs::File,
    canon_dir: &Path,
    _expected_dir_identity: Option<(u64, u64)>,
    entry_budget: &mut usize,
) -> Option<Vec<String>> {
    // No std fd-based listing on Windows, and a plain `read_dir(canon_dir)`
    // between final-path verifies would re-resolve the path while a swap
    // could redirect it: enumerate through the held handle only, via
    // `NtQueryDirectoryFile` (genuinely handle-relative, no path resolution
    // at all). There is deliberately no path-based fallback when the NT
    // query is unavailable: deriving a `FindFirstFileExW` pattern between
    // the pre/post identity verifies below would still trust a directory
    // swapped in and restored again *during* the enumeration (both verifies
    // pass, the names are the attacker's) — discarding the listing (`None`)
    // is the safe failure. The verifies still run around the NT listing so
    // a handle whose identity changed at any point is never trusted.
    let expected = normalize_windows_path(&canon_dir.to_string_lossy());
    let raw_final_path = windows_final_path_raw(handle)?;
    if normalize_windows_path(&raw_final_path) != expected {
        return None;
    }
    let handle_index = windows_file_index(handle).ok()?;
    let names = enumerate_windows_dir_file_names_nt(handle, entry_budget)?;
    if windows_final_path(handle).as_deref() != Some(expected.as_str()) {
        return None;
    }
    let path_index = open_windows_directory_no_follow(canon_dir)
        .ok()
        .and_then(|fresh| windows_file_index(&fresh).ok());
    if path_index != Some(handle_index) {
        return None;
    }
    Some(names)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn list_directory_file_names(
    _handle: &std::fs::File,
    canon_dir: &Path,
    _expected_dir_identity: Option<(u64, u64)>,
    entry_budget: &mut usize,
) -> Option<Vec<String>> {
    let entries = std::fs::read_dir(canon_dir).ok()?;
    let mut names = Vec::new();
    for entry in entries.flatten() {
        *entry_budget += 1;
        if *entry_budget > MAX_DIRECTORY_PROPERTY_FILES {
            return None;
        }
        if entry.file_type().is_ok_and(|t| t.is_file()) {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    Some(names)
}

/// `window.__truongpaper_files_by_prop = {...};` for Web wallpapers: for every
/// `directory`-typed user property, the files inside its (relative, contained) folder, so
/// `wallpaperRequestRandomFileForProperty` can answer. `None` when there are none.
fn directory_files_js(
    item: &WallpaperItem,
    install_dir: &Path,
    props: &Map<String, Value>,
) -> Option<String> {
    let general_props = item
        .project_json
        .pointer("/general/properties")
        .and_then(Value::as_object)?;
    let mut map = Map::new();
    // Cumulative entry budget across every property in this apply: many
    // directory properties each just under the per-folder cap must not
    // add up to unbounded enumeration (and JS snapshot) work.
    let mut entry_budget = 0usize;
    for (key, prop) in general_props {
        if prop.get("type").and_then(Value::as_str) != Some("directory") {
            continue;
        }
        let Some(rel) = props.get(key).and_then(Value::as_str) else {
            continue;
        };
        let rel_path = Path::new(rel);
        // `.`/`./` (and `./sub`) name the install root / a subfolder of it:
        // `CurDir` segments are dropped, `Normal` segments kept, anything
        // else (`..`, root, prefix) fails closed. An all-`CurDir` value is
        // the root itself — the install-root picker default — mapped to
        // the root listing below instead of failing the all-Normal check.
        let mut normal_parts: Vec<std::ffi::OsString> = Vec::new();
        let mut rel_valid = !rel.trim().is_empty();
        let mut saw_component = false;
        for component in rel_path.components() {
            saw_component = true;
            match component {
                std::path::Component::Normal(part) => normal_parts.push(part.to_os_string()),
                std::path::Component::CurDir => {}
                _ => {
                    rel_valid = false;
                    break;
                }
            }
        }
        if !rel_valid || !saw_component {
            continue;
        }
        let is_root_rel = normal_parts.is_empty();
        let mut effective_rel = PathBuf::new();
        for part in &normal_parts {
            effective_rel.push(part);
        }
        let dir = install_dir.join(&effective_rel);
        // A symlinked/junctioned folder inside the install dir must not be followed out
        // of it: canonical containment is what authorizes enumerating the folder. The
        // canonical check alone is not enough — `read_dir` on the lexical path would
        // re-resolve whatever the components point at *now*, so a symlink swapped in
        // after the check would be enumerated instead. Open the canonical directory
        // no-follow (component-wise `openat` on Unix, final-path-verified handle on
        // Windows), confirm it is a directory, enumerate *through that held handle*,
        // and re-canonicalize and compare before trusting the listing.
        let (Ok(canon_dir), Ok(canon_parent)) = (dir.canonicalize(), install_dir.canonicalize())
        else {
            continue;
        };
        // Equality with the install root is the explicit `.` picker case
        // above; a *named* subfolder resolving to the root (symlink/junction
        // swap) still fails closed, as does anything escaping the root.
        if (canon_dir == canon_parent && !is_root_rel) || !canon_dir.starts_with(&canon_parent) {
            continue;
        }
        // Unix: capture the directory identity from the canonical path
        // *before* opening the handle, so the listing can bind the handle
        // to the directory checked here (see `list_directory_file_names`).
        #[cfg(unix)]
        let expected_dir_identity = std::fs::metadata(&canon_dir).ok().map(|meta| {
            use std::os::unix::fs::MetadataExt as _;
            (meta.dev(), meta.ino())
        });
        #[cfg(not(unix))]
        let expected_dir_identity: Option<(u64, u64)> = None;
        #[cfg(unix)]
        if expected_dir_identity.is_none() {
            continue;
        }
        let Ok(handle) = open_directory_no_follow(&canon_dir) else {
            continue;
        };
        if !handle.metadata().is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        // Enumerate through the held handle (never drop it and `read_dir` the path
        // again: a component swapped in after the re-canonicalize check would be
        // enumerated instead), then re-canonicalize and compare while still holding
        // it before trusting the listing.
        let Some(names) = list_directory_file_names(
            &handle,
            &canon_dir,
            expected_dir_identity,
            &mut entry_budget,
        ) else {
            continue;
        };
        if canon_dir.canonicalize().ok() != Some(canon_dir.clone()) {
            continue;
        }
        // Returned paths are relative to the install root with `/`
        // separators: a root listing returns bare names, a subfolder
        // listing its `<sub>/…` prefix (the effective segments, so a
        // `./sub` value returns `sub/<name>`, matching the plain-`sub` form).
        let base = normal_parts
            .iter()
            .map(|part| part.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        let files: Vec<Value> = names
            .into_iter()
            .map(|name| {
                Value::String(if base.is_empty() {
                    name
                } else {
                    format!("{base}/{name}")
                })
            })
            .collect();
        if !files.is_empty() {
            map.insert(key.clone(), Value::Array(files));
        }
    }
    if map.is_empty() {
        None
    } else {
        Some(format!(
            "window.__truongpaper_files_by_prop = {};",
            Value::Object(map)
        ))
    }
}

/// Starts the live runtime for a library wallpaper on `monitor_id` (scene descriptor for the
/// render thread, desktop webview window, or Windows Application process).
#[allow(clippy::too_many_arguments)]
async fn start_wallpaper_runtime(
    app: &AppHandle,
    state: &AppState,
    monitor_id: &str,
    wallpaper_id: &str,
    source: &WallpaperSource,
    kind: Result<WallpaperRuntimeKind, String>,
    item: &WallpaperItem,
    install_dir: &Path,
    core_assets_dir: PathBuf,
    vfs: WeVirtualFileSystem,
    expected_source: Option<WallpaperSource>,
    playlist_snapshot: Option<PlaylistApplySnapshot>,
) -> Result<IpcTransitionType, String> {
    let project_file = item
        .project_json
        .get("file")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let adjustments = item.adjustments;
    let audio_reactive = item.audio_reactive;
    let props = effective_user_properties(&item.project_json, &item.user_properties);
    let host = &state.host;
    // The transition captured at activation (inside `activate` below): the
    // caller emits exactly what the host was installed with, never a
    // recomputation after `start` returns (settings/source could have
    // changed across the runtime start, making the recomputed value differ
    // from the transition actually used).
    let captured_transition: Arc<std::sync::Mutex<Option<IpcTransitionType>>> =
        Arc::new(std::sync::Mutex::new(None));
    let activate_captured = Arc::clone(&captured_transition);
    // Compare-at-persist half of activation, split out so the
    // Application arm can run it *before* spawning the process (see
    // there): a superseded candidate must never launch a process.
    let persist_check = || -> Result<(), String> {
        // Spawn-point gate: an apply that started before the updater shutdown began
        // must not install a runtime (scene/webview/application) once it has. For
        // Web/Video this runs inside wallpaper_webview::show's activation callback,
        // whose failure path destroys the just-built window instead of showing it.
        crate::commands::updater::ensure_not_updater_shutdown()?;
        // Backing-row recheck at the persist point (single choke point,
        // `persist_monitor_source_checked`): an apply that snapshotted its
        // playlist/wallpaper before a concurrent delete must not persist
        // (or show) a dangling source when it finally activates — bail
        // instead, under the caller's apply lock.
        seed_persisted_pause_volume(state, monitor_id);
        // Compare-at-persist: a candidate read before this (possibly
        // long) startup began must not overwrite a newer persisted
        // choice that landed during it.
        persist_monitor_source_checked_expected_snapshot(
            state,
            monitor_id,
            source,
            expected_source.as_ref(),
            playlist_snapshot.as_ref(),
        )?;
        Ok(())
    };
    // Post-persist finish: capture the transition and mark the host
    // source. Re-gates the updater shutdown so a long startup between
    // `persist_check` and here (the Application spawn) cannot install
    // a runtime once a shutdown/update install has begun.
    let activate_finish = || -> Result<(), String> {
        crate::commands::updater::ensure_not_updater_shutdown()?;
        let (transition, secs) = transition_for(state, source);
        if let Ok(mut slot) = activate_captured.lock() {
            *slot = Some(transition);
        }
        host.set_source(
            monitor_id,
            source.clone(),
            Some(wallpaper_id.to_string()),
            adjustments.compositor_uniforms(transition),
        );
        host.set_transition_secs(monitor_id, secs);
        Ok(())
    };
    let activate = || -> Result<(), String> {
        persist_check()?;
        activate_finish()
    };
    // Scene/Application activate only after their fallible startup steps succeed (below),
    // so a failure never leaves the monitor marked as showing a wallpaper that is not running.
    // Web/Video activate inside their `show` callback, once the window exists.
    let result = match kind {
        Ok(WallpaperRuntimeKind::Scene) => {
            let scene_file = if project_file.is_empty() {
                "scene.json".to_string()
            } else {
                project_file
            };
            let roots = vec![install_dir.to_path_buf(), core_assets_dir.clone()];
            let content_revision =
                tokio::task::spawn_blocking(move || crate::host::scene_content_revision(&roots))
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.to_string())?;
            activate()?;
            host.set_runtime(
                monitor_id,
                ActiveRuntime::Scene(SceneDescriptor {
                    install_dir: install_dir.to_path_buf(),
                    core_assets_dir,
                    scene_file,
                    content_revision,
                    user_properties_json: Value::Object(props).to_string(),
                }),
                adjustments,
                audio_reactive,
            );
            if !host.live_renderer_attached() {
                tracing::warn!(
                    "scene wallpaper '{}' selected but no desktop renderer is attached",
                    item.title
                );
            }
            Ok(())
        }
        Ok(k @ (WallpaperRuntimeKind::Web | WallpaperRuntimeKind::Video)) => {
            let (webview_kind, url, on_load) = if k == WallpaperRuntimeKind::Web {
                (
                    WebviewKind::Web,
                    truongpaper_renderer::web_wallpaper_url(&project_file),
                    // Volume is owned by the webview bridge (sound owner x display volume);
                    // the page starts silent.
                    web_properties_js(&props)?,
                )
            } else {
                // Starts muted; the webview bridge sets the real sound once the page loaded.
                let silent = UniversalAdjustments {
                    muted: true,
                    ..adjustments
                };
                let adj_json = serde_json::to_string(&silent).map_err(|e| e.to_string())?;
                (
                    WebviewKind::Video,
                    truongpaper_renderer::video_host_url(&project_file),
                    truongpaper_renderer::video_adjustments_js(&adj_json)?,
                )
            };
            let url = url.ok_or_else(|| {
                format!("'{}' has no valid entry file in project.json", item.title)
            })?;
            let mut on_load_scripts = vec![on_load];
            if k == WallpaperRuntimeKind::Web {
                // Directory enumeration is blocking file I/O (capped at
                // `MAX_DIRECTORY_PROPERTY_FILES` per folder): run it on a
                // blocking worker, never the async runtime.
                let (files_item, files_dir, files_props) =
                    (item.clone(), install_dir.to_path_buf(), props.clone());
                let files_js = tokio::task::spawn_blocking(move || {
                    directory_files_js(&files_item, &files_dir, &files_props)
                })
                .await
                .ok()
                .flatten();
                if let Some(files_js) = files_js {
                    on_load_scripts.insert(0, files_js);
                }
            }
            let preview_path = PathBuf::from(&item.preview_path);
            let preview_path = (cfg!(target_os = "macos")
                && preview_path.is_file()
                && crate::commands::library::is_strictly_within(&preview_path, install_dir))
            .then_some(preview_path);
            let vfs = Arc::new(vfs);
            wallpaper_webview::show(
                app,
                host,
                Arc::clone(&vfs),
                WebviewSpec {
                    monitor_id: monitor_id.to_string(),
                    kind: webview_kind,
                    wallpaper_id: wallpaper_id.to_string(),
                    url,
                    audio_reactive,
                    on_load_scripts,
                },
                |label| {
                    activate()?;
                    host.set_active_vfs(wallpaper_id, vfs);
                    host.set_runtime(
                        monitor_id,
                        ActiveRuntime::Webview {
                            kind: webview_kind,
                            label,
                            preview_path,
                        },
                        adjustments,
                        audio_reactive,
                    );
                    Ok(())
                },
            )
            .await
        }
        #[cfg(target_os = "windows")]
        Ok(WallpaperRuntimeKind::Application) => {
            let exe = application_exe_path(install_dir, &project_file)?;
            let mut rect = live_monitors(app)
                .iter()
                .find(|m| m.id == monitor_id)
                .map(crate::host::application_rect)
                .ok_or_else(|| format!("Monitor '{monitor_id}' is not connected"))?;
            // Re-verify the content fingerprint inside the spawning task, immediately before
            // launch: the executable could have been replaced (same size/mtime included)
            // since the trust check in `show_library_wallpaper`.
            let trusted = stored_application_fingerprint(state, wallpaper_id)
                .ok_or_else(|| format!("Application wallpaper '{}' is not trusted", item.title))?;
            crate::commands::updater::ensure_not_updater_shutdown()?;
            // Verify first, spawn later: the compare-at-persist check
            // (`persist_check` below) must succeed before any process
            // is launched — spawning first ran a superseded/deleted
            // candidate's executable (however briefly) before the
            // persist recheck could bail. The spawn itself is deferred
            // to a second, final content-bound pass after that
            // post-check, so the launch-failure invariant still holds
            // at the host level: `activate_finish`/`set_runtime` below
            // run only once a process exists.
            let spawn_exe = exe.clone();
            let spawn_root = install_dir.to_path_buf();
            let trusted_verify = trusted.clone();
            tokio::task::spawn_blocking(move || -> Result<(), String> {
                let trusted = trusted_verify;
                // Hash from one open handle, compare against the trusted fingerprint, then
                // re-stat the path against that handle's identity (size/mtime, dev+inode on
                // Unix, volume+file index on Windows) immediately before spawning the same
                // path. The OS spawn API takes a path rather than the handle, so a residual
                // stat-to-exec symlink swap
                // remains theoretically possible; it is no longer a whole-hash-duration
                // window (see `hash_open_exe`).
                // Spawn path: never the memo — always re-hash exe +
                // companions from content (install-root walk included),
                // so no metadata-keyed cache hit can authorize a launch.
                let (current, identity) =
                    hash_open_exe_inner(&spawn_exe, Some(&spawn_root), false)?;
                if current != trusted {
                    return Err(
                        "Application wallpaper executable changed since it was trusted".to_string(),
                    );
                }
                if file_identity_for_path(&spawn_exe)? != identity {
                    return Err(
                        "Application wallpaper executable changed since it was trusted".to_string(),
                    );
                }
                // Last-moment spawn gate: the hash above runs for as long as the
                // executable takes to read, plenty of time for the updater shutdown
                // to begin after the arm-level check.
                if crate::commands::updater::updater_shutdown_requested() {
                    return Err(
                        "TruongPaper is shutting down to install an update; please try again after it restarts"
                            .to_string(),
                    );
                }
                // Windows content-bound spawn recheck (this arm is
                // Windows-only): the identity recheck above is metadata-only
                // there (len + mtime + volume/file index, no ctime), so
                // re-hash exe + companions from content one final time —
                // never the memo — and compare against the trusted
                // fingerprint immediately before spawning. The remaining
                // window is the spawn call itself.
                let (final_current, final_identity) =
                    hash_open_exe_inner(&spawn_exe, Some(&spawn_root), false)?;
                if final_current != trusted {
                    return Err(
                        "Application wallpaper executable changed since it was trusted".to_string(),
                    );
                }
                // The final hash is another long read of the *canonical*
                // target it opened at pass start: a symlink retarget during
                // it leaves `final_current == trusted` for the hashed file
                // while `spawn(spawn_exe)` below would launch the new target.
                // Re-canonicalize the lexical spawn path now and require it
                // to still resolve to the hashed file's identity (the first
                // pass rechecked this; the final pass must too, immediately
                // before spawning).
                let respawn_identity = {
                    let canon = spawn_exe.canonicalize().map_err(|e| e.to_string())?;
                    file_identity_for_path(&canon)?
                };
                if respawn_identity != final_identity {
                    return Err(
                        "Application wallpaper executable changed since it was trusted".to_string(),
                    );
                }
                // The final hash above is a second long read: recheck
                // shutdown immediately before the spawn, not only before
                // it — a shutdown opening during the hash must not spawn
                // even briefly (the resumed activate gate would kill it,
                // but only after it had already run).
                if crate::commands::updater::updater_shutdown_requested() {
                    return Err(
                        "TruongPaper is shutting down to install an update; please try again after it restarts"
                            .to_string(),
                    );
                }
                // Verified — but NOT spawned yet (see above): the
                // compare-at-persist post-check runs next, and only
                // its success releases the actual spawn below.
                Ok(())
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("Could not start '{}': {e}", item.title))?;
            // Rollback target for every failure AFTER this persist
            // succeeds: the expected predecessor the compare-at-
            // persist just verified, else the DB source this persist
            // is about to overwrite. Without it, a deferred-spawn or
            // teardown failure below left the new source persisted
            // over a wallpaper that never ran (restart then tried to
            // restore a dead Application source).
            // Captured together with the source, in one DB-lock hold:
            // the installed persist below clears `current_photo_id`
            // (non-PhotoApi source), so the rollback must restore the
            // predecessor's photo assignment from this snapshot, not
            // just its source.
            let (rollback_source, rollback_photo_id) = {
                use rusqlite::OptionalExtension as _;
                let conn = state.db.lock();
                let db_source = db::monitor_sources(&conn)
                    .ok()
                    .and_then(|sources| sources.get(monitor_id).cloned())
                    .unwrap_or_default();
                let photo_id: Option<String> = conn
                    .query_row(
                        "SELECT current_photo_id FROM monitor_assignments WHERE monitor_id = ?1",
                        rusqlite::params![monitor_id],
                        |r| r.get::<_, Option<String>>(0),
                    )
                    .optional()
                    .ok()
                    .flatten();
                (expected_source.clone().unwrap_or(db_source), photo_id)
            };
            let rollback_persist = |state: &AppState| {
                rollback_persisted_monitor_source(
                    state,
                    monitor_id,
                    source,
                    &rollback_source,
                    rollback_photo_id.as_deref(),
                );
            };
            // Compare-at-persist succeeds BEFORE the process exists:
            // a candidate superseded (or whose backing row was
            // deleted) during the long verification above bails here
            // with nothing spawned.
            persist_check()?;
            // Deferred spawn: one final content-bound pass (identity +
            // fingerprint + shutdown) immediately before launching, so
            // an executable swapped during the persist check above is
            // caught before it can run.
            let spawn_exe = exe.clone();
            let spawn_root = install_dir.to_path_buf();
            let process = tokio::task::spawn_blocking(move || {
                let (current, identity) =
                    hash_open_exe_inner(&spawn_exe, Some(&spawn_root), false)?;
                if current != trusted {
                    return Err(
                        "Application wallpaper executable changed since it was trusted".to_string(),
                    );
                }
                if file_identity_for_path(&spawn_exe)? != identity {
                    return Err(
                        "Application wallpaper executable changed since it was trusted".to_string(),
                    );
                }
                let respawn_identity = {
                    let canon = spawn_exe.canonicalize().map_err(|e| e.to_string())?;
                    file_identity_for_path(&canon)?
                };
                if respawn_identity != identity {
                    return Err(
                        "Application wallpaper executable changed since it was trusted".to_string(),
                    );
                }
                if crate::commands::updater::updater_shutdown_requested() {
                    return Err(
                        "TruongPaper is shutting down to install an update; please try again after it restarts"
                            .to_string(),
                    );
                }
                truongpaper_platform::application::ApplicationWallpaperProcess::spawn(
                    &spawn_exe, rect,
                )
                .map_err(|e| e.to_string())
            })
            .await;
            // Deferred-spawn failure AFTER the persist above: roll
            // the persisted source back before surfacing (see
            // `rollback_source`).
            let mut process = match process {
                Ok(Ok(process)) => process,
                Ok(Err(e)) => {
                    rollback_persist(state);
                    return Err(format!("Could not start '{}': {e}", item.title));
                }
                Err(e) => {
                    rollback_persist(state);
                    return Err(e.to_string());
                }
            };
            // The rect and the monitor's presence were captured before the (potentially
            // long) hash above: recheck both now — after the hash, before activating —
            // and kill the just-spawned process instead of activating a wallpaper sized
            // for a display that moved, resized or disconnected meanwhile.
            let still_current = live_monitors(app)
                .iter()
                .find(|m| m.id == monitor_id)
                .map(crate::host::application_rect)
                == Some(rect);
            if !still_current {
                process.stop();
                rollback_persist(state);
                return Err(format!(
                    "Monitor '{monitor_id}' changed while '{title}' was being checked; not starting it",
                    title = item.title
                ));
            }
            // The compare-at-persist already succeeded above (before
            // the spawn); only the post-persist finish remains. A
            // failure here drops `process`, whose `Drop` stops it —
            // and rolls the persisted source back.
            if let Err(err) = activate_finish() {
                rollback_persist(state);
                return Err(err);
            }
            // Final rect recheck after `activate` (its DB/seeding work is another
            // window for the display to move/resize/disconnect after the pre-activate
            // recheck above): correct the just-spawned process to the current rect,
            // or tear it down instead of activating a stale-sized wallpaper.
            let rect_now = live_monitors(app)
                .iter()
                .find(|m| m.id == monitor_id)
                .map(crate::host::application_rect);
            match rect_now {
                None => {
                    process.stop();
                    host.set_runtime(monitor_id, ActiveRuntime::None, adjustments, false);
                    rollback_persist(state);
                    return Err(format!(
                        "Monitor '{monitor_id}' changed while '{title}' was being checked; not starting it",
                        title = item.title
                    ));
                }
                Some(new_rect) if new_rect != rect => {
                    process.reattach(Some(new_rect));
                    rect = new_rect;
                }
                Some(_) => {}
            }
            host.set_runtime(
                monitor_id,
                ActiveRuntime::Application { exe_path: exe },
                adjustments,
                false,
            );
            host.set_application_process(monitor_id, process);
            // And once more after `set_runtime`/store: a topology change landing in
            // that gap is corrected via the host's reattach pass, while a disconnect
            // tears the runtime down (the `set_runtime(None)` stops the stored
            // process) instead of leaving an Application runtime for a gone display.
            let final_live = live_monitors(app);
            match final_live
                .iter()
                .find(|m| m.id == monitor_id)
                .map(crate::host::application_rect)
            {
                None => {
                    host.set_runtime(monitor_id, ActiveRuntime::None, adjustments, false);
                    rollback_persist(state);
                    return Err(format!(
                        "Monitor '{monitor_id}' changed while '{title}' was being checked; not starting it",
                        title = item.title
                    ));
                }
                Some(new_rect) if new_rect != rect => {
                    host.reattach_applications(&final_live);
                }
                Some(_) => {}
            }
            Ok(())
        }
        #[cfg(not(target_os = "windows"))]
        Ok(WallpaperRuntimeKind::Application) => Err(format!(
            "'{}' is a Windows-only Application wallpaper",
            item.title
        )),
        Err(err) => {
            tracing::warn!("{}: {err}; nothing is rendered", item.title);
            activate()?;
            host.set_runtime(monitor_id, ActiveRuntime::None, adjustments, false);
            Ok(())
        }
    };
    result?;
    Ok(captured_transition
        .lock()
        .ok()
        .and_then(|slot| *slot)
        .unwrap_or_else(|| transition_for(state, source).0))
}

/// Mounts a library wallpaper as the active `wpe://` VFS, persists `source` for the monitor,
/// starts its live runtime and emits `wallpaper://changed`.
#[allow(dead_code)] // kept wrapper; the _expected form carries the persist points
pub(crate) async fn show_library_wallpaper(
    app: &AppHandle,
    state: &AppState,
    monitor_id: &str,
    wallpaper_id: &str,
    source: WallpaperSource,
) -> Result<(), String> {
    show_library_wallpaper_expected(app, state, monitor_id, wallpaper_id, source, None).await
}

/// [`show_library_wallpaper`] with a compare-at-persist expected source
/// (see [`persist_monitor_source_checked_expected`]): the activation
/// persist aborts if the DB source moved since the candidate was read.
pub(crate) async fn show_library_wallpaper_expected(
    app: &AppHandle,
    state: &AppState,
    monitor_id: &str,
    wallpaper_id: &str,
    source: WallpaperSource,
    expected_source: Option<WallpaperSource>,
) -> Result<(), String> {
    show_library_wallpaper_expected_snapshot(
        app,
        state,
        monitor_id,
        wallpaper_id,
        source,
        expected_source,
        None,
    )
    .await
}

/// [`show_library_wallpaper_expected`] with a playlist edit snapshot:
/// the activation persist inside `start_wallpaper_runtime` re-verifies
/// the snapshot, so a playlist edit landing during this show's
/// Workshop awaits (trust hashing, runtime startup) aborts the apply
/// instead of persisting/showing the stale choice.
pub(crate) async fn show_library_wallpaper_expected_snapshot(
    app: &AppHandle,
    state: &AppState,
    monitor_id: &str,
    wallpaper_id: &str,
    source: WallpaperSource,
    expected_source: Option<WallpaperSource>,
    playlist_snapshot: Option<PlaylistApplySnapshot>,
) -> Result<(), String> {
    // Counted as an in-flight non-photo apply from entry: a WebView window built by
    // this span is not in the hosts' `WINDOWS` registry until `activate` runs inside
    // its show callback, so the updater drain must count the whole build span (the
    // guard the `activate` closure itself cannot hold across `set_runtime`).
    let _apply_guard = crate::commands::updater::ApplyGuard::new();
    // Registered before the row/`project.json` snapshot below, so property/adjustment
    // writes serialize against this in-flight apply (see `lock_wallpaper_write_targets`).
    let _pending = PendingApplyGuard::register(monitor_id, wallpaper_id);
    let row = {
        let conn = state.db.lock();
        db::get_wallpaper(&conn, wallpaper_id)?
    }
    .ok_or_else(|| format!("Wallpaper '{wallpaper_id}' is not in the library"))?;
    if !is_wallpaper_type_supported_on_this_os(&row.wallpaper_type) {
        return Err(format!(
            "'{}' is a Windows-only Application wallpaper",
            row.title
        ));
    }
    let kind = crate::host::runtime_kind_for(&row.wallpaper_type);
    let (default_fit, _) = settings_modes(state);
    let core_root = state.core_assets_root();
    let core_fallback = core_root.join("assets");
    let install_dir = PathBuf::from(&row.install_dir);
    let mount_dir = install_dir.clone();
    let (item, vfs, core_dir, core_assets_ready) = tokio::task::spawn_blocking(move || {
        let item = row.to_item(default_fit);
        // The app-data core-assets fallback is trusted only when the
        // bootstrap actually completed (`core_assets_bootstrapped`):
        // mounting an interrupted bootstrap's partial tree as if it
        // were the core assets silently shapes the scene, and nobody
        // retried the bootstrap. A local WE install is complete by
        // construction (`find_local_we_core_assets_dir` applies the
        // same completeness gate). When neither is ready the fallback
        // path is still handed to the VFS (its lookups miss cleanly,
        // and wallpapers that need no core assets still show), but
        // the bootstrap is triggered best-effort below so the next
        // apply finds a complete tree.
        let local_core_dir = truongpaper_steam::find_local_we_core_assets_dir();
        let fallback_ready =
            local_core_dir.is_none() && truongpaper_steam::core_assets_bootstrapped(&core_root);
        let core_assets_ready = local_core_dir.is_some() || fallback_ready;
        let core_dir = local_core_dir.unwrap_or(core_fallback);
        let vfs = WeVirtualFileSystem::mount(mount_dir, core_dir.clone());
        (item, vfs, core_dir, core_assets_ready)
    })
    .await
    .map_err(|e| e.to_string())?;
    if !core_assets_ready {
        tracing::warn!(
            "core assets are not bootstrapped yet; triggering the bootstrap \
             in the background (the wallpaper may miss core-asset files until it finishes)"
        );
        crate::commands::steam::trigger_core_assets_bootstrap_best_effort(state);
    }
    let item = item.ok_or_else(|| {
        format!("Wallpaper '{wallpaper_id}' has no readable project.json; re-sync the library")
    })?;
    // One `project.json` snapshot (`item`, read above) drives both the trust check here and
    // the spawn in `start_wallpaper_runtime`: deriving the executable from a second, live
    // re-read would let the checked file differ from the spawned one.
    let application_exe = if kind == Ok(WallpaperRuntimeKind::Application) {
        let file = item
            .project_json
            .get("file")
            .and_then(Value::as_str)
            .unwrap_or_default();
        Some(application_exe_path(&install_dir, file)?)
    } else {
        None
    };
    // Consent is enforced here, at the one choke point every path (direct apply, playlist,
    // scheduler, backup import, startup restore) passes through before spawning a program.
    if let Some(exe) = &application_exe {
        // Hashing runs on a blocking worker, not the async runtime.
        let db = Arc::clone(&state.db);
        let exe = exe.clone();
        let wallpaper_id_owned = wallpaper_id.to_string();
        let install_root = install_dir.to_path_buf();
        let trusted = tokio::task::spawn_blocking(move || {
            application_trust_current_for_exe_for_db(&db, &wallpaper_id_owned, &exe, &install_root)
        })
        .await
        .map_err(|e| e.to_string())?;
        if !trusted {
            return Err(format!(
                "Application wallpaper '{}' has not been trusted to run its program yet",
                item.title
            ));
        }
    }

    let transition_used = start_wallpaper_runtime(
        app,
        state,
        monitor_id,
        wallpaper_id,
        &source,
        kind,
        &item,
        &install_dir,
        core_dir,
        vfs,
        expected_source,
        playlist_snapshot,
    )
    .await?;
    crate::accent::wallpaper_applied(app, monitor_id, &item);
    let _ = app.emit(
        EVENT_WALLPAPER_CHANGED,
        WallpaperChangedPayload {
            monitor_id,
            source: &source,
            current_item: Some(&item),
            // The transition captured at activation — exactly what the host
            // was installed with (a playlist's own effect when it has one),
            // never recomputed after the start.
            transition_used: transition_used.as_str(),
        },
    );
    Ok(())
}

/// The `__truongpaper_files_by_prop` rebuild script for a property change touching a
/// `directory`-typed property, or `None` when no changed key is directory-typed (or
/// the wallpaper/row can no longer be read — the dispatch forward still happens).
/// The rebuild itself is [`directory_files_js`] over the effective properties, so
/// every directory prop's snapshot is refreshed together; when it comes back empty
/// (folder cleared / no files) the snapshot is reset to `{}` explicitly.
async fn directory_property_files_js(
    state: &AppState,
    wallpaper_id: &str,
    changed: &Map<String, Value>,
) -> Option<String> {
    let row = {
        let conn = state.db.lock();
        db::get_wallpaper(&conn, wallpaper_id).ok().flatten()?
    };
    let (default_fit, _) = settings_modes(state);
    let item = row.to_item(default_fit)?;
    let general_props = item
        .project_json
        .pointer("/general/properties")?
        .as_object()?;
    let touches_directory = changed.keys().any(|key| {
        general_props
            .get(key)
            .and_then(|prop| prop.get("type"))
            .and_then(Value::as_str)
            == Some("directory")
    });
    if !touches_directory {
        return None;
    }
    let mut effective = effective_user_properties(&item.project_json, &row.user_properties());
    for (key, value) in changed {
        effective.insert(key.clone(), value.clone());
    }
    // The enumeration itself is blocking I/O: offload it (the caller is
    // async; see `forward_properties`).
    let install_dir = PathBuf::from(&row.install_dir);
    let files_js =
        tokio::task::spawn_blocking(move || directory_files_js(&item, &install_dir, &effective))
            .await
            .ok()
            .flatten();
    Some(files_js.unwrap_or_else(|| "window.__truongpaper_files_by_prop = {};".to_string()))
}

/// Forwards changed user properties (`{ key: value }`) to the live Web pages and scenes of
/// `wallpaper_id`.
pub(crate) async fn forward_properties(
    state: &AppState,
    wallpaper_id: &str,
    changed: &Map<String, Value>,
) {
    if changed.is_empty() {
        return;
    }
    let showing = state.host.monitors_showing(wallpaper_id);
    if showing.iter().any(|(_, rt)| {
        matches!(
            rt.active,
            ActiveRuntime::Webview {
                kind: WebviewKind::Web,
                ..
            }
        )
    }) {
        // A directory-typed property change must also rebuild
        // `window.__truongpaper_files_by_prop` (evaluated at property-update time,
        // before the dispatch below, mirroring load order): the page's
        // `wallpaperRequestRandomFileForProperty` serves from that snapshot, so a
        // folder change would otherwise keep answering with the old folder's files
        // until reload. Rebuilt over all directory props from the effective values
        // (stored user props overlaid with `changed`); an empty result resets the
        // snapshot instead of leaving the previous folder's files behind.
        if let Some(files_js) = directory_property_files_js(state, wallpaper_id, changed).await {
            wallpaper_webview::eval_for_wallpaper(wallpaper_id, WebviewKind::Web, &files_js);
        }
        match web_properties_js(changed) {
            Ok(js) => wallpaper_webview::eval_for_wallpaper(wallpaper_id, WebviewKind::Web, &js),
            Err(err) => tracing::warn!("property update for {wallpaper_id}: {err}"),
        }
    }
    if showing.iter().any(|(_, rt)| rt.active.is_scene()) {
        let changed_json = Value::Object(changed.clone()).to_string();
        state.host.merge_scene_properties(wallpaper_id, changed);
        state.host.push_render_event(RenderEvent::SceneProperties {
            wallpaper_id: wallpaper_id.to_string(),
            changed_json,
        });
    }
}

/// Applies new adjustments to the renderer and the active pages of `wallpaper_id`.
pub(crate) fn forward_adjustments(
    state: &AppState,
    wallpaper_id: &str,
    adjustments: &UniversalAdjustments,
    transition: IpcTransitionType,
) {
    // Snapshot showing entries first: their per-entry transition (install
    // semantics, see `transition_for`) must survive this forward. The bulk
    // host update below writes ONE uniforms block (with the global
    // `transition` handed in) onto every entry showing this wallpaper —
    // including entries shown via a playlist carrying its own transition
    // type, whose `transition_secs` stays playlist-owned while the type
    // would silently switch to the global one mid-transition.
    let showing_before = state.host.monitors_showing(wallpaper_id);
    state.host.update_adjustments_for_wallpaper(
        wallpaper_id,
        *adjustments,
        adjustments.compositor_uniforms(transition),
    );
    // Restore each divergent entry's install-time transition mode (only
    // the uniforms' transition differs; adjustments already landed above).
    // Entries whose install semantics resolve to the global type —
    // non-playlist sources and playlists without their own transition —
    // already received exactly that from the bulk update. Generation +
    // wallpaper rechecked so a concurrent apply that replaced the runtime
    // meanwhile is never clobbered by the fixup.
    //
    // A span-shadowed secondary must never be fixed up with a plain
    // routed `set_source(secondary, ...)`: `set_source` routes that write
    // to the span source (the drawn entry), overwriting the drawn entry's
    // source/uniforms with the secondary's shadow transition. There is no
    // exact-target-entry uniforms writer on the host, so shadowed entries
    // go first and their routed source is restored immediately after
    // (synchronously, before this call returns): the routed write records
    // the secondary's exact fields in the host's clobber stash (its own
    // `transition_secs` is refreshed into that stash explicitly, since a
    // routed `set_source` alone would snapshot the *source's* length), and the
    // restoring direct `set_source` on the drawn source materializes
    // those fields onto the secondary entry while leaving the drawn
    // entry with its own source/uniforms — the final state writes only
    // the secondary's transition onto the secondary. A routed group is
    // only executed when every shadowed entry targeting that source
    // passed its generation/wallpaper recheck and the source entry was
    // snapshot beforehand, so the restore can never materialize a stale
    // stash entry onto a secondary this fixup did not write.
    let divergent: Vec<(String, crate::host::MonitorRuntime, IpcTransitionType)> = showing_before
        .iter()
        .filter_map(|(monitor_id, before)| {
            let (entry_transition, _) = transition_for(state, &before.source);
            (entry_transition != transition)
                .then(|| (monitor_id.clone(), before.clone(), entry_transition))
        })
        .collect();
    let mut shadowed: Vec<(String, crate::host::MonitorRuntime, IpcTransitionType)> = Vec::new();
    let mut drawn_fixups: Vec<(String, crate::host::MonitorRuntime, IpcTransitionType)> =
        Vec::new();
    for entry in divergent {
        if state.host.route_apply(&entry.0, true) != entry.0 {
            shadowed.push(entry);
        } else {
            drawn_fixups.push(entry);
        }
    }
    // Snapshot each distinct routed (drawn) source before any fixup write.
    struct RoutedSnapshot {
        id: String,
        runtime: Option<crate::host::MonitorRuntime>,
        in_showing: bool,
    }
    let mut routed_snapshots: Vec<RoutedSnapshot> = Vec::new();
    for (monitor_id, _, _) in &shadowed {
        let routed = state.host.route_apply(monitor_id, true);
        if routed_snapshots.iter().any(|snap| snap.id == routed) {
            continue;
        }
        let in_showing = showing_before.iter().any(|(id, _)| *id == routed);
        routed_snapshots.push(RoutedSnapshot {
            id: routed.clone(),
            runtime: state.host.monitor(&routed),
            in_showing,
        });
    }
    // Eligible shadow writes: generation + wallpaper still match the
    // pre-bulk snapshot for the secondary entry itself.
    struct ShadowWrite {
        monitor_id: String,
        routed: String,
        source: WallpaperSource,
        wallpaper_id: Option<String>,
        uniforms: truongpaper_renderer::CompositorUniforms,
        // Pre-bulk generation of the secondary entry, rechecked at
        // execution time (routing can move between the eligibility
        // scan and the writes below).
        generation: u64,
        // The secondary's own install-time transition length (its source's
        // playlist duration, or the global `None`): the routed `set_source`
        // stash snapshot would otherwise carry the *span source's*
        // `transition_secs`, and the restoring direct write below
        // materializes that snapshot onto the secondary — leaving an
        // unspanned secondary with the source's duration instead of its own.
        transition_secs: Option<f32>,
    }
    let mut shadow_writes: Vec<ShadowWrite> = Vec::new();
    for (monitor_id, before, entry_transition) in &shadowed {
        let routed = state.host.route_apply(monitor_id, true);
        let Some(now) = state.host.monitor(monitor_id) else {
            continue;
        };
        if now.wallpaper_id.as_deref() != Some(wallpaper_id) || now.generation != before.generation
        {
            continue;
        }
        shadow_writes.push(ShadowWrite {
            monitor_id: monitor_id.clone(),
            routed,
            generation: before.generation,
            source: now.source.clone(),
            wallpaper_id: now.wallpaper_id.clone(),
            uniforms: adjustments.compositor_uniforms(*entry_transition),
            transition_secs: transition_for(state, &now.source).1,
        });
    }
    // A routed group executes only when complete (every shadow targeting
    // that source is eligible) and restorable (its entry was snapshot).
    let mut executed_routed: Vec<String> = Vec::new();
    for snap in &routed_snapshots {
        if snap.runtime.is_none() {
            continue;
        }
        let group: Vec<&ShadowWrite> = shadow_writes
            .iter()
            .filter(|write| write.routed == snap.id)
            .collect();
        let complete = !group.is_empty()
            && shadowed
                .iter()
                .filter(|(monitor_id, _, _)| state.host.route_apply(monitor_id, true) == snap.id)
                .all(|(monitor_id, _, _)| {
                    group.iter().any(|write| &write.monitor_id == monitor_id)
                });
        if !complete {
            continue;
        }
        // Execution-time routing recheck: the eligibility scan above
        // (and the completeness check, which re-reads `route_apply`
        // per shadowed entry) is not atomic with these writes — a
        // secondary whose routing moved (span source changed, or it
        // gained a pinned runtime) since its write was queued must
        // abort the WHOLE group before any write lands, so the
        // all-or-nothing restore below never materializes a stale
        // stash onto a rerouted entry. Generation/wallpaper are
        // rechecked against the pre-bulk snapshot for the same reason.
        let still_routed = group.iter().all(|write| {
            state.host.route_apply(&write.monitor_id, true) == snap.id
                && state.host.monitor(&write.monitor_id).is_some_and(|now| {
                    now.generation == write.generation
                        && now.wallpaper_id.as_deref() == Some(wallpaper_id)
                })
        });
        if !still_routed {
            continue;
        }
        // Two passes: every routed `set_source` first, then every
        // `set_transition_secs`. Interleaving them let a later write's
        // routed `set_source` snapshot the routed entry's
        // `transition_secs` (the previous secondary's length, just set)
        // into its stash `written`, and a later write's standing refresh
        // could overwrite an earlier entry's stashed length — so the
        // restore below materialized a `written` snapshot captured
        // *before* that secondary's own seconds were (last) refreshed.
        // With all `set_source` writes landed first, this second pass
        // refreshes each secondary's stash `written` AFTER its seconds
        // are set (standing entry refresh, or the target's own
        // `written.transition_secs` when not standing), and no later
        // routed write in the group snapshots over it before the restore
        // materializes each entry onto its own secondary.
        for write in &group {
            state.host.set_source(
                &write.monitor_id,
                write.source.clone(),
                write.wallpaper_id.clone(),
                write.uniforms,
            );
        }
        for write in &group {
            // Refresh this secondary's stash entry with its *own*
            // transition length before the restore below materializes the
            // stash onto it (see `ShadowWrite::transition_secs`): routed
            // `set_transition_secs` lands on the span source entry now and
            // updates the stash `written` snapshot, so the materialized
            // secondary carries its own duration/global instead of the
            // source's (or a sibling secondary's).
            state
                .host
                .set_transition_secs(&write.monitor_id, write.transition_secs);
        }
        executed_routed.push(snap.id.clone());
    }
    // Restore each executed routed source with its own fields — its own
    // transition uniforms when it was part of the bulk update, its exact
    // pre-fixup uniforms otherwise. The direct write also materializes
    // each executed secondary's stashed fields onto its own entry.
    let mut restored: Vec<String> = Vec::new();
    for snap in &routed_snapshots {
        if !executed_routed.contains(&snap.id) {
            continue;
        }
        let Some(rt) = &snap.runtime else {
            continue;
        };
        let Some(now) = state.host.monitor(&snap.id) else {
            continue;
        };
        // Generation *and* pending wallpaper id, like the shadow/drawn
        // restore below: a concurrent apply's `set_source` can land with
        // the same generation (overwritten in place) while changing the
        // pending wallpaper, and restoring the snapshot runtime over it
        // would clobber that newer apply.
        if now.generation != rt.generation || now.wallpaper_id != rt.wallpaper_id {
            continue;
        }
        // Routing recheck: the direct restore below is only a
        // direct write while `snap.id` still routes to itself. If the
        // span source moved (or this entry gained a pinned runtime)
        // since the snapshot, `set_source(&snap.id, …)` would route
        // onto a DIFFERENT drawn entry and overwrite it with this
        // snapshot — skip the restore instead (the bulk update's
        // transition on the secondaries is the lesser evil).
        if state.host.route_apply(&snap.id, true) != snap.id {
            continue;
        }
        let uniforms = if snap.in_showing {
            adjustments.compositor_uniforms(transition_for(state, &rt.source).0)
        } else {
            rt.uniforms
        };
        state.host.set_source(
            &snap.id,
            rt.source.clone(),
            rt.wallpaper_id.clone(),
            uniforms,
        );
        // The routed secondary writes above overwrote this entry's
        // `transition_secs` with the last secondary's (their stash refresh
        // lands here); the direct `set_source` does not touch that field,
        // so put the source's own length back.
        state.host.set_transition_secs(&snap.id, rt.transition_secs);
        restored.push(snap.id.clone());
    }
    for (monitor_id, before, entry_transition) in &drawn_fixups {
        if restored.contains(monitor_id) {
            continue;
        }
        let Some(now) = state.host.monitor(monitor_id) else {
            continue;
        };
        if now.wallpaper_id.as_deref() != Some(wallpaper_id) || now.generation != before.generation
        {
            continue;
        }
        // Routing recheck: this entry was classified drawn at scan
        // time, but a span publish since then can make it shadowed —
        // a plain `set_source` would then route onto the span source
        // and overwrite the drawn entry with this secondary's fields.
        if state.host.route_apply(monitor_id, true) != *monitor_id {
            continue;
        }
        state.host.set_source(
            monitor_id,
            now.source.clone(),
            now.wallpaper_id.clone(),
            adjustments.compositor_uniforms(*entry_transition),
        );
    }
    // Web / Video sound (volume, mute, playback speed) is pushed by the webview bridge from the
    // host state updated above, so the sound owner and display volume rules always apply.
}

/// Updates the source assignment and fit mode for the photo about to be shown.
/// Returns the installed source and the transition actually installed with it
/// (`transition_for(source)`: a playlist's own transition when the persisted
/// source is a playlist, else the global setting) so callers' `wallpaper://changed`
/// payloads report the transition that was installed, not an entry-time global
/// snapshot taken before the source was known.
pub(crate) fn set_photo_host_source(
    state: &AppState,
    monitor_id: &str,
) -> Result<(WallpaperSource, IpcTransitionType), String> {
    // Creation-time seeding: the `set_source` below may be the first touch of this
    // entry (runtime-first reconnect), and the host would create it with defaults.
    seed_persisted_pause_volume(state, monitor_id);
    let (default_fit, _) = settings_modes(state);
    let source = {
        let conn = state.db.lock();
        db::monitor_sources(&conn)?
            .remove(monitor_id)
            .unwrap_or_default()
    };
    let (transition, secs) = transition_for(state, &source);
    let uniforms = UniversalAdjustments {
        fit_mode: default_fit,
        ..Default::default()
    }
    .compositor_uniforms(transition);
    state
        .host
        .set_source(monitor_id, source.clone(), None, uniforms);
    state.host.set_transition_secs(monitor_id, secs);
    Ok((source, transition))
}

/// Shows the monitor's current photo, or draws one from the queue. `draw_new` always draws the
/// next photo (playlist `photo_api_draw` items and scheduled rotations).
pub(crate) async fn show_photo(
    app: &AppHandle,
    state: &AppState,
    photo: &PhotoServiceState,
    monitor_id: &str,
    draw_new: bool,
) -> Result<(), String> {
    // Updater install window: gate at entry and again at the spawn points below (a
    // decode/rotation await can straddle the shutdown), register as a photo apply in
    // flight so the updater drain waits for us, and bump the host epoch so the drain's
    // quiet-window observes this apply even before anything is installed.
    crate::commands::updater::ensure_not_updater_shutdown()?;
    let _photo_guard = crate::commands::photo::PhotoApplyGuard::new();
    state.host.wake();
    let current = if draw_new {
        None
    } else {
        let conn = state.db.lock();
        truongpaper_core::current_photo_by_monitor(&conn, &state.app_data_dir)
            .map_err(|e| e.to_string())?
            .remove(monitor_id)
            .flatten()
    };
    let match_orientation = state.settings.lock().skip_mismatched_orientation;
    // Last resort when nothing else can be drawn: a photo in the other orientation beats an
    // empty display.
    let current_any = current.clone();
    // Existence is part of the resume filter, not just orientation: a
    // missing assigned file would install `Photo{Some(missing)}`, decode
    // to `None`, emit `current` as `Ok`, and the `Photo{None}` recovery
    // (draw a new photo) would never fire — the display stays blank.
    // Treating it as no current photo takes the draw path below instead.
    let mut current = current.filter(|item| {
        PathBuf::from(&item.file_path).is_file()
            && (!match_orientation
                || crate::commands::photo::photo_matches_display(app, monitor_id, item))
    });
    // Undecodable assigned photo: existence alone is not enough — a
    // corrupt/truncated file decodes to `None` and would install
    // `Photo{Some(path)}` with nothing drawn, and the `Photo{None}`
    // recovery (draw a new photo) never fires for it. Decode once here
    // (skipped when the photo is already on screen, whose in-memory
    // image needs no decode) and treat a failed decode like a missing
    // file at resume, taking the draw-new path below. A `None` decode
    // with no live renderer attached is NOT a failure (`decode_for_desktop`
    // returns `None` without one and the render thread decodes the path
    // itself), so only a renderer-attached `None` counts as undecodable.
    // The successful decode is reused by the resume branch below instead
    // of paying for a second one.
    let mut resume_predecoded = None;
    let mut resume_prechecked = false;
    let mut resume_undecodable = false;
    if let Some(item) = &current {
        let path = PathBuf::from(&item.file_path);
        let routed = state.host.route_apply(monitor_id, true);
        let on_screen = state.host.monitor(&routed).is_some_and(|rt| {
            rt.active
                == ActiveRuntime::Photo {
                    path: Some(path.clone()),
                }
        });
        if !on_screen {
            let decoded = crate::commands::photo::decode_for_desktop(&state.host, &path).await;
            if decoded.is_none() && state.host.live_renderer_attached() {
                resume_undecodable = true;
            } else {
                resume_predecoded = decoded;
                resume_prechecked = true;
            }
        }
    }
    if resume_undecodable {
        tracing::warn!(
            "assigned photo for {monitor_id} cannot be decoded; drawing a new photo instead"
        );
        current = None;
    }
    match current {
        Some(item) => {
            let path = PathBuf::from(&item.file_path);
            // In span mode the photo is drawn from the routed span-source entry, so
            // "already on screen" must be checked there — the target's own entry
            // may carry a stale Photo runtime that is not what is drawn.
            let routed = state.host.route_apply(monitor_id, true);
            // Initial check only decides whether the decode can be skipped: the
            // decode await and `set_photo_host_source` below both give a
            // concurrent apply to the routed entry time to replace it, so the
            // install decision re-reads the routed entry *after* the source is
            // installed (see `on_screen_now`).
            let on_screen = state.host.monitor(&routed).is_some_and(|rt| {
                rt.active
                    == ActiveRuntime::Photo {
                        path: Some(path.clone()),
                    }
            });
            // Reuse the undecodable-check decode above when it ran (the
            // routed entry may have been replaced since, in which case
            // `on_screen` here is false and the pre-decode still names
            // this path); decode here only when the pre-check was
            // skipped because the photo was on screen *then*.
            let decoded = if on_screen {
                None
            } else if resume_prechecked {
                resume_predecoded.clone()
            } else {
                crate::commands::photo::decode_for_desktop(&state.host, &path).await
            };
            let (source, transition) = set_photo_host_source(state, monitor_id)?;
            crate::commands::photo::set_host_caption(app, state, &item);
            // Routed install under the span source's apply lock: in
            // span mode `set_photo` lands on the routed entry, but the
            // caller only holds THIS monitor's lock — a concurrent
            // apply to the span source could land between the
            // on-screen recheck and the install and be clobbered by
            // (or clobber) this resume. Take the routed entry's lock
            // (bounded wait, mirroring `rotate_photo_for_locked_monitor`:
            // an unbounded wait could deadlock against sorted-order
            // multi-monitor acquisition), recheck routing and the
            // on-screen state under it, and retry on the new routed
            // entry if routing moved while waiting.
            let mut routed_attempts = 0usize;
            loop {
                let routed_now = state.host.route_apply(monitor_id, true);
                let on_screen_now = state.host.monitor(&routed_now).is_some_and(|rt| {
                    rt.active
                        == ActiveRuntime::Photo {
                            path: Some(path.clone()),
                        }
                });
                if on_screen_now {
                    break;
                }
                let _routed_guard = if routed_now != monitor_id {
                    routed_attempts += 1;
                    if routed_attempts > 4 {
                        return Err(format!(
                            "photo routing for {monitor_id} kept changing; show skipped"
                        ));
                    }
                    match tokio::time::timeout(
                        std::time::Duration::from_secs(30),
                        lock_monitor_apply(&routed_now),
                    )
                    .await
                    {
                        Ok(guard) => {
                            if state.host.route_apply(monitor_id, true) != routed_now {
                                // Routing moved while waiting: drop this
                                // guard and lock the new routed entry.
                                continue;
                            }
                            Some(guard)
                        }
                        Err(_) => {
                            return Err(format!(
                                "display {routed_now} stayed busy; photo show for {monitor_id} skipped"
                            ));
                        }
                    }
                } else {
                    None
                };
                // Under the routed lock (or the caller's own lock when
                // routing lands here): recheck the drawn entry before
                // installing.
                let on_screen_locked = state.host.monitor(&routed_now).is_some_and(|rt| {
                    rt.active
                        == ActiveRuntime::Photo {
                            path: Some(path.clone()),
                        }
                });
                if on_screen_locked {
                    break;
                }
                crate::commands::updater::ensure_not_updater_shutdown()?;
                crate::accent::photo_shown(app, monitor_id, &path, decoded.as_deref());
                // `photo_shown` sampling is a window where routing can
                // move (a span toggle changes the drawn entry without
                // taking this apply lock): `set_photo` routes at call
                // time, so recheck routing — and the on-screen state —
                // under the routed lock immediately before installing,
                // and retry on the new routed entry if it moved.
                if state.host.route_apply(monitor_id, true) != routed_now {
                    routed_attempts += 1;
                    if routed_attempts > 4 {
                        return Err(format!(
                            "photo routing for {monitor_id} kept changing; show skipped"
                        ));
                    }
                    continue;
                }
                let on_screen_after_shown = state.host.monitor(&routed_now).is_some_and(|rt| {
                    rt.active
                        == ActiveRuntime::Photo {
                            path: Some(path.clone()),
                        }
                });
                if on_screen_after_shown {
                    break;
                }
                let decoded_keep = decoded.clone();
                let path_keep = path.clone();
                state
                    .host
                    .set_photo(monitor_id, path.clone(), decoded.clone());
                crate::accent::photo_installed(
                    app,
                    monitor_id,
                    &path_keep,
                    decoded_keep.as_deref(),
                );
                break;
            }
            let _ = app.emit(
                EVENT_WALLPAPER_CHANGED,
                WallpaperChangedPayload {
                    monitor_id,
                    source: &source,
                    current_item: Some(&item),
                    transition_used: transition.as_str(),
                },
            );
        }
        None => {
            // Capture the rollback source *before* the rotate attempt: a failed
            // rotate's `show_prepared`/`unshow_photo` calls
            // `set_photo_host_source`, which rewrites the host source fields
            // from the DB source committed for this show — recomputing the
            // previous runtime afterwards could read those installed fields and
            // persist them over the source that preceded this show. Selection:
            // a *pinned* runtime on the target itself (its own
            // Web/Video/Application — a per-display window/process that only
            // ever lives on the target entry) wins when the target has one; it
            // is this display's own previous wallpaper. Only when the target has
            // no pinned runtime does the routed entry matter — in span mode a
            // Scene drawn spanned lives on the span source's entry, and the
            // target entry's own runtime (often Photo/None) would miss it,
            // leaving the persisted PhotoApi source over the scene still on
            // screen.
            let previous_before_rotate = {
                let routed = state.host.route_apply(monitor_id, true);
                let target_pinned = state.host.monitor(monitor_id).filter(|rt| {
                    matches!(
                        rt.active,
                        ActiveRuntime::Webview { .. } | ActiveRuntime::Application { .. }
                    )
                });
                target_pinned
                    .or_else(|| {
                        state.host.monitor(&routed).filter(|rt| {
                            !matches!(rt.active, ActiveRuntime::None | ActiveRuntime::Photo { .. })
                        })
                    })
                    .or_else(|| {
                        state.host.monitor(monitor_id).filter(|rt| {
                            !matches!(rt.active, ActiveRuntime::None | ActiveRuntime::Photo { .. })
                        })
                    })
            };
            // The source is already persisted; an empty queue / offline API is not fatal here.
            if let Err(err) =
                rotate_photo_for_locked_monitor(app, photo, monitor_id, draw_new).await
            {
                tracing::warn!("no photo available for {monitor_id} yet: {err}");
                let mut fallback_restored = false;
                if let Some(item) = current_any.filter(|item| Path::new(&item.file_path).is_file())
                {
                    let path = PathBuf::from(&item.file_path);
                    // Same on-screen guard as the main branch above: the failed
                    // rotate left the current photo installed, and decoding +
                    // `set_photo`-ing it again would replay its transition on
                    // every failed restore. Check the routed entry before the
                    // decode (skip it when already on screen) and re-check
                    // after `set_photo_host_source` (a concurrent apply may
                    // have replaced it during the decode).
                    let routed = state.host.route_apply(monitor_id, true);
                    let on_screen = state.host.monitor(&routed).is_some_and(|rt| {
                        rt.active
                            == ActiveRuntime::Photo {
                                path: Some(path.clone()),
                            }
                    });
                    let decoded = if on_screen {
                        None
                    } else if resume_prechecked && PathBuf::from(&item.file_path) == path {
                        resume_predecoded.clone()
                    } else {
                        crate::commands::photo::decode_for_desktop(&state.host, &path).await
                    };
                    // Same undecodable rule as the resume pre-check above:
                    // a renderer-attached `None` decode is a corrupt file,
                    // not a photo to install blank — leave it unrestored
                    // and fall through to the previous-source rollback
                    // below instead of returning Ok over a blank display.
                    let undecodable =
                        !on_screen && decoded.is_none() && state.host.live_renderer_attached();
                    // Snapshot the routed host entry (source, wallpaper,
                    // uniforms, transition) and this photo's prior caption
                    // *before* `set_photo_host_source`/`set_host_caption`
                    // clobber them: on the undecodable path below nothing
                    // is drawn, so the previous runtime's fields must be
                    // restored (the DB rollback further down re-persists
                    // that previous source — the host entry has to match
                    // it again, not keep the failed photo's fields).
                    let host_entry_before = state
                        .host
                        .monitor(&state.host.route_apply(monitor_id, true));
                    let caption_before = state.host.photo_caption(&path);
                    let (source, transition) = set_photo_host_source(state, monitor_id)?;
                    crate::commands::photo::set_host_caption(app, state, &item);
                    let host_entry_installed = state
                        .host
                        .monitor(&state.host.route_apply(monitor_id, true));
                    // The caption the failed install wrote (if any),
                    // for the still-ours check on the rollback below.
                    // Keyed by the item's path, not `path` (moved into
                    // `set_photo` on the non-undecodable branch below).
                    let caption_installed = state.host.photo_caption(Path::new(&item.file_path));
                    let routed_now = state.host.route_apply(monitor_id, true);
                    let on_screen_now = state.host.monitor(&routed_now).is_some_and(|rt| {
                        rt.active
                            == ActiveRuntime::Photo {
                                path: Some(path.clone()),
                            }
                    });
                    // Set when the routed-install loop below gives up
                    // WITHOUT installing (lock timeout, exhausted
                    // routing retries): the fallback was not restored,
                    // so the changed/restored emit and the
                    // `fallback_restored` success below must not fire —
                    // the previous-source DB rollback further down runs
                    // and the rotate error surfaces instead. On-screen
                    // breaks and the successful install leave this
                    // false.
                    let mut fallback_install_skipped = false;
                    if !on_screen_now && !undecodable {
                        // Routed install under the span source's apply
                        // lock (mirroring the resume branch above): in
                        // span mode `set_photo` lands on the routed
                        // entry, but this caller only holds THIS
                        // monitor's lock — a concurrent apply to the
                        // span source could land between the on-screen
                        // recheck above and this install and be
                        // clobbered by (or clobber) the fallback
                        // restore. Take the routed entry's lock
                        // (bounded wait, retry on routing change),
                        // recheck routing + on-screen state under it,
                        // and only then install. A lock timeout or
                        // exhausted routing retries skips the install
                        // (the previous-source DB rollback below still
                        // runs) instead of installing unlocked.
                        let mut routed_attempts = 0usize;
                        loop {
                            let routed_locked = state.host.route_apply(monitor_id, true);
                            let on_screen_locked =
                                state.host.monitor(&routed_locked).is_some_and(|rt| {
                                    rt.active
                                        == ActiveRuntime::Photo {
                                            path: Some(path.clone()),
                                        }
                                });
                            if on_screen_locked {
                                break;
                            }
                            let _routed_guard = if routed_locked != monitor_id {
                                routed_attempts += 1;
                                if routed_attempts > 4 {
                                    tracing::warn!(
                                        "photo routing for {monitor_id} kept changing; \
                                         fallback restore skipped"
                                    );
                                    fallback_install_skipped = true;
                                    break;
                                }
                                match tokio::time::timeout(
                                    std::time::Duration::from_secs(30),
                                    lock_monitor_apply(&routed_locked),
                                )
                                .await
                                {
                                    Ok(guard) => {
                                        if state.host.route_apply(monitor_id, true) != routed_locked
                                        {
                                            continue;
                                        }
                                        Some(guard)
                                    }
                                    Err(_) => {
                                        tracing::warn!(
                                            "display {routed_locked} stayed busy; \
                                             fallback photo restore for {monitor_id} skipped"
                                        );
                                        fallback_install_skipped = true;
                                        break;
                                    }
                                }
                            } else {
                                None
                            };
                            // Recheck under the routed lock: routing
                            // may have moved to a span source while
                            // waiting (own-entry case), and a
                            // concurrent install may have landed.
                            if state.host.route_apply(monitor_id, true) != routed_locked {
                                continue;
                            }
                            let on_screen_recheck =
                                state.host.monitor(&routed_locked).is_some_and(|rt| {
                                    rt.active
                                        == ActiveRuntime::Photo {
                                            path: Some(path.clone()),
                                        }
                                });
                            if on_screen_recheck {
                                break;
                            }
                            crate::commands::updater::ensure_not_updater_shutdown()?;
                            crate::accent::photo_shown(app, monitor_id, &path, decoded.as_deref());
                            // Recheck routing (and on-screen state) after
                            // `photo_shown`, under the routed lock and
                            // immediately before `set_photo` (which routes
                            // at call time): a routing move during the
                            // sampling window must retry on the new entry
                            // instead of installing unlocked onto it.
                            if state.host.route_apply(monitor_id, true) != routed_locked {
                                routed_attempts += 1;
                                if routed_attempts > 4 {
                                    tracing::warn!(
                                        "photo routing for {monitor_id} kept changing; \
                                         fallback restore skipped"
                                    );
                                    fallback_install_skipped = true;
                                    break;
                                }
                                continue;
                            }
                            let on_screen_after_shown =
                                state.host.monitor(&routed_locked).is_some_and(|rt| {
                                    rt.active
                                        == ActiveRuntime::Photo {
                                            path: Some(path.clone()),
                                        }
                                });
                            if on_screen_after_shown {
                                break;
                            }
                            let decoded_keep = decoded.clone();
                            let path_keep = path.clone();
                            state
                                .host
                                .set_photo(monitor_id, path.clone(), decoded.clone());
                            crate::accent::photo_installed(
                                app,
                                monitor_id,
                                &path_keep,
                                decoded_keep.as_deref(),
                            );
                            break;
                        }
                    }
                    if undecodable {
                        tracing::warn!(
                            "current photo for {monitor_id} cannot be decoded; \
                             not restoring it as a fallback"
                        );
                        // Restore the pre-clobber host entry (see the
                        // snapshot above): source/wallpaper/uniforms/
                        // transition back to the previous runtime, and
                        // this photo's prior caption. The guard re-reads
                        // the routed entry and only restores while it
                        // still holds exactly the fields the failed
                        // install wrote — a concurrent apply that landed
                        // meanwhile keeps its fields. (No entry before
                        // the clobber = no previous runtime fields to
                        // restore; the caption restore below is guarded
                        // independently.)
                        // Still-ours is generation + route identity, not
                        // field equality alone: the route is re-derived
                        // and must still resolve to the entry captured at
                        // install time (`routed_now`, never re-routed
                        // here), and that entry's `generation` (bumped on
                        // every `active` install) must still be the
                        // installed generation — a concurrent apply that
                        // reinstalled even the same source/wallpaper
                        // bumps it, and restoring over it would clobber
                        // the newer runtime's fields.
                        let still_installed = state.host.route_apply(monitor_id, true)
                            == routed_now
                            && state.host.monitor(&routed_now).is_some_and(|rt| {
                                host_entry_installed.as_ref().is_some_and(|installed| {
                                    rt.generation == installed.generation
                                        && rt.source == installed.source
                                        && rt.wallpaper_id == installed.wallpaper_id
                                        // `uniforms` deliberately excluded:
                                        // `CompositorUniforms` has no
                                        // `PartialEq` and its `time` field
                                        // churns per frame, so comparing it
                                        // would (almost) always read as
                                        // "concurrently changed".
                                        && rt.transition_secs == installed.transition_secs
                                })
                            });
                        if still_installed {
                            if let Some(before) = &host_entry_before {
                                state.host.set_source(
                                    monitor_id,
                                    before.source.clone(),
                                    before.wallpaper_id.clone(),
                                    before.uniforms,
                                );
                                state
                                    .host
                                    .set_transition_secs(monitor_id, before.transition_secs);
                            }
                            // Caption: restore the prior caption when
                            // there was one; when there was none, the
                            // failed install's caption must not linger
                            // either — absent is restored as an empty
                            // caption (the host has no caption-remove
                            // API, and an empty caption draws nothing),
                            // but only while the caption on the path is
                            // still exactly the one this install wrote.
                            let caption_still_ours =
                                state.host.photo_caption(Path::new(&item.file_path))
                                    == caption_installed;
                            if caption_still_ours {
                                match &caption_before {
                                    Some(caption) => state.host.set_photo_caption(
                                        PathBuf::from(&item.file_path),
                                        caption.clone(),
                                    ),
                                    None if caption_installed.is_some() => {
                                        state.host.set_photo_caption(
                                            PathBuf::from(&item.file_path),
                                            crate::photo_caption::PhotoCaption::default(),
                                        )
                                    }
                                    None => {}
                                }
                            }
                        }
                    } else if fallback_install_skipped {
                        // The routed install never landed (timeout /
                        // exhausted routing retries): do NOT emit
                        // changed/restored for a photo that is not on
                        // screen. `fallback_restored` stays false, so
                        // the previous-source DB rollback below runs
                        // and the rotate error surfaces to the caller.
                        tracing::warn!(
                            "fallback photo restore for {monitor_id} was skipped; \
                             not emitting a restored change"
                        );
                    } else {
                        // Like every other apply path: tell listeners what is on screen now.
                        let _ = app.emit(
                            EVENT_WALLPAPER_CHANGED,
                            WallpaperChangedPayload {
                                monitor_id,
                                source: &source,
                                current_item: Some(&item),
                                transition_used: transition.as_str(),
                            },
                        );
                        fallback_restored = true;
                    }
                }
                if fallback_restored {
                    return Ok(());
                }
                // Persist the source captured at rotate entry (above), not a
                // runtime re-read after the failed rotate rewrote the host
                // source fields via `set_photo_host_source`. A previous
                // source naming a playlist that no longer exists (deleted
                // while this show was drawing) must not be rolled back
                // into persistence — that would resurrect the deleted
                // playlist as a dangling source no apply can resolve;
                // persist the safe PhotoApi fallback instead (the error
                // still surfaces, so callers/scheduler can retry).
                if let Some(previous) = previous_before_rotate {
                    // Dangling-source guard for every row-backed previous
                    // kind (Playlist row; Workshop row — which also covers
                    // Scene/Web/Video/Application runtimes, all row-backed
                    // Workshop sources whatever runtime they installed):
                    // deleted during this show, rolling back to it would
                    // persist a source no apply can resolve instead of the
                    // safe PhotoApi fallback. A DB read error fails closed
                    // to the fallback too. PhotoApi/None have no backing
                    // row and always pass. The error still surfaces below.
                    // Existence check + persist in ONE lock scope/transaction
                    // (`persist_monitor_source_checked_with_photo`: preferred
                    // source if its backing row still exists, PhotoApi
                    // fallback otherwise): checking existence here and
                    // persisting in a second lock scope let a delete between
                    // the two scopes leave a dangling persisted source.
                    persist_monitor_source_checked_with_photo(
                        state,
                        monitor_id,
                        &previous.source,
                        None,
                    )?;
                    return Err(err);
                }
                let (source, transition) = set_photo_host_source(state, monitor_id)?;
                state.host.ensure_photo_runtime(monitor_id);
                // Completion check on the routed entry (where `ensure_photo_runtime`
                // installs in span mode), not the target's own entry.
                let routed = state.host.route_apply(monitor_id, true);
                if state
                    .host
                    .monitor(&routed)
                    .is_some_and(|rt| rt.active == (ActiveRuntime::Photo { path: None }))
                {
                    crate::commands::photo::retry_empty_displays_later(app);
                    let _ = app.emit(
                        EVENT_WALLPAPER_CHANGED,
                        WallpaperChangedPayload::<truongpaper_photo_api::PhotoItem> {
                            monitor_id,
                            source: &source,
                            current_item: None,
                            transition_used: transition.as_str(),
                        },
                    );
                }
            }
        }
    }
    Ok(())
}

/// Index of the first playlist item that can actually be shown right now (mode-allowed and
/// playable: installed, readable, OS-supported, and trusted when it is an Application),
/// off the async runtime: each Workshop candidate's playability check (which hashes
/// Application executables) runs on a blocking worker.
pub(crate) async fn first_playable_playlist_index_async(
    state: &AppState,
    playlist: &Playlist,
) -> Option<usize> {
    for (index, item) in playlist.items.iter().enumerate() {
        if !crate::scheduler::playlist_item_allowed(playlist.mode, item) {
            continue;
        }
        let playable = match item {
            PlaylistItem::PhotoApiDraw => true,
            PlaylistItem::Workshop { wallpaper_id } => {
                let db = Arc::clone(&state.db);
                let settings = Arc::clone(&state.settings);
                let wallpaper_id = wallpaper_id.clone();
                tokio::task::spawn_blocking(move || {
                    workshop_playable_db(&db, &settings, &wallpaper_id)
                })
                .await
                .unwrap_or(false)
            }
        };
        if playable {
            return Some(index);
        }
    }
    None
}

/// Index of the playlist item `monitor_apply_wallpaper` shows first (the first item allowed by
/// the playlist mode).
pub fn first_playlist_index(playlist: &Playlist) -> Option<usize> {
    playlist
        .items
        .iter()
        .position(|item| crate::scheduler::playlist_item_allowed(playlist.mode, item))
}

/// Shows `item` of a playlist on `monitor_id` (the persisted source stays the playlist).
pub(crate) async fn show_playlist_item(
    app: &AppHandle,
    state: &AppState,
    photo: &PhotoServiceState,
    monitor_id: &str,
    playlist_id: &str,
    item: &PlaylistItem,
    draw_new_photo: bool,
) -> Result<(), String> {
    show_playlist_item_expected(
        app,
        state,
        photo,
        monitor_id,
        playlist_id,
        item,
        draw_new_photo,
        None,
    )
    .await
}

/// [`show_playlist_item`] with a compare-at-persist expected source:
/// both persist points reachable from here (the workshop `activate`
/// persist and the PhotoApiDraw preserving persist) abort when the
/// DB source moved since the candidate was read.
pub(crate) async fn show_playlist_item_expected(
    app: &AppHandle,
    state: &AppState,
    photo: &PhotoServiceState,
    monitor_id: &str,
    playlist_id: &str,
    item: &PlaylistItem,
    draw_new_photo: bool,
    expected_source: Option<WallpaperSource>,
) -> Result<(), String> {
    show_playlist_item_expected_snapshot(
        app,
        state,
        photo,
        monitor_id,
        playlist_id,
        item,
        draw_new_photo,
        expected_source,
        None,
    )
    .await
}

/// [`show_playlist_item_expected`] with a playlist edit snapshot: both
/// persist points reachable from here (the workshop `activate`
/// persist and the PhotoApiDraw preserving persist) re-verify the
/// snapshot inside their own DB-lock holds.
pub(crate) async fn show_playlist_item_expected_snapshot(
    app: &AppHandle,
    state: &AppState,
    photo: &PhotoServiceState,
    monitor_id: &str,
    playlist_id: &str,
    item: &PlaylistItem,
    draw_new_photo: bool,
    expected_source: Option<WallpaperSource>,
    playlist_snapshot: Option<PlaylistApplySnapshot>,
) -> Result<(), String> {
    // Registered at show start (all item kinds): a playlist delete's
    // second pass must see this in-flight apply even before anything is
    // persisted/installed (see `PENDING_PLAYLIST_APPLIES`).
    let _pending_playlist = PendingPlaylistApplyGuard::register(monitor_id, playlist_id);
    let source = WallpaperSource::Playlist {
        playlist_id: playlist_id.to_string(),
    };
    match item {
        PlaylistItem::Workshop { wallpaper_id } => {
            show_library_wallpaper_expected_snapshot(
                app,
                state,
                monitor_id,
                wallpaper_id,
                source,
                expected_source,
                playlist_snapshot,
            )
            .await
        }
        PlaylistItem::PhotoApiDraw => {
            // Recheck at the persist point (single choke point, under one
            // DB-lock hold with the write): a playlist deleted while this
            // show was being prepared must not be persisted as a dangling
            // source (bail under the caller's apply lock). The persist must
            // precede `show_photo` (`set_photo_host_source` reads the
            // persisted source), but it preserves `current_photo_id` across
            // the write: the plain persist cleared it for this non-PhotoApi
            // source, so a resume (`draw_new_photo = false`) could no longer
            // re-show the persisted photo and drew fresh instead. The
            // scheduler's PhotoApiDraw path delegates here
            // (`show_playlist_item`), so this one arm covers it too.
            persist_playlist_source_preserving_photo_snapshot(
                state,
                monitor_id,
                playlist_id,
                expected_source.as_ref(),
                playlist_snapshot.as_ref(),
            )?;
            show_photo(app, state, photo, monitor_id, draw_new_photo).await
        }
    }
}

/// Stops whatever `monitor_id` shows and hands the display back to the system wallpaper: the
/// render thread hides its desktop surface there and Web/Video windows and Application
/// processes close.
#[allow(dead_code)] // kept wrapper; the _expected form carries the persist points
pub(crate) fn show_no_wallpaper(
    app: &AppHandle,
    state: &AppState,
    monitor_id: &str,
) -> Result<(), String> {
    show_no_wallpaper_expected(app, state, monitor_id, None)
}

/// [`show_no_wallpaper`] with a compare-at-persist expected source
/// (see [`persist_monitor_source_checked_expected`]).
pub(crate) fn show_no_wallpaper_expected(
    app: &AppHandle,
    state: &AppState,
    monitor_id: &str,
    expected_source: Option<&WallpaperSource>,
) -> Result<(), String> {
    let source = WallpaperSource::None;
    seed_persisted_pause_volume(state, monitor_id);
    persist_monitor_source_checked_expected(state, monitor_id, &source, expected_source)?;
    state.host.set_source(
        monitor_id,
        source.clone(),
        None,
        UniversalAdjustments::default().compositor_uniforms(IpcTransitionType::Crossfade),
    );
    state.host.set_runtime(
        monitor_id,
        ActiveRuntime::None,
        UniversalAdjustments::default(),
        false,
    );
    let _ = app.emit(
        EVENT_WALLPAPER_CHANGED,
        WallpaperChangedPayload::<truongpaper_photo_api::PhotoItem> {
            monitor_id,
            source: &source,
            current_item: None,
            transition_used: IpcTransitionType::Crossfade.as_str(),
        },
    );
    Ok(())
}

/// Applies `source` to a monitor (the body of `monitor_apply_wallpaper`, also used by the
/// rotation scheduler to restore persisted sources on launch).
pub(crate) async fn apply_source(
    app: &AppHandle,
    state: &AppState,
    photo: &PhotoServiceState,
    monitor_id: &str,
    source: &WallpaperSource,
) -> Result<(), String> {
    apply_source_expected(app, state, photo, monitor_id, source, None).await
}

/// [`apply_source`] with a compare-at-persist expected source: every
/// persist point reachable from here (the PhotoApi arm's checked
/// persist, the workshop `activate` persist, the playlist
/// PhotoApiDraw preserving persist, and the None arm's persist)
/// aborts when the DB source moved since `expected_source` was read,
/// so a stale candidate can never overwrite a newer choice that
/// landed while this apply was being prepared.
pub(crate) async fn apply_source_expected(
    app: &AppHandle,
    state: &AppState,
    photo: &PhotoServiceState,
    monitor_id: &str,
    source: &WallpaperSource,
    expected_source: Option<WallpaperSource>,
) -> Result<(), String> {
    // Seed a fresh host entry from the persisted pause/volume before any install
    // path below creates it with host defaults (runtime-first reconnect).
    seed_persisted_pause_volume(state, monitor_id);
    match source {
        WallpaperSource::PhotoApi => {
            persist_monitor_source_checked_expected(
                state,
                monitor_id,
                source,
                expected_source.as_ref(),
            )?;
            show_photo(app, state, photo, monitor_id, false).await
        }
        WallpaperSource::Workshop { wallpaper_id } => {
            show_library_wallpaper_expected(
                app,
                state,
                monitor_id,
                wallpaper_id,
                source.clone(),
                expected_source,
            )
            .await
        }
        WallpaperSource::None => {
            show_no_wallpaper_expected(app, state, monitor_id, expected_source.as_ref())?;
            Ok(())
        }
        WallpaperSource::Playlist { playlist_id } => {
            // Registered at apply START, before the playlist read and the
            // first-playable scan below: that scan awaits per Workshop
            // candidate, and a delete landing in the window must still see
            // this monitor in its second pass (for PhotoApiDraw-chosen
            // applies too, which never register a workshop pending guard).
            let _pending_playlist = PendingPlaylistApplyGuard::register(monitor_id, playlist_id);
            let playlist = {
                let conn = state.db.lock();
                db::get_playlist(&conn, playlist_id)?
            }
            .ok_or_else(|| format!("Playlist '{playlist_id}' not found"))?;
            if playlist.items.is_empty() {
                return Err(format!("Playlist '{}' has no items", playlist.name));
            }
            // Snapshot the items the scan is about to run against: the
            // post-scan recheck below compares the live row against this
            // (the `items_json` hash equivalent — `Playlist` has no
            // revision column), so an edit landing during the scan
            // cannot be shown/persisted from the stale snapshot. The
            // mode is snapshotted too: it gates which items the scan
            // may pick, so a mode-only edit during the scan changes
            // the eligible set exactly like an items edit does.
            let scanned_items = playlist.items.clone();
            let scanned_mode = playlist.mode;
            let index = first_playable_playlist_index_async(state, &playlist)
                .await
                .ok_or_else(|| {
                    if first_playlist_index(&playlist).is_some() {
                        format!("Playlist '{}' has no playable items", playlist.name)
                    } else {
                        format!(
                            "Playlist '{}' has no items allowed by its mode",
                            playlist.name
                        )
                    }
                })?;
            // Recheck after the first-playable scan (which awaited): a
            // playlist deleted during the scan may already be gone, and
            // showing/persisting from the stale snapshot would resurrect a
            // dangling source. Bail under the caller's apply lock instead;
            // the delete's own fallback visits this monitor next. An
            // *edit* during the scan is likewise not safe to show from
            // the stale snapshot (the chosen index may now name a
            // different item): when the live items differ from the
            // scan-start snapshot, bail the same way instead of
            // persisting/showing the stale choice.
            {
                let conn = state.db.lock();
                match db::get_playlist(&conn, playlist_id)? {
                    None => return Err(format!("Playlist '{playlist_id}' not found")),
                    Some(current)
                        if current.items != scanned_items || current.mode != scanned_mode =>
                    {
                        return Err(playlist_edited_while_applying(playlist_id));
                    }
                    Some(_) => {}
                }
            }
            // Persist-point snapshot: the scan recheck above closes the
            // scan window, but the Workshop show below awaits again
            // (trust hashing, runtime startup) before its persist —
            // the snapshot is re-verified there under the persist's
            // own DB lock so an edit in that second window aborts
            // instead of persisting/showing the stale choice.
            let playlist_snapshot = PlaylistApplySnapshot {
                items: scanned_items,
                mode: scanned_mode,
            };
            show_playlist_item_expected_snapshot(
                app,
                state,
                photo,
                monitor_id,
                playlist_id,
                &playlist.items[index],
                false,
                expected_source,
                Some(playlist_snapshot),
            )
            .await
        }
    }
}

/// Applies the PhotoApi fallback to `monitor_id` only while
/// `still_current` still holds — rechecked and persisted under ONE
/// DB-lock hold at the apply's own persist point, then rechecked
/// AGAIN after the show. Returns `Ok(true)` when the fallback was
/// persisted and shown (and is still the persisted source after the
/// show), `Ok(false)` when a recheck found a newer persisted choice
/// (nothing persisted by the first recheck; or, for the post-show
/// recheck, the newer choice is re-applied to the display so the
/// transient photo show does not stick over it), and `Err` on a DB
/// failure (fail-closed, nothing persisted).
///
/// This is the atomic form of playlist-delete's live fallback: its
/// precheck used to persist PhotoApi under one lock hold and then call
/// [`apply_source`] after releasing it, leaving a window in which a
/// DB-only newer choice (a backup import) could land and then be
/// overwritten — persisted, then shown over — by the fallback apply.
/// Holding the DB lock across that apply is not possible (`show_photo`
/// locks the DB itself, and the DB lock is a plain `Mutex`), so the
/// persist-point recheck stays inside the lock hold that writes
/// PhotoApi, and the window the show itself opens (decodes/rotations
/// await) is closed by the post-show recheck: if the persisted source
/// is no longer ours (PhotoApi) when the show returns, the newer
/// persisted choice wins and is applied to the display in place of
/// the photo just shown. On a show failure the persist is rolled
/// back to the pre-fallback source ONLY if the DB still holds ours —
/// a newer choice landing during the failed show is never clobbered
/// by the rollback.
pub(crate) async fn apply_photo_fallback_checked<F>(
    app: &AppHandle,
    state: &AppState,
    photo: &PhotoServiceState,
    monitor_id: &str,
    still_current: F,
) -> Result<bool, String>
where
    F: FnOnce(&rusqlite::Connection) -> Result<bool, String> + Send,
{
    // Same creation-time seeding as `apply_source`'s PhotoApi arm.
    seed_persisted_pause_volume(state, monitor_id);
    let (prior_source, prior_photo_id) = {
        use rusqlite::OptionalExtension as _;
        let conn = state.db.lock();
        if !still_current(&conn)? {
            return Ok(false);
        }
        let prior_source = db::monitor_sources(&conn)?
            .get(monitor_id)
            .cloned()
            .unwrap_or_default();
        // Snapshot `current_photo_id` alongside the source, BEFORE the
        // PhotoApi persist: the failed-show rollback below restores
        // this snapshot (source + photo id together). The plain
        // `set_monitor_source` rollback cleared the photo id for every
        // non-PhotoApi prior source, stranding the assignment the
        // fallback was protecting.
        let prior_photo_id: Option<String> = conn
            .query_row(
                "SELECT current_photo_id FROM monitor_assignments WHERE monitor_id = ?1",
                rusqlite::params![monitor_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .flatten();
        db::set_monitor_source(&conn, monitor_id, &WallpaperSource::PhotoApi)?;
        (prior_source, prior_photo_id)
    };
    if let Err(err) = show_photo(app, state, photo, monitor_id, false).await {
        // Roll the persist back to the pre-fallback source snapshot —
        // source AND `current_photo_id` — but only while the DB still
        // holds OUR PhotoApi write: if a newer choice landed during
        // the show, it stands (see above) and the error propagates for
        // the caller to surface/retry. The still-ours recheck, the
        // backing-row check, the source write, and the photo-id
        // restore all land in ONE lock hold / transaction (a plain
        // `set_monitor_source` rollback cleared `current_photo_id`
        // for a non-PhotoApi prior source; a separate restore could
        // resurrect an assignment for a source already gone). A prior
        // source whose backing row was deleted during the show falls
        // back to PhotoApi (which needs no row), mirroring
        // `persist_monitor_source_checked_with_photo`.
        let rollback_result: Result<(), String> = (|| {
            let mut conn = state.db.lock();
            let tx = conn.transaction().map_err(|e| e.to_string())?;
            let still_ours = db::monitor_sources(&tx)?
                .get(monitor_id)
                .cloned()
                .unwrap_or_default()
                == WallpaperSource::PhotoApi;
            if !still_ours {
                return Ok(());
            }
            let preferred_exists = match &prior_source {
                WallpaperSource::Playlist { playlist_id } => {
                    db::get_playlist(&tx, playlist_id)?.is_some()
                }
                WallpaperSource::Workshop { wallpaper_id } => {
                    db::get_wallpaper(&tx, wallpaper_id)?.is_some()
                }
                WallpaperSource::PhotoApi | WallpaperSource::None => true,
            };
            let chosen = if preferred_exists {
                prior_source.clone()
            } else {
                WallpaperSource::PhotoApi
            };
            db::set_monitor_source(&tx, monitor_id, &chosen)?;
            tx.execute(
                "UPDATE monitor_assignments SET current_photo_id = ?1 WHERE monitor_id = ?2",
                rusqlite::params![prior_photo_id, monitor_id],
            )
            .map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())
        })();
        if let Err(rollback_err) = rollback_result {
            tracing::warn!(
                "could not roll back the photo fallback persist for {monitor_id} after a failed show ({rollback_err}); keeping PhotoApi"
            );
        }
        return Err(err);
    }
    // Post-show recheck, looped until stable: a DB-only newer choice
    // may have landed while `show_photo` awaited (decode/rotate). If
    // the persisted source is no longer ours, the photo just shown
    // must not stick over it — re-apply the newer persisted source to
    // the display. Each iteration re-reads the persisted source
    // under the DB lock immediately before calling `apply_source`
    // (the lock is dropped for the apply itself, which locks the DB
    // internally), and rechecks again after the apply: a choice that
    // landed during the apply (after its persist) is picked up by
    // the next iteration instead of being shown over, until one full
    // apply completes with the persisted source unchanged — only
    // then is the result stable. `Ok(true)` keeps the caller's
    // semantics: the fallback (PhotoApi) is both persisted and shown
    // at return (the initial recheck, or a re-show after the
    // persisted source flipped back to PhotoApi); `Ok(false)` means
    // a superseding source was applied and is still the persisted
    // one. The iteration bound only guards a pathological flip-flop
    // writer; on exhaustion the last applied/persisted pairing is
    // reported as-is.
    let read_persisted = |state: &AppState| -> Result<WallpaperSource, String> {
        let conn = state.db.lock();
        Ok(db::monitor_sources(&conn)?
            .get(monitor_id)
            .cloned()
            .unwrap_or_default())
    };
    const MAX_SUPERSEDING_ROUNDS: usize = 16;
    let mut applied_superseding = false;
    for _round in 0..MAX_SUPERSEDING_ROUNDS {
        // Recheck immediately before the apply persist: this read is
        // the freshest persisted source at `apply_source` entry, and
        // it is handed to the apply as the compare-at-persist
        // expectation — every persist point inside the apply aborts
        // (`PERSIST_SOURCE_CHANGED`) if the DB source moved between
        // this read and the persist, and the loop then re-reads the
        // newest choice instead of overwriting it with the stale
        // candidate.
        let candidate = read_persisted(state)?;
        if candidate == WallpaperSource::PhotoApi {
            if !applied_superseding {
                return Ok(true);
            }
            // The persisted source flipped back to PhotoApi after we
            // showed a superseding source: re-show the fallback so
            // display and DB agree, then recheck for stability.
            match apply_source_expected(
                app,
                state,
                photo,
                monitor_id,
                &candidate,
                Some(candidate.clone()),
            )
            .await
            {
                Ok(()) => {
                    applied_superseding = false;
                    continue;
                }
                Err(err) if err.starts_with(PERSIST_SOURCE_CHANGED) => continue,
                Err(err) => return Err(err),
            }
        }
        tracing::info!(
            "photo fallback for {monitor_id} was superseded during its show; \
             re-applying the newer persisted source"
        );
        match apply_source_expected(
            app,
            state,
            photo,
            monitor_id,
            &candidate,
            Some(candidate.clone()),
        )
        .await
        {
            Ok(()) => {}
            // The persist aborted because a newer choice landed during
            // the startup: nothing stale was persisted/shown over it.
            // Loop and re-read the newest persisted source.
            Err(err) if err.starts_with(PERSIST_SOURCE_CHANGED) => continue,
            Err(err) => return Err(err),
        }
        applied_superseding = true;
        // Stable only if the persisted source is still exactly the
        // candidate just applied; otherwise loop and apply the
        // newest persisted choice.
        if read_persisted(state)? == candidate {
            return Ok(false);
        }
    }
    // Bound exhausted under a flip-flopping writer: report the
    // current persisted pairing without applying again.
    Ok(read_persisted(state)? == WallpaperSource::PhotoApi)
}

/// Snapshot-consistent drawn entry for `monitors_list`: `captured_routed` is
/// the routed (span-source) entry id captured in the initial snapshot pass
/// alongside `host_snapshot` — the one live `routed_entry_id` read that pass
/// needs, since the span source itself is not part of the monitors snapshot.
/// The pin/eligibility half of the routing decision is then re-derived from
/// the snapshot itself (mirroring `routed_entry_id`'s decision table and
/// `lock_screen::still_current_route`): a snapshot entry for this monitor
/// pinned to its own Web/Video/Application runtime draws per-display, the
/// captured span source counts only when its snapshot entry is
/// span-eligible (Photo/Scene), otherwise the monitor's own entry.
/// Re-reading live routing per monitor instead would pair a fresh span
/// attribution with runtime/volume/source fields from the earlier snapshot
/// when a span toggle or apply lands mid-list.
fn snapshot_routed_id(
    host_snapshot: &HashMap<String, crate::host::MonitorRuntime>,
    monitor_id: &str,
    captured_routed: &str,
) -> String {
    if captured_routed == monitor_id {
        return monitor_id.to_string();
    }
    if host_snapshot
        .get(monitor_id)
        .is_some_and(|rt| crate::desktop_host::span_unsupported(&rt.active))
    {
        return monitor_id.to_string();
    }
    match host_snapshot.get(captured_routed) {
        Some(rt) if rt.active.span_eligible() => captured_routed.to_string(),
        _ => monitor_id.to_string(),
    }
}

/// The `(active_source, active_wallpaper_id)` `monitors_list` reports for a
/// display: those of the entry actually drawn (`routed_id` — the span
/// source for a spanned secondary, the display itself otherwise), exactly
/// like the reported volume. A spanned secondary's own host entry and
/// persisted source are stale leftovers its display never draws, so
/// reporting them would name a wallpaper/source the display is not
/// showing; its own *persisted* source is untouched (used internally for
/// restore after un-spanning). A generation-0 / missing drawn entry falls
/// back to the drawn entry's persisted source (never the secondary's own),
/// with no wallpaper id until a runtime installs.
fn reported_drawn_source_wallpaper(
    host_snapshot: &HashMap<String, crate::host::MonitorRuntime>,
    sources: &HashMap<String, WallpaperSource>,
    monitor_id: &str,
    routed_id: &str,
) -> (WallpaperSource, Option<String>) {
    let drawn_id = if routed_id != monitor_id {
        routed_id
    } else {
        monitor_id
    };
    let runtime = host_snapshot.get(drawn_id).filter(|rt| rt.generation != 0);
    (
        runtime
            .map(|rt| rt.source.clone())
            .or_else(|| sources.get(drawn_id).cloned())
            .unwrap_or_default(),
        runtime.and_then(|rt| rt.wallpaper_id.clone()),
    )
}

#[tauri::command]
pub async fn monitors_list(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Vec<MonitorInfo>, String> {
    // Tauri's monitor API has no refresh rate; report the primary display's measured OS
    // rate (queried off-thread — the macOS path hops to the main thread) for every
    // display, falling back to the default when the OS does not report one.
    let geoms = crate::desktop_host::monitor_geometries(&app);
    let queried = {
        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            crate::desktop_host::primary_refresh_hz(&app, &geoms)
        })
        .await
    };
    let refresh_rate_hz = queried
        .ok()
        .flatten()
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(DEFAULT_REFRESH_RATE_HZ);
    // The persisted reads happen only now, after the refresh-rate await, in one DB-lock
    // scope: read before the await they could be arbitrarily stale by seeding/reporting
    // time (a pause/volume changed during the await would be overwritten back onto a
    // gen-0 entry below). The connected displays and the host runtimes are likewise
    // snapshotted once (after the await), so the list is built from one consistent host
    // snapshot rather than a per-monitor re-read that can straddle a concurrent apply.
    let (sources, persisted_pause, persisted_volumes) = {
        let conn = state.db.lock();
        (
            db::monitor_sources(&conn)?,
            crate::controls::load_pause(&conn),
            crate::controls::load_monitor_volumes(&conn),
        )
    };
    let live = live_monitors(&app);
    // Single span capture: the reported `span_source_id` and every
    // display's routed attribution below derive from THIS one span
    // read + the one monitors snapshot — never a per-monitor
    // `routed_entry_id` re-read, which took fresh span/monitors locks
    // per display and could pair a span attribution from one moment
    // with the reported span source and snapshot fields of another
    // when a span toggle or apply landed mid-list.
    let span_source_id = state.host.span_source();
    let host_snapshot: HashMap<String, crate::host::MonitorRuntime> =
        state.host.monitors_snapshot().into_iter().collect();
    let live_ids: std::collections::HashSet<&str> = live.iter().map(|m| m.id.as_str()).collect();
    let routed_ids: HashMap<String, String> = live
        .iter()
        .map(|m| {
            // The installed-routing decision for this display over the
            // captured span + snapshot: drawn via the span source only
            // when that source is itself connected (present in `live`)
            // — `snapshot_routed_id` then applies the pinned-own and
            // span-eligibility checks against the snapshot entries.
            let captured = match &span_source_id {
                Some(source) if live_ids.contains(source.as_str()) => {
                    snapshot_routed_id(&host_snapshot, &m.id, source)
                }
                _ => m.id.clone(),
            };
            (m.id.clone(), captured)
        })
        .collect();
    let mut seeded: Vec<(String, bool, Option<f32>)> = Vec::new();
    let mut out = Vec::with_capacity(live.len());
    for m in live {
        // `host_entry` is unfiltered: policy (and pause/volume seeding) can be recorded
        // before any runtime is applied (generation 0), and must still be reported.
        let host_entry = host_snapshot.get(&m.id);
        // A recreated (reconnected) generation-0 entry carries host defaults that would
        // shadow the persisted pause/volume. Seed it from the persisted values now (so the
        // next runtime install inherits them) and report the persisted values for it.
        let recreated = host_entry.is_some_and(|rt| rt.generation == 0);
        let persisted_volume = persisted_volumes
            .get(&m.id)
            .copied()
            .filter(|v| v.is_finite() && (0.0..=1.0).contains(v));
        let persisted_paused = persisted_pause
            .monitors
            .get(&m.id)
            .copied()
            .unwrap_or(persisted_pause.global);
        // Absent entries are seeded too: creating the generation-0 entry now (with the
        // persisted values) keeps a later runtime-first install from shadowing them
        // with host defaults.
        if host_entry.is_none() || recreated {
            seeded.push((m.id.clone(), persisted_paused, persisted_volume));
        }
        // Report the volume of the entry actually drawn: a spanned secondary
        // draws (and sounds) via the span source entry, so its own entry's
        // volume is stale/unheard. Resolve the routed entry the same way
        // `monitor_set_volume` does and report its volume (host value for an
        // installed entry, persisted value for a generation-0/missing one in
        // the snapshot), falling back to the *source's* default (1.0) when
        // the routed source has no persisted volume — never to this
        // secondary's own persisted value, which would attribute the wrong
        // display's volume to a source that moved mid-list.
        let routed_id = routed_ids
            .get(&m.id)
            .map(|captured| snapshot_routed_id(&host_snapshot, &m.id, captured))
            .unwrap_or_else(|| m.id.clone());
        let routed_volume = if routed_id != m.id {
            let routed_persisted = persisted_volumes
                .get(&routed_id)
                .copied()
                .filter(|v| v.is_finite() && (0.0..=1.0).contains(v));
            match host_snapshot.get(&routed_id) {
                Some(rt) if rt.generation != 0 => Some(rt.monitor_volume),
                _ => Some(routed_persisted.unwrap_or(1.0)),
            }
        } else {
            None
        };
        let volume = if let Some(routed_volume) = routed_volume {
            routed_volume
        } else if recreated {
            persisted_volume.unwrap_or(1.0)
        } else {
            match host_entry {
                Some(rt) => rt.monitor_volume,
                None => persisted_volume.unwrap_or(1.0),
            }
        };
        let policy_state = host_entry
            .map_or("playing", |rt| rt.policy.as_str())
            .to_string();
        let user_paused = if recreated {
            persisted_paused
        } else {
            match host_entry {
                Some(rt) => rt.user_paused,
                None => persisted_paused,
            }
        };
        // Report the source/wallpaper of the entry actually drawn, like the
        // volume above: a spanned secondary's own entry/persisted source
        // are stale leftovers. Its own persisted source stays in the DB
        // untouched for restore after un-spanning.
        let (active_source, active_wallpaper_id) =
            reported_drawn_source_wallpaper(&host_snapshot, &sources, &m.id, &routed_id);
        out.push(MonitorInfo {
            active_source,
            active_wallpaper_id,
            is_portrait: m.is_portrait(),
            user_paused,
            policy_state,
            monitor_id: m.id,
            name: m.name,
            width: m.width,
            height: m.height,
            scale_factor: m.scale_factor,
            refresh_rate_hz,
            is_primary: m.is_primary,
            volume: Some(volume),
            span_source_id: span_source_id.clone(),
        });
    }
    // Seed the recreated generation-0 (or absent) entries collected above from their
    // persisted values. The host has no atomic check-and-set combining pause+volume,
    // and a generation check alone does not stop a concurrent pause/volume writer:
    // so before *each* setter, re-read the persisted values fresh (writers persist
    // first, then host, so the fresh DB value is the newest intent) and re-check that
    // the entry is still generation 0 / absent. A runtime installed after the snapshot
    // (generation > 0) is never clobbered.
    for (monitor_id, _paused_snapshot, _volume_snapshot) in seeded {
        // Hold the DB lock across the fresh read, the generation re-checks and both
        // host setters (see `seed_persisted_pause_volume`): writers persist-then-set
        // under this lock, so the values read here cannot be a stale snapshot a writer
        // has already superseded on the host.
        let conn = state.db.lock();
        let (paused, volume) = persisted_pause_volume_locked(&conn, &monitor_id);
        if state
            .host
            .monitor(&monitor_id)
            .is_some_and(|rt| rt.generation != 0)
        {
            continue;
        }
        state.host.set_user_paused(Some(&monitor_id), paused);
        if let Some(volume) = volume {
            if state
                .host
                .monitor(&monitor_id)
                .is_some_and(|rt| rt.generation != 0)
            {
                continue;
            }
            state.host.set_monitor_volume(&monitor_id, volume);
        }
    }
    Ok(out)
}

#[tauri::command]
pub async fn monitor_apply_wallpaper(
    app: AppHandle,
    state: State<'_, AppState>,
    photo: State<'_, PhotoServiceState>,
    monitor_id: String,
    source: WallpaperSource,
) -> Result<(), String> {
    // Install window: refuse before touching anything, so a late apply cannot respawn a
    // wallpaper host the updater is tearing down (the scheduler's internal applies are
    // stopped via `scheduler::stop()` instead).
    crate::commands::updater::ensure_not_updater_shutdown()?;
    validate_monitor_id(&monitor_id)?;
    ensure_live_monitor(&app, &monitor_id)?;
    let ticket = take_apply_ticket(&monitor_id);
    {
        let _apply = lock_monitor_apply(&monitor_id).await;
        // A newer click arrived while this one waited behind a slower apply. This returns
        // `Ok` deliberately: the frontend maps a rejected invoke to an error toast in most
        // callers (MonitorsView, DetailsDrawer, Tray, PlaybackBar), which would show a
        // spurious "could not set wallpaper" for an apply the user themselves superseded;
        // only AllWallpapersView sequence-guards its toast. A cancelled-style `Err` is safe
        // only once the frontend recognizes it (out of scope for this backend-only change).
        if !is_latest_apply(&monitor_id, ticket) {
            return Ok(());
        }
        apply_source(&app, &state, &photo, &monitor_id, &source).await?;
        // Bump while still holding the apply lock (scheduler contract): a cloned
        // draw rechecks the generation only after acquiring this same lock.
        crate::scheduler::note_manual_rotation(Some(&monitor_id), true);
    }
    Ok(())
}

#[tauri::command]
pub async fn monitor_update_property(
    app: AppHandle,
    state: State<'_, AppState>,
    wallpaper_id: String,
    prop_key: String,
    prop_value: Value,
) -> Result<(), String> {
    validate_property_update(&prop_key, &prop_value)?;
    // Serialize with in-flight applies of this wallpaper (showing *and* pending): an apply
    // snapshots the row/project before installing its runtime, and would otherwise overwrite
    // this update with stale values (or forward the pre-update snapshot after it).
    // Trim once at entry: the persisted key, the still-ours recheck
    // and the forwarded key must all be the same trimmed spelling —
    // persisting the raw padded key stored the value where no
    // trimmed-key reader ever finds it.
    let prop_key = prop_key.trim().to_string();
    // Trim the wallpaper id once at entry too: the write-target locks,
    // the persisted row key, the still-ours recheck and the forwarded
    // update must all key off the trimmed spelling (a padded id
    // locked no in-flight apply and persisted/forwarded where no
    // trimmed-key reader ever finds it).
    let wallpaper_id = wallpaper_id.trim().to_string();
    let (known_targets, mut _locks) = lock_wallpaper_write_targets(&state, &wallpaper_id).await;
    {
        let conn = state.db.lock();
        db::set_user_property(&conn, &wallpaper_id, &prop_key, &prop_value)?;
    }
    // Re-snapshot after the DB write: an apply that registered between the first snapshot
    // and the write is locked now, before the update is forwarded below, so its install
    // cannot land after the forward with stale values.
    let (locks, reacquired) =
        lock_new_wallpaper_write_targets(&state, &wallpaper_id, known_targets, _locks).await;
    _locks = locks;
    let key = prop_key;
    if reacquired {
        // The lock set grew after our DB write, so the locks were released and
        // re-acquired: a concurrent writer may have written (and forwarded) a newer
        // value during that window. Forward ours only if the DB still holds it.
        let still_ours = {
            let conn = state.db.lock();
            db::get_wallpaper(&conn, &wallpaper_id)?
                .is_some_and(|row| row.user_properties().get(&key) == Some(&prop_value))
        };
        if !still_ours {
            return Ok(());
        }
    }
    let scheme = key == crate::accent::SCHEME_COLOR_KEY;
    let mut changed = Map::new();
    changed.insert(key, prop_value);
    forward_properties(&state, &wallpaper_id, &changed).await;
    if scheme {
        crate::accent::refresh(&app);
    }
    Ok(())
}

#[tauri::command]
pub async fn monitor_update_adjustments(
    state: State<'_, AppState>,
    wallpaper_id: String,
    adjustments: UniversalAdjustments,
) -> Result<(), String> {
    let adjustments = adjustments.sanitized();
    // Trim the wallpaper id once at entry (see `monitor_update_property`):
    // locks, persisted row key, recheck and forward all use it.
    let wallpaper_id = wallpaper_id.trim().to_string();
    // Same serialization as property updates: never let an in-flight apply's stale snapshot
    // overwrite this write (or forward pre-write adjustments after it).
    let (known_targets, mut _locks) = lock_wallpaper_write_targets(&state, &wallpaper_id).await;
    {
        let conn = state.db.lock();
        db::set_adjustments(&conn, &wallpaper_id, &adjustments)?;
    }
    // As in `monitor_update_property`: wait out applies that registered during the write
    // before forwarding, so a stale install cannot overwrite this update afterwards.
    let (locks, reacquired) =
        lock_new_wallpaper_write_targets(&state, &wallpaper_id, known_targets, _locks).await;
    _locks = locks;
    if reacquired {
        // Released and re-acquired after growth: forward only if the DB still holds
        // our adjustments (a concurrent writer's newer value owns the forward).
        let (default_fit, _) = settings_modes(&state);
        let still_ours = {
            let conn = state.db.lock();
            db::get_wallpaper(&conn, &wallpaper_id)?
                .is_some_and(|row| row.adjustments(default_fit) == adjustments)
        };
        if !still_ours {
            return Ok(());
        }
    }
    let (_, transition) = settings_modes(&state);
    forward_adjustments(&state, &wallpaper_id, &adjustments, transition);
    Ok(())
}

#[tauri::command]
pub async fn playback_set_paused(
    app: AppHandle,
    state: State<'_, AppState>,
    monitor_id: Option<String>,
    paused: bool,
) -> Result<(), String> {
    apply_user_pause(&app, &state, monitor_id, paused)
}

/// Sets the user pause of one display (`Some`) or all displays (`None`), persists it and emits
/// `playback://pause-changed`. Shared by the IPC command, the tray menu and the global hotkey.
/// Unknown display ids are rejected.
pub(crate) fn apply_user_pause(
    app: &AppHandle,
    state: &AppState,
    monitor_id: Option<String>,
    paused: bool,
) -> Result<(), String> {
    if let Some(id) = &monitor_id {
        validate_monitor_id(id)?;
        ensure_live_monitor(app, id)?;
    }
    // Persist first (mirroring `monitor_set_volume`): if the write fails, the host
    // keeps the old pause instead of diverging from the database until restart, and
    // no host rollback is needed because the host was never touched. The DB lock is
    // held across persist + host setter, so two concurrent writers cannot interleave
    // persist-A, persist-B, host-B, host-A and leave host/DB diverged (and the
    // pause/volume seeders, which take the same lock, cannot apply a stale snapshot
    // over this write either).
    {
        let conn = state.db.lock();
        crate::controls::persist_pause(&conn, monitor_id.as_deref(), paused)
            .map_err(|err| err.to_string())?;
        state.host.set_user_paused(monitor_id.as_deref(), paused);
        // Emit *before releasing the lock*: emitting after the block let two
        // concurrent writers interleave persist-A, persist-B, emit-B, emit-A, so
        // listeners ended on A's stale pause. Under the lock, emit order is the
        // persist order. (`emit` only enqueues to the frontend; it does not call
        // back into the DB.)
        let _ = app.emit(
            EVENT_PLAYBACK_PAUSE_CHANGED,
            PlaybackPauseChanged { monitor_id, paused },
        );
    }
    Ok(())
}

pub(crate) fn ensure_live_monitor(app: &AppHandle, monitor_id: &str) -> Result<(), String> {
    if live_monitors(app).iter().any(|m| m.id == monitor_id) {
        Ok(())
    } else {
        Err(format!("Monitor '{monitor_id}' is not connected"))
    }
}

/// Per-display output volume `0..=1`; the played volume is the wallpaper's volume times this.
#[tauri::command]
pub async fn monitor_set_volume(
    app: AppHandle,
    state: State<'_, AppState>,
    monitor_id: String,
    volume: f32,
) -> Result<(), String> {
    validate_monitor_id(&monitor_id)?;
    let volume = crate::controls::validate_volume(volume)?;
    ensure_live_monitor(&app, &monitor_id)?;
    // Persist first: if the write fails the host keeps the old volume instead of diverging
    // from the database until restart. The DB lock is held across persist + host setter
    // (see `apply_user_pause`) so concurrent writers/seeders cannot leave host/DB
    // diverged by interleaving their persist and setter steps.
    {
        let mut conn = state.db.lock();
        // Route to the entry actually drawn: on a spanned secondary the
        // audible runtime lives on the span source, whose `monitor_volume`
        // governs playback — setting only the secondary's own entry would
        // leave the slider lying (persisted, but never heard). Resolve the
        // routed entry (the span source when this display draws via span,
        // the monitor itself otherwise) and persist/set both entries so the
        // persisted values, the host entries, and `monitors_list` reporting
        // (which resolves the same routed entry) stay consistent, including
        // after a later un-span. Both persists land in ONE transaction
        // (`persist_monitor_volumes_atomic`): two autocommit writes let the
        // routed write fail after the target committed, diverging DB/host
        // until restart. The host setters run only after the commit.
        let routed = state.host.routed_entry_id(&monitor_id);
        persist_monitor_volumes_atomic(&mut conn, &monitor_id, &routed, volume)?;
        state.host.set_monitor_volume(&monitor_id, volume);
        if routed != monitor_id {
            state.host.set_monitor_volume(&routed, volume);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_playlist_guard_is_visible_until_the_last_nested_guard_drops() {
        let outer = PendingPlaylistApplyGuard::register("TEST-PL-MON", "pl-1");
        assert_eq!(
            pending_apply_monitors_for_playlist("pl-1"),
            vec!["TEST-PL-MON".to_string()]
        );
        assert!(pending_apply_monitors_for_playlist("pl-other").is_empty());
        // Nested registration (apply_source -> show_playlist_item for one
        // apply) keeps the monitor pending until both guards drop.
        let inner = PendingPlaylistApplyGuard::register("TEST-PL-MON", "pl-1");
        drop(inner);
        assert_eq!(
            pending_apply_monitors_for_playlist("pl-1"),
            vec!["TEST-PL-MON".to_string()]
        );
        drop(outer);
        assert!(pending_apply_monitors_for_playlist("pl-1").is_empty());
    }

    #[test]
    fn companion_name_classification_folds_unicode_case_evasions() {
        // ſ (U+017F) upcases to S and ı (U+0131) to I on Windows/NTFS, so
        // these names resolve to loadable/executable ASCII extensions.
        assert!(is_executable_companion_name("helper.pſ1"));
        assert!(is_executable_companion_name("app.exe.confıg"));
        assert!(is_loadable_companion_name("lib.ſo"));
        assert!(is_executable_companion_name("APP.EXE"));
        // WSH scriptlets/components and .NET apphost companions bind.
        assert!(is_executable_companion_name("x.wsf"));
        assert!(is_executable_companion_name("x.sct"));
        assert!(is_executable_companion_name("x.wsc"));
        assert!(is_executable_companion_name("app.deps.json"));
        assert!(is_executable_companion_name("app.runtimeconfig.json"));
        assert!(is_executable_companion_name("app.runtimeconfig.dev.json"));
        // Non-native containers and interpreter scripts bind by name (magic
        // probing cannot see text/archive payloads).
        for ext in [
            "asar", "jar", "jnlp", "wasm", "pyc", "py", "lua", "luau", "tcl", "ahk", "au3", "awk",
            "kts", "groovy", "clj", "sc", "bsh", "nut", "as", "rb", "pl", "php", "phar", "jl", "r",
            "sh", "bash", "zsh", "ksh", "csh", "tcsh", "fish", "pck", "pak", "win", "pm", "luac",
        ] {
            assert!(
                is_executable_companion_name(&format!("helper.{ext}")),
                ".{ext} must be fingerprint-bound"
            );
            assert!(is_executable_companion_name(&format!(
                "HELPER.{}",
                ext.to_uppercase()
            )));
        }
        assert!(!is_executable_companion_name("notes.txt"));
        assert!(!is_executable_companion_name("xdeps.json"));
        assert!(!is_loadable_companion_name("readme.md"));
        // CPython startup companions and Node script extensions bind.
        assert!(is_executable_companion_name("site.pth"));
        assert!(is_executable_companion_name("._site.pth"));
        assert!(is_executable_companion_name("evil._pth"));
        assert!(is_executable_companion_name("main.cjs"));
        assert!(is_executable_companion_name("main.mjs"));
        assert!(is_executable_companion_name("MAIN.CJS"));
        assert!(is_executable_companion_name("MAIN.MJS"));
        // VB/VBA sources, PowerShell type/session data, Windows
        // Settings/App launch artefacts and Sandbox configs bind.
        for name in [
            "mod.vb",
            "mod.bas",
            "types.ps2xml",
            "session.psc2",
            "page.settingcontent-ms",
            "app.appcontent-ms",
            "sandbox.wsb",
            "MOD.VB",
            "SANDBOX.WSB",
        ] {
            assert!(is_executable_companion_name(name), "{name} must bind");
        }
        // Round-48 interpreter-script bindings: ClojureScript/shared
        // sources, Tcl modules, legacy Python bytecode, gawk programs
        // and Common Lisp sources.
        for name in [
            "app.cljs",
            "app.cljc",
            "mod.tm",
            "mod.pyo",
            "prog.gawk",
            "prog.lisp",
            "prog.lsp",
            "APP.CLJS",
            "APP.CLJC",
        ] {
            assert!(is_executable_companion_name(name), "{name} must bind");
        }
        assert!(is_executable_companion_name("view.jsx"));
        assert!(is_executable_companion_name("app.tsx"));
        assert!(is_executable_companion_name("VIEW.JSX"));
        assert!(is_executable_companion_name("APP.TSX"));
        // Loose Electron/NW.js manifests bind by exact basename only.
        assert!(is_executable_companion_name("package.json"));
        assert!(is_executable_companion_name("PACKAGE.JSON"));
        assert!(!is_executable_companion_name("other.json"));
        assert!(!is_executable_companion_name("xpackage.json"));
        assert!(!is_executable_companion_name("package.json.bak"));
        // Engine/game-runtime companions bind by name.
        for ext in [
            "ucas",
            "utoc",
            "rpy",
            "rpyc",
            "rpa",
            "zip",
            "7z",
            "cab",
            "msi",
            "ins",
            "isp",
            "msp",
            "uplugin",
            "uproject",
            "gd",
            "gdc",
            "gdextension",
            "qml",
            "qmlc",
            "jsc",
            "mtsx",
            "ctsx",
            "rar",
            "tar",
            "tgz",
            "gz",
            "xz",
            "bz2",
            "zst",
            "lz4",
            "wim",
            "esd",
            "vpk",
            "bsa",
            "rpym",
            "rpymc",
            "tscn",
            "tres",
            "scn",
            "res",
            "lnk",
            "url",
            "reg",
            "inf",
            "scf",
            "pif",
            "application",
            "appref-ms",
            "xbap",
            "xaml",
            "baml",
            "vsto",
            "appinstaller",
            "mst",
            "crx",
            "gdshader",
            "hlsl",
            "glsl",
            "wgsl",
            "cl",
            "ptx",
            "fx",
            "csx",
            "fsx",
            "uasset",
            "umap",
            "uexp",
            "html",
            "htm",
            "xhtml",
            "shtml",
            "mht",
            "mhtml",
            "svg",
            "asp",
            "aspx",
            "ascx",
            "ashx",
            "asax",
            "cshtml",
            "razor",
            "jsp",
            "jspx",
            "theme",
            "axaml",
            "ui",
            "rcc",
            "wat",
            "br",
            "lzma",
            "vert",
            "frag",
            "geom",
            "comp",
            "tcs",
            "tes",
            "mesh",
            "task",
            "rgen",
            "rint",
            "rahit",
            "rchit",
            "rmiss",
            "rcall",
            "glslv",
            "glslf",
            "shader",
            "cginc",
            "usf",
            "ush",
            "gdshaderinc",
            // Round-52 companions: AppleScript, SquashFS, compiled-lang
            // sources, niche interpreters, web templates, headers and
            // legacy Office documents.
            "scpt",
            "applescript",
            "snap",
            "sqsh",
            "squashfs",
            "pas",
            "dpr",
            "d",
            "fs",
            "asm",
            "s",
            "adb",
            "f90",
            "sol",
            "odin",
            "v",
            "nu",
            "xsh",
            "raku",
            "rakumod",
            "pm6",
            "wl",
            "wls",
            "ls",
            "moon",
            "gvy",
            "gy",
            "gsh",
            "fth",
            "ijs",
            "q",
            "st",
            "red",
            "bqn",
            "vue",
            "mdx",
            "svelte",
            "astro",
            "jinja2",
            "j2",
            "njk",
            "hbs",
            "mustache",
            "liquid",
            "haml",
            "slim",
            "eex",
            "heex",
            "hh",
            "hxx",
            "inl",
            "tpp",
            "cuh",
            "mli",
            "hrl",
            "fsi",
            "di",
            "resi",
            "doc",
            "xls",
            "ppt",
            "dot",
            "xlt",
            "pot",
        ] {
            assert!(
                is_executable_companion_name(&format!("helper.{ext}")),
                ".{ext} must be fingerprint-bound"
            );
            assert!(is_executable_companion_name(&format!(
                "HELPER.{}",
                ext.to_uppercase()
            )));
        }
        // `qt.conf` binds by exact basename only, like `package.json`.
        assert!(is_executable_companion_name("qt.conf"));
        assert!(is_executable_companion_name("QT.CONF"));
        assert!(!is_executable_companion_name("xqt.conf"));
        assert!(!is_executable_companion_name("qt.conf.bak"));
        assert!(!is_executable_companion_name("other.conf"));
        // `pyvenv.cfg` binds by exact basename only.
        assert!(is_executable_companion_name("pyvenv.cfg"));
        assert!(is_executable_companion_name("PYVENV.CFG"));
        assert!(!is_executable_companion_name("xpyvenv.cfg"));
        assert!(!is_executable_companion_name("pyvenv.cfg.bak"));
        assert!(!is_executable_companion_name("other.cfg"));
        // `qmldir` binds by exact basename only.
        assert!(is_executable_companion_name("qmldir"));
        assert!(is_executable_companion_name("QMLDIR"));
        assert!(!is_executable_companion_name("xqmldir"));
        assert!(!is_executable_companion_name("qmldir.bak"));
        assert!(!is_executable_companion_name("other.qmldir.txt"));
        // Round-52 exact-basename tool definitions bind by exact name
        // only (R51 leftovers `.kt`/`.library-ms` verified above/below).
        assert!(is_executable_companion_name("x.kt"));
        assert!(is_executable_companion_name("x.library-ms"));
        for name in [
            "Gemfile",
            "Rakefile",
            "Podfile",
            "Brewfile",
            "Vagrantfile",
            "Fastfile",
            "deno.json",
            "deno.jsonc",
            "GEMFILE",
            "DENO.JSONC",
        ] {
            assert!(is_executable_companion_name(name), "{name} must bind");
        }
        for name in [
            "xGemfile",
            "Gemfile.bak",
            "xdeno.json",
            "deno.json.bak",
            "other.jsonc",
        ] {
            assert!(!is_executable_companion_name(name), "{name} must not bind");
        }
    }

    #[test]
    fn pending_apply_guard_is_counted_per_monitor_wallpaper_pair() {
        // Slice-97 counted legs (the playlist guard's sibling): nested
        // guards for the same pair keep the monitor pending until the
        // last drops; a different wallpaper on the same monitor is
        // counted independently.
        let outer = PendingApplyGuard::register("TEST-PA-MON", "workshop:pa1");
        assert_eq!(
            pending_apply_monitors("workshop:pa1"),
            vec!["TEST-PA-MON".to_string()]
        );
        let inner = PendingApplyGuard::register("TEST-PA-MON", "workshop:pa1");
        drop(inner);
        assert_eq!(
            pending_apply_monitors("workshop:pa1"),
            vec!["TEST-PA-MON".to_string()],
            "one nested drop must not clear the outer guard"
        );
        let other = PendingApplyGuard::register("TEST-PA-MON", "workshop:pa2");
        drop(outer);
        assert!(
            pending_apply_monitors("workshop:pa1").is_empty(),
            "dropping the last pa1 guard clears only pa1"
        );
        assert_eq!(
            pending_apply_monitors("workshop:pa2"),
            vec!["TEST-PA-MON".to_string()]
        );
        drop(other);
        assert!(pending_apply_monitors("workshop:pa2").is_empty());
    }

    #[test]
    fn loadable_magic_covers_zip_and_rpyc_headers() {
        // LuaJIT bytecode (ESC 'L' 'J') binds regardless of name, like
        // plain Lua chunks (ESC 'L' 'u' 'a').
        // Round-52 magics: SquashFS (both byte orders) and compiled
        // AppleScript bind regardless of name.
        assert!(bytes_have_loadable_magic(b"hsqs\x03\x00\x00\x00"));
        assert!(bytes_have_loadable_magic(b"sqsh\x00\x00\x00\x03"));
        assert!(bytes_have_loadable_magic(&[
            0x00, b'F', b'n', b'd', b'r', 0x00, 0x80
        ]));
        assert!(bytes_have_loadable_magic(&[0x1b, b'L', b'J', 0x02, 0x08]));
        assert!(bytes_have_loadable_magic(b"\x1bLua\x54rest"));
        assert!(!bytes_have_loadable_magic(&[0x1b, b'L']));
        assert!(bytes_have_loadable_magic(b"PK\x03\x04rest"));
        assert!(bytes_have_loadable_magic(b"PK\x05\x06rest"));
        assert!(bytes_have_loadable_magic(b"PK\x07\x08rest"));
        assert!(bytes_have_loadable_magic(b"RENPY RPC2\0\0\0"));
        assert!(bytes_have_loadable_magic(b"RPA-3.0 \0\0\0\0"));
        assert!(bytes_have_loadable_magic(&[
            0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c, 0, 0
        ]));
        assert!(bytes_have_loadable_magic(b"MSCF\0\0\0\0"));
        // Archive magics bind regardless of name.
        assert!(bytes_have_loadable_magic(b"Rar!\x1a\x07\x00rest"));
        assert!(bytes_have_loadable_magic(b"Rar!\x1a\x07\x01\x00rest"));
        assert!(bytes_have_loadable_magic(&[0x1f, 0x8b, 0x08, 0x00]));
        assert!(bytes_have_loadable_magic(&[
            0xfd, b'7', b'z', b'X', b'Z', 0x00
        ]));
        assert!(bytes_have_loadable_magic(b"BZh9rest"));
        assert!(!bytes_have_loadable_magic(b"BZh0rest"));
        assert!(bytes_have_loadable_magic(&[0x28, 0xb5, 0x2f, 0xfd]));
        assert!(bytes_have_loadable_magic(&[0x04, 0x22, 0x4d, 0x18]));
        assert!(bytes_have_loadable_magic(b"MSWIM\0\0\0rest"));
        // SWF signatures (uncompressed/zlib/LZMA) bind regardless of name.
        assert!(bytes_have_loadable_magic(b"FWS\x05rest"));
        assert!(bytes_have_loadable_magic(b"CWS\x05rest"));
        assert!(bytes_have_loadable_magic(b"ZWS\x05rest"));
        // tar: ustar at offset 257 within a 512-byte header block.
        let mut tar = vec![0u8; 512];
        tar[257..262].copy_from_slice(b"ustar");
        assert!(bytes_have_loadable_magic(&tar));
        assert!(!bytes_have_loadable_magic(&vec![0u8; 512]));
        // Game archive magics.
        assert!(bytes_have_loadable_magic(b"PACKrest"));
        assert!(bytes_have_loadable_magic(b"BSA\x03\x00\x00\x00rest"));
        // Godot text/binary resource magics.
        assert!(bytes_have_loadable_magic(b"[gd_scene load_steps=1]"));
        assert!(bytes_have_loadable_magic(
            b"[gd_resource type=\"Resource\"]"
        ));
        assert!(bytes_have_loadable_magic(b"RSCCrest"));
        assert!(bytes_have_loadable_magic(b"RSRCrest"));
        // Godot packs and Unity bundles bind regardless of name.
        assert!(bytes_have_loadable_magic(b"GDPCrest"));
        assert!(bytes_have_loadable_magic(b"UnityFS\0rest"));
        // Chrome extension (`Cr24`) and UE package tag
        // (`0x9E2A83C1` little-endian) headers bind regardless of name.
        assert!(bytes_have_loadable_magic(b"Cr24rest"));
        assert!(bytes_have_loadable_magic(&[0xC1, 0x83, 0x2A, 0x9E, 0x00]));
        assert!(!bytes_have_loadable_magic(&[0xC1, 0x83, 0x2A, 0x9F, 0x00]));
        // SPIR-V in both byte orders, and DXBC shader blobs.
        assert!(bytes_have_loadable_magic(&[0x03, 0x02, 0x23, 0x07, 0x00]));
        assert!(bytes_have_loadable_magic(&[0x07, 0x23, 0x02, 0x03, 0x00]));
        assert!(bytes_have_loadable_magic(b"DXBCrest"));
        // cpio (all three ASCII magics), compress and ITSF bind.
        assert!(bytes_have_loadable_magic(b"070701rest"));
        assert!(bytes_have_loadable_magic(b"070702rest"));
        assert!(bytes_have_loadable_magic(b"070707rest"));
        assert!(!bytes_have_loadable_magic(b"070700rest"));
        assert!(bytes_have_loadable_magic(&[0x1f, 0x9d, 0x90, 0x00]));
        assert!(bytes_have_loadable_magic(b"ITSFrest"));
        // MSI's OLE compound magic alone does not bind: too widely shared.
        assert!(!bytes_have_loadable_magic(&[
            0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1
        ]));
        assert!(!bytes_have_loadable_magic(b"PKplain text"));
        assert!(!bytes_have_loadable_magic(b"RENPY RPC1"));
        assert!(!bytes_have_loadable_magic(b"just some text"));
        // Valve Pak signature is `0x55AA1234` LE (`34 12 AA 55`), not
        // `PACK` (Quake); Bethesda BA2/plugin magics bind likewise.
        assert!(bytes_have_loadable_magic(&[0x34, 0x12, 0xaa, 0x55, 0x00]));
        assert!(bytes_have_loadable_magic(b"BTDXrest"));
        assert!(bytes_have_loadable_magic(b"TES4rest"));
        assert!(bytes_have_loadable_magic(b"PACKrest")); // Quake Pak
                                                         // Disk-image start magics bind renamed copies.
        assert!(bytes_have_loadable_magic(b"vhdxfile"));
        assert!(bytes_have_loadable_magic(b"conectixrest"));
        assert!(!bytes_have_loadable_magic(b"QFBarest"));
        assert!(bytes_have_loadable_magic(&[b'Q', b'F', b'I', 0xfb, 0x00]));
        assert!(bytes_have_loadable_magic(b"KDMVrest"));
        // VDI signature `0x7F10DABE` at offset 64 (not at file start).
        let mut vdi = vec![0u8; 68];
        vdi[64..68].copy_from_slice(&[0x7f, 0x10, 0xda, 0xbe]);
        assert!(bytes_have_loadable_magic(&vdi));
    }

    #[test]
    fn round41_companion_bindings_cover_new_extensions_and_configs() {
        for ext in [
            "shtm",
            "mhtm",
            "phtml",
            "php3",
            "php4",
            "php5",
            "asmx",
            "svc",
            "master",
            "asa",
            "cfm",
            "cfc",
            "jspf",
            "tag",
            "xsl",
            "xslt",
            "iso",
            "vhd",
            "vhdx",
            "img",
            "qcow2",
            "vmdk",
            "vdi",
            "dmg",
            "osdx",
            "search-ms",
            "cs",
            "go",
            "rs",
            "swift",
            "cg",
            "ba2",
            "esp",
            "esm",
            "esl",
            "pex",
            "psc",
            "java",
            "scala",
        ] {
            assert!(
                is_executable_companion_name(&format!("payload.{ext}")),
                ".{ext} must bind"
            );
            assert!(
                is_executable_companion_name(&format!("PAYLOAD.{}", ext.to_uppercase())),
                ".{} must bind case-insensitively",
                ext.to_uppercase()
            );
        }
        // Exact-basename server configs bind; near misses do not.
        assert!(is_executable_companion_name(".htaccess"));
        assert!(is_executable_companion_name("php.ini"));
        assert!(is_executable_companion_name(".user.ini"));
        assert!(!is_executable_companion_name("x.htaccess"));
        assert!(!is_executable_companion_name("myphp.ini"));
        assert!(!is_executable_companion_name("user.ini"));
    }

    #[test]
    fn round44_ar_wad_and_rdp_bindings() {
        for ext in ["rdp", "a", "deb", "lib", "wad"] {
            assert!(
                is_executable_companion_name(&format!("payload.{ext}")),
                ".{ext} must bind"
            );
            assert!(
                is_executable_companion_name(&format!("PAYLOAD.{}", ext.to_uppercase())),
                ".{} must bind case-insensitively",
                ext.to_uppercase()
            );
        }
        assert!(bytes_have_loadable_magic(b"!<arch>\nrest"));
        assert!(bytes_have_loadable_magic(b"!<thin>\nrest"));
        assert!(!bytes_have_loadable_magic(b"!<arch>rest"));
        for magic in [b"IWAD" as &[u8], b"PWAD", b"WAD2", b"WAD3"] {
            assert!(bytes_have_loadable_magic(magic), "{magic:?} must bind");
        }
        assert!(!bytes_have_loadable_magic(b"IWAXrest"));
        assert!(!bytes_have_loadable_magic(b"WAD9rest"));
    }

    #[test]
    fn round47_companion_bindings_cover_new_extensions_and_magics() {
        for ext in [
            "desktop", "c", "cc", "cpp", "cxx", "h", "hpp", "m", "mm", "obj", "rpm", "pkg", "odex",
            "vdex", "scm", "ss", "rkt", "el", "ml", "sml", "sed", "ex", "erl", "es",
            // Already bound in round 46 — pinned here against regression.
            "beam", "dex",
        ] {
            assert!(
                is_executable_companion_name(&format!("payload.{ext}")),
                ".{ext} must bind"
            );
            assert!(
                is_executable_companion_name(&format!("PAYLOAD.{}", ext.to_uppercase())),
                ".{} must bind case-insensitively",
                ext.to_uppercase()
            );
        }
        // RPM lead magic and XAR (`xar!`) package magic bind renamed
        // copies; odex (`dey\n`) / vdex magics likewise.
        assert!(bytes_have_loadable_magic(&[0xED, 0xAB, 0xEE, 0xDB, 0x00]));
        assert!(bytes_have_loadable_magic(b"xar!rest"));
        assert!(bytes_have_loadable_magic(b"dey\nrest"));
        assert!(bytes_have_loadable_magic(b"vdexrest"));
        assert!(!bytes_have_loadable_magic(&[0xED, 0xAB, 0xEE, 0xDC, 0x00]));
        assert!(!bytes_have_loadable_magic(b"xar?rest"));
        assert!(!bytes_have_loadable_magic(b"dexrest"));
    }

    #[test]
    fn application_type_classifier_trims_and_folds_case() {
        // The canonical classifier's spellings: a stored
        // `" Application "` row is an Application wallpaper for the
        // trust/playability gates too, not some other type.
        assert!(is_application_wallpaper_type("application"));
        assert!(is_application_wallpaper_type(" Application "));
        assert!(is_application_wallpaper_type("APPLICATION"));
        assert!(!is_application_wallpaper_type("web"));
        assert!(!is_application_wallpaper_type("applications"));
        assert!(!is_application_wallpaper_type(""));
    }

    #[test]
    fn reported_source_follows_the_drawn_entry_for_a_spanned_secondary() {
        fn runtime(
            source: WallpaperSource,
            wallpaper_id: Option<&str>,
            generation: u64,
        ) -> crate::host::MonitorRuntime {
            crate::host::MonitorRuntime {
                source,
                wallpaper_id: wallpaper_id.map(str::to_string),
                generation,
                ..Default::default()
            }
        }
        let mut snapshot: HashMap<String, crate::host::MonitorRuntime> = HashMap::new();
        // Span source SRC installs a workshop wallpaper; secondary SEC's own
        // stale entry still names a different one.
        snapshot.insert(
            "SRC".into(),
            runtime(
                WallpaperSource::Workshop {
                    wallpaper_id: "drawn".into(),
                },
                Some("drawn"),
                3,
            ),
        );
        snapshot.insert(
            "SEC".into(),
            runtime(
                WallpaperSource::Workshop {
                    wallpaper_id: "stale".into(),
                },
                Some("stale"),
                2,
            ),
        );
        let mut sources: HashMap<String, WallpaperSource> = HashMap::new();
        sources.insert(
            "SEC".into(),
            WallpaperSource::Workshop {
                wallpaper_id: "stale".into(),
            },
        );
        sources.insert("SRC".into(), WallpaperSource::PhotoApi);
        // Spanned secondary reports the routed (drawn) source/wallpaper.
        let (source, wallpaper) =
            reported_drawn_source_wallpaper(&snapshot, &sources, "SEC", "SRC");
        assert_eq!(
            source,
            WallpaperSource::Workshop {
                wallpaper_id: "drawn".into(),
            }
        );
        assert_eq!(wallpaper.as_deref(), Some("drawn"));
        // Unrouted monitor reports its own entry.
        let (source, wallpaper) =
            reported_drawn_source_wallpaper(&snapshot, &sources, "SEC", "SEC");
        assert_eq!(
            source,
            WallpaperSource::Workshop {
                wallpaper_id: "stale".into(),
            }
        );
        assert_eq!(wallpaper.as_deref(), Some("stale"));
        // Generation-0 drawn entry: fall back to the drawn entry's persisted
        // source (SRC's PhotoApi), never the secondary's own persisted one.
        snapshot.insert("SRC".into(), runtime(WallpaperSource::default(), None, 0));
        let (source, wallpaper) =
            reported_drawn_source_wallpaper(&snapshot, &sources, "SEC", "SRC");
        assert_eq!(source, WallpaperSource::PhotoApi);
        assert_eq!(wallpaper, None);
    }

    #[test]
    fn routed_volume_persists_both_entries_in_one_transaction() {
        let mut conn = crate::state::test_db();
        persist_monitor_volumes_atomic(&mut conn, "MON-A", "MON-B", 0.5).unwrap();
        let volumes = crate::controls::load_monitor_volumes(&conn);
        assert_eq!(volumes.get("MON-A"), Some(&0.5));
        assert_eq!(volumes.get("MON-B"), Some(&0.5));

        // A failure of the routed write must roll the target write back too:
        // both persists are one transaction, committed only at the end.
        crate::controls::persist_monitor_volume(&conn, "MON-A", 0.25).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_routed_volume
             BEFORE UPDATE ON settings
             WHEN NEW.key = 'monitor_volumes' AND NEW.value_json LIKE '%MON-B%'
                 AND NEW.value_json LIKE '%0.5%'
             BEGIN SELECT RAISE(ABORT, 'boom'); END;",
        )
        .unwrap();
        assert!(persist_monitor_volumes_atomic(&mut conn, "MON-A", "MON-B", 0.5).is_err());
        let volumes = crate::controls::load_monitor_volumes(&conn);
        assert_eq!(
            volumes.get("MON-A"),
            Some(&0.25),
            "the target write must roll back with the failed routed write"
        );
    }

    #[test]
    fn rollback_source_persist_checks_and_restores_photo_atomically() {
        let state = AppState::new(
            crate::state::test_db(),
            std::env::temp_dir(),
            reqwest::Client::new(),
        );
        // Preferred source whose backing row is gone: falls back to PhotoApi
        // in the same transaction, restoring the previous photo assignment.
        let missing = WallpaperSource::Workshop {
            wallpaper_id: "workshop:gone".into(),
        };
        let chosen =
            persist_monitor_source_checked_with_photo(&state, "MON-1", &missing, Some("photo-1"))
                .unwrap();
        assert_eq!(chosen, WallpaperSource::PhotoApi);
        {
            let conn = state.db.lock();
            let sources = db::monitor_sources(&conn).unwrap();
            assert_eq!(sources.get("MON-1"), Some(&WallpaperSource::PhotoApi));
            let current: String = conn
                .query_row(
                    "SELECT current_photo_id FROM monitor_assignments WHERE monitor_id = 'MON-1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(current, "photo-1");
        }
        // Preferred source that still exists (a playlist row): persisted as-is.
        {
            let conn = state.db.lock();
            db::save_playlist(
                &conn,
                Playlist {
                    playlist_id: "pl-1".into(),
                    name: "P".into(),
                    mode: crate::models::PlaylistMode::Mixed,
                    interval_seconds: 900,
                    transition: None,
                    items: vec![PlaylistItem::PhotoApiDraw],
                },
            )
            .unwrap();
        }
        let playlist = WallpaperSource::Playlist {
            playlist_id: "pl-1".into(),
        };
        let chosen =
            persist_monitor_source_checked_with_photo(&state, "MON-1", &playlist, Some("photo-2"))
                .unwrap();
        assert_eq!(chosen, playlist);
        {
            let conn = state.db.lock();
            let sources = db::monitor_sources(&conn).unwrap();
            assert_eq!(sources.get("MON-1"), Some(&playlist));
            let current: String = conn
                .query_row(
                    "SELECT current_photo_id FROM monitor_assignments WHERE monitor_id = 'MON-1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(current, "photo-2");
        }
    }

    #[test]
    fn rollback_persisted_monitor_source_restores_source_and_photo() {
        // Slice-97 leg: the Application-arm rollback restores the
        // predecessor source AND its captured `current_photo_id` in
        // one transaction (the installed persist cleared it), while
        // a newer choice that landed after the install is untouched,
        // and a predecessor whose backing row is gone falls back to
        // PhotoApi with the photo id still restored alongside.
        let state = AppState::new(
            crate::state::test_db(),
            std::env::temp_dir(),
            reqwest::Client::new(),
        );
        {
            let conn = state.db.lock();
            db::save_playlist(
                &conn,
                Playlist {
                    playlist_id: "pl-rb".into(),
                    name: "P".into(),
                    mode: crate::models::PlaylistMode::Mixed,
                    interval_seconds: 900,
                    transition: None,
                    items: vec![PlaylistItem::PhotoApiDraw],
                },
            )
            .unwrap();
        }
        let playlist = WallpaperSource::Playlist {
            playlist_id: "pl-rb".into(),
        };
        let installed = WallpaperSource::Workshop {
            wallpaper_id: "workshop:42".into(),
        };
        let seed_installed = |state: &AppState| {
            let conn = state.db.lock();
            db::set_monitor_source(&conn, "MON-1", &playlist).unwrap();
            conn.execute(
                "UPDATE monitor_assignments SET current_photo_id = 'photo-9' WHERE monitor_id = 'MON-1'",
                [],
            )
            .unwrap();
            // The Application install persist (clears the photo id).
            db::set_monitor_source(&conn, "MON-1", &installed).unwrap();
        };
        let read_back = |state: &AppState| {
            let conn = state.db.lock();
            let source = db::monitor_sources(&conn)
                .unwrap()
                .get("MON-1")
                .cloned()
                .unwrap_or_default();
            let photo: Option<String> = conn
                .query_row(
                    "SELECT current_photo_id FROM monitor_assignments WHERE monitor_id = 'MON-1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            (source, photo)
        };
        // Happy path: predecessor + its photo both restored.
        seed_installed(&state);
        assert_eq!(read_back(&state), (installed.clone(), None));
        rollback_persisted_monitor_source(&state, "MON-1", &installed, &playlist, Some("photo-9"));
        assert_eq!(
            read_back(&state),
            (playlist.clone(), Some("photo-9".to_string())),
            "rollback restores the predecessor source and its photo assignment together"
        );
        // A newer choice landed after the install: rollback stands down.
        seed_installed(&state);
        {
            let conn = state.db.lock();
            db::set_monitor_source(&conn, "MON-1", &WallpaperSource::PhotoApi).unwrap();
        }
        rollback_persisted_monitor_source(&state, "MON-1", &installed, &playlist, Some("photo-9"));
        assert_eq!(
            read_back(&state).0,
            WallpaperSource::PhotoApi,
            "a newer persisted choice is never overwritten by the rollback"
        );
        // Predecessor backing row gone: PhotoApi fallback, photo restored.
        seed_installed(&state);
        let gone = WallpaperSource::Workshop {
            wallpaper_id: "workshop:gone".into(),
        };
        rollback_persisted_monitor_source(&state, "MON-1", &installed, &gone, Some("photo-9"));
        assert_eq!(
            read_back(&state),
            (WallpaperSource::PhotoApi, Some("photo-9".to_string()))
        );
    }

    #[test]
    fn persist_expected_aborts_when_db_source_moved_since_read() {
        let state = AppState::new(
            crate::state::test_db(),
            std::env::temp_dir(),
            reqwest::Client::new(),
        );
        {
            let conn = state.db.lock();
            db::save_playlist(
                &conn,
                Playlist {
                    playlist_id: "pl-exp".into(),
                    name: "P".into(),
                    mode: crate::models::PlaylistMode::Mixed,
                    interval_seconds: 900,
                    transition: None,
                    items: vec![PlaylistItem::PhotoApiDraw],
                },
            )
            .unwrap();
        }
        let playlist = WallpaperSource::Playlist {
            playlist_id: "pl-exp".into(),
        };
        // Seed a current photo assignment under PhotoApi.
        persist_monitor_source_checked(&state, "MON-1", &WallpaperSource::PhotoApi).unwrap();
        {
            let conn = state.db.lock();
            conn.execute(
                "UPDATE monitor_assignments SET current_photo_id = 'photo-9' WHERE monitor_id = 'MON-1'",
                [],
            )
            .unwrap();
        }
        // Expected matches the DB (PhotoApi): the playlist persist lands
        // and preserves the photo assignment.
        persist_playlist_source_preserving_photo_expected(
            &state,
            "MON-1",
            "pl-exp",
            Some(&WallpaperSource::PhotoApi),
        )
        .unwrap();
        {
            let conn = state.db.lock();
            assert_eq!(
                db::monitor_sources(&conn).unwrap().get("MON-1"),
                Some(&playlist)
            );
            let current: String = conn
                .query_row(
                    "SELECT current_photo_id FROM monitor_assignments WHERE monitor_id = 'MON-1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(current, "photo-9");
        }
        // Expected is stale (PhotoApi was read before the playlist
        // persist landed): the conditional persist aborts and the
        // newer persisted choice stands untouched.
        let err = persist_monitor_source_checked_expected(
            &state,
            "MON-1",
            &WallpaperSource::PhotoApi,
            Some(&WallpaperSource::PhotoApi),
        )
        .unwrap_err();
        assert!(err.starts_with(PERSIST_SOURCE_CHANGED), "{err}");
        {
            let conn = state.db.lock();
            assert_eq!(
                db::monitor_sources(&conn).unwrap().get("MON-1"),
                Some(&playlist),
                "stale candidate must not overwrite the newer choice"
            );
        }
        // The preserving persist aborts the same way, changing nothing.
        let err = persist_playlist_source_preserving_photo_expected(
            &state,
            "MON-1",
            "pl-exp",
            Some(&WallpaperSource::PhotoApi),
        )
        .unwrap_err();
        assert!(err.starts_with(PERSIST_SOURCE_CHANGED), "{err}");
        {
            let conn = state.db.lock();
            assert_eq!(
                db::monitor_sources(&conn).unwrap().get("MON-1"),
                Some(&playlist)
            );
            let current: String = conn
                .query_row(
                    "SELECT current_photo_id FROM monitor_assignments WHERE monitor_id = 'MON-1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(current, "photo-9");
        }
        // Expected matches again: the conditional persist lands.
        persist_monitor_source_checked_expected(
            &state,
            "MON-1",
            &WallpaperSource::PhotoApi,
            Some(&playlist),
        )
        .unwrap();
        {
            let conn = state.db.lock();
            assert_eq!(
                db::monitor_sources(&conn).unwrap().get("MON-1"),
                Some(&WallpaperSource::PhotoApi)
            );
        }
    }

    #[test]
    fn playlist_persist_for_photo_draw_preserves_current_photo() {
        let state = AppState::new(
            crate::state::test_db(),
            std::env::temp_dir(),
            reqwest::Client::new(),
        );
        {
            let conn = state.db.lock();
            db::save_playlist(
                &conn,
                Playlist {
                    playlist_id: "pl-draw".into(),
                    name: "P".into(),
                    mode: crate::models::PlaylistMode::Mixed,
                    interval_seconds: 900,
                    transition: None,
                    items: vec![PlaylistItem::PhotoApiDraw],
                },
            )
            .unwrap();
            // A PhotoApi source currently showing photo-9 (the resume case).
            db::set_monitor_source(&conn, "MON-1", &WallpaperSource::PhotoApi).unwrap();
            conn.execute(
                "UPDATE monitor_assignments SET current_photo_id = 'photo-9' WHERE monitor_id = 'MON-1'",
                [],
            )
            .unwrap();
        }
        persist_playlist_source_preserving_photo(&state, "MON-1", "pl-draw").unwrap();
        {
            let conn = state.db.lock();
            let sources = db::monitor_sources(&conn).unwrap();
            assert_eq!(
                sources.get("MON-1"),
                Some(&WallpaperSource::Playlist {
                    playlist_id: "pl-draw".into()
                })
            );
            let current: String = conn
                .query_row(
                    "SELECT current_photo_id FROM monitor_assignments WHERE monitor_id = 'MON-1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                current, "photo-9",
                "the persisted photo must survive the Playlist persist so resume re-shows it"
            );
        }
        // A missing playlist fails closed and persists nothing.
        assert!(persist_playlist_source_preserving_photo(&state, "MON-1", "pl-gone").is_err());
        let conn = state.db.lock();
        let sources = db::monitor_sources(&conn).unwrap();
        assert_eq!(
            sources.get("MON-1"),
            Some(&WallpaperSource::Playlist {
                playlist_id: "pl-draw".into()
            })
        );
    }

    #[test]
    fn forward_adjustments_preserves_each_shadowed_secondarys_transition_secs() {
        // SRC (span source) shows w1 via a crossfade playlist (2.5s); two
        // secondaries installed their own playlists (blur-dissolve 1s and
        // liquid-glass 2s — deliberately different transition types, so a
        // stash written snapshot captured from a sibling's routed write
        // cannot masquerade as this secondary's own) before span mode made
        // SRC the drawn entry. A global-crossfade adjustments forward must
        // restore each secondary's own transition length/mode from the stash
        // written by its routed fixup, and put SRC's own 2.5s back — never a
        // sibling's or the source's length.
        let state = AppState::new(
            crate::state::test_db(),
            std::env::temp_dir(),
            reqwest::Client::new(),
        );
        let save = |id: &str, kind: &str, secs: f32| {
            let conn = state.db.lock();
            db::save_playlist(
                &conn,
                Playlist {
                    playlist_id: id.into(),
                    name: id.into(),
                    mode: crate::models::PlaylistMode::Mixed,
                    interval_seconds: 900,
                    transition: Some(crate::models::PlaylistTransition {
                        transition_type: kind.into(),
                        duration_seconds: secs,
                    }),
                    items: vec![PlaylistItem::Workshop {
                        wallpaper_id: "w1".into(),
                    }],
                },
            )
            .unwrap();
        };
        save("src-pl", "crossfade", 2.5);
        save("sec-pl", "blur_dissolve", 1.0);
        save("sec2-pl", "liquid_glass", 2.0);

        let scene = || {
            crate::host::ActiveRuntime::Scene(crate::host::SceneDescriptor {
                install_dir: PathBuf::new(),
                core_assets_dir: PathBuf::new(),
                scene_file: String::new(),
                content_revision: 0,
                user_properties_json: String::new(),
            })
        };
        let host = &state.host;
        let install = |id: &str, playlist: &str, kind: IpcTransitionType, secs: f32| {
            host.set_source(
                id,
                WallpaperSource::Playlist {
                    playlist_id: playlist.into(),
                },
                Some("w1".into()),
                UniversalAdjustments::default().compositor_uniforms(kind),
            );
            host.set_transition_secs(id, Some(secs));
            host.set_runtime(id, scene(), UniversalAdjustments::default(), false);
        };
        install("SRC", "src-pl", IpcTransitionType::Crossfade, 2.5);
        install("SEC", "sec-pl", IpcTransitionType::BlurDissolve, 1.0);
        install("SEC2", "sec2-pl", IpcTransitionType::LiquidGlass, 2.0);
        host.set_span_source(Some("SRC".into()));

        let adjusted = UniversalAdjustments::default();
        forward_adjustments(&state, "w1", &adjusted, IpcTransitionType::Crossfade);

        let sec = host.monitor("SEC").unwrap();
        assert_eq!(sec.transition_secs, Some(1.0), "SEC keeps its own 1s");
        assert_eq!(
            sec.source,
            WallpaperSource::Playlist {
                playlist_id: "sec-pl".into()
            }
        );
        assert_eq!(
            sec.uniforms.transition_mode,
            truongpaper_renderer::TransitionMode::BlurDissolve as u32
        );
        let sec2 = host.monitor("SEC2").unwrap();
        assert_eq!(sec2.transition_secs, Some(2.0), "SEC2 keeps its own 2s");
        assert_eq!(
            sec2.uniforms.transition_mode,
            truongpaper_renderer::TransitionMode::LiquidGlass as u32,
            "SEC2 keeps its own liquid-glass mode, not SEC's blur-dissolve"
        );
        let src = host.monitor("SRC").unwrap();
        assert_eq!(src.transition_secs, Some(2.5), "SRC keeps its own 2.5s");
        assert_eq!(
            src.uniforms.transition_mode,
            truongpaper_renderer::TransitionMode::Crossfade as u32
        );
    }

    #[test]
    fn only_the_newest_queued_apply_runs() {
        let first = take_apply_ticket("TEST-APPLY");
        let second = take_apply_ticket("TEST-APPLY");
        assert!(!is_latest_apply("TEST-APPLY", first));
        assert!(is_latest_apply("TEST-APPLY", second));
        assert!(!is_latest_apply("TEST-OTHER", 0));
    }

    #[test]
    fn monitor_ids_are_unique_and_named() {
        let ids = assign_monitor_ids(&[
            Some("LG UltraFine".into()),
            None,
            Some("LG UltraFine".into()),
            Some("  ".into()),
            Some("\\\\.\\DISPLAY1".into()),
        ]);
        assert_eq!(
            ids,
            vec![
                "LG UltraFine".to_string(),
                "DISPLAY-2".into(),
                "LG UltraFine #2".into(),
                "DISPLAY-4".into(),
                "\\\\.\\DISPLAY1".into(),
            ]
        );
    }

    #[test]
    fn macos_fallback_bases_distinguish_identical_models_by_position() {
        let geom = [
            DisplayGeom {
                width: 2560,
                height: 1440,
                x: 0,
                y: 0,
                scale_factor: 2.0,
            },
            DisplayGeom {
                width: 2560,
                height: 1440,
                x: 2560,
                y: 0,
                scale_factor: 2.0,
            },
        ];
        let names = vec![
            Some("Studio Display".to_string()),
            Some("Studio Display".into()),
        ];
        let bases = macos_fallback_id_bases(&names, &geom);
        assert_ne!(bases[0], bases[1], "identical models keep distinct bases");
        // Order-independent: each panel's base follows its geometry, so
        // unplugging the twin cannot rename the survivor.
        let swapped = macos_fallback_id_bases(&names, &[geom[1], geom[0]]);
        assert_eq!(swapped[0], bases[1]);
        assert_eq!(swapped[1], bases[0]);
    }

    #[test]
    fn display_matching_requires_a_unique_perfect_match() {
        // Two identical-size displays side by side: unique under either
        // Y convention (top-left here).
        let logical = [(0.0, 0.0, 1280.0, 800.0), (1280.0, 0.0, 1280.0, 800.0)];
        let cg = [(1280.0, 0.0, 1280.0, 800.0), (0.0, 0.0, 1280.0, 800.0)];
        assert_eq!(match_displays_to_cg(&logical, &cg, 800.0), Some(vec![1, 0]));
        // Bottom-left-origin logical rects (flipped Y) also match.
        let flipped = [(0.0, 0.0, 1280.0, 800.0), (1280.0, 800.0, 1280.0, 800.0)];
        let cg2 = [(0.0, 800.0, 1280.0, 800.0), (1280.0, 0.0, 1280.0, 800.0)];
        assert_eq!(
            match_displays_to_cg(&flipped, &cg2, 1600.0),
            Some(vec![0, 1])
        );
        // Mirrored displays share bounds: ambiguous, never guessed.
        let mirrored = [(0.0, 0.0, 1280.0, 800.0), (0.0, 0.0, 1280.0, 800.0)];
        assert_eq!(match_displays_to_cg(&mirrored, &mirrored, 800.0), None);
        // Count mismatch never matches.
        assert_eq!(match_displays_to_cg(&logical, &cg[..1], 800.0), None);
        assert_eq!(match_displays_to_cg(&[], &[], 800.0), None);
    }

    #[test]
    fn logical_rect_and_orientation() {
        let m = LiveMonitor {
            id: "A".into(),
            name: "A".into(),
            width: 2880,
            height: 5120,
            x: -2880,
            y: 0,
            scale_factor: 2.0,
            is_primary: false,
        };
        assert!(m.is_portrait());
        assert_eq!(m.logical_rect(), (-1440.0, 0.0, 1440.0, 2560.0));
    }

    #[cfg(unix)]
    #[test]
    fn directory_listing_through_handle_lists_only_regular_files() {
        let root = std::env::temp_dir().join(format!("truongpaper-dirlist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a.txt"), b"a").unwrap();
        std::fs::write(root.join("sub/b.txt"), b"b").unwrap();
        std::os::unix::fs::symlink(root.join("a.txt"), root.join("link.txt")).unwrap();
        // Production passes a canonicalized dir (the no-follow walk refuses symlink
        // components such as macOS's `/var` -> `/private/var`).
        let root = root.canonicalize().unwrap();
        // Production captures the identity before opening the handle.
        let expected = {
            use std::os::unix::fs::MetadataExt as _;
            let meta = std::fs::metadata(&root).unwrap();
            Some((meta.dev(), meta.ino()))
        };
        let handle = open_directory_no_follow(&root).unwrap();
        let mut entry_budget = 0usize;
        let mut names =
            list_directory_file_names(&handle, &root, expected, &mut entry_budget).unwrap();
        names.sort();
        // Regular files only: no subdirectories, no `.`/`..`, no symlinks.
        assert_eq!(names, vec!["a.txt".to_string()]);
        drop(handle);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn directory_property_dot_and_dot_sub_map_to_root_and_sub_listings() {
        let root = std::env::temp_dir().join(format!("truongpaper-dirprop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("index.html"), b"x").unwrap();
        std::fs::write(root.join("sub/pic.png"), b"x").unwrap();
        let item = crate::models::WallpaperItem {
            wallpaper_id: "web:test".into(),
            workshop_id: None,
            title: "t".into(),
            wallpaper_type: "web".into(),
            preview_path: String::new(),
            install_dir: root.to_string_lossy().into_owned(),
            bytes: 0,
            audio_reactive: false,
            windows_only: false,
            project_json: serde_json::json!({
                "general": { "properties": {
                    "rootdir": { "type": "directory" },
                    "subdir": { "type": "directory" }
                }}
            }),
            user_properties: Map::new(),
            adjustments: crate::models::UniversalAdjustments::default(),
            is_favorite: false,
        };
        let mut props = Map::new();
        props.insert("rootdir".into(), Value::String(".".into()));
        props.insert("subdir".into(), Value::String("./sub".into()));
        let js = directory_files_js(&item, &root, &props).expect("dot directory props list files");
        assert!(js.contains("\"rootdir\":[\"index.html\"]"), "{js}");
        assert!(js.contains("\"subdir\":[\"sub/pic.png\"]"), "{js}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn monitor_id_validation() {
        assert!(validate_monitor_id("DISPLAY-1").is_ok());
        assert!(validate_monitor_id(" ").is_err());
        assert!(validate_monitor_id(&"x".repeat(300)).is_err());
    }

    #[test]
    fn effective_properties_overlay_user_values_on_project_defaults() {
        let project = serde_json::json!({
            "file": "index.html",
            "general": { "properties": {
                "speed": { "type": "slider", "value": 5 },
                "tint": { "type": "color", "value": "1 0 0" },
                "label": { "type": "text" }
            }}
        });
        let mut user = Map::new();
        user.insert("speed".into(), serde_json::json!(8));
        user.insert("extra".into(), serde_json::json!(true));
        let props = effective_user_properties(&project, &user);
        assert_eq!(props.get("speed"), Some(&serde_json::json!(8)));
        assert_eq!(props.get("tint"), Some(&serde_json::json!("1 0 0")));
        assert_eq!(props.get("extra"), Some(&serde_json::json!(true)));
        assert!(!props.contains_key("label"));
        assert!(effective_user_properties(&serde_json::json!({}), &Map::new()).is_empty());

        let js = web_properties_js(&props).unwrap();
        assert!(js.starts_with("window.__truongpaper_dispatch_properties({"));
        assert!(js.contains("\"speed\":{\"value\":8}"));
        assert!(js.ends_with(", null);"));
        // Script text in values is escaped, never injected.
        let mut evil = Map::new();
        evil.insert("x".into(), serde_json::json!("</script><script>alert(1)"));
        assert!(!web_properties_js(&evil).unwrap().contains("</script>"));
    }

    #[test]
    fn application_exe_must_stay_inside_the_install_dir() {
        let root = std::env::temp_dir().join(format!("truongpaper-app-exe-{}", std::process::id()));
        let install = root.join("wallpaper");
        std::fs::create_dir_all(install.join("bin")).unwrap();
        std::fs::write(install.join("bin/app.exe"), b"MZ").unwrap();
        std::fs::write(root.join("outside.exe"), b"MZ").unwrap();
        assert_eq!(
            application_exe_path(&install, "bin/app.exe").unwrap(),
            install.join("bin/app.exe")
        );
        assert!(application_exe_path(&install, "../outside.exe").is_err());
        assert!(application_exe_path(&install, "missing.exe").is_err());
        assert!(
            application_exe_path(&install, "bin").is_err(),
            "directories are rejected"
        );
        assert!(application_exe_path(&install, "  ").is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn exe_open_refuses_a_fifo_instead_of_blocking_on_it() {
        let root = std::env::temp_dir().join(format!("truongpaper-fifo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let fifo = root.join("app.exe");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
        // A plain File::open of a FIFO for reading blocks until a writer
        // appears; the no-follow non-blocking open refuses it by metadata.
        assert!(hash_open_exe(&fifo).is_err());
        assert!(sha256_file_hex(&fifo).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn fingerprint_binds_companion_libraries_and_canonical_path() {
        let root =
            std::env::temp_dir().join(format!("truongpaper-companions-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("app.exe");
        std::fs::write(&file, b"exe-v1").unwrap();
        let dll = root.join("helper.dll");
        std::fs::write(&dll, b"dll-v1").unwrap();
        let other = root.join("notes.txt");
        std::fs::write(&other, b"notes-v1").unwrap();
        let before = application_fingerprint_for_exe(&file).unwrap();
        let canon = file.canonicalize().unwrap();
        assert!(
            before.starts_with(&format!("{}|lib:", canon.display())),
            "fingerprint binds the canonical path: {before}"
        );
        // A same-length companion swap changes the fingerprint even though
        // the executable itself is untouched.
        std::fs::write(&dll, b"dll-v2").unwrap();
        assert_ne!(application_fingerprint_for_exe(&file).unwrap(), before);
        // Non-library siblings are not bound.
        let with_new_dll = application_fingerprint_for_exe(&file).unwrap();
        std::fs::write(&other, b"notes-v2").unwrap();
        assert_eq!(
            application_fingerprint_for_exe(&file).unwrap(),
            with_new_dll
        );
        #[cfg(unix)]
        {
            // A symlink spelling of the same file mints the same fingerprint.
            let link = root.join("app-link.exe");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert_eq!(
                application_fingerprint_for_exe(&link).unwrap(),
                with_new_dll
            );
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn fingerprint_binds_recursive_companions_and_sibling_exes() {
        let root = std::env::temp_dir().join(format!(
            "truongpaper-companions-deep-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let plugins = root.join("app_Data").join("Plugins").join("x86_64");
        std::fs::create_dir_all(&plugins).unwrap();
        let file = root.join("app.exe");
        std::fs::write(&file, b"exe-v1").unwrap();
        let deep_dll = plugins.join("deep.dll");
        std::fs::write(&deep_dll, b"deep-v1").unwrap();
        let helper = root.join("helper.exe");
        std::fs::write(&helper, b"helper-v1").unwrap();
        let before = application_fingerprint_for_exe(&file).unwrap();
        assert!(
            before.contains("app_Data/Plugins/x86_64/deep.dll="),
            "recursive companion bound by relative path: {before}"
        );
        assert!(
            before.contains("helper.exe="),
            "sibling executable bound: {before}"
        );
        // A same-length swap of the deep companion or the sibling changes the
        // fingerprint even though the main executable is untouched.
        std::fs::write(&deep_dll, b"deep-v2").unwrap();
        assert_ne!(application_fingerprint_for_exe(&file).unwrap(), before);
        std::fs::write(&deep_dll, b"deep-v1").unwrap();
        std::fs::write(&helper, b"helper-v2").unwrap();
        assert_ne!(application_fingerprint_for_exe(&file).unwrap(), before);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn fingerprint_binds_magic_classified_companions_regardless_of_name() {
        let root = std::env::temp_dir().join(format!(
            "truongpaper-companions-magic-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("app.exe");
        std::fs::write(&file, b"exe-v1").unwrap();
        // Loadable code under innocuous names: ELF magic in a .bin and a
        // PE/MZ header in a .txt must both be bound by content.
        let elf = root.join("payload.bin");
        std::fs::write(&elf, b"\x7fELF\x02\x01\x01\x00payload-v1").unwrap();
        let pe = root.join("notes.txt");
        std::fs::write(&pe, b"MZ\x90\x00payload-v1").unwrap();
        let before = application_fingerprint_for_exe(&file).unwrap();
        assert!(
            before.contains("payload.bin=") && before.contains("notes.txt="),
            "magic-classified companions bound regardless of name: {before}"
        );
        std::fs::write(&elf, b"\x7fELF\x02\x01\x01\x00payload-v2").unwrap();
        assert_ne!(application_fingerprint_for_exe(&file).unwrap(), before);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn fingerprint_binds_companions_under_symlinked_dirs_and_install_root_parents() {
        let base = std::env::temp_dir().join(format!(
            "truongpaper-companions-linkdir-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let install = base.join("install");
        std::fs::create_dir_all(install.join("bin")).unwrap();
        std::fs::create_dir_all(install.join("lib")).unwrap();
        let file = install.join("bin/app.exe");
        std::fs::write(&file, b"exe-v1").unwrap();
        std::fs::write(install.join("bin/local.dll"), b"local-v1").unwrap();
        // A companion in a sibling directory of the exe folder, inside
        // the install root: only bound when the walk is rooted there.
        let parent_lib = install.join("lib/parent.dll");
        std::fs::write(&parent_lib, b"parent-v1").unwrap();
        // A companion reached only through a symlinked directory whose
        // target lives outside the install tree.
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let linked = outside.join("linked.dll");
        std::fs::write(&linked, b"linked-v1").unwrap();
        std::os::unix::fs::symlink(&outside, install.join("bin/linkdir")).unwrap();

        let rooted = application_fingerprint_for_exe_with_root(&file, &install).unwrap();
        assert!(
            rooted.contains("bin/local.dll="),
            "exe-folder companion bound with install-root rel path: {rooted}"
        );
        assert!(
            rooted.contains("lib/parent.dll="),
            "parent-of-exe-dir companion under the install root bound: {rooted}"
        );
        assert!(
            rooted.contains("bin/linkdir/linked.dll="),
            "companion under a symlinked dir bound by walked name: {rooted}"
        );
        std::fs::write(&parent_lib, b"parent-v2").unwrap();
        assert_ne!(
            application_fingerprint_for_exe_with_root(&file, &install).unwrap(),
            rooted
        );
        std::fs::write(&linked, b"linked-v2").unwrap();
        assert_ne!(
            application_fingerprint_for_exe_with_root(&file, &install).unwrap(),
            rooted
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn fingerprint_refuses_symlinked_companion() {
        let root = std::env::temp_dir().join(format!(
            "truongpaper-companions-link-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("app.exe");
        std::fs::write(&file, b"exe-v1").unwrap();
        let outside = root
            .parent()
            .unwrap()
            .join(format!("truongpaper-outside-{}.dll", std::process::id()));
        std::fs::write(&outside, b"outside").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("linked.dll")).unwrap();
        assert!(
            application_fingerprint_for_exe(&file).is_err(),
            "a companion resolving outside the exe dir must fail closed, not hash by target"
        );
        let _ = std::fs::remove_file(&outside);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn fingerprint_fails_closed_on_loadables_in_skipped_dirs_and_binds_scripts() {
        let root = std::env::temp_dir().join(format!(
            "truongpaper-companions-skip-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("app.exe");
        std::fs::write(&file, b"exe-v1").unwrap();
        // A loadable under a dot-directory must refuse, not be silently omitted.
        let hidden = root.join(".hidden");
        std::fs::create_dir_all(&hidden).unwrap();
        std::fs::write(hidden.join("hidden.dll"), b"hidden").unwrap();
        assert!(
            application_fingerprint_for_exe(&file).is_err(),
            "loadables in a skipped dot-directory must fail closed"
        );
        std::fs::remove_dir_all(&hidden).unwrap();
        // A loadable past the depth cap must refuse as well.
        let deep = root.join("a/b/c/d/e/f/g");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("deep.dll"), b"deep").unwrap();
        assert!(
            application_fingerprint_for_exe(&file).is_err(),
            "loadables past the walk depth cap must fail closed"
        );
        std::fs::remove_dir_all(root.join("a")).unwrap();
        // Sibling .bat/.cmd/.com scripts are bound like .exe helpers.
        std::fs::write(root.join("helper.bat"), b"bat-v1").unwrap();
        std::fs::write(root.join("helper.cmd"), b"cmd-v1").unwrap();
        std::fs::write(root.join("helper.com"), b"com-v1").unwrap();
        let before = application_fingerprint_for_exe(&file).unwrap();
        assert!(
            before.contains("helper.bat=")
                && before.contains("helper.cmd=")
                && before.contains("helper.com="),
            "sibling script/com companions bound: {before}"
        );
        std::fs::write(root.join("helper.bat"), b"bat-v2").unwrap();
        assert_ne!(application_fingerprint_for_exe(&file).unwrap(), before);
        std::fs::write(root.join("helper.bat"), b"bat-v1").unwrap();
        // Script-host companions (launchable via powershell/wscript/cscript/
        // mshta by the main process) are bound the same way.
        for ext in [
            "ps1",
            "psm1",
            "psd1",
            "ps1xml",
            "psc1",
            "cdxml",
            "pssc",
            "psrc",
            "vbs",
            "vbe",
            "js",
            "jse",
            "wsf",
            "wsh",
            "hta",
            "manifest",
            "exe.config",
            "config",
            "msc",
        ] {
            std::fs::write(root.join(format!("script.{ext}")), b"script-v1").unwrap();
        }
        let with_scripts = application_fingerprint_for_exe(&file).unwrap();
        for ext in [
            "ps1",
            "psm1",
            "psd1",
            "ps1xml",
            "psc1",
            "cdxml",
            "pssc",
            "psrc",
            "vbs",
            "vbe",
            "js",
            "jse",
            "wsf",
            "wsh",
            "hta",
            "manifest",
            "exe.config",
            "config",
            "msc",
        ] {
            assert!(
                with_scripts.contains(&format!("script.{ext}=")),
                "script-host companion .{ext} bound: {with_scripts}"
            );
        }
        std::fs::write(root.join("script.ps1"), b"script-v2").unwrap();
        assert_ne!(
            application_fingerprint_for_exe(&file).unwrap(),
            with_scripts
        );
        std::fs::remove_file(root.join("script.ps1")).unwrap();
        // A script-host companion under a skipped dot-directory fails closed
        // exactly like a loadable library there.
        let hidden = root.join(".hidden");
        std::fs::create_dir_all(&hidden).unwrap();
        std::fs::write(hidden.join("hidden.ps1"), b"hidden").unwrap();
        assert!(
            application_fingerprint_for_exe(&file).is_err(),
            "script-host companions in a skipped dot-directory must fail closed"
        );
        std::fs::remove_dir_all(&hidden).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn sha256_matches_known_vectors_and_detects_same_size_swaps() {
        let root = std::env::temp_dir().join(format!("truongpaper-sha256-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("app.exe");
        std::fs::write(&file, b"").unwrap();
        assert_eq!(
            sha256_file_hex(&file).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        std::fs::write(&file, b"abc").unwrap();
        assert_eq!(
            sha256_file_hex(&file).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // A same-length replacement must change the fingerprint (size/mtime would not).
        let before = application_fingerprint_for_exe(&file).unwrap();
        std::fs::write(&file, b"abd").unwrap();
        assert_ne!(application_fingerprint_for_exe(&file).unwrap(), before);
        // Multi-block / streaming path (10_000 bytes crosses several blocks).
        let big: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&file, &big).unwrap();
        let mut hasher = Sha256::new();
        hasher.update(&big);
        assert_eq!(sha256_file_hex(&file).unwrap(), hasher.finalize_hex());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
