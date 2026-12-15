//! DepotDownloader's remembered Steam logins (`-remember-password`).
//!
//! DepotDownloader 3.4 keeps them in `account.config`, a raw-deflate protobuf-net
//! `AccountSettingsStore` in .NET's per-user IsolatedStorage (outside TruongPaper's data
//! folder, so uninstalling or signing out of TruongPaper left it behind):
//!
//! - field 2: `ContentServerPenalty` (`map<string, int32>`)
//! - field 4: `LoginTokens` (`map<string, string>`, account name -> refresh token, keys
//!   compared case-insensitively)
//! - field 5: `GuardData` (`map<string, string>`, account name -> Steam Guard data)
//!
//! While a token exists for an account, DepotDownloader logs in with it and never asks for a
//! password, so after "Sign out" any password "worked" for that account name. Signing out
//! removes the account's entries; everything else in the file is kept byte for byte.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const LOGIN_TOKENS: u64 = 4;
const GUARD_DATA: u64 = 5;
/// Largest `account.config` read (real files are a few KB).
const MAX_STORE_BYTES: u64 = 4 * 1024 * 1024;
/// Largest field count materialized by [`fields`] (real stores have a
/// handful of fields). A 4 MiB store of 1-byte varint fields could
/// otherwise materialize ~2M `Field` entries (~100 MB transient) on
/// every parse; past this bound the store is rejected outright, which
/// every caller already treats fail-closed (present/malformed).
const MAX_STORE_FIELDS: usize = 100_000;

