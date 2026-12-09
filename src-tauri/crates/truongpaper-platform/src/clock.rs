//! Whether the user's clock shows 24-hour time (Windows region format, macOS "24-hour time").
//!
//! Callers (the render thread) never wait for the system: the answer is cached and refreshed
//! every few minutes on a background thread (reading it on macOS starts a `defaults` process).

use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const CACHE_FOR: Duration = Duration::from_secs(300);

static CACHE: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
static REFRESHING: AtomicBool = AtomicBool::new(false);

/// `true` when the system clock is set to 24-hour time. Returns the cached answer at once
/// (`false` until the first read finishes) and starts a background refresh when it is stale.
pub fn uses_24_hour_clock() -> bool {
    let cached = *CACHE.lock();
    let stale = cached.is_none_or(|(at, _)| at.elapsed() >= CACHE_FOR);
    if stale && !REFRESHING.swap(true, Ordering::AcqRel) {
        // Drop guard: even a panic inside the refresh clears the flag, so one bad read can
        // never wedge clock-format refreshes for the rest of the process.
        struct RefreshGuard;
        impl Drop for RefreshGuard {
            fn drop(&mut self) {
                REFRESHING.store(false, Ordering::Release);
            }
        }
        let spawned = std::thread::Builder::new()
            .name("clock-format".into())
            .spawn(|| {
                let _guard = RefreshGuard;
                let value = read_system_setting();
                *CACHE.lock() = Some((Instant::now(), value));
            });
        if spawned.is_err() {
            REFRESHING.store(false, Ordering::Release);
        }
    }
    cached.is_some_and(|(_, value)| value)
}

/// A Windows short-time pattern uses 24-hour time when its hours are `H` / `HH` outside
/// single-quoted literal text (`''` inside a literal is an escaped quote, not its end).
pub fn pattern_is_24_hour(pattern: &str) -> bool {
    let mut chars = pattern.chars().peekable();
    let mut in_literal = false;
    while let Some(c) = chars.next() {
        if c == '\'' {
            if in_literal && chars.peek() == Some(&'\'') {
                chars.next();
            } else {
                in_literal = !in_literal;
            }
        } else if !in_literal && c == 'H' {
            return true;
        }
    }
    false
}

/// Regions whose default clock is 12-hour (used on macOS when the user has not forced either).
pub fn region_defaults_to_12_hour(region: &str) -> bool {
    matches!(
        region.to_ascii_uppercase().as_str(),
        "US" | "CA" | "AU" | "NZ" | "IN" | "PH" | "PK" | "BD" | "EG" | "SA" | "MY" | "CO" | "MX"
    )
}

#[cfg(target_os = "windows")]
fn read_system_setting() -> bool {
    use windows::core::w;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};

    let mut buf = [0u16; 80];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: `buf` and `len` outlive the call; `len` is the buffer size in bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Control Panel\International"),
            w!("sShortTime"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut len),
        )
    };
    if status != ERROR_SUCCESS {
        return false;
    }
    let chars = (len as usize / 2).min(buf.len());
    let pattern = String::from_utf16_lossy(&buf[..chars]);
    pattern_is_24_hour(pattern.trim_end_matches('\0'))
}

#[cfg(target_os = "macos")]
fn read_system_setting() -> bool {
    // Bounded `defaults` invocations: a hung child must not wedge the refresh thread (or
    // the REFRESHING flag) forever.
    fn read(key: &str) -> Option<String> {
        let mut child = std::process::Command::new("/usr/bin/defaults")
            .args(["read", "-g", key])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }
        let out = child.wait_with_output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
    if read("AppleICUForce24HourTime").as_deref() == Some("1") {
        return true;
    }
    if read("AppleICUForce12HourTime").as_deref() == Some("1") {
        return false;
    }
    let locale = read("AppleLocale").unwrap_or_default();
    // Region = first subtag after the language that looks like one (2 ASCII letters or
    // 3 digits), ignoring any `@variant`: `zh_Hans_US` -> US, `pa_Guru_IN` -> IN.
    let locale = locale.split('@').next().unwrap_or_default();
    let region = locale
        .split(['_', '-'])
        .skip(1)
        .find(|sub| {
            (sub.len() == 2 && sub.bytes().all(|b| b.is_ascii_alphabetic()))
                || (sub.len() == 3 && sub.bytes().all(|b| b.is_ascii_digit()))
        })
        .unwrap_or("US")
        .to_string();
    !region_defaults_to_12_hour(&region)
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn read_system_setting() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_windows_patterns() {
        assert!(pattern_is_24_hour("HH:mm"));
        assert!(pattern_is_24_hour("H:mm"));
        assert!(!pattern_is_24_hour("h:mm tt"));
        // Quoted literals are not hour specifiers (and '' inside a literal is an escape).
        assert!(!pattern_is_24_hour("h:mm 'H'"));
        assert!(!pattern_is_24_hour("h:mm 'o''H clock'"));
        assert!(pattern_is_24_hour("h:mm 'H' HH"));
    }

    #[test]
    fn knows_12_hour_regions() {
        assert!(region_defaults_to_12_hour("US"));
        assert!(!region_defaults_to_12_hour("DE"));
        assert!(!region_defaults_to_12_hour("gb"));
    }

    #[test]
    fn the_system_setting_can_be_read() {
        // Either answer is fine; the first call returns at once and the background read
        // fills the cache soon after.
        let _ = uses_24_hour_clock();
        let deadline = Instant::now() + Duration::from_secs(10);
        while CACHE.lock().is_none() {
            assert!(Instant::now() < deadline, "clock format was never read");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
