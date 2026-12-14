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
//! path; no EDID serial is exposed by `DISPLAYCONFIG_TARGET_DEVICE_NAME`) plus a short
//! hash, for *every* panel. Giving identical panels a bare id for the first enumerated
//! and a suffixed id for the second made both ids swap whenever enumeration reordered,
//! and change the remaining panel's id when the first was unplugged; suffixing all
//! panels by their own tail keeps each panel's id independent of enumeration order and
//! of which other identical panel is connected. A panel with a `UID` port subcomponent
//! is suffixed by the stable adapter segment plus that `UID`, unconditionally
//! (see [`uid_with_adapter_suffix`]): `UID` numbers are per-adapter, so identical
//! panels on different adapters can share a `UID`, and suffixing by the adapter only
//! while both are connected would rename the survivor when its sibling is unplugged.
//! A panel with no `UID` is instead suffixed by a hash of its target id plus
//! the stable adapter segment (the same [`adapter_device_path_segment`] the
//! `UID` panels use) and the stable segments of its path tail beyond it
//! (see [`no_uid_primary_discriminator`]). Omitting the adapter there made
//! identical no-`UID` panels on different adapters (same per-adapter target
//! id and tail) collide in their primary id, so they were only told apart
//! while both were connected and the survivor was renamed on unplug.
//! Tradeoff: the `UID`/adapter encode the connector/port/dock/adapter, so
//! moving a panel to a different port/dock/adapter changes its id (no
//! serial is exposed to do better).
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
/// are stripped here and used only as a tiebreak (see [`stable_device_path_suffix`]).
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
    // Non-`DISPLAY#` paths get the same ASCII-uppercase normalization as
    // the `DISPLAY#<PnP>` branch above (round-49): driver casing of the
    // remaining segments is not guaranteed, and a casing flip must not
    // rename the monitor.
    Some(path.to_ascii_uppercase())
}

/// The instance tail of a device path (everything after
/// `DISPLAY#<PnP id>#`, minus the trailing `#{GUID}`):
/// `5&1d5ab3f3&0&UID4352` for the example in [`stable_id_from_device_path`].
/// `None` when the path has no tail segment.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn device_path_instance_tail(path: &str) -> Option<String> {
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
    (!tail.is_empty()).then(|| tail.to_string())
}

/// The stable subcomponent(s) of a device path's instance tail: the `UID`
/// port segment(s) (`UID4352` for the example in
/// [`stable_id_from_device_path`]), hashed into every panel's stable id
/// (see [`panel_stable_id`]).
///
/// Everything before `&UID…` (`5&1d5ab3f3&0`) is the card part: derived
/// from the graphics adapter's own device instance, shared by every panel
/// on that adapter (two different monitors on one GPU carry the identical
/// card part), and rotating with the adapter/slot/driver. Hashing it (as
/// an earlier version did after stripping only the leading `5`) renamed
/// every panel when the adapter changed. The `UID` port number is the
/// stable per-connection part, so only it is hashed here. A tail with no
/// `UID` segment yields `None` (the connector discriminator is used
/// instead).
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn stable_device_path_suffix(path: &str) -> Option<String> {
    let tail = device_path_instance_tail(path)?;
    let stable: Vec<&str> = tail
        .split('&')
        .filter(|s| {
            !s.is_empty()
                && s.get(..3)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("UID"))
        })
        .collect();
    (!stable.is_empty()).then(|| stable.join("&"))
}

/// The adapter-derived card part of a device path's instance tail
/// (`5&1d5ab3f3` for the example in [`stable_id_from_device_path`]): every
/// subcomponent before the `UID` segment, minus the trailing child
/// enumerator immediately preceding it (`&0&`/`&1&` in
/// `<card part>&0&UID<port>`). This is the monitor path's adapter instance
/// prefix: stable across reboots and driver restarts (unlike the adapter
/// LUID), and different for panels on different adapters, so identical
/// panels whose per-adapter port/target numbers collide can still be
/// told apart (see the Windows connector discriminator). `None` when the
/// path has no usable tail.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn adapter_device_path_segment(path: &str) -> Option<String> {
    let tail = device_path_instance_tail(path)?;
    let mut subs: Vec<&str> = tail.split('&').filter(|s| !s.is_empty()).collect();
    if let Some(pos) = subs.iter().position(|s| {
        s.get(..3)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("UID"))
    }) {
        subs.truncate(pos);
    }
    // Drop the child enumerator right before `UID…` (`0`/`1`) when the card
    // part itself has at least two subcomponents: it numbers the child on
    // the adapter, not the adapter (see the doc comment above).
    if subs.len() >= 3 {
        let last = subs.last().copied().unwrap_or_default();
        if !last.is_empty() && last.len() <= 2 && last.bytes().all(|b| b.is_ascii_digit()) {
            subs.pop();
        }
    }
    (!subs.is_empty()).then(|| subs.join("&"))
}

/// The stable segments of a device path's instance tail *minus* the
/// adapter-instance segment and the leading child enumerator (`UID4352`
/// for the example in [`stable_id_from_device_path`]): the `UID` port
/// that follows the adapter segment. The adapter segment itself
/// (`5&1d5ab3f3`) is excluded here — it names the graphics adapter, not
/// this panel's connector — and so is the child enumerator (`0`) right
/// after it: that counter rotates on driver reinstall (the same reason
/// [`adapter_device_path_segment`] drops it), so hashing it renamed
/// no-`UID` panels across reinstalls (round-10 slice 60). `None` when
/// nothing stable remains after stripping both.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn stable_tail_segments(path: &str) -> Option<String> {
    let tail = device_path_instance_tail(path)?;
    if let Some(adapter) = adapter_device_path_segment(path) {
        if let Some(rest) = tail.strip_prefix(&adapter) {
            let rest = rest.strip_prefix('&').unwrap_or(rest);
            // Drop the leading child enumerator (short all-digit segment,
            // same rule as the adapter segment's trailing enumerator).
            let mut segs = rest.split('&').filter(|s| !s.is_empty());
            if let Some(first) = segs.next() {
                if !(first.len() <= 2 && first.bytes().all(|b| b.is_ascii_digit())) {
                    // Not an enumerator: the whole rest is stable.
                    return Some(rest.to_string());
                }
                let remaining: Vec<&str> = segs.collect();
                if !remaining.is_empty() {
                    return Some(remaining.join("&"));
                }
            }
            // Nothing stable left beyond the adapter segment (any `UID`
            // segment is excluded from the adapter segment itself).
            return stable_device_path_suffix(path);
        }
    }
    stable_device_path_suffix(path)
}