fn read_varint(b: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    for idx in 0u32..10 {
        let byte = *b.get(*at)?;
        *at += 1;
        let payload = u64::from(byte & 0x7f);
        // The 10th byte may only contribute bit 63: a payload above 1
        // sets bits at or past 2^64, which the shifted-or below would
        // silently truncate into a DIFFERENT value. Reject overflow
        // varints outright (and a continuation on the 10th byte, which
        // would need an 11th byte past the u64 range).
        if idx == 9 && (payload > 1 || byte & 0x80 != 0) {
            return None;
        }
        value |= payload << (idx * 7);
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

/// One top-level field: number, and the byte range of the whole field (tag included).
struct Field {
    number: u64,
    raw: std::ops::Range<usize>,
    /// Payload of a length-delimited field.
    body: Option<std::ops::Range<usize>>,
}

/// Splits a protobuf message into its fields; `None` when it is not valid protobuf.
fn fields(b: &[u8]) -> Option<Vec<Field>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < b.len() {
        let start = at;
        let tag = read_varint(b, &mut at)?;
        // Protobuf field numbers fit in 29 bits and a tag varint in a
        // u32: a larger tag is malformed, never a field to preserve or
        // match. Fail closed (every caller already treats a parse
        // failure as a present/malformed store).
        if tag > u64::from(u32::MAX) {
            return None;
        }
        let (number, wire) = (tag >> 3, tag & 7);
        if number == 0 || number > (1u64 << 29) - 1 {
            return None;
        }
        let body = match wire {
            0 => {
                read_varint(b, &mut at)?;
                None
            }
            1 => {
                at = at.checked_add(8).filter(|&e| e <= b.len())?;
                None
            }
            2 => {
                let len = usize::try_from(read_varint(b, &mut at)?).ok()?;
                let end = at.checked_add(len).filter(|&e| e <= b.len())?;
                let body = at..end;
                at = end;
                Some(body)
            }
            5 => {
                at = at.checked_add(4).filter(|&e| e <= b.len())?;
                None
            }
            _ => return None,
        };
        if out.len() >= MAX_STORE_FIELDS {
            return None;
        }
        out.push(Field {
            number,
            raw: start..at,
            body,
        });
    }
    Some(out)
}

/// Key (field 1) of a map entry. Protobuf semantics are last-wins for repeated
/// singular fields, so a duplicated key field resolves to its LAST occurrence.
fn entry_key(entry: &[u8]) -> Option<String> {
    let f = fields(entry)?;
    let key = f.iter().rev().find(|f| f.number == 1)?.body.clone()?;
    String::from_utf8(entry[key].to_vec()).ok()
}

/// Reads a store file bounded by bytes actually read (cap+1): `Ok(None)` when the
/// contents exceed [`MAX_STORE_BYTES`], instead of a stat-then-unbounded-read that a
/// growing file races past.
fn read_store_bounded(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let file = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    file.take(MAX_STORE_BYTES + 1).read_to_end(&mut buf)?;
    Ok((buf.len() as u64 <= MAX_STORE_BYTES).then_some(buf))
}

/// Simple case folding of one character, mirroring .NET
/// `OrdinalIgnoreCase` (Unicode simple case folding per codepoint, NOT
/// full folding): where the full lowercase mapping is a single char it
/// is the simple fold for almost every codepoint, but a handful of
/// codepoints fold differently from (or despite having no) lowercase
/// mapping — Kelvin sign U+212A → `k`, long s U+017F → `s`, micro sign
/// U+00B5 → Greek mu U+03BC, final sigma U+03C2 → sigma U+03C3,
/// combining ypogegrammeni U+0345 → U+03B9, long-s-with-dot U+1E9B →
/// U+1E61 (ṡ, NOT `s`), Greek prosgegrammeni U+1FBE → U+03B9, the
/// Greek symbol letters (U+03D0 ϐ → U+03B2, U+03D1 ϑ → U+03B8,
/// U+03D5 ϕ → U+03C6, U+03D6 ϖ → U+03C0, U+03F0 ϰ → U+03BA,
/// U+03F1 ϱ → U+03C1, U+03F5 ϵ → U+03B5), the Greek small letters
/// whose canonical fold differs from their (identity) lowercase
/// (U+1FD3 → U+0390, U+1FE3 → U+03B0), the long-s-t ligature
/// U+FB05 → U+FB06, and the Cyrillic variant
/// small letters U+1C80–U+1C88 (whose lowercase is themselves, so the
/// lowercase fallback below would never equate them with the standard
/// letters U+0432/0434/043E/0441/0442/044A/0463/A64B they fold to).
/// Cherokee is the one range where the simple fold differs from the
/// lowercase mapping in the OTHER direction (U+13A0–13F5 fold to
/// themselves, U+AB70–ABBF fold up to U+13A0–13EF, U+13F8–13FD fold to
/// U+13F0–13F5); mapping both ranges explicitly keeps the same
/// equivalences the lowercase fallback coincidentally produced, at
/// the canonical fold targets. Chars whose full lowercase expands
/// (U+0130 İ → i + combining dot) have NO simple fold and fold to
/// themselves. Multi-char full folds (U+1FB3 Greek ypogegrammeni
/// letters → alpha+iota, ß → ss) have no single-char simple fold for
/// the lowercase letter itself, so it folds to itself — its capital
/// counterpart still reaches it through the single-char lowercase
/// mapping (U+1FBC → U+1FB3).
fn fold_key_char(c: char) -> char {
    match c {
        '\u{212A}' => 'k',
        '\u{017F}' => 's',
        '\u{1E9B}' => '\u{1E61}',
        '\u{00B5}' => '\u{03BC}',
        '\u{03C2}' => '\u{03C3}',
        '\u{0345}' | '\u{1FBE}' => '\u{03B9}',
        '\u{03D0}' => '\u{03B2}',
        '\u{03D1}' => '\u{03B8}',
        '\u{03D5}' => '\u{03C6}',
        '\u{03D6}' => '\u{03C0}',
        '\u{03F0}' => '\u{03BA}',
        '\u{03F1}' => '\u{03C1}',
        '\u{03F5}' => '\u{03B5}',
        '\u{1FD3}' => '\u{0390}',
        '\u{1FE3}' => '\u{03B0}',
        '\u{FB05}' => '\u{FB06}',
        '\u{1C80}' => '\u{0432}',
        '\u{1C81}' => '\u{0434}',
        '\u{1C82}' => '\u{043E}',
        '\u{1C83}' => '\u{0441}',
        '\u{1C84}' | '\u{1C85}' => '\u{0442}',
        '\u{1C86}' => '\u{044A}',
        '\u{1C87}' => '\u{0463}',
        '\u{1C88}' => '\u{A64B}',
        // Cherokee capitals fold to themselves (not to their
        // lowercase U+AB70… forms); the small letters fold up to them.
        '\u{13A0}'..='\u{13F5}' => c,
        '\u{13F8}'..='\u{13FD}' => char::from_u32(0x13F0 + (c as u32 - 0x13F8)).unwrap_or(c),
        '\u{AB70}'..='\u{ABBF}' => char::from_u32(0x13A0 + (c as u32 - 0xAB70)).unwrap_or(c),
        _ => {
            let mut lower = c.to_lowercase();
            match (lower.next(), lower.next()) {
                (Some(one), None) => one,
                _ => c,
            }
        }
    }
}

/// `.NET OrdinalIgnoreCase` equality for account keys: codepoint-wise
/// simple-fold equality (see [`fold_key_char`]), so keys Steam/.NET
/// treat as the same account (`KELVIN` vs `Kelvin`, `ſteam` vs
/// `steam`) match here too — `eq_ignore_ascii_case` missed every
/// non-ASCII fold.
fn ordinal_ignore_case_eq(a: &str, b: &str) -> bool {
    let mut ai = a.chars();
    let mut bi = b.chars();
    loop {
        match (ai.next(), bi.next()) {
            (None, None) => return true,
            (Some(x), Some(y)) if fold_key_char(x) == fold_key_char(y) => {}
            _ => return false,
        }
    }
}

/// `store` without the entries of `account` in the maps `remove` (field numbers). `None` when
/// `store` is not an `AccountSettingsStore` or holds nothing for `account`.
#[cfg(test)] // production path uses `without_account_parsed` directly
fn without_account(store: &[u8], account: &str, remove: &[u64]) -> Option<Vec<u8>> {
    let parsed = fields(store)?;
    without_account_parsed(store, &parsed, account, remove)
}

/// [`without_account`] on an already-parsed store, so callers that
/// parsed once for validation (`forget_in_file`) reuse that parse
/// instead of materializing a second field vec while the first is
/// still retained.
fn without_account_parsed(
    store: &[u8],
    parsed: &[Field],
    account: &str,
    remove: &[u64],
) -> Option<Vec<u8>> {
    // Unknown/future fields are preserved byte-for-byte on rewrite (only entries in
    // `remove` whose key matches are dropped): rejecting them would make legacy or
    // newer stores unwritable even though the token removal itself is well-defined.
    // `has_login_token` applies the same no-whitelist rule, so both agree on a store.
    let mut out = Vec::with_capacity(store.len());
    let mut removed = false;
    for f in parsed {
        let drop = remove.contains(&f.number)
            && f.body
                .clone()
                .and_then(|body| entry_key(&store[body]))
                .is_some_and(|key| ordinal_ignore_case_eq(&key, account));
        if drop {
            removed = true;
        } else {
            out.extend_from_slice(&store[f.raw.clone()]);
        }
    }
    removed.then_some(out)
}

fn inflate(compressed: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    // Read one byte past the cap: an oversized store is rejected outright instead of being
    // silently truncated (a truncated prefix could parse and then be rewritten without the
    // remainder of the file).
    flate2::read::DeflateDecoder::new(compressed)
        .take(MAX_STORE_BYTES + 1)
        .read_to_end(&mut out)
        .ok()?;
    if out.len() as u64 > MAX_STORE_BYTES {
        return None;
    }
    Some(out)
}

fn deflate(raw: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder =
        flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(raw)?;
    encoder.finish()
}

/// The passwd entry for the effective UID via `getpwuid_r` (NSS /
/// OpenDirectory on macOS, NSS on Linux), as `(uid, name, home)`:
/// users that exist only in NSS/OD have no `/etc/passwd` line, so the
/// file parse in [`home_dir_candidates`] misses them when `$HOME` is
/// unset. The kernel credential cannot be spoofed by env vars, so this
/// entry is authoritative when it resolves. Layouts are the platform
/// `struct passwd` definitions (BSD/macOS and glibc differ past
/// `pw_gid`); other Unix targets return `None` rather than guessing.
#[cfg(unix)]
#[cfg(target_os = "macos")]
#[repr(C)]
struct PasswdEntry {
    pw_name: *const std::ffi::c_char,
    pw_passwd: *const std::ffi::c_char,
    pw_uid: u32,
    pw_gid: u32,
    pw_change: i64,
    pw_class: *const std::ffi::c_char,
    pw_gecos: *const std::ffi::c_char,
    pw_dir: *const std::ffi::c_char,
    pw_shell: *const std::ffi::c_char,
    // macOS `struct passwd` carries a trailing `pw_expire` (time_t):
    // the real struct is 72 B on 64-bit targets, so a 64 B buffer let
    // `getpwuid_r` write past the entry. `_tail` pads every entry to
    // a common 128 B so the callee's struct always fits with room.
    pw_expire: i64,
    _tail: [u64; 7],
}

#[cfg(unix)]
#[cfg(target_os = "freebsd")]
#[repr(C)]
struct PasswdEntry {
    pw_name: *const std::ffi::c_char,
    pw_passwd: *const std::ffi::c_char,
    pw_uid: u32,
    pw_gid: u32,
    pw_change: i64,
    pw_class: *const std::ffi::c_char,
    pw_gecos: *const std::ffi::c_char,
    pw_dir: *const std::ffi::c_char,
    pw_shell: *const std::ffi::c_char,
    // FreeBSD additionally carries `pw_fields` (int) after
    // `pw_expire`: 80 B with trailing padding on 64-bit targets.
    pw_expire: i64,
    pw_fields: i32,
    _pad: u32,
    _tail: [u64; 6],
}

#[cfg(unix)]
#[cfg(target_os = "linux")]
#[repr(C)]
struct PasswdEntry {
    pw_name: *const std::ffi::c_char,
    pw_passwd: *const std::ffi::c_char,
    pw_uid: u32,
    pw_gid: u32,
    pw_gecos: *const std::ffi::c_char,
    pw_dir: *const std::ffi::c_char,
    pw_shell: *const std::ffi::c_char,
    _tail: [u64; 10],
}

#[cfg(unix)]
fn euid_passwd_entry() -> Option<(u32, String, PathBuf)> {
    #[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "linux"))]
    {
        extern "C" {
            fn geteuid() -> u32;
            fn getpwuid_r(
                uid: u32,
                pwd: *mut PasswdEntry,
                buf: *mut std::ffi::c_char,
                buflen: usize,
                result: *mut *mut PasswdEntry,
            ) -> std::ffi::c_int;
        }
        unsafe {
            use std::os::unix::ffi::OsStringExt;
            let uid = geteuid();
            // `getpwuid_r` reports ERANGE (34 on macOS/Linux/FreeBSD)
            // when the name/gecos/dir/shell strings do not fit the
            // caller buffer: retry with a doubled buffer (to a 64 KiB
            // cap) instead of giving up on entries with long fields.
            // The entry is re-zeroed per attempt (`getpwuid_r` may
            // have partially filled it), and the strings are copied
            // out before the attempt's buffer drops.
            let mut buflen = 4096usize;
            loop {
                let mut entry = std::mem::zeroed::<PasswdEntry>();
                let mut buf = vec![0u8; buflen];
                let mut result: *mut PasswdEntry = std::ptr::null_mut();
                let rc = getpwuid_r(
                    uid,
                    &mut entry,
                    buf.as_mut_ptr().cast::<std::ffi::c_char>(),
                    buf.len(),
                    &mut result,
                );
                if rc == 34 && buflen < 64 * 1024 {
                    buflen *= 2;
                    continue;
                }
                if rc != 0
                    || result.is_null()
                    || entry.pw_uid != uid
                    || entry.pw_name.is_null()
                    || entry.pw_dir.is_null()
                {
                    return None;
                }
                let name = std::ffi::CStr::from_ptr(entry.pw_name)
                    .to_string_lossy()
                    .into_owned();
                // Home dirs are paths, not text: build the candidate from
                // the raw bytes (`OsString`) so a non-UTF-8 `pw_dir` keeps
                // its exact bytes instead of lossy-replacement corruption
                // pointing the scan at a different (wrong-user) directory.
                let dir = PathBuf::from(std::ffi::OsString::from_vec(
                    std::ffi::CStr::from_ptr(entry.pw_dir).to_bytes().to_vec(),
                ));
                if dir.as_os_str().is_empty() {
                    return None;
                }
                return Some((uid, name, dir));
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "freebsd", target_os = "linux")))]
    {
        None
    }
}

