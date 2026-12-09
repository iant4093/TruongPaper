//! Stable display identities.
//!
//! Windows numbers GDI display devices (`\\.\DISPLAY1`, `\\.\DISPLAY2`, ...) in the order it
//! (re)creates them, so the same monitor becomes `\\.\DISPLAY5` after a few power cycles or
//! reboots. Using that name as a TruongPaper monitor id loses the display's wallpaper, volume and
//! playlist position each time, and showing it to the user reads as "display 5 of 6" on a
//! two-monitor desk.
//!
//! Instead, each active GDI source is mapped (through `QueryDisplayConfig`) to the monitor
//! connected to it: its device interface path, which encodes the EDID product code and the
//! connector, and its EDID friendly name ("DELL U2720Q"). The monitor id is
//! `DISPLAY#<manufacturer+product>` (derived from the EDID PnP id already present in the
//! path; no EDID serial is exposed by `DISPLAYCONFIG_TARGET_DEVICE_NAME`) plus — whenever
//! the path carries an instance tail — a short hash of that tail, for *every* panel.
//! Giving identical panels a bare id for the first enumerated and a suffixed id for the
//! second made both ids swap whenever enumeration reordered, and change the remaining
//! panel's id when the first was unplugged; suffixing all panels by their own tail keeps
//! each panel's id independent of enumeration order and of which other identical panel is
//! connected. Tradeoff: the tail encodes the connector/port/dock, so moving a panel to a
//! different port/dock changes its id (no serial is exposed to do better).
//!
//! Migration note: older builds keyed settings by the full device path
//! (`DISPLAY#DEL41B8#5&...&UID4352`) and a later build by the bare `DISPLAY#DEL41B8` base.
//! Neither matches the hashed-suffix id, so each monitor's saved
//! wallpaper/volume/playlist position is orphaned once after upgrading and then stays
//! stable across reboots, enumeration order and identical-panel (un)plugs.
//!
//! On other platforms the OS display name is already stable and is used as is.

/// The monitor behind one OS display device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayIdentity {
    /// OS display device name (`\\.\DISPLAY1` on Windows).
    pub gdi_name: String,
    /// Stable TruongPaper monitor id base (before duplicate suffixes).
    pub stable_id: String,
    /// EDID monitor name, when the monitor reports one.
    pub friendly_name: Option<String>,
}

/// `\\?\DISPLAY#DEL41B8#5&1d5ab3f3&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}` ->
/// `DISPLAY#DEL41B8`. The `#<PnP id>` segment is the EDID manufacturer+product code
/// (the panel), while the later `#<instance>#<UID>` segments encode the connector/port
/// the panel is plugged into and change when it moves to another port/dock, so they
/// are stripped here and used only as a tiebreak (see [`volatile_device_path_suffix`]).
/// `None` for an empty path.
pub fn stable_id_from_device_path(path: &str) -> Option<String> {
    let path = path.trim();
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    let path = match path.rfind("#{") {
        Some(i) if path.ends_with('}') => &path[..i],
        _ => path,
    };
    let path = path.trim_matches('#').trim();
    if path.is_empty() {
        return None;
    }
    // Keep only `DISPLAY#<PnP id>`; the instance/UID tail is port-volatile.
    let mut segments = path.split('#');
    let first = segments.next().unwrap_or_default();
    if first.eq_ignore_ascii_case("DISPLAY") {
        if let Some(pnp) = segments.next().filter(|s| !s.is_empty()) {
            return Some(format!("DISPLAY#{pnp}"));
        }
        return None;
    }
    Some(path.to_string())
}

/// The port-volatile tail of a device path (`5&1d5ab3f3&0&UID4352` for the example in
/// [`stable_id_from_device_path`]): the per-connection discriminator hashed into every
/// panel's stable id (see [`panel_stable_id`]).
/// `None` when the path has no such tail.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn volatile_device_path_suffix(path: &str) -> Option<String> {
    let path = path.trim();
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    let path = match path.rfind("#{") {
        Some(i) if path.ends_with('}') => &path[..i],
        _ => path,
    };
    let path = path.trim_matches('#').trim();
    let mut segments = path.split('#');
    segments.next()?;
    segments.next()?;
    let rest: Vec<&str> = segments.filter(|s| !s.is_empty()).collect();
    (!rest.is_empty()).then(|| rest.join("#"))
}

/// FNV-1a (32-bit) as 8 hex digits: a deterministic, dependency-free hash for the
/// device-path tail (std's `DefaultHasher` would also work, but spelling the hash out
/// keeps the ids obviously stable across Rust versions).
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn tail_hash(tail: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    for &b in tail.as_bytes() {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("{hash:08x}")
}

/// Stable id for one panel: `base` plus a hash of its own device-path tail, applied
/// consistently to every panel (identical or not, first enumerated or not) whenever a
/// tail exists. A panel's id therefore does not depend on enumeration order or on
/// whether an identical sibling is currently connected. Panels without a tail (or a
/// fallback base, e.g. the GDI name) keep the bare base.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn panel_stable_id(base: &str, tail: Option<&str>) -> String {
    match tail.map(str::trim).filter(|t| !t.is_empty()) {
        Some(tail) => format!("{base}-{}", tail_hash(tail)),
        None => base.to_string(),
    }
}