/// Primary suffix input for a panel with a `UID` port segment: the stable
/// adapter segment plus the `UID`, unconditionally
/// (`5&1d5ab3f3:UID4352:<raw-tail hash>`). `UID` numbers are per-adapter,
/// so identical panels on different adapters can share one; including the
/// adapter segment in every such panel's primary hash (not only while a
/// collision is currently present) keeps the id deterministic per adapter
/// and stable when a same-`UID` sibling on another adapter is unplugged.
/// The raw-tail hash (round-47, mirroring the no-adapter branch below) is
/// appended in the adapter branch too: the adapter/`UID` decomposition
/// drops the popped child enumerator before the `UID`
/// ([`adapter_device_path_segment`]) and every non-`UID` segment after
/// the first `UID`, so two panels differing only in dropped segments
/// would otherwise collide in their primary id and be told apart only
/// while both are connected. Hashing the whole raw tail separates them
/// (at the same tradeoff the no-adapter branch already makes: an
/// enumerator flip on driver reinstall renames the panel instead of
/// silently sharing the sibling's id).
/// When no adapter segment parses (the `UID` is the first/only tail
/// subcomponent the adapter parser can see), the bare `UID` must not be
/// used either: identical panels on different adapters would collide in
/// their primary id and the survivor would be renamed on unplug. Append
/// a deterministic discriminator instead — a hash of the raw instance
/// tail segment string — so any raw-tail distinction the parser dropped
/// (segments after the `UID`, unusual orderings) still separates panels,
/// and the suffix is never the bare per-adapter `UID` alone. The
/// production query uses [`uid_with_adapter_suffix_seeded`] instead,
/// whose no-adapter branch additionally seeds the adapter LUID and the
/// per-adapter target id (the same degraded fallback
/// [`luid_seeded_primary`] applies to no-`UID` panels): with no stable
/// adapter segment in the path, identical `UID`-first tails are
/// byte-identical across adapters, so the raw-tail hash alone cannot
/// tell two such panels apart — and seeding only while both are
/// connected would rename the survivor on unplug. This path-only form
/// remains for path-only callers/tests.
/// `None` when the path carries no `UID` segment.
#[allow(dead_code)]
fn uid_with_adapter_suffix(path: &str) -> Option<String> {
    uid_adapter_suffix_inner(path, None)
}

/// [`uid_with_adapter_suffix`] with the QueryDisplayConfig adapter LUID
/// and target id available: when a stable adapter segment parses, the
/// suffix is exactly the unseeded path-only form (the session-scoped
/// LUID must not rename the panel across reboots/driver restarts, and
/// the stable adapter segment already separates adapters). When no
/// adapter segment parses, the suffix is seeded with the LUID plus the
/// per-adapter target id — via [`conn_fallback_hash_seed`], exactly as
/// [`luid_seeded_primary`] seeds a no-`UID` primary that lacks a stable
/// adapter segment — so identical `UID`-first panels on different
/// adapters (or under different per-adapter target ids on one adapter)
/// differ in their primary id even when only one is connected.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn uid_with_adapter_suffix_seeded(
    path: &str,
    target_id: u32,
    adapter_low: u32,
    adapter_high: i32,
) -> Option<String> {
    uid_adapter_suffix_inner(path, Some((target_id, adapter_low, adapter_high)))
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn uid_adapter_suffix_inner(path: &str, seed: Option<(u32, u32, i32)>) -> Option<String> {
    let uid = stable_device_path_suffix(path)?;
    // Raw instance tail for the target-ish discriminator below (shared by
    // both branches): hashing it covers every segment the adapter/`UID`
    // decomposition drops — the popped child enumerator and any
    // non-`UID` segments after the first `UID`.
    let raw_tail = device_path_instance_tail(path)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.trim().to_string());
    match adapter_device_path_segment(path) {
        Some(adapter) if !adapter.is_empty() => {
            Some(format!("{adapter}:{uid}:{}", tail_hash(&raw_tail)))
        }
        _ => Some(match seed {
            // No stable adapter segment: per-adapter `UID`/target ids
            // collide across adapters and the raw tail is identical, so
            // seed the LUID + target id (see the seeded wrapper above).
            Some((target_id, adapter_low, adapter_high)) => conn_fallback_hash_seed(
                adapter_low,
                adapter_high,
                &format!("{target_id}:{uid}:{}", tail_hash(&raw_tail)),
            ),
            None => format!("{uid}:{}", tail_hash(&raw_tail)),
        }),
    }
}