/// Home-directory candidates for the Unix IsolatedStorage roots:
/// 1. `$HOME` when set, non-empty and absolute. A relative (non-empty)
///    HOME yields NO candidates at all (fail closed, like a UID
///    mismatch): .NET would use it verbatim as a CWD-relative root,
///    so a passwd/conventional home could be the wrong user's store.
///    An EMPTY HOME falls through to the candidates below.
/// 2. The effective-UID passwd entry via `getpwuid_r` (NSS/OD aware —
///    see [`euid_passwd_entry`]). On macOS this is UNIONED with an
///    absolute `$HOME` (`.NET`'s getpwuid home can differ from an
///    overridden `$HOME`, and a store under either root must be
///    found; the roots dedupe canonically in
///    [`isolated_storage_roots`]); elsewhere it is used when `$HOME`
///    is unset/empty. When it resolves absolutely it is authoritative
///    and the fallbacks below are skipped.
/// 3. Otherwise the passwd entry: `/etc/passwd` is parsed for the entry
///    whose UID matches `$UID` (when set) or whose name matches `$USER`,
///    and its home field (field 6) is used when absolute.
/// 4. Otherwise the conventional dirs-equivalent path — `/Users/<USER>` on
///    macOS, `/home/<USER>` on Linux — but only when `$USER` is a plain
///    single path component and that directory actually exists.
/// `pub(crate)`: `local_sync::find_default_steam_roots` shares this
/// resolution (round-47 slice-85) instead of re-deriving `$HOME`.
pub(crate) fn home_dir_candidates() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut home_env_absolute = false;
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let home = PathBuf::from(home);
        if !home.is_absolute() {
            // Relative (non-empty) HOME: fail closed with NO candidates,
            // exactly like a UID mismatch below. .NET uses a relative HOME
            // verbatim (a CWD-relative root this scan must never adopt),
            // while the passwd/conventional fallbacks would resolve some
            // OTHER home and could miss (or worse, rewrite) the store
            // under the relative root .NET actually uses — so no candidate
            // is proven, and callers treat the scan as incomplete.
            return out;
        }
        home_env_absolute = true;
        out.push(home);
    }
    #[cfg(unix)]
    {
        // NSS/OD-aware effective-UID entry, consulted before the
        // `/etc/passwd` file parse below (an OD-only user has no passwd
        // line). An absolute entry is authoritative for this process:
        // union it with an absolute `$HOME` on macOS, use it alone when
        // `$HOME` is unset/empty, and keep `$HOME` alone elsewhere
        // (the pre-existing behaviour there).
        if let Some((_, _, euid_home)) =
            euid_passwd_entry().filter(|(_, _, home)| home.is_absolute())
        {
            if (!home_env_absolute || cfg!(target_os = "macos")) && !out.contains(&euid_home) {
                out.push(euid_home);
            }
            return out;
        }
        // `UID` gets the same empty-filtering as `USER` (an empty UID must
        // behave as unset, not as a uid that can never match), and a UID
        // passwd match additionally requires the env value to PARSE as a
        // number (compared numerically against the passwd uid field) plus
        // `USER` agreement when both are present. A present-but-unparseable
        // UID yields no passwd match at all AND is positive mismatch
        // evidence: the conventional `/Users/<USER>` / `/home/<USER>`
        // fallback below is SKIPPED (a UID exists that cannot be verified
        // against the passwd entry for `USER`, so the conventional home
        // could be the wrong user's).
        // Non-UTF8 env values are PRESENT-unparseable, never unset:
        // `std::env::var` Err(NotUnicode) must not silently drop a UID/USER
        // that actually exists and would disagree with the passwd entry.
        // Presence is tracked on the OsString; parsing/agreement require
        // valid UTF-8 (os_str compare via `to_str()`).
        let uid_os = std::env::var_os("UID").filter(|v| !v.is_empty());
        let uid_present = uid_os.is_some();
        let uid = uid_os
            .as_deref()
            .and_then(|v| v.to_str())
            .and_then(|u| u.trim().parse::<u32>().ok());
        let user_os = std::env::var_os("USER").filter(|v| !v.is_empty());
        let user_present = user_os.is_some();
        let user = user_os
            .as_deref()
            .and_then(|v| v.to_str())
            .filter(|u| !u.is_empty())
            .map(str::to_string);
        // Positive mismatch evidence (ANY of it skips the conventional
        // fallback entirely, since that fallback would return the WRONG
        // user's home):
        // - a UID is present but unparseable/non-UTF8 (cannot be verified
        //   against any passwd entry);
        // - the env UID's own passwd entry exists but its name differs
        //   from a present USER;
        // - USER's passwd entry exists but its UID differs from the env
        //   UID (including an unparseable passwd UID field).
        let mut passwd_uid_mismatch = uid_present && uid.is_none();
        // First matching home, recorded but NOT returned yet: the whole file
        // is scanned so mismatch evidence on ANY line (even after the match)
        // wins over the match — a later line whose UID/name contradicts the
        // env identity means the match is not this user's home.
        let mut matched_home: Option<PathBuf> = None;
        match std::fs::read_to_string("/etc/passwd") {
            Ok(passwd) => {
                for line in passwd.lines() {
                    let fields: Vec<&str> = line.split(':').collect();
                    // Lines with at least the name/uid fields participate
                    // in the MISMATCH checks below (a `name:x:uid` line is
                    // enough evidence); only the home-returning match
                    // needs the full 6-field shape.
                    if fields.len() < 2 {
                        continue;
                    }
                    let name = fields[0];
                    let entry_uid_parsed = fields
                        .get(2)
                        .and_then(|entry_uid| entry_uid.trim().parse::<u32>().ok());
                    if let (Some(uid), Some(user)) = (uid, &user) {
                        if entry_uid_parsed == Some(uid) && name != user.as_str() {
                            passwd_uid_mismatch = true;
                        }
                        if name == user.as_str() && entry_uid_parsed != Some(uid) {
                            passwd_uid_mismatch = true;
                        }
                    }
                    if fields.len() < 6 {
                        continue;
                    }
                    let home = fields[5];
                    let matches = match (uid, &user) {
                        (Some(uid), Some(user)) => {
                            entry_uid_parsed == Some(uid) && name == user.as_str()
                        }
                        (Some(uid), None) if !user_present => entry_uid_parsed == Some(uid),
                        (None, Some(user)) if !uid_present => name == user.as_str(),
                        _ => false,
                    };
                    if matches && home.starts_with('/') && matched_home.is_none() {
                        matched_home = Some(PathBuf::from(home));
                    }
                }
            }
            Err(_) => {
                // Unreadable/non-UTF8 passwd: no entry can vouch for the
                // env identity, so a parseable UID counts as mismatch
                // evidence and the conventional fallback is skipped.
                if uid.is_some() {
                    passwd_uid_mismatch = true;
                }
            }
        }
        if passwd_uid_mismatch {
            return out;
        }
        if let Some(home) = matched_home {
            if !out.contains(&home) {
                out.push(home);
            }
            return out;
        }
        if out.is_empty() {
            if let Some(user) = user {
                // Single-component sanity: the conventional path is built by
                // joining the username, so separators/dots must never let it
                // escape the conventional parent.
                let plain = !user.is_empty()
                    && user != "."
                    && user != ".."
                    && user
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
                if plain {
                    #[cfg(target_os = "macos")]
                    let candidate = PathBuf::from(format!("/Users/{user}"));
                    #[cfg(target_os = "linux")]
                    let candidate = PathBuf::from(format!("/home/{user}"));
                    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
                    let candidate = PathBuf::from(format!("/home/{user}"));
                    if candidate.is_dir() {
                        out.push(candidate);
                    }
                }
            }
        }
    }
    out
}

/// The `FOLDERID_LocalAppData` known-folder path via
/// `SHGetKnownFolderPath` — the resolution `.NET` itself uses on
/// Windows, which can disagree with BOTH env-derived roots when the
/// shell folders are redirected (env values stale/cleared,
/// `%USERPROFILE%` overridden) while the known-folder registry value
/// still points at the real per-user folder. `None` on any failure
/// (callers keep the env-derived roots).
/// Thread-local COM apartment for `SHGetKnownFolderPath`, initialized
/// once per thread via `CoInitializeEx(APARTMENTTHREADED)` and balanced
/// by `CoUninitialize` at thread exit. Both success returns arm the
/// guard: `S_OK` (this call performed the initialization) and
/// `S_FALSE` (already initialized on this thread with the same model —
/// the call still incremented the thread's initialization count, so
/// leaving it disarmed would leak one balance and keep the apartment
/// (and anything it pins) alive past thread exit). `RPC_E_CHANGED_MODE`
/// (already initialized with a different model) is a failure the
/// apartment nonetheless exists for the known-folder call; this call
/// did not increment the count, so the guard stays disarmed for it.
#[cfg(windows)]
struct WindowsComInit(bool);

#[cfg(windows)]
impl Drop for WindowsComInit {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: paired with the successful `CoInitializeEx` in
            // the thread-local initializer below, on this thread.
            unsafe {
                windows::Win32::System::Com::CoUninitialize();
            }
        }
    }
}

#[cfg(windows)]
thread_local! {
    static WINDOWS_COM_INIT: WindowsComInit = {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        // SAFETY: plain COM initialization on the current thread. Arm on
        // either success (`S_OK` == 0, `S_FALSE` == 1): both incremented
        // this thread's initialization count and must be balanced by the
        // guard's `CoUninitialize` at thread exit. A failure HRESULT
        // (e.g. `RPC_E_CHANGED_MODE`) incremented nothing.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        WindowsComInit(hr.0 == 0 || hr.0 == 1)
    };
}

#[cfg(windows)]
fn ensure_windows_com() {
    let _ = WINDOWS_COM_INIT.try_with(|_| {});
}

