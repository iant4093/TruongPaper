//! Resident RAM for this process, not photo-cache bytes or total system memory.

#[cfg(target_os = "macos")]
pub fn resident_memory_bytes() -> anyhow::Result<u64> {
    let mut info = std::mem::MaybeUninit::<libc::mach_task_basic_info>::zeroed();
    let mut count = libc::MACH_TASK_BASIC_INFO_COUNT;
    // SAFETY: the output buffer and count match MACH_TASK_BASIC_INFO; the task is our own.
    // libc is moving Mach bindings to mach2; this OS API remains supported.
    #[allow(deprecated)]
    let result = unsafe {
        libc::task_info(
            libc::mach_task_self(),
            libc::MACH_TASK_BASIC_INFO,
            info.as_mut_ptr().cast(),
            &mut count,
        )
    };
    anyhow::ensure!(
        result == libc::KERN_SUCCESS,
        "Cannot read app RAM (Mach error {result})"
    );
    // SAFETY: successful task_info initialized this fixed-layout buffer.
    Ok(unsafe { info.assume_init() }.resident_size)
}

/// Windows: this process plus every process it started, directly or not. That covers the
/// WebView2 browser, renderer and GPU processes behind Studio and Web/Video wallpapers, the
/// Steam downloader and Application wallpapers, which run as our child processes.
#[cfg(target_os = "windows")]
pub fn resident_memory_bytes() -> anyhow::Result<u64> {
    use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId};
    // SAFETY: pseudo-handle refers to this process.
    let own = unsafe { working_set(GetCurrentProcess()) }?;
    let me = unsafe { GetCurrentProcessId() };
    use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_INVALID_PARAMETER};
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    let mut children: u64 = 0;
    let mut inaccessible = 0usize;
    let mut exited = 0usize;
    let mut unverified_identity = 0usize;
    // Descendants only, with creation identities captured during the ToolHelp
    // enumeration itself (see `process_snapshot`).
    let snapshot = process_snapshot(me)?;
    for entry in &snapshot {
        let pid = entry.pid;
        // Identity captured at enumeration time; a recycled pid opened below
        // must present the same creation time or it is a different process.
        let expected_created = entry.created_100ns;
        // SAFETY: the handle is closed below; a process that exited just fails to open.
        unsafe {
            let h = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                Ok(h) => h,
                Err(_) => {
                    // ERROR_INVALID_PARAMETER = no such process (exited between the
                    // snapshot and the open): expected, not an error. Anything else
                    // (access denied, ...) means the reading under-reports.
                    if GetLastError() == ERROR_INVALID_PARAMETER {
                        exited += 1;
                    } else {
                        inaccessible += 1;
                    }
                    continue;
                }
            };
            if expected_created != 0 {
                match process_creation_100ns(h) {
                    Ok(created) if created == expected_created => {}
                    // Exited and the pid was recycled (or the creation time could
                    // not be verified): never attribute another process's working
                    // set to this descendant.
                    _ => {
                        exited += 1;
                        let _ = CloseHandle(h);
                        continue;
                    }
                }
            } else {
                // No identity was captured for this pid (0 = unavailable during
                // enumeration, e.g. a protected process): skip the identity
                // check explicitly rather than verifying a reopened handle
                // against a value captured from that same reopened handle
                // (which a pid recycled before capture would always pass).
                // The reading is pid-only for this one descendant and is
                // surfaced in the warning below.
                unverified_identity += 1;
            }
            match working_set(h) {
                Ok(bytes) => children += bytes,
                Err(_) => {
                    if GetLastError() == ERROR_INVALID_PARAMETER {
                        exited += 1;
                    } else {
                        inaccessible += 1;
                    }
                }
            }
            let _ = CloseHandle(h);
        }
    }
    if inaccessible > 0 || unverified_identity > 0 {
        // Per the existing contract a *snapshot*/own-process failure is a hard
        // error, but one unreadable descendant (e.g. elevated/protected) must not
        // fail the whole reading — surface it loudly instead of silently
        // under-reporting, and let the caller see the total is a floor.
        tracing::warn!(
            "resident memory: {inaccessible} descendant process(es) could not be read \
             ({exited} already exited, {unverified_identity} counted by pid alone \
             without a captured creation identity); total {total} is a lower bound",
            total = own + children
        );
    }
    Ok(own + children)
}

#[cfg(target_os = "windows")]
unsafe fn working_set(h: windows::Win32::Foundation::HANDLE) -> anyhow::Result<u64> {
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: size,
        ..Default::default()
    };
    GetProcessMemoryInfo(h, &mut counters, size)?;
    Ok(counters.WorkingSetSize as u64)
}

/// One process from a snapshot: identity triple (pid, parent pid, creation
/// time in 100ns units since 1601, 0 when it could not be read). Pids are
/// recycled, so the creation time is the part that tells *which* process a
/// pid referred to at snapshot time.
#[cfg(target_os = "windows")]
struct ProcessSnapshotEntry {
    pid: u32,
    parent_pid: u32,
    created_100ns: u64,
}

/// Creation time of the process behind `h` as a single 100ns count, for
/// comparison against the value captured in the snapshot.
///
/// # Safety
/// `h` must be a valid process handle on the current call.
#[cfg(target_os = "windows")]
unsafe fn process_creation_100ns(h: windows::Win32::Foundation::HANDLE) -> anyhow::Result<u64> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::GetProcessTimes;
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: all out-pointers valid for the call.
    unsafe { GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user) }?;
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