/// Builds the user-facing names for a list of displays: the friendly name, `Display <n>`
/// (1-based position) when there is none, and ` (2)`, ` (3)` ... for repeated names.
pub fn display_names(friendly: &[Option<String>]) -> Vec<String> {
    let base: Vec<String> = friendly
        .iter()
        .enumerate()
        .map(|(i, name)| {
            name.as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("Display {}", i + 1))
        })
        .collect();
    let mut emitted: std::collections::HashSet<String> = std::collections::HashSet::new();
    base.iter()
        .map(|name| {
            // Suffix until actually unused: a literal later name may equal an earlier
            // suffixed one (`A`, `A`, `A (2)`).
            let mut candidate = name.clone();
            let mut n = 1;
            while emitted.contains(&candidate) {
                n += 1;
                candidate = format!("{name} ({n})");
            }
            emitted.insert(candidate.clone());
            candidate
        })
        .collect()
}

/// Identity of every active display (empty off Windows, where OS names are already stable).
pub fn display_identities() -> Vec<DisplayIdentity> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::cached()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Vec::new()
    }
}

/// Stable monitor id for an OS display name (the name itself when no identity is known).
pub fn stable_monitor_id(os_name: &str) -> String {
    display_identities()
        .into_iter()
        .find(|d| d.gdi_name.eq_ignore_ascii_case(os_name))
        .map(|d| d.stable_id)
        .unwrap_or_else(|| os_name.to_string())
}