#[cfg(windows)]
fn windows_known_folder_local_app_data() -> Option<PathBuf> {
    ensure_windows_com();
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    let pwstr =
        unsafe { SHGetKnownFolderPath(&FOLDERID_LocalAppData, KF_FLAG_DEFAULT, None).ok()? };
    let raw = pwstr.0;
    let text = unsafe { pwstr.to_string().ok() };
    // The returned PWSTR is CoTaskMem-allocated: freed exactly once here,
    // whether or not the UTF-16 conversion succeeded.
    unsafe { CoTaskMemFree(Some(raw.cast::<std::ffi::c_void>())) };
    let text = text?;
    if text.is_empty() {
        return None;
    }
    let path = PathBuf::from(text);
    path.is_absolute().then_some(path)
}

/// Folders .NET may use as the per-user IsolatedStorage root. Empty or
/// relative env values never produce a root (they would be CWD-relative):
/// on Windows the `FOLDERID_LocalAppData` known-folder root AND both the
/// `LOCALAPPDATA` root and the `%USERPROFILE%\AppData\Local` root are
/// scanned (`.NET`'s known-folder resolution, SHGetKnownFolderPath, can
/// disagree with a redirected/stale env value, and a store under any of
/// these roots must be found — duplicates collapse canonically below);
/// on Unix an unset/empty `HOME` falls back per [`home_dir_candidates`]
/// and a relative `HOME` yields no HOME-derived root at all.
fn isolated_storage_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if cfg!(windows) {
        let mut locals: Vec<PathBuf> = Vec::new();
        #[cfg(windows)]
        if let Some(known) = windows_known_folder_local_app_data() {
            locals.push(known);
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            locals.push(local);
        }
        if let Some(profile_local) = std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .map(|profile| profile.join("AppData").join("Local"))
        {
            locals.push(profile_local);
        }
        for local in locals {
            roots.push(local.join("IsolatedStorage"));
        }
    } else {
        // .NET on Unix honours $XDG_DATA_HOME (default ~/.local/share);
        // a relative XDG value is invalid per spec and ignored.
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            roots.push(xdg.join("IsolatedStorage"));
        }
        for home in home_dir_candidates() {
            // .NET 8+ on macOS, then older .NET / other Unix.
            roots.push(home.join("Library/Application Support/IsolatedStorage"));
            roots.push(home.join(".local/share/IsolatedStorage"));
        }
    }
    // Dedupe by canonical identity (falling back to the literal path
    // when the root does not exist yet): the two Windows roots above
    // routinely resolve to the same folder through different spellings
    // (env override vs profile-derived), and scanning it twice would
    // only duplicate work.
    let mut seen = std::collections::HashSet::new();
    roots
        .retain(|r| r.is_absolute() && seen.insert(r.canonicalize().unwrap_or_else(|_| r.clone())));
    roots
}

/// Every `account.config` under `root` (IsolatedStorage nests it 4 folders deep).
/// Symlinked dirs/files are followed deliberately, but only when their canonical
/// target stays inside the canonicalized root, so a link cannot pull the scan (or a
/// rewrite) outside IsolatedStorage. Unreadable dirs are logged instead of silently
/// skipped. Stale `truongpaper-tmp-*` crash leftovers from [`forget_in_file`] are
/// swept on the scan (only ones older than an hour, so a concurrent update's temp
/// file is never removed from under it).
#[allow(dead_code)] // completeness-discarding view retained for tests/callers
fn store_files(root: &Path) -> Vec<PathBuf> {
    store_files_scan(root).0
}

/// [`store_files`] plus a completeness flag: `false` when any part of the tree
/// could not be scanned (unreadable dir, uninspectable entry, an out-of-root or
/// unresolvable symlink, or a directory skipped at the depth cap), so a store
/// may hide in the unscanned remainder. Fail-closed callers
/// ([`has_login_token`]) treat an incomplete scan as "token present".
/// Whether `path`'s existence must be treated as UNPROVEN for completeness
/// purposes: `exists()` returns false both for genuinely missing paths and
/// for metadata errors (EACCES on a parent, symlink loop, …), which would
/// silently mark an unscannable tree complete. Classify via
/// `symlink_metadata`: `Ok` (present, incl. a dangling link) or any error
/// OTHER than `NotFound` (PermissionDenied, FilesystemLoop, …) counts as
/// incomplete; only a clean `NotFound` is proven missing.
fn existence_unproven(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(err) => err.kind() != std::io::ErrorKind::NotFound,
    }
}

fn store_files_scan(root: &Path) -> (Vec<PathBuf>, bool) {
    const TMP_STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(3600);
    let mut found = Vec::new();
    let mut complete = true;
    let canonical_root = root.canonicalize().ok();
    if canonical_root.is_none() && existence_unproven(root) {
        complete = false;
    }
    // Breadth-first (queue by depth): directories are POPPED in
    // nondecreasing depth order, so the first visit to any canonical
    // directory is its SHALLOWEST visit. That makes the visited set
    // depth-safe: a directory first reached through a deep symlink
    // chain (whose subtree the depth cap would truncate) is still
    // scanned again via its shallow path, because the shallow entry
    // is queued and popped before any deeper revisit. (The old LIFO
    // stack with a depth-blind visited set let a deep first visit
    // suppress the shallow one and silently truncate the subtree.)
    // Queue entries carry their canonical identity at push time so the
    // queued set below can be maintained exactly (remove on pop) without
    // re-canonicalizing at pop.
    let mut queue: std::collections::VecDeque<(PathBuf, usize, Option<PathBuf>)> =
        std::collections::VecDeque::new();
    // Canonical identities of directories currently QUEUED (pushed but
    // not yet popped/scanned): the depth-cap exception below must excuse
    // an alias whose target is queued at a shallower depth exactly like
    // one already visited — checking only `visited_dirs` marked such
    // scans spuriously incomplete. Entries leave the set on pop (the
    // scanned set takes over from there).
    let mut queued_dirs: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let root_canon = root.canonicalize().ok();
    if let Some(canon) = &root_canon {
        queued_dirs.insert(canon.clone());
    }
    queue.push_back((root.to_path_buf(), 0usize, root_canon));
    // Canonical identities of directories already scanned: an in-root
    // symlinked dir is pushed by its canonical target, and a self-link
    // (`a/self -> a`) or any link cycle would otherwise rescan the same
    // tree at every depth (branching^depth — a hang on sign-in/out, with
    // duplicate found paths). A revisit is NOT an incomplete scan: the
    // tree under it was already scanned once (at a depth <= this one).
    let mut visited_dirs: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    while let Some((dir, depth, queued_canon)) = queue.pop_front() {
        if let Some(canon) = &queued_canon {
            queued_dirs.remove(canon);
        }
        if let Ok(canon_dir) = dir.canonicalize() {
            if !visited_dirs.insert(canon_dir) {
                continue;
            }
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) => {
                if existence_unproven(&dir) {
                    complete = false;
                    tracing::warn!(
                        "skipping unreadable isolated storage dir {}: {err}",
                        dir.display()
                    );
                }
                continue;
            }
        };
        for entry in entries {
            // Iteration errors (a dir entry that cannot be read) mark the scan
            // incomplete instead of being silently flattened away.
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    complete = false;
                    tracing::warn!(
                        "skipping unreadable isolated storage entry in {}: {err}",
                        dir.display()
                    );
                    continue;
                }
            };
            let Ok(kind) = entry.file_type() else {
                complete = false;
                continue;
            };
            let path = entry.path();
            let file_name = entry.file_name();
            // Only regular `truongpaper-tmp-*` FILES are our crash leftovers:
            // a directory or symlink merely carrying the substring is scanned
            // normally, so it cannot conceal an `account.config` beneath it.
            if kind.is_file()
                && !kind.is_symlink()
                && file_name.to_string_lossy().contains("truongpaper-tmp")
            {
                let stale = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|modified| {
                        std::time::SystemTime::now()
                            .duration_since(modified)
                            .is_ok_and(|age| age > TMP_STALE_AFTER)
                    });
                if stale {
                    let _ = std::fs::remove_file(&path);
                }
                continue;
            }
            let is_link = kind.is_symlink();
            let is_dir = kind.is_dir() || (is_link && path.is_dir());
            let is_file = kind.is_file() || (is_link && path.is_file());
            if is_link && !is_dir && !is_file {
                // Dangling symlink (target missing) or a link to something that
                // is neither file nor dir — including a `symlink_metadata`
                // failure: the scan cannot prove nothing hides behind it.
                complete = false;
                continue;
            }
            if is_dir && depth >= 6 {
                // Depth cap: a store below here would be missed — incomplete scan.
                // Exception: a directory whose canonical identity was
                // already visited (scanned at a shallower depth — the
                // queue is breadth-first, so the first visit is the
                // shallowest) OR is still queued at a shallower depth
                // (pushed but not yet popped — it will be scanned before
                // any deeper alias of it) hides nothing new below this
                // alias, so it must not force the scan incomplete.
                let already_visited = path.canonicalize().is_ok_and(|canon| {
                    visited_dirs.contains(&canon) || queued_dirs.contains(&canon)
                });
                if !already_visited {
                    complete = false;
                }
            } else if is_dir {
                if is_link {
                    match (path.canonicalize(), &canonical_root) {
                        (Ok(canon_dir), Some(canon_root)) if canon_dir.starts_with(canon_root) => {
                            queued_dirs.insert(canon_dir.clone());
                            queue.push_back((canon_dir.clone(), depth + 1, Some(canon_dir)));
                        }
                        _ => {
                            complete = false;
                            tracing::warn!(
                                "skipping symlinked isolated storage dir outside its root: {}",
                                path.display()
                            );
                        }
                    }
                } else {
                    let canon = path.canonicalize().ok();
                    if let Some(canon) = &canon {
                        queued_dirs.insert(canon.clone());
                    }
                    queue.push_back((path, depth + 1, canon));
                }
            } else if is_file
                && file_name
                    .to_string_lossy()
                    .eq_ignore_ascii_case("account.config")
            {
                if is_link {
                    match (path.canonicalize(), &canonical_root) {
                        (Ok(canon_file), Some(canon_root))
                            if canon_file.starts_with(canon_root) =>
                        {
                            // Queue the canonical TARGET path, not the link path:
                            // `forget_in_file` renames its temp file over the path
                            // it is given, and renaming over a symlink would
                            // replace the link itself and leave the real store
                            // (with its token) untouched.
                            found.push(canon_file);
                        }
                        _ => {
                            complete = false;
                            tracing::warn!(
                                "skipping symlinked account store outside its root: {}",
                                path.display()
                            );
                        }
                    }
                } else {
                    found.push(path);
                }
            } else if file_name
                .to_string_lossy()
                .eq_ignore_ascii_case("account.config")
            {
                // A non-regular, non-symlink entry carrying the store
                // name (FIFO, socket, device, …): it is neither
                // scannable nor provably not a store, so fail closed
                // exactly like an out-of-root/special-target symlink
                // above instead of falling through as a complete scan.
                complete = false;
                tracing::warn!(
                    "skipping non-regular account store entry: {}",
                    path.display()
                );
            }
        }
    }
    (found, complete)
}