/// Primary discriminator for a panel with no `UID` segment (or no parsable
/// base): the QueryDisplayConfig target id plus the stable adapter segment
/// (see [`adapter_device_path_segment`] — the adapter-instance prefix
/// before any `UID`, minus the child enumerator, the same segment
/// [`uid_with_adapter_suffix`] uses for `UID` panels) plus the path tail's
/// stable segments beyond it (see [`stable_tail_segments`]) plus a hash
/// of the raw instance tail (round-50, mirroring the raw-tail hash
/// [`uid_with_adapter_suffix`] appends for `UID` panels). Target ids
/// are per-adapter, so omitting the adapter made identical no-`UID`
/// panels on different adapters collide in their primary id; they were
/// then only separated by the full connector discriminator while both
/// were connected, and the survivor was renamed on unplug. The raw-tail
/// hash additionally covers every segment the adapter/stable-tail
/// decomposition drops (the popped child enumerator and any non-stable
/// segments), so two panels differing only in dropped segments no
/// longer collide in their primary id and are told apart only while
/// both are connected; the tradeoff matches the `UID` branch (an
/// enumerator flip on driver reinstall renames the panel instead of
/// silently sharing the sibling's id). The full
/// connector discriminator is still kept for the collision safety net in
/// [`suffix_duplicate_stable_ids`].
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn no_uid_primary_discriminator(target_id: u32, path: Option<&str>) -> String {
    let stable = path.and_then(stable_tail_segments).unwrap_or_default();
    let adapter = path
        .and_then(adapter_device_path_segment)
        .unwrap_or_default();
    // Raw instance tail for the hash appended below (same derivation as
    // `uid_with_adapter_suffix`): hash the whole tail segment string the
    // decomposition above dropped most of, falling back to the trimmed
    // whole path when there is no usable tail.
    let raw_tail = path
        .and_then(|p| device_path_instance_tail(p).filter(|s| !s.is_empty()))
        .map(|s| s.to_string())
        .unwrap_or_else(|| path.map(|p| p.trim().to_string()).unwrap_or_default());
    let raw_hash = tail_hash(&raw_tail);
    if adapter.is_empty() {
        format!("{target_id}:{stable}:{raw_hash}")
    } else if stable.is_empty() {
        format!("{target_id}:{adapter}:{raw_hash}")
    } else {
        format!("{target_id}:{adapter}:{stable}:{raw_hash}")
    }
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

/// Hash seed for the `DISPLAY#CONN-…` fallback id used when no device path
/// could be read at all: the adapter LUID plus the primary discriminator
/// (which already carries the per-adapter target id). Target ids are
/// per-adapter, so without the adapter two panels on different adapters
/// whose target lookups both failed would hash to the same `CONN` id and
/// only be told apart by the volatile GDI-name fallback. The LUID is
/// session-scoped — normally excluded everywhere else because it is
/// reassigned on reboot/driver restart — but with no device path there
/// is no stable adapter segment to use instead, and this branch is
/// already a degraded fallback.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn conn_fallback_hash_seed(adapter_low: u32, adapter_high: i32, primary: &str) -> String {
    format!("{adapter_low:x}:{adapter_high:x}:{primary}")
}

/// Hash seed for the no-`UID`/unparsable primary (see
/// [`no_uid_primary_discriminator`]): when the device path yielded a stable
/// adapter segment, the primary already carries it and the session-scoped
/// adapter LUID must NOT also be seeded (it rotates on reboot/driver
/// restart and would rename the panel). Only when no stable adapter
/// segment could be parsed (empty/short device-path tail) does the primary
/// lack any cross-adapter distinction — per-adapter target ids collide
/// there — so fall back to the LUID seed, the same degraded fallback
/// [`conn_fallback_hash_seed`] documents for the no-device-path branch.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn luid_seeded_primary(
    primary: &str,
    has_stable_adapter: bool,
    adapter_low: u32,
    adapter_high: i32,
) -> String {
    if has_stable_adapter {
        primary.to_string()
    } else {
        conn_fallback_hash_seed(adapter_low, adapter_high, primary)
    }
}

/// Stable id for one panel: `base` plus a hash of its own suffix input (see
/// [`uid_with_adapter_suffix`]), applied consistently to every panel (identical or
/// not, first enumerated or not) whenever a suffix exists. A panel's id therefore
/// does not depend on enumeration order or on whether an identical sibling is
/// currently connected. Panels without a suffix (or a fallback base, e.g. the GDI
/// name) keep the bare base.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn panel_stable_id(base: &str, tail: Option<&str>) -> String {
    match tail.map(str::trim).filter(|t| !t.is_empty()) {
        Some(tail) => format!("{base}-{}", tail_hash(tail)),
        None => base.to_string(),
    }
}

/// Suffixes *every* member of a duplicated stable id with a hash of its own
/// enumeration-independent discriminator (`discriminators[i]` for
/// `entries[i]`: the QueryDisplayConfig target id plus the device path's
/// stable `UID` segment and its adapter segment, which name the connector/
/// port and the adapter rather than the enumeration position or the
/// volatile render-source assignment — and, unlike the adapter LUID,
/// survive reboots/driver restarts).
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
    // Second pass: anything still duplicated gets its GDI name too.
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
    // Third pass: cloned displays share one GDI name across their
    // per-target entries, so the GDI suffix above is identical for every
    // clone target of an otherwise-colliding clone group and the ids are
    // still duplicates. Append a per-clone ordinal (position within the
    // still-colliding group) so each clone entry is unique this session.
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for e in entries.iter() {
        *counts.entry(e.stable_id.clone()).or_default() += 1;
    }
    if counts.values().all(|&n| n <= 1) {
        return;
    }
    // Ordinals are assigned in stable discriminator order, not enumeration
    // order: `discriminators[i]` is the device-path-derived stable key for
    // `entries[i]` (target id + adapter/`UID` path segments), so sorting
    // each still-colliding group by it (then friendly/GDI name, then index
    // for fully identical keys) maps the same path to the same ordinal when
    // enumeration reorders the clone group, instead of swapping ordinals.
    let mut groups: std::collections::HashMap<String, Vec<usize>> =
        std::collections::HashMap::new();
    for (i, e) in entries.iter().enumerate() {
        if counts.get(e.stable_id.as_str()).copied().unwrap_or(0) > 1 {
            groups.entry(e.stable_id.clone()).or_default().push(i);
        }
    }
    for (base, mut indices) in groups {
        indices.sort_by(|&a, &b| {
            discriminators[a]
                .cmp(&discriminators[b])
                .then_with(|| entries[a].friendly_name.cmp(&entries[b].friendly_name))
                .then_with(|| entries[a].gdi_name.cmp(&entries[b].gdi_name))
                .then_with(|| a.cmp(&b))
        });
        for (rank, idx) in indices.into_iter().enumerate() {
            entries[idx].stable_id = format!("{}#{}", base, rank + 1);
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
    display_identities_with_status().0
}

/// Like [`display_identities`], plus whether the identity enumeration
/// actually SUCCEEDED (round-42): `false` when the fresh
/// `QueryDisplayConfig` failed (the returned list is the previous cache,
/// or empty when there is none) or was incomplete (round-43: a
/// source-name lookup failed/empty, and the returned partial list was
/// not cached) — a stale/fallback answer that
/// must not be treated as a complete fresh topology. Internal callers
/// gating a topology payload on completeness (the Windows poll refresh)
/// need the distinction the plain list conflates. Off Windows there is
/// no query to fail, so the status is always `true`.
///
/// Public since round-49 so host callers outside this crate can gate a
/// topology payload on the same completeness flag (wrapped unchanged
/// from the internal query; [`display_identities`] keeps its plain-list
/// shape for existing callers).
pub fn display_identities_with_status() -> (Vec<DisplayIdentity>, bool) {
    #[cfg(target_os = "windows")]
    {
        windows_impl::cached_with_status()
    }
    #[cfg(not(target_os = "windows"))]
    {
        (Vec::new(), true)
    }
}

/// Resolves a GDI name to a stable id among `identities`.
///
/// Cloned displays share one GDI source, so several per-target entries
/// (each with its own target's stable id) legitimately carry the same GDI
/// name. A GDI name alone cannot name a specific clone target, so the
/// resolution must at least be a deterministic function of that per-target
/// set rather than whichever target enumeration happened to list first:
/// pick the smallest stable id among the matches, which is independent of
/// enumeration order (and unchanged when a clone target is added/removed
/// unless it becomes the new minimum).
pub fn stable_id_for_gdi_name<'a>(
    identities: &'a [DisplayIdentity],
    os_name: &str,
) -> Option<&'a str> {
    identities
        .iter()
        .filter(|d| d.gdi_name.eq_ignore_ascii_case(os_name))
        .min_by(|a, b| a.stable_id.cmp(&b.stable_id))
        .map(|d| d.stable_id.as_str())
}