/// Drops the cached identities (call after a display topology change).
pub fn invalidate_display_identities() {
    #[cfg(target_os = "windows")]
    windows_impl::invalidate();
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use super::{stable_id_from_device_path, DisplayIdentity};
    use parking_lot::Mutex;
    use std::time::{Duration, Instant};
    use windows::Win32::Devices::Display::{
        DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
        DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
        DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
        DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
    };
    use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS};

    /// Short safety net in case a topology notification is missed.
    const TTL: Duration = Duration::from_secs(2);
    static CACHE: Mutex<Option<(Instant, Vec<DisplayIdentity>)>> = Mutex::new(None);

    pub(super) fn cached() -> Vec<DisplayIdentity> {
        let mut cache = CACHE.lock();
        if let Some((at, list)) = cache.as_ref() {
            if at.elapsed() < TTL {
                return list.clone();
            }
        }
        // Only a complete query refreshes the cache/timestamp: a failed or partial
        // QueryDisplayConfig must be retried on the next call instead of being
        // cached for the whole TTL (the previous value, if any, is kept stale).
        match query() {
            Some(list) => {
                *cache = Some((Instant::now(), list.clone()));
                list
            }
            None => cache
                .as_ref()
                .map(|(_, list)| list.clone())
                .unwrap_or_default(),
        }
    }

    pub(super) fn invalidate() {
        *CACHE.lock() = None;
    }

    fn wide(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    /// `None` when the topology or any per-display lookup failed (partial result):
    /// callers must not cache it (see `cached`).
    fn query() -> Option<Vec<DisplayIdentity>> {
        let paths = active_paths()?;
        let mut out: Vec<DisplayIdentity> = Vec::new();
        for path in &paths {
            // SAFETY: plain-data request packets sized by their own struct.
            let gdi_name = unsafe {
                let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                    header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                        r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                        size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                        adapterId: path.sourceInfo.adapterId,
                        id: path.sourceInfo.id,
                    },
                    ..Default::default()
                };
                if DisplayConfigGetDeviceInfo(&mut source.header) != ERROR_SUCCESS.0 as i32 {
                    return None;
                }
                wide(&source.viewGdiDeviceName)
            };
            if gdi_name.is_empty() {
                return None;
            }
            if out.iter().any(|d| d.gdi_name == gdi_name) {
                // A cloned (duplicated) display: the first target names the source.
                continue;
            }
            let (device_path, friendly) = unsafe {
                let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME {
                    header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                        r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                        size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                        adapterId: path.targetInfo.adapterId,
                        id: path.targetInfo.id,
                    },
                    ..Default::default()
                };
                if DisplayConfigGetDeviceInfo(&mut target.header) != ERROR_SUCCESS.0 as i32 {
                    return None;
                }
                (
                    wide(&target.monitorDevicePath),
                    wide(&target.monitorFriendlyDeviceName),
                )
            };
            // Per-monitor fallback: one unparsable device path degrades only that
            // monitor to its (volatile) GDI name instead of failing the whole
            // identity query for every display.
            let base_id =
                stable_id_from_device_path(&device_path).unwrap_or_else(|| gdi_name.clone());
            // Every panel is suffixed by a hash of its own path tail (when present),
            // so identical panels never swap ids across enumeration reorders and
            // unplugging one does not rename the other. Only a pathological tail
            // collision falls back to the GDI name, keeping ids unique this session.
            let stable_id = super::panel_stable_id(
                &base_id,
                super::volatile_device_path_suffix(&device_path).as_deref(),
            );
            let stable_id = if out.iter().any(|d| d.stable_id == stable_id) {
                match stable_id_from_device_path(&device_path) {
                    Some(_) => format!("{stable_id}#{gdi_name}"),
                    None => stable_id,
                }
            } else {
                stable_id
            };
            let friendly = friendly.trim().to_string();
            out.push(DisplayIdentity {
                gdi_name,
                stable_id,
                friendly_name: (!friendly.is_empty()).then_some(friendly),
            });
        }
        Some(out)
    }

    fn active_paths() -> Option<Vec<DISPLAYCONFIG_PATH_INFO>> {
        // The topology can change between the size query and the query itself; retry then.
        for _ in 0..3 {
            let (mut n_paths, mut n_modes) = (0u32, 0u32);
            // SAFETY: out-pointers to local counters.
            let err = unsafe {
                GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut n_paths, &mut n_modes)
            };
            if err != ERROR_SUCCESS {
                return None;
            }
            let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); n_paths as usize];
            let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); n_modes as usize];
            // SAFETY: buffers sized by the counts passed alongside them.
            let err = unsafe {
                QueryDisplayConfig(
                    QDC_ONLY_ACTIVE_PATHS,
                    &mut n_paths,
                    paths.as_mut_ptr(),
                    &mut n_modes,
                    modes.as_mut_ptr(),
                    None,
                )
            };
            if err == ERROR_SUCCESS {
                paths.truncate(n_paths as usize);
                return Some(paths);
            }
            if err != ERROR_INSUFFICIENT_BUFFER {
                return None;
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_path_becomes_a_short_stable_id() {
        // Only the panel-identifying EDID PnP segment survives: the instance/UID
        // tail encodes the port/dock and changes when the panel moves.
        assert_eq!(
            stable_id_from_device_path(
                r"\\?\DISPLAY#DEL41B8#5&1d5ab3f3&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
            )
            .as_deref(),
            Some("DISPLAY#DEL41B8")
        );
        assert_eq!(
            stable_id_from_device_path(r"DISPLAY#GSM5B7F#4&2b0d4c&0&UID256").as_deref(),
            Some("DISPLAY#GSM5B7F")
        );
        // The same panel on a different port yields the same stable id; the volatile
        // tail is kept separately for tiebreaking identical panels.
        assert_eq!(
            stable_id_from_device_path(
                r"\\?\DISPLAY#DEL41B8#4&99&0&UID8192#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
            )
            .as_deref(),
            Some("DISPLAY#DEL41B8")
        );
        assert_eq!(
            volatile_device_path_suffix(
                r"\\?\DISPLAY#DEL41B8#5&1d5ab3f3&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
            )
            .as_deref(),
            Some("5&1d5ab3f3&0&UID4352")
        );
        assert_eq!(stable_id_from_device_path(""), None);
        assert_eq!(stable_id_from_device_path(r"\\?\"), None);
    }

    #[test]
    fn panel_ids_depend_only_on_the_panels_own_tail() {
        let path_a =
            r"\\?\DISPLAY#DEL41B8#5&1d5ab3f3&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";
        let path_b = r"\\?\DISPLAY#DEL41B8#4&2&0&UID256#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";
        let id_of = |p: &str| {
            panel_stable_id(
                &stable_id_from_device_path(p).unwrap(),
                volatile_device_path_suffix(p).as_deref(),
            )
        };
        let (a, b) = (id_of(path_a), id_of(path_b));
        // Identical panels get distinct ids from their own tails alone — neither
        // depends on enumeration order or on the sibling being connected, so
        // reordering cannot swap them and unplugging one cannot rename the other.
        assert_ne!(a, b);
        assert_eq!(a, id_of(path_a));
        assert!(a.starts_with("DISPLAY#DEL41B8-"), "{a}");
        assert!(b.starts_with("DISPLAY#DEL41B8-"), "{b}");
        // No tail (or a GDI-name fallback base): the bare base is kept.
        assert_eq!(panel_stable_id("DISPLAY#DEL41B8", None), "DISPLAY#DEL41B8");
        assert_eq!(panel_stable_id(r"\\.\DISPLAY3", Some("")), r"\\.\DISPLAY3");
    }

    #[test]
    fn names_fall_back_to_position_and_number_repeats() {
        assert_eq!(
            display_names(&[
                Some("DELL U2720Q".into()),
                None,
                Some("DELL U2720Q".into()),
                Some("  ".into()),
            ]),
            vec!["DELL U2720Q", "Display 2", "DELL U2720Q (2)", "Display 4"]
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn every_connected_windows_display_has_an_identity() {
        invalidate_display_identities();
        let ids = display_identities();
        let gdi = unsafe { crate::win_desktop::enumerate_monitors_win32() };
        for m in &gdi {
            let found = ids.iter().find(|d| d.gdi_name == m.device_name);
            assert!(
                found.is_some(),
                "{} has no identity in {ids:?}",
                m.device_name
            );
        }
        let mut unique: Vec<_> = ids.iter().map(|d| &d.stable_id).collect();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), ids.len());
        eprintln!("display identities: {ids:#?}");
    }
}