/// Removes `account` from the DepotDownloader store at `path`. `Ok(true)` when it changed.
fn malformed_entry(msg: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg.to_string())
}

/// Identity fingerprint of a store file for the freshness recheck in
/// [`forget_in_file`]: (dev, ino, mtime, len) on Unix; (len, mtime) elsewhere
/// (std exposes no inode there). `None` when the file cannot be stat'ed.
fn store_fingerprint(path: &Path) -> Option<(u64, u64, u64, Option<std::time::SystemTime>)> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let (dev, ino) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let (dev, ino) = (0, 0);
    Some((dev, ino, meta.len(), meta.modified().ok()))
}

fn forget_in_file(path: &Path, account: &str, remove: &[u64]) -> std::io::Result<bool> {
    // Oversized/unparseable stores are failures, not "nothing to remove": the caller
    // records them in `failed_stores` so fail-closed sign-in paths notice the token
    // may still be present (mirroring `has_login_token`).
    let Some(compressed) = read_store_bounded(path)? else {
        return Err(malformed_entry("account store exceeds the size limit"));
    };
    let fingerprint = store_fingerprint(path);
    let Some(raw) = inflate(&compressed) else {
        return Err(malformed_entry("account store is not valid deflate data"));
    };
    let Some(parsed) = fields(&raw) else {
        return Err(malformed_entry("account store is not valid protobuf"));
    };
    // A malformed entry in a field we are removing (no readable key) cannot be proven
    // to belong to another account: fail closed and leave the file untouched instead
    // of silently keeping a possibly-matching token.
    if parsed.iter().any(|f| {
        remove.contains(&f.number)
            && f.body
                .clone()
                .and_then(|body| entry_key(&raw[body]))
                .is_none()
    }) {
        return Err(malformed_entry(
            "account store has a malformed entry that cannot be attributed",
        ));
    }
    // Reuse the parse above (dropped at the end of this call) instead
    // of `without_account` materializing a second field vec while
    // `parsed` is still live.
    let Some(updated) = without_account_parsed(&raw, &parsed, account, remove) else {
        return Ok(false);
    };
    let packed = deflate(&updated)?;
    // Written next to the file and renamed over it, so a crash never leaves half a store. The
    // temp name is unique per call and created without following symlinks. The replacement
    // is owner-only (0600 on Unix) ALWAYS — never the original file's mode, which may have
    // been group/world-readable and would expose the remaining tokens. On Windows there is
    // no mode bit to set; the file inherits the per-user IsolatedStorage ACLs instead.
    static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let tmp = path.with_extension(format!(
        "config.truongpaper-tmp{}-{}-{nanos}",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let write_result = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(&packed)?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    // Freshness recheck: the store may have changed between our read and the rename
    // (another process writing a new token). Re-reading and comparing the exact bytes
    // we transformed aborts the rewrite instead of clobbering the newer store. This is
    // reported as a failure (`failed_stores`) like other unwritable stores.
    match read_store_bounded(path) {
        Ok(Some(current)) if current == compressed => {}
        Ok(_) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "account store changed while it was being updated",
            ));
        }
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
    }
    // Final stat immediately before the rename: catches a swap (new inode) or
    // rewrite (mtime/len) that landed after the byte recheck above. Residual:
    // std has no renameat2(RENAME_EXCHANGE/NOREPLACE) and no file locking here,
    // so a writer racing between this stat and the rename itself can still be
    // clobbered — the window is now the single rename syscall gap, and the
    // byte-identical recheck keeps it to a writer that changed the file twice
    // within it. Accepted and documented rather than claimed closed.
    if store_fingerprint(path) != fingerprint {
        let _ = std::fs::remove_file(&tmp);
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "account store changed while it was being updated",
        ));
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    // fsync the parent directory so the rename itself survives a crash (best-effort on
    // platforms that do not support directory sync).
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(true)
}

/// Outcome of a forget pass: how many stores changed, and which stores could not be
/// updated (their tokens may still be present — callers that must fail closed, like the
/// password sign-in path, check `failed_stores` and/or re-run [`has_login_token`]).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ForgetOutcome {
    pub changed: usize,
    pub failed_stores: Vec<PathBuf>,
}

/// Whether a required known-folder root could not be resolved, so a
/// non-empty root list still does not prove the scan covered every
/// location .NET may use. On macOS the known-folder roots are HOME-derived
/// (`~/Library/Application Support/IsolatedStorage` etc.): an XDG-only root
/// list (absolute `XDG_DATA_HOME` set, but no HOME-derived candidate at all)
/// is NOT sufficient on its own — the token may sit in the Library location
/// under a home this process failed to resolve. (On Windows both
/// known-folder-derived roots are scanned whenever either env source
/// resolves, so the plain empty-roots guard already covers it; on
/// other Unix the XDG root is authoritative when set.)
fn missing_required_known_folder_root() -> bool {
    cfg!(target_os = "macos") && home_dir_candidates().is_empty()
}

fn forget(account: &str, remove: &[u64]) -> ForgetOutcome {
    let account = account.trim();
    if account.is_empty() {
        // Fail closed: an empty account name cannot prove any token gone,
        // so record a failure (empty-path sentinel) instead of a clean
        // no-op success — mirroring the scan side, which reports `true`.
        tracing::warn!("cannot forget login data for an empty account name");
        let mut outcome = ForgetOutcome::default();
        outcome.failed_stores.push(PathBuf::new());
        return outcome;
    }
    let mut outcome = ForgetOutcome::default();
    let roots = isolated_storage_roots();
    if roots.is_empty() || missing_required_known_folder_root() {
        // Fail closed: with no resolved root — or, on macOS, only an
        // XDG-derived root and no HOME-derived root — the token cannot be
        // proven gone, so the pass records a failure (empty-path sentinel)
        // instead of reporting a clean no-op success.
        tracing::warn!("no isolated storage roots resolved; cannot forget login data");
        outcome.failed_stores.push(PathBuf::new());
        return outcome;
    }
    for root in roots {
        // An incomplete scan of a root is a forget FAILURE for that root (its
        // unscanned remainder may hold the token): record the root itself in
        // `failed_stores` so fail-closed callers notice, instead of discarding
        // the completeness flag and reporting a clean pass.
        let (files, complete) = store_files_scan(&root);
        if !complete {
            tracing::warn!(
                "incomplete isolated storage scan under {}: a store may remain",
                root.display()
            );
            outcome.failed_stores.push(root.clone());
        }
        for file in files {
            match forget_in_file(&file, account, remove) {
                Ok(true) => outcome.changed += 1,
                Ok(false) => {}
                Err(err) => {
                    tracing::warn!("could not update {}: {err}", file.display());
                    outcome.failed_stores.push(file);
                }
            }
        }
    }
    outcome
}