/// Stable monitor id for an OS display name (the name itself when no identity is known).
pub fn stable_monitor_id(os_name: &str) -> String {
    stable_id_for_gdi_name(&display_identities(), os_name)
        .map(str::to_string)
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

    /// The cached/fresh identity list plus whether this call's
    /// enumeration succeeded (round-42): a TTL hit and a completed query
    /// are successes; a failed topology query returns the previous cache
    /// (or empty) with `false`, and an incomplete query (round-43: a
    /// source-name lookup failed or came back empty for some path)
    /// returns its partial list with `false` — so completeness checks on
    /// a post-refresh payload never mistake either fallback for a fresh
    /// result.
    pub(super) fn cached_with_status() -> (Vec<DisplayIdentity>, bool) {
        let mut cache = CACHE.lock();
        if let Some((at, list)) = cache.as_ref() {
            if at.elapsed() < TTL {
                return (list.clone(), true);
            }
        }
        // Only a complete query refreshes the cache/timestamp: a failed or
        // incomplete QueryDisplayConfig must be retried on the next call
        // instead of being cached for the whole TTL as a fresh success
        // (the previous value, if any, is kept stale in the cache; an
        // incomplete query's partial list is returned for this call only).
        match query() {
            Some((list, true)) => {
                *cache = Some((Instant::now(), list.clone()));
                (list, true)
            }
            Some((list, false)) => (list, false),
            None => (
                cache
                    .as_ref()
                    .map(|(_, list)| list.clone())
                    .unwrap_or_default(),
                false,
            ),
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
    /// QueryDisplayConfig target id plus the device path's stable `UID`
    /// segment and adapter segment (see [`super::stable_device_path_suffix`]
    /// and [`super::adapter_device_path_segment`]). The source id is
    /// deliberately excluded: it names the render-source (GDI) assignment,
    /// which changes when the same panel is moved between sources/clone
    /// groups. The adapter LUID is likewise excluded: it is reassigned on
    /// reboot/driver restart and would rename every monitor whose id is
    /// derived from this — the device path's adapter segment provides the
    /// stable cross-adapter distinction instead, so identical panels on
    /// different adapters (whose per-adapter target/`UID` numbers may
    /// collide) still differ.
    fn connector_discriminator(
        path: &DISPLAYCONFIG_PATH_INFO,
        device_path: Option<&str>,
    ) -> String {
        let tail = device_path
            .and_then(super::stable_device_path_suffix)
            .unwrap_or_default();
        let adapter = device_path
            .and_then(super::adapter_device_path_segment)
            .unwrap_or_default();
        format!("{}:{adapter}:{tail}", path.targetInfo.id)
    }

    /// Primary discriminator hashed into a no-`UID` panel's stable id:
    /// target id plus the stable adapter segment (the same segment
    /// [`super::adapter_device_path_segment`] gives `UID` panels) plus the
    /// path tail's stable segments beyond it (see
    /// [`super::no_uid_primary_discriminator`]). Including the adapter
    /// unconditionally keeps identical no-`UID` panels on different
    /// adapters distinct even when only one is connected, so unplugging a
    /// sibling does not rename the survivor.
    fn primary_discriminator(path: &DISPLAYCONFIG_PATH_INFO, device_path: Option<&str>) -> String {
        super::no_uid_primary_discriminator(path.targetInfo.id, device_path)
    }

    /// `None` only when the topology query itself fails (`cached` keeps the
    /// previous list then). Otherwise the identity list plus whether the
    /// query was *complete* (round-43): a failed or empty source-name
    /// lookup degrades only that monitor (skipped — its enumerated
    /// monitor falls back to its GDI name) and every other monitor keeps
    /// its stable id, instead of one failure aborting the whole query,
    /// but the missing entry makes the result incomplete, so the caller
    /// reports `false` and does not cache it as a fresh success. A target
    /// lookup failure alone stays a per-monitor discriminator fallback
    /// and does not mark the query incomplete.
    fn query() -> Option<(Vec<DisplayIdentity>, bool)> {
        let paths = active_paths()?;
        let mut complete = true;
        let mut out: Vec<DisplayIdentity> = Vec::new();
        // Enumeration-independent discriminator per entry (target id +
        // device-path `UID` and adapter segments; NO source id and NO
        // adapter LUID, both of which change without the panel moving),
        // used when stable ids collide and to suffix no-tail panels
        // unconditionally (see `suffix_duplicate_stable_ids` /
        // `connector_discriminator`).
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
                    // But the entry is missing, so the query as a whole is
                    // incomplete (round-43) and must not be cached/reported
                    // as a fresh success.
                    complete = false;
                    continue;
                }
                wide(&source.viewGdiDeviceName)
            };
            if gdi_name.is_empty() {
                complete = false;
                continue;
            }
            // Cloned (duplicated) displays share one GDI source: paths with
            // the same GDI name but different targets each keep their own
            // entry/discriminator (target id + own tail) instead of the
            // first-enumerated target silently naming the source, so the
            // identity set does not depend on clone enumeration order.
            // GDI-name lookups resolve deterministically over the whole
            // per-target set (see `stable_id_for_gdi_name`): a clone is one
            // logical GDI monitor, and its id must not depend on which
            // target enumeration listed first.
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
                // discriminator-based id (connector target id, no source
                // id and no LUID) instead of its bare volatile GDI name,
                // which would be renumbered on reconnect; all others keep
                // their ids.
                let discriminator = connector_discriminator(path, None);
                // No device path: seed the CONN hash with the adapter
                // LUID as well as the (per-adapter) target id, or two
                // target-lookup failures on different adapters with the
                // same target id collide here (see
                // `conn_fallback_hash_seed`).
                let adapter = path.targetInfo.adapterId;
                let stable_id = format!(
                    "DISPLAY#CONN-{}",
                    super::tail_hash(&super::conn_fallback_hash_seed(
                        adapter.LowPart,
                        adapter.HighPart,
                        &primary_discriminator(path, None),
                    ))
                );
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
            // target id + stable `UID`/adapter segments from the device
            // path, never the source id or the adapter LUID.
            let discriminator = connector_discriminator(path, Some(&device_path));
            // Every panel is suffixed by a hash of its own path (when present),
            // so identical panels never swap ids across enumeration reorders and
            // unplugging one does not rename the other. A `UID` panel's hash
            // input is its stable adapter segment plus its `UID`,
            // unconditionally: `UID`s are per-adapter, so identical panels on
            // different adapters sharing a `UID` must differ by adapter even
            // when only one of them is connected (suffixing by adapter only
            // for a currently-present collision would rename the survivor on
            // unplug). A panel with no `UID` gets the same always-suffixed
            // treatment from its primary discriminator — target id plus the
            // stable adapter segment plus the tail's stable segments beyond
            // it (nor only when a duplicate is currently present, nor only
            // when the path parsed) — for exactly the same reason: target
            // ids are per-adapter, so an adapter-free primary would collide
            // across adapters and rename the survivor on unplug. Any
            // remaining collision is suffixed for *all* of them below (with
            // the full connector discriminator), not just later ones.
            // Seeded `UID` suffix: when no stable adapter segment parses
            // (`UID`-first tail), the path alone is identical across
            // adapters, so the branch seeds the target adapter's LUID
            // plus the per-adapter target id — mirroring the
            // `luid_seeded_primary` seeding of the no-`UID` primaries
            // below (round-53). Panels whose adapter segment did parse
            // keep the unseeded path-only suffix, so the session-scoped
            // LUID never renames them across reboots.
            let target_adapter = path.targetInfo.adapterId;
            let tail = super::uid_with_adapter_suffix_seeded(
                &device_path,
                path.targetInfo.id,
                target_adapter.LowPart,
                target_adapter.HighPart,
            );
            let stable_id = match (parsed_base.as_deref(), tail.as_deref()) {
                (Some(base), Some(t)) => super::panel_stable_id(base, Some(t)),
                // No-`UID` and unparsable-path primaries include the adapter
                // LUID seed when the path gave no stable adapter segment
                // (see `luid_seeded_primary`): the primary otherwise carries
                // only the per-adapter target id (plus stable tail), so two
                // panels on different adapters collided here.
                (Some(base), None) => {
                    let adapter = path.targetInfo.adapterId;
                    let has_stable_adapter = super::adapter_device_path_segment(&device_path)
                        .is_some_and(|s| !s.is_empty());
                    let seeded = super::luid_seeded_primary(
                        &primary_discriminator(path, Some(&device_path)),
                        has_stable_adapter,
                        adapter.LowPart,
                        adapter.HighPart,
                    );
                    format!("{base}-{}", super::tail_hash(&seeded))
                }
                (None, _) => {
                    let adapter = path.targetInfo.adapterId;
                    let has_stable_adapter = super::adapter_device_path_segment(&device_path)
                        .is_some_and(|s| !s.is_empty());
                    let seeded = super::luid_seeded_primary(
                        &primary_discriminator(path, Some(&device_path)),
                        has_stable_adapter,
                        adapter.LowPart,
                        adapter.HighPart,
                    );
                    format!("DISPLAY#CONN-{}", super::tail_hash(&seeded))
                }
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
        Some((out, complete))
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
            // The counts come from the OS/driver: an implausible value must
            // fail the query (callers keep the previous cache) instead of
            // sizing an allocation from it. Real topologies are far below
            // this bound.
            if n_paths > 1024 || n_modes > 1024 {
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
        // Only the stable `UID` port segment is hashed: the card part
        // (`5&1d5ab3f3&0`, derived from the adapter's device instance and
        // shared by every panel on that adapter) rotates with the
        // adapter/driver and is excluded, so a new adapter/card part alone
        // does not rename the panel.
        assert_eq!(
            stable_device_path_suffix(
                r"\\?\DISPLAY#DEL41B8#5&1d5ab3f3&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
            )
            .as_deref(),
            Some("UID4352")
        );
        // Same panel after an adapter/driver change (new card part, same
        // `UID` port): the hashed tail — and so the stable id — is unchanged.
        assert_eq!(
            stable_device_path_suffix(
                r"\\?\DISPLAY#DEL41B8#9&deadbeef&1&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
            )
            .as_deref(),
            Some("UID4352")
        );
        // A card-part-only tail (no `UID`) has no stable segment left.
        assert_eq!(
            stable_device_path_suffix(
                r"\\?\DISPLAY#DEL41B8#5&1d5ab3f3&0#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
            ),
            None
        );
        assert_eq!(
            stable_device_path_suffix(
                r"\\?\DISPLAY#DEL41B8#5#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
            ),
            None
        );
        // The adapter segment is the card part before `&0&UID…` (child
        // enumerator dropped): stable across reboots, different between
        // adapters, and shared by panels on the same adapter.
        assert_eq!(
            adapter_device_path_segment(
                r"\\?\DISPLAY#DEL41B8#5&1d5ab3f3&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
            )
            .as_deref(),
            Some("5&1d5ab3f3")
        );
        assert_eq!(
            adapter_device_path_segment(
                r"\\?\DISPLAY#GSM5B7F#5&1d5ab3f3&0&UID4353#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
            )
            .as_deref(),
            Some("5&1d5ab3f3")
        );
        assert_ne!(
            adapter_device_path_segment(r"\\?\DISPLAY#DEL41B8#7&307b5912&0&UID4352#{}"),
            adapter_device_path_segment(r"\\?\DISPLAY#DEL41B8#5&1d5ab3f3&0&UID4352#{}")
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
        // Non-`DISPLAY#` paths are ASCII-uppercase normalized too
        // (round-49), like the PnP branch above.
        assert_eq!(
            stable_id_from_device_path(r"\\?\foo#bar123#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}")
                .as_deref(),
            Some("FOO#BAR123")
        );
        assert_eq!(
            stable_id_from_device_path("someDisplayPath").as_deref(),
            Some("SOMEDISPLAYPATH")
        );
        // Tail hashing folds case (UID segment casing varies).
        assert_eq!(tail_hash("uid4352"), tail_hash("UID4352"));
        // Collisions are decided by the stable `UID` segment alone:
        // differing only in the rotating card part hashes the same,
        // differing in the `UID` port does not.
        let suffix_of = |p: &str| stable_device_path_suffix(p).unwrap();
        assert_eq!(
            suffix_of(r"\\?\DISPLAY#DEL41B8#5&AAAA&0&UID1#{}"),
            suffix_of(r"\\?\DISPLAY#DEL41B8#9&BBBB&0&UID1#{}")
        );
        assert_ne!(
            suffix_of(r"\\?\DISPLAY#DEL41B8#5&AAAA&0&UID1#{}"),
            suffix_of(r"\\?\DISPLAY#DEL41B8#5&AAAA&0&UID2#{}")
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
                stable_device_path_suffix(p).as_deref(),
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
    fn uid_and_no_uid_panels_carry_their_adapter_unconditionally() {
        // Identical panels on different adapters sharing a per-adapter
        // `UID`: the primary suffix (stable adapter segment + `UID`) must
        // already differ, so neither id changes when the sibling unplugs.
        let path_a =
            r"\\?\DISPLAY#DEL41B8#5&1d5ab3f3&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";
        let path_b =
            r"\\?\DISPLAY#DEL41B8#7&307b5912&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";
        // Adapter branch (round-47): adapter + `UID` + raw-tail hash, so
        // segments the decomposition drops (the popped child enumerator
        // and non-`UID` segments after the `UID`) also discriminate —
        // exactly the raw-tail hash the no-adapter branch already carried.
        assert_eq!(
            uid_with_adapter_suffix(path_a).as_deref(),
            Some(format!("5&1d5ab3f3:UID4352:{}", tail_hash("5&1d5ab3f3&0&UID4352")).as_str())
        );
        assert_ne!(
            uid_with_adapter_suffix(path_a),
            uid_with_adapter_suffix(path_b)
        );
        // Differing only in the popped child enumerator (`0` vs `1`, the
        // segment `adapter_device_path_segment` drops): the raw-tail
        // hash still separates the panels instead of colliding their
        // primary ids.
        assert_ne!(
            uid_with_adapter_suffix(r"\\?\DISPLAY#DEL41B8#5&1d5ab3f3&0&UID4352#{}"),
            uid_with_adapter_suffix(r"\\?\DISPLAY#DEL41B8#5&1d5ab3f3&1&UID4352#{}")
        );
        // Differing only in a non-`UID` segment after the `UID` (also
        // dropped by the adapter/`UID` decomposition): separated too.
        assert_ne!(
            uid_with_adapter_suffix(r"\\?\DISPLAY#DEL41B8#5&1d5ab3f3&0&UID4352&AAAA#{}"),
            uid_with_adapter_suffix(r"\\?\DISPLAY#DEL41B8#5&1d5ab3f3&0&UID4352&BBBB#{}")
        );
        assert_eq!(
            uid_with_adapter_suffix(path_a),
            uid_with_adapter_suffix(path_a),
            "identical raw tails hash identically (deterministic)"
        );
        let id_of = |p: &str| {
            panel_stable_id(
                &stable_id_from_device_path(p).unwrap(),
                uid_with_adapter_suffix(p).as_deref(),
            )
        };
        assert_ne!(id_of(path_a), id_of(path_b));
        assert_eq!(id_of(path_a), id_of(path_a));
        // No adapter segment parses (`UID` first in the tail): never the
        // bare per-adapter `UID` alone, and a raw-tail distinction the
        // adapter parser dropped (segments after the `UID`) separates
        // panels deterministically.
        let bare_a = r"\\?\DISPLAY#DEL41B8#UID4352&AAAA#{}";
        let bare_b = r"\\?\DISPLAY#DEL41B8#UID4352&BBBB#{}";
        assert_eq!(
            adapter_device_path_segment(bare_a),
            None,
            "precondition: no parsed adapter segment"
        );
        let bare_suffix_a = uid_with_adapter_suffix(bare_a).unwrap();
        assert_ne!(bare_suffix_a, "UID4352");
        assert!(bare_suffix_a.starts_with("UID4352:"), "{bare_suffix_a}");
        assert_eq!(uid_with_adapter_suffix(bare_a).unwrap(), bare_suffix_a);
        assert_ne!(
            uid_with_adapter_suffix(bare_a),
            uid_with_adapter_suffix(bare_b)
        );
        // A `UID`-only tail is likewise never bare.
        assert_ne!(
            uid_with_adapter_suffix(r"\\?\DISPLAY#DEL41B8#UID4352#{}").as_deref(),
            Some("UID4352")
        );
        // No-`UID` primary: stable tail segments beyond the adapter segment,
        // plus that adapter segment (same segment `UID` panels carry).
        // The child enumerator (`0`) after the adapter segment rotates on
        // driver reinstall and is excluded, like in the adapter segment.
        assert_eq!(
            stable_tail_segments(r"\\?\DISPLAY#DEL41B8#5&AAAA&0&UID1#{}").as_deref(),
            Some("UID1")
        );
        assert_eq!(
            stable_tail_segments(r"\\?\DISPLAY#DEL41B8#5&AAAA&0#{}").as_deref(),
            None
        );
        // Identical no-`UID` panels on different adapters share the
        // per-adapter target id and stable tail (`0`), so the primary must
        // carry the stable adapter segment unconditionally — otherwise
        // they collide while both are connected and the survivor is
        // renamed on unplug (exactly the `UID` case above).
        assert_eq!(
            no_uid_primary_discriminator(7, Some(r"\\?\DISPLAY#DEL41B8#5&AAAA&0#{}")),
            format!("7:5&AAAA:{}", tail_hash("5&AAAA&0"))
        );
        assert_ne!(
            no_uid_primary_discriminator(7, Some(r"\\?\DISPLAY#DEL41B8#5&AAAA&0#{}")),
            no_uid_primary_discriminator(7, Some(r"\\?\DISPLAY#DEL41B8#9&BBBB&0#{}"))
        );
        // Differing only in the dropped child enumerator (`0` vs `1`): the
        // adapter/stable-tail decomposition drops it for both panels, so
        // the raw-tail hash (round-50) is what separates them.
        assert_ne!(
            no_uid_primary_discriminator(7, Some(r"\\?\DISPLAY#DEL41B8#5&AAAA&0#{}")),
            no_uid_primary_discriminator(7, Some(r"\\?\DISPLAY#DEL41B8#5&AAAA&1#{}"))
        );
        // Same adapter, same target, same tail: stable.
        assert_eq!(
            no_uid_primary_discriminator(7, Some(r"\\?\DISPLAY#DEL41B8#5&AAAA&0#{}")),
            no_uid_primary_discriminator(7, Some(r"\\?\DISPLAY#DEL41B8#5&AAAA&0#{}"))
        );
        assert_ne!(
            no_uid_primary_discriminator(7, Some(r"\\?\DISPLAY#DEL41B8#5&AAAA&0#{}")),
            no_uid_primary_discriminator(8, Some(r"\\?\DISPLAY#DEL41B8#5&AAAA&0#{}"))
        );
        assert_eq!(
            no_uid_primary_discriminator(7, None),
            format!("7::{}", tail_hash(""))
        );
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
        let discs = vec!["512:5&AAAA:UID1".to_string(), "513:5&AAAA:UID2".to_string()];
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
    fn conn_fallback_seed_distinguishes_adapters() {
        // Same per-adapter target id, different adapter LUIDs: the CONN
        // hash seed must differ (and be stable for the same adapter).
        assert_ne!(
            conn_fallback_hash_seed(0x1111, 0, "7:"),
            conn_fallback_hash_seed(0x2222, 0, "7:")
        );
        assert_ne!(
            conn_fallback_hash_seed(0x1111, 0, "7:"),
            conn_fallback_hash_seed(0x1111, 1, "7:")
        );
        assert_eq!(
            conn_fallback_hash_seed(0x1111, 0, "7:"),
            conn_fallback_hash_seed(0x1111, 0, "7:")
        );
        assert_ne!(
            tail_hash(&conn_fallback_hash_seed(0x1111, 0, "7:")),
            tail_hash(&conn_fallback_hash_seed(0x2222, 0, "7:"))
        );
    }

    #[test]
    fn uid_no_adapter_suffix_seeds_luid_and_target() {
        // `UID`-first tails carry no adapter segment: two identical
        // panels on different adapters have byte-identical device paths,
        // so the path-only suffix collides (round-53). The seeded form
        // used by the query must separate them by LUID and by target id,
        // deterministically for the same adapter/target.
        let bare = r"\\?\DISPLAY#DEL41B8#UID4352&AAAA#{}";
        assert_eq!(
            adapter_device_path_segment(bare),
            None,
            "precondition: no parsed adapter segment"
        );
        let seeded_a = uid_with_adapter_suffix_seeded(bare, 7, 0x1111, 0).unwrap();
        let seeded_b = uid_with_adapter_suffix_seeded(bare, 7, 0x2222, 0).unwrap();
        assert_ne!(seeded_a, seeded_b);
        assert_ne!(
            seeded_a,
            uid_with_adapter_suffix_seeded(bare, 8, 0x1111, 0).unwrap()
        );
        assert_ne!(
            uid_with_adapter_suffix_seeded(bare, 7, 0x1111, 0).unwrap(),
            uid_with_adapter_suffix_seeded(bare, 7, 0x1111, 1).unwrap()
        );
        assert_eq!(
            seeded_a,
            uid_with_adapter_suffix_seeded(bare, 7, 0x1111, 0).unwrap()
        );
        // The LUID/target seed rides the same conn-fallback seed shape
        // `luid_seeded_primary` uses for no-`UID` panels.
        assert_eq!(
            seeded_a,
            conn_fallback_hash_seed(
                0x1111,
                0,
                &format!("7:UID4352:{}", tail_hash("UID4352&AAAA")),
            )
        );
        // And the resulting panel ids differ (no collision fallback needed).
        let id_of_seeded = |low: u32| {
            panel_stable_id(
                &stable_id_from_device_path(bare).unwrap(),
                uid_with_adapter_suffix_seeded(bare, 7, low, 0).as_deref(),
            )
        };
        assert_ne!(id_of_seeded(0x1111), id_of_seeded(0x2222));
        // With a stable adapter segment, the seed is NOT applied: the
        // suffix is the path-only form regardless of LUID/target, so a
        // reboot-scoped LUID change cannot rename the panel.
        let with_adapter =
            r"\\?\DISPLAY#DEL41B8#5&1d5ab3f3&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";
        assert_eq!(
            uid_with_adapter_suffix_seeded(with_adapter, 7, 0x1111, 0),
            uid_with_adapter_suffix(with_adapter)
        );
        assert_eq!(
            uid_with_adapter_suffix_seeded(with_adapter, 9, 0x2222, 3),
            uid_with_adapter_suffix(with_adapter)
        );
    }

    #[test]
    fn luid_seed_only_when_no_stable_adapter_segment() {
        // Stable adapter segment present: primary is used unchanged (the
        // session-scoped LUID must not rename the panel across reboots).
        assert_eq!(luid_seeded_primary("7:5&AAAA", true, 0x1111, 0), "7:5&AAAA");
        assert_eq!(luid_seeded_primary("7:5&AAAA", true, 0x2222, 9), "7:5&AAAA");
        // No stable adapter segment: per-adapter target ids collide, so the
        // LUID seed separates adapters (stable for the same adapter).
        assert_ne!(
            luid_seeded_primary("7:", false, 0x1111, 0),
            luid_seeded_primary("7:", false, 0x2222, 0)
        );
        assert_eq!(
            luid_seeded_primary("7:", false, 0x1111, 0),
            luid_seeded_primary("7:", false, 0x1111, 0)
        );
    }

    #[test]
    fn clone_ordinals_follow_discriminator_order_not_enumeration_order() {
        // These two discriminators collide under `tail_hash` (FNV-1a), so
        // passes 1-2 leave the clone ids identical and pass 3 must separate
        // them. The ordinal must follow the discriminator (device-path
        // derived) order, not the enumeration position: reversing the
        // enumeration swaps the positions but not the per-disc ordinals.
        let entry = DisplayIdentity {
            gdi_name: r"\\.\DISPLAY1".to_string(),
            stable_id: "DISPLAY#DEL41B8".to_string(),
            friendly_name: None,
        };
        let disc_a = "512:5&AAAA:UID122789".to_string();
        let disc_b = "512:5&AAAA:UID339192".to_string();
        assert_eq!(tail_hash(&disc_a), tail_hash(&disc_b));
        let mut forward = vec![entry.clone(), entry.clone()];
        suffix_duplicate_stable_ids(&mut forward, &[disc_a.clone(), disc_b.clone()]);
        let mut reversed = vec![entry.clone(), entry.clone()];
        suffix_duplicate_stable_ids(&mut reversed, &[disc_b, disc_a]);
        // disc_a < disc_b lexicographically, so disc_a gets #1 in both orders.
        assert!(forward[0].stable_id.ends_with("#1"), "{forward:?}");
        assert!(forward[1].stable_id.ends_with("#2"), "{forward:?}");
        assert_eq!(reversed[0].stable_id, forward[1].stable_id);
        assert_eq!(reversed[1].stable_id, forward[0].stable_id);
    }

    #[test]
    fn clone_group_fallback_is_unique_per_clone() {
        // Cloned targets share one GDI name and (pathologically) one
        // discriminator: the GDI suffix alone cannot separate them, so
        // each clone entry must still end up with a unique id.
        let entry = DisplayIdentity {
            gdi_name: r"\\.\DISPLAY1".to_string(),
            stable_id: "DISPLAY#DEL41B8".to_string(),
            friendly_name: None,
        };
        let mut entries = vec![entry.clone(), entry.clone(), entry];
        let discs = vec![
            "512::".to_string(),
            "512::".to_string(),
            "512::".to_string(),
        ];
        suffix_duplicate_stable_ids(&mut entries, &discs);
        let mut ids: Vec<&str> = entries.iter().map(|e| e.stable_id.as_str()).collect();
        let total = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), total, "clone ids not unique: {entries:?}");
    }

    #[test]
    fn cloned_gdi_resolution_is_enumeration_independent() {
        // A clone group shares one GDI name across per-target entries:
        // resolution must name the same entry regardless of the order the
        // targets were enumerated in (not silently the first-listed).
        let entry = |stable_id: &str| DisplayIdentity {
            gdi_name: r"\\.\DISPLAY1".to_string(),
            stable_id: stable_id.to_string(),
            friendly_name: None,
        };
        let forward = vec![entry("DISPLAY#BBB-2222"), entry("DISPLAY#AAA-1111")];
        let mut reversed = forward.clone();
        reversed.reverse();
        assert_eq!(
            stable_id_for_gdi_name(&forward, r"\\.\DISPLAY1"),
            Some("DISPLAY#AAA-1111")
        );
        assert_eq!(
            stable_id_for_gdi_name(&reversed, r"\\.\DISPLAY1"),
            Some("DISPLAY#AAA-1111")
        );
        assert_eq!(stable_id_for_gdi_name(&forward, r"\\.\DISPLAY9"), None);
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
        // Non-empty + exact-count parity (round-44): an empty identity
        // list (or one covering fewer/more GDI devices than are
        // actually connected) must fail here, not pass vacuously
        // through the per-monitor loop below.
        assert!(
            !ids.is_empty(),
            "no display identities reported for {} connected GDI display(s)",
            gdi.len()
        );
        assert!(
            !gdi.is_empty(),
            "no connected GDI displays enumerated; identities: {ids:?}"
        );
        // Cloned topologies legitimately yield more identities than GDI
        // names (several target ids share one GDI name), so exact-count
        // parity would false-fail there; instead every identity must
        // name a connected GDI device and every GDI device must appear.
        for d in &ids {
            assert!(
                gdi.iter().any(|m| m.device_name == d.gdi_name),
                "stale identity {} names no connected GDI display (gdi: {:?})",
                d.gdi_name,
                gdi.iter().map(|m| &m.device_name).collect::<Vec<_>>()
            );
        }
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
