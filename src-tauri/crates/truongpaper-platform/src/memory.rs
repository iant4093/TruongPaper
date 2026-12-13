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
    // Retained for the snapshot API/debug output: the descendant walk is
    // recomputed from the raw ToolHelp pairs, so no caller reads this back,
    // but dropping it would lose the parent link the snapshot captured.
    #[allow(dead_code)]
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
/// opens — plus the snapshot moment (taken immediately after the snapshot
/// handle is created, so every pid in the frozen list was created no later
/// than it). A failed snapshot is an error, never an empty list: "no descendants
/// found" and "could not look" must not be indistinguishable (the caller would
/// silently under-report RAM, and a truncated parent tree would silently drop
/// whole descendant subtrees).
#[cfg(target_os = "windows")]
fn enumerate_process_parents() -> anyhow::Result<(Vec<(u32, u32)>, u64)> {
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
        // Frozen-list moment: every pid in this snapshot was created by now.
        let snapshot_100ns = system_filetime_100ns();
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
        Ok((out, snapshot_100ns))
    }
}

/// Current system time as a FILETIME-style 100ns count (same clock/epoch as
/// process creation times, so the two are directly comparable).
#[cfg(target_os = "windows")]
fn system_filetime_100ns() -> u64 {
    use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
    // SAFETY: wrapper returns the time by value; no pointers involved.
    let ft = unsafe { GetSystemTimeAsFileTime() };
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

/// Snapshot entries for the descendants of `root` only, with each entry's
/// creation identity captured during a ToolHelp enumeration pass.
///
/// Identity capture is deliberately two-pass and descendant-scoped:
/// 1. a first pass collects the `(pid, parent)` tree (no opens) and the
///    descendant set is computed from it — filtering first means the capture
///    pass opens only descendants (a handful of pids), not every process on
///    the system on every polling tick;
/// 2. a second pass re-enumerates, capturing creation times in-loop for
///    pass-1 descendants. The descendant sets of BOTH passes are then
///    unioned: freezing pass 1's set alone missed descendants created
///    between the passes. Pass-2-only descendants get their creation time
///    after the loop, verified against the snapshot timestamp (below).
///    Union-only admissions (in the pass-1 set but no longer linked in
///    pass 2, e.g. orphaned by a parent's exit) additionally require a
///    creation time no later than the pass-1 snapshot: without it, a pid
///    recycled between the passes by an unrelated process (whose pass-2
///    parent is not a descendant) would be admitted on the strength of
///    the dead descendant's pass-1 membership alone. Union-only
///    admissions must additionally verify the pass-1 link order
///    (`pass1_link_order_ok`: every pass-1 ancestor's pass-1-era
///    creation no later than its descendant's), else a recycled
///    ancestor's false descendant — old pid, wrong chain — is admitted;
///    an ancestor that exited with no pass-1-era capture excludes the
///    candidate fail-closed. Every admission
///    (union-only or pass-2-linked) must also satisfy the parent lower
///    bound (`creation >= parent creation`, the parent looked up in the
///    snapshot map) when the claimed parent's incarnation is known in
///    pass 2: a child predating its claimed parent is a recycled
///    pid/parent pairing, not a real descent.
///
/// Recycle guard: the ToolHelp snapshot is a frozen point-in-time list, so
/// every pid in it was created no later than the snapshot moment. The
/// snapshot timestamp is taken immediately after creating that snapshot;
/// a captured creation time *after* it means the pid exited and was
/// recycled between the snapshot entry and our open (the opened process is
/// a different process than the snapshotted one) — such entries are
/// skipped entirely instead of self-verifying against the recycled
/// process's own creation time. (Opening every pid during enumeration to
/// close the window further would tax every polling tick; the timestamp
/// check was accepted instead.)
#[cfg(target_os = "windows")]
fn process_snapshot(root: u32) -> anyhow::Result<Vec<ProcessSnapshotEntry>> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    let (parents1, pass1_snapshot_100ns) = enumerate_process_parents()?;
    let descendants1: std::collections::HashSet<u32> =
        descendant_pids(&parents1, root).into_iter().collect();

    let mut parents2: Vec<(u32, u32)> = Vec::new();
    // Creation times captured in-loop for pass-1 descendants (0 = unreadable).
    let mut captured: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();
    let mut snapshot_100ns: u64 = 0;
    // SAFETY: snapshot handle closed below; the entry carries its own size.
    unsafe {
        use windows::Win32::Foundation::{GetLastError, ERROR_NO_MORE_FILES};
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?;
        // Frozen-list moment: every pid in this snapshot was created by now.
        snapshot_100ns = system_filetime_100ns();
        let mut e = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let first = Process32FirstW(snap, &mut e);
        let mut failure: Option<windows::core::Error> = None;
        if first.is_ok() {
            loop {
                parents2.push((e.th32ProcessID, e.th32ParentProcessID));
                if descendants1.contains(&e.th32ProcessID) {
                    // Capture the creation time now, while this snapshot entry
                    // is current (0 = unreadable; the caller then skips the
                    // identity check explicitly for this entry). The timestamp
                    // guard below rejects a pid recycled in this very window.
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
                    captured.insert(e.th32ProcessID, created_100ns);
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

    // Union of both passes' descendant sets (pass-2 entries are the ones
    // emitted; a pass-1 descendant gone by pass 2 has exited). The pass-2
    // set is kept separately: union-only admissions must still prove they
    // are the pass-1 process (see the emission loop below).
    let descendants2: std::collections::HashSet<u32> =
        descendant_pids(&parents2, root).into_iter().collect();
    let mut descendants = descendants2.clone();
    descendants.extend(descendants1.iter().copied());

    let mut out = Vec::new();
    // Creation times by pid for the parent lower bound below, seeded with
    // the in-loop captures and filled on demand for claimed parents.
    let mut created_by_pid: std::collections::HashMap<u32, u64> = captured.clone();
    // Seeded captures made after the pass-2 snapshot moment describe a
    // recycled incarnation of that pid, not the snapshotted process: they
    // must not serve as parent/ancestor evidence (the candidate's own
    // value is still available in `captured` for its timestamp rejection
    // below). Missing/`0` entries are recaptured on demand, guarded.
    if snapshot_100ns != 0 {
        created_by_pid.retain(|_, created| *created == 0 || *created <= snapshot_100ns);
    }
    // Guarded on-demand capture for claimed parents/ancestors (evidence
    // captures, not the candidate's own creation): a creation after the
    // pass-2 snapshot is a recycled pid, so it is reported as unavailable
    // (`0`) — the ancestor walk then fails closed for a load-bearing
    // ancestor present in the snapshot instead of trusting it.
    let mut capture_created_guarded = |pid: u32| -> u64 {
        // SAFETY: `pid` is from the frozen snapshot; the handle is closed
        // below before its value is used.
        let created = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            Ok(h) => {
                // SAFETY: `h` is a live handle closed below.
                let created = unsafe { process_creation_100ns(h) }.unwrap_or(0);
                let _ = unsafe { CloseHandle(h) };
                created
            }
            Err(_) => 0,
        };
        if snapshot_100ns != 0 && created > snapshot_100ns {
            0
        } else {
            created
        }
    };
    // Pass-1-era creation evidence for the union-only link-order check
    // below (round-37): only in-loop captures no later than the pass-1
    // snapshot describe the incarnations pass 1 actually saw — a
    // capture after it is a recycled pid, not pass-1 evidence, and is
    // excluded. Root's creation is captured once (guarded like the
    // ancestor evidence above); ancestors that have exited by pass 2
    // have no capture at all, so their pass-1 link order is unprovable
    // and union-only candidates under them are excluded (fail closed).
    let mut pass1_created_by_pid: std::collections::HashMap<u32, u64> =
        std::collections::HashMap::new();
    if pass1_snapshot_100ns != 0 {
        for (&pid, &created) in &captured {
            if created != 0 && created <= pass1_snapshot_100ns {
                pass1_created_by_pid.insert(pid, created);
            }
        }
        let root_created = capture_created_guarded(root);
        if root_created != 0 && root_created <= pass1_snapshot_100ns {
            pass1_created_by_pid.insert(root, root_created);
        }
    }
    for &(pid, parent_pid) in &parents2 {
        if !descendants.contains(&pid) {
            continue;
        }
        let created_100ns = match captured.get(&pid) {
            Some(&created) => created,
            None => {
                // Pass-2-only descendant: capture now, verified against the
                // snapshot timestamp below (creation after the snapshot =
                // a recycled pid, not the snapshotted process).
                // SAFETY: `pid` is from the frozen snapshot; the handle is
                // closed below before its value is used.
                match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
                    Ok(h) => {
                        // SAFETY: `h` is a live handle closed below.
                        let created = unsafe { process_creation_100ns(h) }.unwrap_or(0);
                        let _ = unsafe { CloseHandle(h) };
                        created
                    }
                    Err(_) => 0,
                }
            }
        };
        // NOTE: the candidate's creation is deliberately NOT memoised into
        // `created_by_pid` yet: only after every rejection below (parent/
        // ancestor bounds, union-only, snapshot timestamp) passes may it
        // become ancestor evidence for later candidates — a rejected
        // recycled pid must not vouch for its claimed descendants.
        {
            // Parent lower bound for ALL admissions (not only union-only):
            // the claimed parent (from the pass-2 snapshot map) cannot have
            // been created after this process. The parent's creation comes
            // from the snapshot captures when available, else is captured
            // on demand when the parent incarnation is known in pass 2
            // (present in `parents2`); a parent absent from pass 2 (exited
            // — the legitimate orphan case) cannot be checked and passes.
            // A cached `0` for a parent present in pass 2 is not trusted:
            // it is recaptured (snapshot-guarded) exactly like the ancestor
            // walk recaptures, and if it is still unavailable the admission
            // fails closed — consistent with ancestor links, and covering
            // the direct-child-of-root case the ancestor walk cannot check.
            let parent_in_pass2 = parents2.iter().any(|&(p, _)| p == parent_pid);
            let known_parent_created = created_by_pid
                .get(&parent_pid)
                .copied()
                .filter(|&created| created != 0);
            let parent_created_100ns = if let Some(known) = known_parent_created {
                known
            } else if !parent_in_pass2 {
                0
            } else {
                let created = capture_created_guarded(parent_pid);
                created_by_pid.insert(parent_pid, created);
                created
            };
            if parent_in_pass2 && parent_created_100ns == 0 {
                continue;
            }
            if !creation_parent_bound_ok(created_100ns, parent_created_100ns) {
                continue;
            }
            // Transitive bound: the direct-parent check alone admits a
            // child through a rejected intermediate link (child 150 under
            // intermediate 50 under root 100 passes both child-vs-ancestor
            // comparisons, yet the intermediate link itself is impossible).
            // Walk the ancestor chain to `root`, comparing EACH link
            // against its own parent (`ancestor_chain_bound_ok`). Ancestor
            // creations not captured yet (absent from `created_by_pid`
            // because in-loop capture only covered pass-1 descendants, or
            // because the ancestor appears later in `parents2`) are
            // captured on demand here, exactly like the direct-parent path
            // above; an ancestor present in `parents2` whose creation
            // still cannot be read fails closed (see the helper).
            if !ancestor_chain_bound_ok(
                &parents2,
                &mut created_by_pid,
                root,
                parent_pid,
                &mut capture_created_guarded,
            ) {
                continue;
            }
        }
        if !descendants2.contains(&pid) {
            // Union-only admission: this pid was a descendant in pass 1 but
            // is no longer descendant-linked in pass 2. Only a process that
            // already existed at the pass-1 snapshot can be that pass-1
            // descendant (e.g. orphaned by its parent's exit); a pid first
            // created after pass 1 is a recycled pid whose pass-2 parent is
            // unrelated, and must not inherit the dead descendant's place.
            if !(created_100ns != 0
                && pass1_snapshot_100ns != 0
                && created_100ns <= pass1_snapshot_100ns)
            {
                continue;
            }
            // Pass-1 link order must also verify (round-37): membership +
            // `created <= pass1 snapshot` alone still admits a recycled
            // *ancestor's* false descendant — the pid existed at pass 1,
            // but the pass-1 ancestor chain it claims is not its own
            // (the ancestor pid was recycled: its pass-1-era creation
            // is either missing, filtered out above as post-pass-1, or
            // is not before the candidate). Walk the pass-1 chain
            // requiring every link's ancestor creation (pass-1-era
            // evidence only) to be no later than the descendant's; an
            // exited/unprovable ancestor excludes the candidate
            // fail-closed.
            if !pass1_link_order_ok(&parents1, &pass1_created_by_pid, root, pid) {
                continue;
            }
        }
        if snapshot_100ns != 0 && created_100ns != 0 && created_100ns > snapshot_100ns {
            continue;
        }
        // Every rejection has passed: only now may this candidate's creation
        // be memoised as ancestor evidence for later candidates.
        created_by_pid.insert(pid, created_100ns);
        out.push(ProcessSnapshotEntry {
            pid,
            parent_pid,
            created_100ns,
        });
    }
    Ok(out)
}

/// Parent lower bound for a descendant admission: a process cannot be
/// created before its parent, so `child_created >= parent_created` must
/// hold (100ns creation counts from the snapshot map). A `0` on either
/// side means that creation time was unavailable, in which case the bound
/// cannot be checked and passes — the other admission checks (snapshot
/// timestamps) still apply. A recycled parent pid (a newer process than
/// the child claiming it) or a recycled child pid predating its claimed
/// parent both fail this bound.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn creation_parent_bound_ok(child_created_100ns: u64, parent_created_100ns: u64) -> bool {
    child_created_100ns == 0
        || parent_created_100ns == 0
        || child_created_100ns >= parent_created_100ns
}

/// Transitive ancestor bound: every link of the chain from `parent_pid`
/// up to `root` must satisfy `creation_parent_bound_ok` against ITS OWN
/// parent (per-link ordering) — comparing the descendant candidate itself
/// against each ancestor would admit a child through an impossible
/// intermediate link. The walk stops at `root` (links above it are not
/// this admission's concern) or at an ancestor absent from `parents`
/// (exited before the snapshot: the legitimate-orphan case, which the
/// direct-parent check also passes unchecked).
///
/// Creations are taken from `created_by_pid`; a missing/`0` creation for
/// a pid that IS present in `parents` is captured on demand via
/// `capture` (memoised into the map, `0` included) — mirroring the
/// direct-parent capture. If the capture still yields `0` for such a
/// load-bearing ancestor, the walk FAILS CLOSED (returns `false`):
/// unlike the direct check (which passes on `0` by design, see
/// `creation_parent_bound_ok`), a transitive link whose ancestor
/// incarnation is known in the snapshot but unreadable cannot be
/// verified at all, and admitting the descendant would let every higher
/// link pass vacuously. The walk is capped at 64 hops and cycles are
/// rejected — neither can terminate at `root`, so neither is admitted.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn ancestor_chain_bound_ok(
    parents: &[(u32, u32)],
    created_by_pid: &mut std::collections::HashMap<u32, u64>,
    root: u32,
    parent_pid: u32,
    capture: &mut dyn FnMut(u32) -> u64,
) -> bool {
    // Creation of `pid`, capturing on demand when missing or `0`.
    fn creation(
        created_by_pid: &mut std::collections::HashMap<u32, u64>,
        capture: &mut dyn FnMut(u32) -> u64,
        pid: u32,
    ) -> u64 {
        match created_by_pid.get(&pid) {
            Some(&created) if created != 0 => created,
            _ => {
                let created = capture(pid);
                created_by_pid.insert(pid, created);
                created
            }
        }
    }
    let mut cur = parent_pid;
    let mut seen = std::collections::HashSet::new();
    for _ in 0..64 {
        if cur == root {
            return true;
        }
        if !seen.insert(cur) {
            return false;
        }
        let Some(&(_, pp)) = parents.iter().find(|&&(p, _)| p == cur) else {
            // Ancestor chain top absent from the snapshot (exited): stop,
            // as the direct-parent orphan case does.
            return true;
        };
        let cur_created = creation(created_by_pid, capture, cur);
        if cur_created == 0 {
            return false;
        }
        if pp != root && !parents.iter().any(|&(p, _)| p == pp) {
            // The claimed parent itself is absent from the snapshot, so
            // its creation cannot be captured and this link cannot be
            // checked; the next iteration terminates the walk there
            // (orphan case above).
            cur = pp;
            continue;
        }
        let pp_created = creation(created_by_pid, capture, pp);
        if pp_created == 0 {
            return false;
        }
        if !creation_parent_bound_ok(cur_created, pp_created) {
            return false;
        }
        cur = pp;
    }
    // 64 hops traversed without an iteration noticing the terminus: the
    // 64th link check may have just moved `cur` ONTO `root` (or onto an
    // ancestor absent from the snapshot), which only the next iteration's
    // checks above would observe — admit exactly that reach-the-root-on-
    // the-64th-check case instead of rejecting it off-by-one, and reject
    // anything still mid-chain here (the chain cannot be verified within
    // the cap).
    cur == root || !parents.iter().any(|&(p, _)| p == cur)
}