/// One ToolHelp pass collecting only `(pid, parent_pid)` pairs — no process
/// opens. A failed snapshot is an error, never an empty list: "no descendants
/// found" and "could not look" must not be indistinguishable (the caller would
/// silently under-report RAM, and a truncated parent tree would silently drop
/// whole descendant subtrees).
#[cfg(target_os = "windows")]
fn enumerate_process_parents() -> anyhow::Result<Vec<(u32, u32)>> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    let mut out = Vec::new();
    // SAFETY: snapshot handle closed below; the entry carries its own size.
    unsafe {
        use windows::Win32::Foundation::{GetLastError, ERROR_NO_MORE_FILES};
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?;
        let mut e = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let first = Process32FirstW(snap, &mut e);
        let mut failure: Option<windows::core::Error> = None;
        if first.is_ok() {
            loop {
                out.push((e.th32ProcessID, e.th32ParentProcessID));
                match Process32NextW(snap, &mut e) {
                    Ok(()) => {}
                    Err(err) => {
                        // ERROR_NO_MORE_FILES is the normal end of the snapshot;
                        // any other error is real and must propagate (treating it
                        // as EOF would silently truncate the descendant tree).
                        if GetLastError() == ERROR_NO_MORE_FILES {
                            break;
                        }
                        failure = Some(err);
                        break;
                    }
                }
            }
        }
        let _ = CloseHandle(snap);
        if let Some(err) = failure {
            return Err(err.into());
        }
        first?;
    }
    Ok(out)
}

/// Snapshot entries for the descendants of `root` only, with each entry's
/// creation identity captured *during* a ToolHelp enumeration pass.
///
/// Identity capture is deliberately two-pass and descendant-scoped:
/// 1. a first pass collects the `(pid, parent)` tree (no opens) and the
///    descendant set is computed from it — filtering first means the capture
///    pass opens only descendants (a handful of pids), not every process on
///    the system on every polling tick;
/// 2. a second pass re-enumerates and, for descendant entries only, opens the
///    pid *while its snapshot entry is current* to read its creation time
///    (0 when unavailable, e.g. a protected process). Capturing there —
///    rather than reopening pids later from a stored snapshot — keeps the
///    capture as close to the snapshot entry as possible, so a pid recycled
///    between snapshot and verification is caught by the caller comparing
///    creation times instead of verifying a reopened handle against an
///    identity captured from that same (recycled) process.
#[cfg(target_os = "windows")]
fn process_snapshot(root: u32) -> anyhow::Result<Vec<ProcessSnapshotEntry>> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    let parents = enumerate_process_parents()?;
    let descendants: std::collections::HashSet<u32> =
        descendant_pids(&parents, root).into_iter().collect();
    if descendants.is_empty() {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    // SAFETY: snapshot handle closed below; the entry carries its own size.
    unsafe {
        use windows::Win32::Foundation::{GetLastError, ERROR_NO_MORE_FILES};
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?;
        let mut e = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let first = Process32FirstW(snap, &mut e);
        let mut failure: Option<windows::core::Error> = None;
        if first.is_ok() {
            loop {
                if descendants.contains(&e.th32ProcessID) {
                    // Capture the creation time now, while this snapshot entry
                    // is current (0 = unreadable; the caller then skips the
                    // identity check explicitly for this entry).
                    let created_100ns = match OpenProcess(
                        PROCESS_QUERY_LIMITED_INFORMATION,
                        false,
                        e.th32ProcessID,
                    ) {
                        Ok(h) => {
                            let created = unsafe { process_creation_100ns(h) }.unwrap_or(0);
                            let _ = CloseHandle(h);
                            created
                        }
                        Err(_) => 0,
                    };
                    out.push(ProcessSnapshotEntry {
                        pid: e.th32ProcessID,
                        parent_pid: e.th32ParentProcessID,
                        created_100ns,
                    });
                }
                match Process32NextW(snap, &mut e) {
                    Ok(()) => {}
                    Err(err) => {
                        if GetLastError() == ERROR_NO_MORE_FILES {
                            break;
                        }
                        failure = Some(err);
                        break;
                    }
                }
            }
        }
        let _ = CloseHandle(snap);
        if let Some(err) = failure {
            return Err(err.into());
        }
        first?;
    }
    Ok(out)
}

/// Every pid below `root` in the `(pid, parent)` tree. Windows reuses pids, so a parent that
/// exited could look like the parent of an unrelated new process; the walk stops at cycles.
pub fn descendant_pids(parents: &[(u32, u32)], root: u32) -> Vec<u32> {
    let mut found: Vec<u32> = Vec::new();
    let mut frontier = vec![root];
    while let Some(p) = frontier.pop() {
        for &(pid, parent) in parents {
            if parent == p && pid != root && pid != 0 && !found.contains(&pid) {
                found.push(pid);
                frontier.push(pid);
            }
        }
    }
    found
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn resident_memory_bytes() -> anyhow::Result<u64> {
    anyhow::bail!("RAM readings are supported on macOS and Windows")
}

#[cfg(test)]
mod tree_tests {
    #[test]
    fn descendants_include_grandchildren_and_survive_cycles() {
        // 10 -> 11 -> 12, 10 -> 13; 20 is unrelated; 30 <-> 31 is a cycle from reused pids.
        let tree = [
            (11, 10),
            (12, 11),
            (13, 10),
            (20, 1),
            (30, 31),
            (31, 30),
            (10, 30),
        ];
        let mut got = super::descendant_pids(&tree, 10);
        got.sort();
        assert_eq!(got, vec![11, 12, 13]);
        let mut cyc = super::descendant_pids(&tree, 30);
        cyc.sort();
        assert_eq!(cyc, vec![10, 11, 12, 13, 31]);
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "windows")))]
mod tests {
    #[test]
    fn native_process_reading_reports_real_resident_bytes() {
        let bytes = super::resident_memory_bytes().unwrap();
        assert!(
            bytes > 0 && bytes < (1u64 << 50),
            "implausible process RAM: {bytes}"
        );
    }
}