/// Sign out: removes the remembered login token and Steam Guard data of `account`, so the
/// next sign-in needs the password again. Returns how many stores changed.
pub fn forget_account(account: &str) -> usize {
    forget_account_checked(account).changed
}

/// [`forget_account`] with per-store failures reported for fail-closed callers.
pub fn forget_account_checked(account: &str) -> ForgetOutcome {
    forget(account, &[LOGIN_TOKENS, GUARD_DATA])
}

/// Before a password sign-in: drops only the login token (Steam Guard data stays, so no extra
/// code prompt), so DepotDownloader really checks the password instead of reusing the token.
pub fn forget_login_token(account: &str) -> usize {
    forget_login_token_checked(account).changed
}

/// [`forget_login_token`] with per-store failures reported for fail-closed callers.
pub fn forget_login_token_checked(account: &str) -> ForgetOutcome {
    forget(account, &[LOGIN_TOKENS])
}

/// Whether one parsed store holds a login-token entry (field [`LOGIN_TOKENS`])
/// for `account`; with `include_guard`, a guard-data entry (field [`GUARD_DATA`])
/// also counts. A TOKEN entry whose key cannot be read counts as present in BOTH
/// modes (it may be this account's; that cannot be proven otherwise — scan
/// incompleteness, fail-closed). An unreadable GUARD entry, however, only counts
/// in guard-inclusive mode: in token-only mode it does not count at all (readable
/// or not), because [`forget_login_token`] deliberately leaves guard data behind,
/// so the password-sign-in verification must not refuse on it. Guard-inclusive
/// mode keeps the fail-closed treatment for unreadable guard entries.
fn store_has_login_entry(raw: &[u8], account: &str, include_guard: bool) -> bool {
    let Some(parsed) = fields(raw) else {
        return true;
    };
    parsed.iter().any(|f| {
        let key = f.body.clone().and_then(|body| entry_key(&raw[body]));
        match f.number {
            LOGIN_TOKENS => key.is_none_or(|k| ordinal_ignore_case_eq(&k, account)),
            GUARD_DATA => match key {
                None => include_guard,
                Some(k) => include_guard && ordinal_ignore_case_eq(&k, account),
            },
            _ => false,
        }
    })
}

fn scan_has_login_entry(account: &str, include_guard: bool) -> bool {
    let account = account.trim();
    if account.is_empty() {
        // Fail closed (mirrors `forget`): an empty account name can never
        // prove absence, so report a possible leftover instead of a clean
        // "no token" answer.
        return true;
    }
    let roots = isolated_storage_roots();
    if roots.is_empty() || missing_required_known_folder_root() {
        // Fail closed: no resolved root — or, on macOS, only an XDG-derived
        // root with no HOME-derived root — means a store may exist in a
        // location this scan never looked at.
        return true;
    }
    for root in roots {
        let (files, complete) = store_files_scan(&root);
        if !complete {
            return true;
        }
        for file in files {
            // Fail closed: ANY store we cannot read, inflate, or parse
            // (including oversized) counts as still holding an entry, because
            // the forget passes cannot rewrite it either.
            let compressed = match read_store_bounded(&file) {
                Ok(Some(bytes)) => bytes,
                Ok(None) | Err(_) => return true,
            };
            let Some(raw) = inflate(&compressed) else {
                return true;
            };
            if store_has_login_entry(&raw, account, include_guard) {
                return true;
            }
        }
    }
    false
}

/// Whether any DepotDownloader store still holds a LOGIN TOKEN (field
/// [`LOGIN_TOKENS`]) for `account` — the password-sign-in verification:
/// after [`forget_login_token`] drops the token (guard data intentionally
/// stays), a readable field-5 guard entry alone must NOT count, or every
/// password sign-in for an account with guard data would be refused.
/// Fail-closed cases still count: an unreadable/oversized/unparseable store,
/// an incomplete directory scan, and any token entry whose key cannot be read
/// (an unreadable guard entry counts only in the guard-inclusive check below).
/// Logout verification needs the guard-inclusive check
/// ([`has_login_token_or_guard_data`]) because sign-out removes both fields.
pub fn has_login_token(account: &str) -> bool {
    scan_has_login_entry(account, false)
}

/// [`has_login_token`] plus guard data: whether any store still holds a login
/// token OR a Steam Guard data entry for `account`. This is the sign-out
/// verification (sign-out removes both fields, so a field-5 leftover means
/// the forget pass did not fully land).
pub fn has_login_token_or_guard_data(account: &str) -> bool {
    scan_has_login_entry(account, true)
}

/// Account names in one parsed store: login-token keys (field
/// [`LOGIN_TOKENS`]) and guard-data keys (field [`GUARD_DATA`]),
/// deduped case-insensitively in first-seen order. `None` when the
/// store does not parse or a token/guard entry's key cannot be read
/// (that account cannot be named, so sole-account proofs fail closed).
fn store_account_names_in(raw: &[u8]) -> Option<(Vec<String>, Vec<String>)> {
    let parsed = fields(raw)?;
    let push_unique = |names: &mut Vec<String>, key: String| {
        if !names.iter().any(|n| ordinal_ignore_case_eq(n, &key)) {
            names.push(key);
        }
    };
    let mut tokens = Vec::new();
    let mut guards = Vec::new();
    for f in &parsed {
        if f.number == LOGIN_TOKENS || f.number == GUARD_DATA {
            let key = f.body.clone().and_then(|body| entry_key(&raw[body]))?;
            if key.trim().is_empty() {
                return None;
            }
            if f.number == LOGIN_TOKENS {
                push_unique(&mut tokens, key);
            } else {
                push_unique(&mut guards, key);
            }
        }
    }
    Some((tokens, guards))
}

/// The sole stored account: the only login-token account when there
/// is exactly one, else the only guard-data account when there are
/// no token accounts and exactly one guard account. `None` on any
/// ambiguity (zero or several candidates).
fn sole_account_from_names(tokens: &[String], guards: &[String]) -> Option<String> {
    let sole = |names: &[String]| (names.len() == 1).then(|| names[0].clone());
    // Token accounts, when any exist, are the candidate set: several
    // token accounts stay ambiguous even if guard data names only one
    // of them (the just-authenticated account may be another).
    if !tokens.is_empty() {
        return sole(tokens);
    }
    sole(guards)
}

/// Scans every store for `(login-token accounts, guard-data
/// accounts)`. `None` when the scan cannot prove completeness (no
/// resolved roots, an incomplete directory scan, or any
/// unreadable/oversized/unparseable store or unreadable entry key) —
/// the same fail-closed posture as [`scan_has_login_entry`].
fn scan_stored_account_names() -> Option<(Vec<String>, Vec<String>)> {
    let roots = isolated_storage_roots();
    if roots.is_empty() || missing_required_known_folder_root() {
        return None;
    }
    let mut tokens: Vec<String> = Vec::new();
    let mut guards: Vec<String> = Vec::new();
    for root in &roots {
        let (files, complete) = store_files_scan(root);
        if !complete {
            return None;
        }
        for file in &files {
            let compressed = match read_store_bounded(file) {
                Ok(Some(bytes)) => bytes,
                Ok(None) | Err(_) => return None,
            };
            let raw = inflate(&compressed)?;
            let (file_tokens, file_guards) = store_account_names_in(&raw)?;
            for key in file_tokens {
                if !tokens.iter().any(|n| ordinal_ignore_case_eq(n, &key)) {
                    tokens.push(key);
                }
            }
            for key in file_guards {
                if !guards.iter().any(|n| ordinal_ignore_case_eq(n, &key)) {
                    guards.push(key);
                }
            }
        }
    }
    Some((tokens, guards))
}

/// Every account name holding a remembered DepotDownloader login
/// token, across all stores (first-seen spelling, case-insensitive
/// dedup). Empty when no complete scan proves otherwise — see
/// [`scan_stored_account_names`].
pub fn stored_login_account_names() -> Vec<String> {
    scan_stored_account_names()
        .map(|(tokens, _)| tokens)
        .unwrap_or_default()
}