/// Pass-1 link-order verification for union-only admissions (round-37):
/// walk `pid`'s ancestor chain in the pass-1 parent list up to `root`,
/// requiring every link's ancestor creation — taken only from
/// pass-1-era evidence (`created_by_pid`, creations no later than the
/// pass-1 snapshot) — to be no later than the descendant's
/// (`creation_parent_bound_ok`, so an ancestor created after the
/// process claiming descent from it fails). Unlike the pass-2
/// `ancestor_chain_bound_ok` there is no capture-on-demand here: a
/// pass-1 ancestor that has exited by pass 2 has no pass-1-era
/// creation to prove the link with, so the order is *unproven* and the
/// walk fails closed (`false`) — the candidate's pass-1 membership +
/// `created <= pass1 snapshot` alone must not admit it (a recycled
/// ancestor pid would otherwise vouch for an unrelated false
/// descendant). The walk is capped at 64 links and cycles are
/// rejected — neither can prove an order ending at `root`. Reaching
/// `root` with every link verified (root's own creation included in
/// the evidence map by the caller) returns `true`.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn pass1_link_order_ok(
    parents1: &[(u32, u32)],
    created_by_pid: &std::collections::HashMap<u32, u64>,
    root: u32,
    pid: u32,
) -> bool {
    let created_of = |p: u32| created_by_pid.get(&p).copied().filter(|&c| c != 0);
    let mut cur = pid;
    let mut seen = std::collections::HashSet::new();
    for _ in 0..64 {
        if cur == root {
            return true;
        }
        if !seen.insert(cur) {
            return false;
        }
        let Some(&(_, parent)) = parents1.iter().find(|&&(p, _)| p == cur) else {
            // Chain does not reach root in pass-1 data: unproven.
            return false;
        };
        let (Some(cur_created), Some(parent_created)) = (created_of(cur), created_of(parent))
        else {
            // Missing/recycled ancestor or descendant incarnation in
            // pass-1-era evidence: order unproven, fail closed.
            return false;
        };
        if !creation_parent_bound_ok(cur_created, parent_created) {
            return false;
        }
        cur = parent;
    }
    // 64 links walked: admit exactly the reach-root-on-the-64th-link
    // case (mirrors `ancestor_chain_bound_ok`'s cap boundary).
    cur == root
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

    #[test]
    fn creation_parent_bound_requires_child_not_older_than_parent() {
        // Equal/child-newer passes; a child predating its claimed parent
        // (recycled pid or recycled parent pid) is rejected.
        assert!(super::creation_parent_bound_ok(10, 10));
        assert!(super::creation_parent_bound_ok(11, 10));
        assert!(!super::creation_parent_bound_ok(9, 10));
        // Unknown (`0`) creation on either side cannot be checked: passes.
        assert!(super::creation_parent_bound_ok(0, 10));
        assert!(super::creation_parent_bound_ok(9, 0));
        assert!(super::creation_parent_bound_ok(0, 0));
    }

    #[test]
    fn pass1_link_order_verifies_each_link_and_fails_closed() {
        // root=1 <- 2 <- 3: every ancestor predates its descendant in
        // pass-1-era evidence, so the union-only candidate verifies.
        let parents1 = [(3, 2), (2, 1), (1, 0)];
        let created: std::collections::HashMap<u32, u64> =
            [(1, 50), (2, 100), (3, 200)].into_iter().collect();
        assert!(super::pass1_link_order_ok(&parents1, &created, 1, 3));
        // Recycled ancestor: the intermediate's pass-1-era creation is
        // *after* the candidate (or absent from the evidence entirely
        // because it was filtered as post-pass-1) — order unproven,
        // excluded even though the candidate itself is old enough.
        let recycled: std::collections::HashMap<u32, u64> =
            [(1, 50), (2, 300), (3, 200)].into_iter().collect();
        assert!(!super::pass1_link_order_ok(&parents1, &recycled, 1, 3));
        let missing_ancestor: std::collections::HashMap<u32, u64> =
            [(1, 50), (3, 200)].into_iter().collect();
        assert!(!super::pass1_link_order_ok(
            &parents1,
            &missing_ancestor,
            1,
            3
        ));
        // A `0` (unreadable) creation is unproven, not a pass.
        let unreadable: std::collections::HashMap<u32, u64> =
            [(1, 50), (2, 0), (3, 200)].into_iter().collect();
        assert!(!super::pass1_link_order_ok(&parents1, &unreadable, 1, 3));
        // Direct child of root: the root link itself is verified too.
        assert!(super::pass1_link_order_ok(
            &[(3, 1), (1, 0)],
            &[(1, 50), (3, 200)].into_iter().collect(),
            1,
            3
        ));
        let root_newer: std::collections::HashMap<u32, u64> =
            [(1, 500), (3, 200)].into_iter().collect();
        assert!(!super::pass1_link_order_ok(
            &[(3, 1), (1, 0)],
            &root_newer,
            1,
            3
        ));
        // A chain that never reaches root in pass-1 data is unproven.
        assert!(!super::pass1_link_order_ok(
            &[(3, 2), (2, 77)],
            &[(2, 100), (3, 200), (77, 50)].into_iter().collect(),
            1,
            3
        ));
    }

    #[test]
    fn ancestor_chain_compares_each_link_against_its_own_parent() {
        // root=100, intermediate=50, child=150: the child passes against
        // every ancestor, but the intermediate link (50 >= 100) fails, so
        // the descendant must be rejected (per-link ordering).
        let parents = [(3, 2), (2, 1), (1, 0)];
        let mut created: std::collections::HashMap<u32, u64> =
            [(1, 100), (2, 50), (3, 150)].into_iter().collect();
        assert!(!super::ancestor_chain_bound_ok(
            &parents,
            &mut created,
            1,
            2,
            &mut |_| 0
        ));
        // Same shape with a sound intermediate link (150 >= 100) passes.
        let mut created: std::collections::HashMap<u32, u64> =
            [(1, 100), (2, 150), (3, 200)].into_iter().collect();
        assert!(super::ancestor_chain_bound_ok(
            &parents,
            &mut created,
            1,
            2,
            &mut |_| 0
        ));
        // Links above root are not this admission's concern: root's own
        // parent link may be anything without rejecting the descendant.
        let parents = [(3, 2), (2, 1), (1, 9)];
        let mut created: std::collections::HashMap<u32, u64> =
            [(1, 100), (2, 150), (3, 200), (9, 9999)]
                .into_iter()
                .collect();
        assert!(super::ancestor_chain_bound_ok(
            &parents,
            &mut created,
            1,
            2,
            &mut |_| 0
        ));
        // Direct child of root: no transitive links to check.
        let mut created: std::collections::HashMap<u32, u64> = [(1, 100)].into_iter().collect();
        assert!(super::ancestor_chain_bound_ok(
            &[(3, 1), (1, 0)],
            &mut created,
            1,
            1,
            &mut |_| 0
        ));
    }

    #[test]
    fn ancestor_chain_captures_missing_creations_on_demand_and_fails_closed() {
        // Intermediate not yet in the map (captured on demand like the
        // direct-parent path): the captured value decides the link and is
        // memoised back into the map.
        let parents = [(3, 2), (2, 1), (1, 0)];
        let mut created: std::collections::HashMap<u32, u64> =
            [(1, 100), (3, 150)].into_iter().collect();
        assert!(!super::ancestor_chain_bound_ok(
            &parents,
            &mut created,
            1,
            2,
            &mut |pid| if pid == 2 { 50 } else { 0 }
        ));
        assert_eq!(created.get(&2), Some(&50));
        // Capture unavailable (`0`) for a load-bearing ancestor present
        // in the snapshot: fail closed instead of passing vacuously.
        let mut created: std::collections::HashMap<u32, u64> = [(1, 100)].into_iter().collect();
        assert!(!super::ancestor_chain_bound_ok(
            &parents,
            &mut created,
            1,
            2,
            &mut |_| 0
        ));
        // An ancestor absent from the snapshot entirely (exited orphan
        // chain top) terminates the walk unchecked, like the direct
        // absent-parent case.
        let mut created: std::collections::HashMap<u32, u64> = [(2, 150)].into_iter().collect();
        assert!(super::ancestor_chain_bound_ok(
            &[(3, 2), (2, 77)],
            &mut created,
            1,
            2,
            &mut |_| 0
        ));
    }

    #[test]
    fn ancestor_chain_rejects_overlong_and_cyclic_chains() {
        // 71-edge chain that never reaches root within the 64-hop cap:
        // reject instead of silently admitting. Creation times DECREASE
        // along the upward chain (each link's child is newer than its
        // parent: 999, 998, ..., so every per-link `creation_parent_bound_ok`
        // passes) — the hop cap is the ONLY rejecting bound here. (Times
        // increasing with pid would fail the very first link check and
        // never exercise the cap at all.)
        let mut parents: Vec<(u32, u32)> = (1..=70).map(|p| (p, p + 1)).collect();
        parents.push((71, 0));
        let mut created: std::collections::HashMap<u32, u64> =
            (1..=71).map(|p| (p, 1000 - u64::from(p))).collect();
        assert!(!super::ancestor_chain_bound_ok(
            &parents,
            &mut created,
            999,
            1,
            &mut |_| 0
        ));
        // Cap boundary, same monotonic-times shape: exactly 64 edges from
        // the parent up to `root` is admitted (the 64th link check lands
        // ON root), while 65 edges is rejected by the cap alone — every
        // link bound passes in both chains.
        let root = 999;
        let mut parents64: Vec<(u32, u32)> = (1..=63).map(|p| (p, p + 1)).collect();
        parents64.push((64, root));
        let mut created64: std::collections::HashMap<u32, u64> =
            (1..=64).map(|p| (p, 1000 - u64::from(p))).collect();
        created64.insert(root, 100);
        assert!(super::ancestor_chain_bound_ok(
            &parents64,
            &mut created64,
            root,
            1,
            &mut |_| 0
        ));
        let mut parents65: Vec<(u32, u32)> = (1..=64).map(|p| (p, p + 1)).collect();
        parents65.push((65, root));
        let mut created65: std::collections::HashMap<u32, u64> =
            (1..=65).map(|p| (p, 1000 - u64::from(p))).collect();
        created65.insert(root, 100);
        assert!(!super::ancestor_chain_bound_ok(
            &parents65,
            &mut created65,
            root,
            1,
            &mut |_| 0
        ));
        // A cycle in the ancestor chain never terminates at root: reject.
        let mut created: std::collections::HashMap<u32, u64> =
            [(1, 10), (2, 10)].into_iter().collect();
        assert!(!super::ancestor_chain_bound_ok(
            &[(1, 2), (2, 1)],
            &mut created,
            999,
            1,
            &mut |_| 0
        ));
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
