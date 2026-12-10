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
//! connected. The tail hash inputs exclude the leading instance-counter
//! subcomponent (a driver reinstall renames it on every panel). A panel whose
//! path carries no usable tail is instead suffixed by a hash of its
//! QueryDisplayConfig connector ids, likewise for every such panel. Tradeoff:
//! the tail encodes the connector/port/dock, so moving a panel to a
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
            // Uppercase-normalize: PnP segment casing is not guaranteed by
            // every driver, and a casing flip must not rename the monitor.
            return Some(format!("DISPLAY#{}", pnp.to_ascii_uppercase()));
        }
        return None;
    }
    Some(path.to_string())
}

/// The port-volatile tail of a device path, minus its counter component
/// (`1d5ab3f3&0&UID4352` for the example in [`stable_id_from_device_path`]): the
/// per-connection discriminator hashed into every panel's stable id (see
/// [`panel_stable_id`]).
///
/// The leading `5` of `5&1d5ab3f3&0&UID4352` is an instance counter assigned when
/// the device is (re)created: a graphics-driver reinstall renames it for every
/// panel, which would rename every monitor id with it. The remaining
/// subcomponents (the serial-derived segment and the `UID` connector segment)
/// survive that, so only they are hashed. A tail that is *only* a counter
/// (no `&` left after stripping) yields `None`.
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
    let tail = rest.join("#");
    // Strip the leading counter subcomponent (everything up to the first '&').
    let tail = match tail.split_once('&') {
        Some((_counter, rest)) if !rest.is_empty() => rest.trim_matches('#').trim(),
        _ => "",
    };
    (!tail.is_empty()).then(|| tail.to_string())
}