/// The single account a successful sign-in must have acted as, when
/// the store proves exactly one candidate: the sole login-token
/// account, or (when no token account exists — e.g. guard data was
/// saved without a token) the sole guard-data account. This is the
/// QR-login fallback: DepotDownloader can finish a QR authentication
/// without naming the account on its success line (the name token
/// omitted, leaving only `-remember-password`), and the caller must
/// not fail signed-out after that successful auth when the store
/// unambiguously names the account. `None` on any ambiguity or
/// incomplete scan.
pub fn sole_stored_login_account() -> Option<String> {
    let (tokens, guards) = scan_stored_account_names()?;
    sole_account_from_names(&tokens, &guards)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn varint(mut v: u64, out: &mut Vec<u8>) {
        while v >= 0x80 {
            out.push((v as u8) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }

    #[test]
    fn read_varint_rejects_u64_overflow() {
        // Canonical u64::MAX: nine 0xFF bytes then 0x01 (bit 63).
        let with_tenth = |tenth: u8| {
            let mut v = vec![0xFFu8; 9];
            v.push(tenth);
            v
        };
        let mut at = 0;
        assert_eq!(read_varint(&with_tenth(0x01), &mut at), Some(u64::MAX));
        assert_eq!(at, 10);
        // 10th byte payload > 1 sets bits at/past 2^64: overflow, None
        // (never a silently truncated value).
        for tenth in [0x02u8, 0x7F] {
            let mut at = 0;
            assert_eq!(
                read_varint(&with_tenth(tenth), &mut at),
                None,
                "10th byte {tenth:#x}"
            );
        }
        // Continuation on the 10th byte would need an 11th: overflow.
        let mut cont = vec![0xFFu8; 10];
        cont.push(0x01);
        let mut at = 0;
        assert_eq!(read_varint(&cont, &mut at), None);
        // Ordinary values unaffected.
        let mut at = 0;
        assert_eq!(read_varint(&[0xAC, 0x02], &mut at), Some(300));
    }

    fn bytes_field(number: u64, body: &[u8], out: &mut Vec<u8>) {
        varint(number << 3 | 2, out);
        varint(body.len() as u64, out);
        out.extend_from_slice(body);
    }

    fn string_entry(key: &str, value: &str) -> Vec<u8> {
        let mut e = Vec::new();
        bytes_field(1, key.as_bytes(), &mut e);
        bytes_field(2, value.as_bytes(), &mut e);
        e
    }

    fn penalty_entry(key: &str, value: u64) -> Vec<u8> {
        let mut e = Vec::new();
        bytes_field(1, key.as_bytes(), &mut e);
        varint(2 << 3, &mut e);
        varint(value, &mut e);
        e
    }

    fn store() -> Vec<u8> {
        let mut s = Vec::new();
        bytes_field(2, &penalty_entry("cdn.example", 3), &mut s);
        bytes_field(4, &string_entry("Ian_T", "token-ian"), &mut s);
        bytes_field(4, &string_entry("other", "token-other"), &mut s);
        bytes_field(5, &string_entry("ian_t", "guard-ian"), &mut s);
        s
    }

    fn keys(s: &[u8], number: u64) -> Vec<String> {
        fields(s)
            .unwrap()
            .into_iter()
            .filter(|f| f.number == number)
            .filter_map(|f| entry_key(&s[f.body.unwrap()]))
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn euid_passwd_entry_resolves_absolute_home_when_present() {
        // On macOS/Linux CI the effective user has an NSS/passwd entry:
        // getpwuid_r must return it with an absolute home. On targets
        // where the FFI layout is not assumed the helper returns None
        // and the passwd-file fallback applies instead.
        if let Some((uid, name, home)) = euid_passwd_entry() {
            assert!(home.is_absolute(), "euid home {home:?} must be absolute");
            assert!(!name.is_empty());
            let _ = uid;
        } else {
            // On the platforms where the `getpwuid_r` FFI layout above is
            // implemented (macOS/FreeBSD/Linux, mirroring the cfg in
            // `euid_passwd_entry`), the effective user on a normal
            // macOS/Linux CI host has a passwd entry, so a None here is a
            // real failure — not a vacuous pass. Other Unix targets have
            // no assumed layout and keep the passwd-file fallback.
            assert!(
                cfg!(not(any(
                    target_os = "macos",
                    target_os = "freebsd",
                    target_os = "linux"
                ))),
                "euid_passwd_entry() must resolve the effective user's \
                 passwd entry on macOS/FreeBSD/Linux"
            );
        }
    }

    #[test]
    fn sign_out_removes_only_that_accounts_token_and_guard_data() {
        let out = without_account(&store(), "IAN_t", &[LOGIN_TOKENS, GUARD_DATA]).unwrap();
        assert_eq!(keys(&out, 4), ["other"]);
        assert!(keys(&out, 5).is_empty());
        assert_eq!(keys(&out, 2), ["cdn.example"]);
    }

    #[test]
    fn password_sign_in_keeps_guard_data() {
        let out = without_account(&store(), "ian_t", &[LOGIN_TOKENS]).unwrap();
        assert_eq!(keys(&out, 4), ["other"]);
        assert_eq!(keys(&out, 5), ["ian_t"]);
    }

    #[test]
    fn other_files_and_unknown_accounts_are_left_alone() {
        assert!(without_account(&store(), "nobody", &[LOGIN_TOKENS]).is_none());
        // Some other program's file: unknown field number.
        let mut other = Vec::new();
        bytes_field(9, &string_entry("ian_t", "x"), &mut other);
        assert!(without_account(&other, "ian_t", &[LOGIN_TOKENS]).is_none());
        assert!(without_account(b"not protobuf \xff\xff", "ian_t", &[LOGIN_TOKENS]).is_none());
    }

    #[test]
    fn file_round_trip_through_deflate() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a.b/c.d/Url.x/AssemFiles");
        std::fs::create_dir_all(&nested).unwrap();
        let file = nested.join("account.config");
        std::fs::write(&file, deflate(&store()).unwrap()).unwrap();
        let unrelated = nested.join("other.config");
        std::fs::write(&unrelated, b"keep").unwrap();

        assert_eq!(store_files(dir.path()), std::slice::from_ref(&file));
        assert!(forget_in_file(&file, "ian_t", &[LOGIN_TOKENS, GUARD_DATA]).unwrap());
        let raw = inflate(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(keys(&raw, 4), ["other"]);
        // Nothing left to remove: the file is not rewritten.
        assert!(!forget_in_file(&file, "ian_t", &[LOGIN_TOKENS]).unwrap());
        assert_eq!(std::fs::read(&unrelated).unwrap(), b"keep");
        // No temp leftovers at all (the temp suffix carries pid/counter/nanos, so
        // checking one fixed name would pass vacuously).
        let leftovers: Vec<_> = std::fs::read_dir(&nested)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("truongpaper-tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp leftovers: {leftovers:?}");
    }

    #[test]
    fn guard_data_alone_is_not_a_login_token() {
        // Token present: both modes report it.
        assert!(store_has_login_entry(&store(), "ian_t", false));
        assert!(store_has_login_entry(&store(), "ian_t", true));
        // After forget_login_token (field 4 dropped, field 5 stays): the
        // password-path token check is clean, the logout check is not.
        let after = without_account(&store(), "ian_t", &[LOGIN_TOKENS]).unwrap();
        assert!(!store_has_login_entry(&after, "ian_t", false));
        assert!(store_has_login_entry(&after, "ian_t", true));
        // Per-account: "other" keeps its own token, "nobody" has neither.
        assert!(store_has_login_entry(&after, "other", false));
        assert!(!store_has_login_entry(&after, "nobody", true));
        // An UNREADABLE field-5 guard entry alone (key cannot be parsed) does not
        // count in token-only mode, but still counts fail-closed when guard data
        // is included; an unreadable field-4 token entry counts in both modes.
        let mut unreadable_guard = Vec::new();
        bytes_field(5, &[0xff], &mut unreadable_guard);
        assert!(!store_has_login_entry(&unreadable_guard, "ian_t", false));
        assert!(store_has_login_entry(&unreadable_guard, "ian_t", true));
        let mut unreadable_token = Vec::new();
        bytes_field(4, &[0xff], &mut unreadable_token);
        assert!(store_has_login_entry(&unreadable_token, "ian_t", false));
        assert!(store_has_login_entry(&unreadable_token, "ian_t", true));
    }

    #[test]
    fn sole_account_from_names_prefers_single_token_then_single_guard() {
        // store(): tokens Ian_T + other, guard ian_t.
        let (tokens, guards) = store_account_names_in(&store()).unwrap();
        assert_eq!(tokens, ["Ian_T", "other"]);
        assert_eq!(guards, ["ian_t"]);
        assert_eq!(
            sole_account_from_names(&tokens, &guards),
            None,
            "two token accounts are ambiguous"
        );
        // Guard data omitted for the QR account, token present: the
        // sole token account is the fallback name.
        let mut token_only = Vec::new();
        bytes_field(4, &string_entry("Ian_T", "token-ian"), &mut token_only);
        let (tokens, guards) = store_account_names_in(&token_only).unwrap();
        assert_eq!(
            sole_account_from_names(&tokens, &guards).as_deref(),
            Some("Ian_T")
        );
        // No token accounts, exactly one guard account: guard fallback.
        let mut guard_only = Vec::new();
        bytes_field(5, &string_entry("ian_t", "guard-ian"), &mut guard_only);
        let (tokens, guards) = store_account_names_in(&guard_only).unwrap();
        assert_eq!(
            sole_account_from_names(&tokens, &guards).as_deref(),
            Some("ian_t")
        );
        // Several guard accounts with no tokens: ambiguous.
        let mut two_guards = Vec::new();
        bytes_field(5, &string_entry("a", "ga"), &mut two_guards);
        bytes_field(5, &string_entry("b", "gb"), &mut two_guards);
        let (tokens, guards) = store_account_names_in(&two_guards).unwrap();
        assert_eq!(sole_account_from_names(&tokens, &guards), None);
        // Case-insensitive duplicates collapse to one candidate.
        let mut dup = Vec::new();
        bytes_field(4, &string_entry("Ian_T", "t1"), &mut dup);
        bytes_field(4, &string_entry("IAN_t", "t2"), &mut dup);
        let (tokens, guards) = store_account_names_in(&dup).unwrap();
        assert_eq!(tokens, ["Ian_T"]);
        assert_eq!(
            sole_account_from_names(&tokens, &guards).as_deref(),
            Some("Ian_T")
        );
        // An unreadable token entry key fails the whole proof closed.
        let mut unreadable = Vec::new();
        bytes_field(4, &[0xff], &mut unreadable);
        assert!(store_account_names_in(&unreadable).is_none());
    }

    #[test]
    fn account_keys_compare_with_dotnet_ordinal_ignore_case() {
        // Simple-fold-only equivalences .NET OrdinalIgnoreCase accepts
        // but eq_ignore_ascii_case missed: Kelvin sign, long s, micro
        // sign, final sigma.
        assert!(ordinal_ignore_case_eq("\u{212A}ELVIN", "kelvin"));
        assert!(ordinal_ignore_case_eq("\u{017F}team", "STEAM"));
        assert!(ordinal_ignore_case_eq("\u{00B5}", "\u{039C}"));
        assert!(ordinal_ignore_case_eq("\u{03C2}", "\u{03A3}"));
        // Long-s-with-dot folds to s-with-dot (U+1E61), never plain `s`.
        assert!(ordinal_ignore_case_eq("\u{1E9B}", "\u{1E61}"));
        assert!(ordinal_ignore_case_eq("\u{1E9B}", "\u{1E60}"));
        assert!(!ordinal_ignore_case_eq("\u{1E9B}", "s"));
        // Greek symbol letters fold to the standard small letters.
        assert!(ordinal_ignore_case_eq("\u{03D0}", "\u{0392}"));
        assert!(ordinal_ignore_case_eq("\u{03D1}", "\u{0398}"));
        assert!(ordinal_ignore_case_eq("\u{03D5}", "\u{03A6}"));
        assert!(ordinal_ignore_case_eq("\u{03D6}", "\u{03A0}"));
        assert!(ordinal_ignore_case_eq("\u{03F0}", "\u{039A}"));
        assert!(ordinal_ignore_case_eq("\u{03F1}", "\u{03A1}"));
        assert!(ordinal_ignore_case_eq("\u{03F5}", "\u{0395}"));
        // Cyrillic variant small letters fold to the standard letters.
        assert!(ordinal_ignore_case_eq("\u{1C80}", "\u{0412}"));
        assert!(ordinal_ignore_case_eq("\u{1C81}", "\u{0414}"));
        assert!(ordinal_ignore_case_eq("\u{1C82}", "\u{041E}"));
        assert!(ordinal_ignore_case_eq("\u{1C84}", "\u{0422}"));
        assert!(ordinal_ignore_case_eq("\u{1C85}", "\u{0422}"));
        assert!(ordinal_ignore_case_eq("\u{1C86}", "\u{042A}"));
        assert!(ordinal_ignore_case_eq("\u{1C87}", "\u{0462}"));
        assert!(ordinal_ignore_case_eq("\u{1C88}", "\u{A64A}"));
        // Greek prosgegrammeni folds to iota.
        assert!(ordinal_ignore_case_eq("\u{1FBE}", "\u{0399}"));
        // Cherokee capitals/small letters fold together.
        assert!(ordinal_ignore_case_eq("\u{13A0}", "\u{AB70}"));
        assert!(ordinal_ignore_case_eq("\u{13F0}", "\u{13F8}"));
        assert!(ordinal_ignore_case_eq("ian_t", "IAN_T"));
        assert!(!ordinal_ignore_case_eq("ian_t", "ian_u"));
        assert!(!ordinal_ignore_case_eq("ian", "ian_t"));
        // U+0130 has no simple fold (full fold is two codepoints): it
        // equals only itself, never plain `i`.
        assert!(ordinal_ignore_case_eq("\u{0130}", "\u{0130}"));
        assert!(!ordinal_ignore_case_eq("\u{0130}", "i"));
        // End to end: a token stored under a Kelvin-spelled key is found
        // (and removable) under its ASCII-folded account name.
        let mut keyed = Vec::new();
        bytes_field(
            4,
            &string_entry("\u{212A}elvin_\u{017F}", "tok"),
            &mut keyed,
        );
        assert!(store_has_login_entry(&keyed, "kelvin_s", false));
        let out = without_account(&keyed, "KELVIN_S", &[LOGIN_TOKENS]).unwrap();
        assert!(keys(&out, 4).is_empty());
    }

    #[test]
    fn scan_tmp_gating_case_and_dangling_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // A DIRECTORY carrying the tmp substring is scanned, and the store
        // name match is case-insensitive (Windows/macOS filesystems).
        let tmp_dir = root.join("truongpaper-tmp-x");
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let upper = tmp_dir.join("ACCOUNT.CONFIG");
        std::fs::write(&upper, deflate(&store()).unwrap()).unwrap();
        // A regular tmp FILE is skipped as a crash leftover.
        std::fs::write(root.join("account.config.truongpaper-tmp1-2-3"), b"junk").unwrap();
        let (found, complete) = store_files_scan(root);
        assert!(complete);
        assert_eq!(found, vec![upper]);

        // A dangling symlink marks the scan incomplete.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("nowhere"), root.join("dangling")).unwrap();
            let (_found, complete) = store_files_scan(root);
            assert!(!complete);
        }
    }

    #[cfg(unix)]
    #[test]
    fn scan_skips_symlink_cycles_without_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let sub = root.join("a");
        std::fs::create_dir_all(&sub).unwrap();
        let store_path = sub.join("account.config");
        std::fs::write(&store_path, deflate(&store()).unwrap()).unwrap();
        // Self-link and parent-link cycles inside the root: without a
        // visited set these rescan the tree at every depth (and duplicate
        // the found path); with it the scan terminates promptly, complete,
        // with the store found exactly once.
        std::os::unix::fs::symlink(&sub, sub.join("self")).unwrap();
        std::os::unix::fs::symlink(root, sub.join("up")).unwrap();
        let (found, complete) = store_files_scan(root);
        assert!(complete);
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[cfg(unix)]
    #[test]
    fn scan_bfs_finds_store_under_shallow_path_despite_deep_link() {
        // The same canonical dir is reachable shallowly (`target/sub`)
        // and through a deep symlink chain (`a/b/c/d/e/link` at the
        // depth cap). Breadth-first popping visits it at its shallow
        // depth first, so the store two levels under it is found and
        // the scan stays complete; a depth-first walk that visited it
        // via the deep link first would truncate the subtree at the
        // cap and miss the store.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let target = root.join("target");
        let sub = target.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let store_path = sub.join("account.config");
        std::fs::write(&store_path, deflate(&store()).unwrap()).unwrap();
        let deep = root.join("a/b/c/d/e");
        std::fs::create_dir_all(&deep).unwrap();
        std::os::unix::fs::symlink(&target, deep.join("link")).unwrap();
        let (found, complete) = store_files_scan(root);
        assert!(complete);
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn fields_count_is_capped() {
        // One-byte varint fields (number 1, wire 0, value 0): at the
        // bound the parse succeeds, one past it fails closed (`None`)
        // instead of materializing an unbounded field vec.
        let mut raw = Vec::new();
        for _ in 0..MAX_STORE_FIELDS {
            raw.extend_from_slice(&[0x08, 0x00]);
        }
        assert_eq!(fields(&raw).unwrap().len(), MAX_STORE_FIELDS);
        raw.extend_from_slice(&[0x08, 0x00]);
        assert!(fields(&raw).is_none());
        // Fail-closed downstream: an over-bound store reads as a
        // possible token rather than a clean absence.
        assert!(store_has_login_entry(&raw, "ian_t", false));
    }

    #[cfg(unix)]
    #[test]
    fn scan_nonregular_account_config_fails_closed() {
        // A socket (non-regular, non-symlink, non-dir) named exactly
        // `account.config` must mark the scan incomplete instead of
        // falling through unscanned-complete.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let _sock = std::os::unix::net::UnixListener::bind(root.join("account.config")).unwrap();
        let (found, complete) = store_files_scan(root);
        assert!(!complete);
        assert!(found.is_empty());
    }
}