/// FNV-1a (32-bit) as 8 hex digits: a deterministic, dependency-free hash for the
/// device-path tail (std's `DefaultHasher` would also work, but spelling the hash out
/// keeps the ids obviously stable across Rust versions).
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn tail_hash(tail: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    // Case-fold the input: device-path segment casing (e.g. hex serial
    // segments or `uid` vs `UID`) varies between drivers/reboots and must
    // not change the hashed discriminator.
    for &b in tail.as_bytes() {
        hash ^= u32::from(b.to_ascii_uppercase());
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

/// Suffixes *every* member of a duplicated stable id with a hash of its own
/// enumeration-independent discriminator (`discriminators[i]` for
/// `entries[i]`: QueryDisplayConfig target/source connector ids plus the
/// device-path tail beyond its leading counter, which name the connector/
/// port and serial segment rather than the enumeration position — and,
/// unlike the adapter LUID, survive reboots/driver restarts).
///
/// Suffixing only the second-and-later panels (the old behaviour) made the
/// first panel's bare id swap whenever enumeration reordered and rename the
/// surviving panel when its identical sibling was unplugged. Suffixing all of
/// them by a per-panel discriminator keeps each id independent of both. If two
/// panels still collide after that (identical discriminator — pathological),
/// all of them additionally get their GDI name, which is at least unique this
/// session.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn suffix_duplicate_stable_ids(entries: &mut [DisplayIdentity], discriminators: &[String]) {
    debug_assert_eq!(entries.len(), discriminators.len());
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for e in entries.iter() {
        *counts.entry(e.stable_id.clone()).or_default() += 1;
    }
    if counts.values().all(|&n| n <= 1) {
        return;
    }
    for (i, e) in entries.iter_mut().enumerate() {
        if counts.get(e.stable_id.as_str()).copied().unwrap_or(0) > 1 {
            e.stable_id = format!("{}-{}", e.stable_id, tail_hash(&discriminators[i]));
        }
    }
    // Second pass: anything still duplicated gets its (unique) GDI name too.
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for e in entries.iter() {
        *counts.entry(e.stable_id.clone()).or_default() += 1;
    }
    for e in entries.iter_mut() {
        if counts.get(e.stable_id.as_str()).copied().unwrap_or(0) > 1 {
            let base = e.stable_id.clone();
            e.stable_id = format!("{base}#{}", e.gdi_name);
        }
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

    /// Persistent, enumeration-independent discriminator for one path: the
    /// QueryDisplayConfig target/source connector ids plus the device-path
    /// tail beyond its leading instance counter (the serial-derived segment
    /// and the `UID` connector segment — see
    /// [`super::volatile_device_path_suffix`]). The adapter LUID is
    /// deliberately excluded: it is reassigned on reboot/driver restart and
    /// would rename every monitor whose id is derived from this. Target/
    /// source ids name the connector/port, which is stable across reboots.
    fn connector_discriminator(
        path: &DISPLAYCONFIG_PATH_INFO,
        device_path: Option<&str>,
    ) -> String {
        let tail = device_path
            .and_then(super::volatile_device_path_suffix)
            .unwrap_or_default();
        format!("{}:{}:{tail}", path.targetInfo.id, path.sourceInfo.id)
    }

    /// `None` only when the topology query itself fails (`cached` keeps the
    /// previous list then). A single monitor's source/target lookup failure
    /// degrades only that monitor (skipped, or a discriminator-based
    /// fallback id) — every other monitor keeps its stable id, instead of
    /// one failure aborting the whole query.
    fn query() -> Option<Vec<DisplayIdentity>> {
        let paths = active_paths()?;
        let mut out: Vec<DisplayIdentity> = Vec::new();
        // Enumeration-independent discriminator per entry (target/source
        // connector ids + device-path tail beyond the counter; NO adapter
        // LUID, which changes on reboot), used when stable ids collide and
        // to suffix no-tail panels unconditionally (see
        // `suffix_duplicate_stable_ids` / `connector_discriminator`).
        let mut discriminators: Vec<String> = Vec::new();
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
                    // Degrade this monitor only: without a GDI name it cannot be
                    // matched to an enumerated monitor anyway, so it falls back
                    // to its OS name there; the other monitors are unaffected.
                    continue;
                }
                wide(&source.viewGdiDeviceName)
            };
            if gdi_name.is_empty() {
                continue;
            }
            // Cloned (duplicated) displays share one GDI source: paths with
            // the same GDI name but different targets each keep their own
            // entry/discriminator (target id + own tail) instead of the
            // first-enumerated target silently naming the source, so the
            // identity set does not depend on clone enumeration order.
            // GDI-name lookups still resolve to the first per-target entry
            // (a clone is one logical GDI monitor).
            let target_ok = unsafe {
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
                    None
                } else {
                    Some((
                        wide(&target.monitorDevicePath),
                        wide(&target.monitorFriendlyDeviceName),
                    ))
                }
            };
            let Some((device_path, friendly)) = target_ok else {
                // Per-monitor degradation: this monitor alone gets a
                // discriminator-based id (connector target/source ids, no
                // LUID) instead of its bare volatile GDI name, which would
                // be renumbered on reconnect; all others keep their ids.
                let discriminator = connector_discriminator(path, None);
                let stable_id = format!("DISPLAY#CONN-{}", super::tail_hash(&discriminator));
                discriminators.push(discriminator);
                out.push(DisplayIdentity {
                    stable_id,
                    gdi_name,
                    friendly_name: None,
                });
                continue;
            };
            // Per-monitor fallback: one unparsable device path degrades only
            // that monitor to a discriminator-based id (below) instead of
            // failing the whole identity query for every display.
            let parsed_base = stable_id_from_device_path(&device_path);
            // Enumeration-independent discriminator naming this connector:
            // target/source ids + tail beyond the counter (serial/UID
            // segments), never the adapter LUID.
            let discriminator = connector_discriminator(path, Some(&device_path));
            // Every panel is suffixed by a hash of its own path tail (when present),
            // so identical panels never swap ids across enumeration reorders and
            // unplugging one does not rename the other. A panel with no usable
            // tail gets the same treatment from its connector discriminator —
            // always, not only when a duplicate is currently present (nor only
            // when the path parsed) — for exactly the same reason. Any
            // remaining collision is suffixed for *all* of them below, not
            // just later ones.
            let tail = super::volatile_device_path_suffix(&device_path);
            let stable_id = match (parsed_base.as_deref(), tail.as_deref()) {
                (Some(base), Some(t)) => super::panel_stable_id(base, Some(t)),
                (Some(base), None) => {
                    format!("{base}-{}", super::tail_hash(&discriminator))
                }
                (None, _) => format!("DISPLAY#CONN-{}", super::tail_hash(&discriminator)),
            };
            let friendly = friendly.trim().to_string();
            discriminators.push(discriminator);
            out.push(DisplayIdentity {
                gdi_name,
                stable_id,
                friendly_name: (!friendly.is_empty()).then_some(friendly),
            });
        }
        super::suffix_duplicate_stable_ids(&mut out, &discriminators);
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
        // The leading counter subcomponent (`5`) is stripped: a driver reinstall
        // renames it for every panel, while the serial/UID segments survive.
        assert_eq!(
            volatile_device_path_suffix(
                r"\\?\DISPLAY#DEL41B8#5&1d5ab3f3&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
            )
            .as_deref(),
            Some("1d5ab3f3&0&UID4352")
        );
        // Same panel after a driver reinstall (new counter, same serial/UID):
        // the hashed tail — and so the stable id — is unchanged.
        assert_eq!(
            volatile_device_path_suffix(
                r"\\?\DISPLAY#DEL41B8#9&1d5ab3f3&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
            )
            .as_deref(),
            Some("1d5ab3f3&0&UID4352")
        );
        // A counter-only tail has no discriminator left.
        assert_eq!(
            volatile_device_path_suffix(
                r"\\?\DISPLAY#DEL41B8#5#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
            ),
            None
        );
        assert_eq!(stable_id_from_device_path(""), None);
        assert_eq!(stable_id_from_device_path(r"\\?\"), None);
        // PnP casing is normalized: a driver reporting `del41b8` must yield
        // the same base id as `DEL41B8`.
        assert_eq!(
            stable_id_from_device_path(
                r"\\?\display#del41b8#5&1d5ab3f3&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
            )
            .as_deref(),
            Some("DISPLAY#DEL41B8")
        );
        // Tail hashing folds case (serial/UID segment casing varies).
        assert_eq!(
            tail_hash("1d5AB3F3&0&uid4352"),
            tail_hash("1D5ab3f3&0&UID4352")
        );
        // Counter-strip collisions are decided by the remaining serial/UID
        // segments: differing only in the leading counter hashes the same,
        // differing beyond it does not.
        let suffix_of = |p: &str| volatile_device_path_suffix(p).unwrap();
        assert_eq!(
            suffix_of(r"\\?\DISPLAY#DEL41B8#5&AAAA&0&UID1#{}"),
            suffix_of(r"\\?\DISPLAY#DEL41B8#9&AAAA&0&UID1#{}")
        );
        assert_ne!(
            suffix_of(r"\\?\DISPLAY#DEL41B8#5&AAAA&0&UID1#{}"),
            suffix_of(r"\\?\DISPLAY#DEL41B8#5&BBBB&0&UID1#{}")
        );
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
    fn identical_no_tail_panels_are_all_suffixed_by_their_own_discriminator() {
        let entry = |gdi: &str| DisplayIdentity {
            gdi_name: gdi.to_string(),
            stable_id: "DISPLAY#DEL41B8".to_string(),
            friendly_name: None,
        };
        // Two identical panels with no usable tail discriminator.
        let mut entries = vec![entry(r"\\.\DISPLAY1"), entry(r"\\.\DISPLAY2")];
        let discs = vec!["10:0:512:0".to_string(), "10:0:513:0".to_string()];
        suffix_duplicate_stable_ids(&mut entries, &discs);
        let first_ids: Vec<String> = entries.iter().map(|e| e.stable_id.clone()).collect();
        // BOTH are suffixed (not bare-first / suffixed-second), distinctly.
        assert!(
            first_ids.iter().all(|id| id != "DISPLAY#DEL41B8"),
            "{first_ids:?}"
        );
        assert_ne!(first_ids[0], first_ids[1]);
        // Enumeration-independent: reversing the enumeration (rows + their
        // discriminators together) maps each panel to the same id.
        let mut reversed = vec![entry(r"\\.\DISPLAY2"), entry(r"\\.\DISPLAY1")];
        suffix_duplicate_stable_ids(&mut reversed, &[discs[1].clone(), discs[0].clone()]);
        assert_eq!(reversed[0].stable_id, first_ids[1]);
        assert_eq!(reversed[1].stable_id, first_ids[0]);
        // Unique ids pass through untouched (the query already suffixes a
        // no-tail panel by its discriminator before this safety net runs).
        let mut single = vec![entry(r"\\.\DISPLAY1")];
        suffix_duplicate_stable_ids(&mut single, &[discs[0].clone()]);
        assert_eq!(single[0].stable_id, "DISPLAY#DEL41B8");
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
