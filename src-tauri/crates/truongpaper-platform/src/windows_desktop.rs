//! Windows desktop integration (classic Win10/11 23H2 `WorkerW` AND Windows 11 24H2+ raised
//! layered desktop).
//!
//! Compiled as `crate::win_desktop` (Windows only).
//!
//! Windows 11 24H2 (build 26100+):
//! 1. `Progman` has `WS_EX_NOREDIRECTIONBITMAP`.
//! 2. `SHELLDLL_DefView` is a `WS_EX_LAYERED` direct child of `Progman`.
//! 3. `WorkerW` is ALSO a direct child of `Progman`.
//! 4. The render `HWND` must be `WS_CHILD` + `WS_EX_LAYERED` (alpha 255), parented to `Progman`,
//!    Z-ordered directly below `SHELLDLL_DefView` and above `WorkerW`.
//! 5. Never call `SystemParametersInfoW(SPI_SETDESKWALLPAPER, ...)`: it destroys the child `WorkerW`.

use std::sync::mpsc::Sender;
use std::sync::OnceLock;
use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, MapWindowPoints, HDC, HMONITOR, MONITORINFOEXW,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

/// Undocumented `Progman` message that spawns the wallpaper `WorkerW` behind the desktop icons.
const WM_SPAWN_WORKERW: u32 = 0x052C;

#[derive(Debug, Clone, Copy)]
pub struct DesktopHandles {
    pub progman: HWND,
    pub shell_dll_defview: HWND,
    pub worker_w: HWND,
    /// True on Windows 11 24H2+ where Progman has WS_EX_NOREDIRECTIONBITMAP
    pub is_raised_layered_desktop: bool,
}

#[derive(Debug, Clone)]
pub struct Win32MonitorDesc {
    /// GDI device name (`\\.\DISPLAY1`). Windows renumbers it as monitors reconnect.
    pub device_name: String,
    /// Stable TruongPaper monitor id (see [`crate::display_identity`]).
    pub monitor_id: String,
    pub monitor_rect: RECT,
    pub work_rect: RECT,
    pub is_primary: bool,
}

#[derive(Debug, Clone)]
pub enum DesktopLifecycleEvent {
    /// explorer.exe restarted; re-run setup_desktop_layer() and re-parent/recreate wallpaper HWNDs
    ExplorerRestarted,
    /// Monitor plugged/unplugged, resolution changed, or work area updated
    DisplayTopologyChanged(Vec<Win32MonitorDesc>),
}

/// Lists all monitors (virtual-screen rects and work areas).
///
/// # Safety
/// Calls raw Win32 APIs.
pub unsafe fn enumerate_monitors_win32() -> Vec<Win32MonitorDesc> {
    let mut list: Vec<Win32MonitorDesc> = Vec::new();

    unsafe extern "system" fn monitor_enum_proc(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _lprect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let out = &mut *(lparam.0 as *mut Vec<Win32MonitorDesc>);
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmonitor, &mut mi.monitorInfo as *mut _ as *mut _).as_bool() {
            let len = mi
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(mi.szDevice.len());
            let device_name = String::from_utf16_lossy(&mi.szDevice[..len]);
            let is_primary = (mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;
            out.push(Win32MonitorDesc {
                monitor_id: device_name.clone(),
                device_name,
                monitor_rect: mi.monitorInfo.rcMonitor,
                work_rect: mi.monitorInfo.rcWork,
                is_primary,
            });
        }
        BOOL(1)
    }

    let _ = EnumDisplayMonitors(
        None,
        None,
        Some(monitor_enum_proc),
        LPARAM(&mut list as *mut Vec<Win32MonitorDesc> as isize),
    );
    let identities = crate::display_identity::display_identities();
    for m in &mut list {
        m.monitor_id = identities
            .iter()
            .find(|d| d.gdi_name.eq_ignore_ascii_case(&m.device_name))
            .map(|d| d.stable_id.clone())
            .unwrap_or_else(|| m.device_name.clone());
    }
    list
}

/// Finds `Progman` / `SHELLDLL_DefView` / `WorkerW` and detects the 24H2 raised layered desktop.
///
/// # Safety
/// Calls raw Win32 APIs; re-run after `ExplorerRestarted` since all handles become invalid.
pub unsafe fn setup_desktop_layer() -> Option<DesktopHandles> {
    // The lookup spans a window message and an enumeration during which Explorer can
    // restart: validate the assembled set (windows alive, class names, 24H2 parentage and
    // Progman style) and retry the whole lookup once on mismatch instead of returning a
    // mixed-generation handle set.
    for _attempt in 0..2 {
        let Some(handles) = setup_desktop_layer_once() else {
            return None;
        };
        if desktop_handles_valid(&handles) {
            return Some(handles);
        }
        tracing::warn!("desktop handles failed revalidation; retrying the lookup");
    }
    None
}

pub(crate) fn window_class_is(hwnd: HWND, expected: &str) -> bool {
    if hwnd.0.is_null() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return false;
    }
    let mut buf = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return false;
    }
    let name = String::from_utf16_lossy(&buf[..len.min(buf.len())]);
    name == expected
}

fn desktop_handles_valid(handles: &DesktopHandles) -> bool {
    if !window_class_is(handles.progman, "Progman") || !window_class_is(handles.worker_w, "WorkerW")
    {
        return false;
    }
    if handles.is_raised_layered_desktop {
        let ex_style = unsafe { GetWindowLongPtrW(handles.progman, GWL_EXSTYLE) as u32 };
        if ex_style & WS_EX_NOREDIRECTIONBITMAP.0 == 0 {
            return false;
        }
        if !window_class_is(handles.shell_dll_defview, "SHELLDLL_DefView") {
            return false;
        }
        let parent_of = |h: HWND| unsafe { GetParent(h).ok() };
        return parent_of(handles.shell_dll_defview) == Some(handles.progman)
            && parent_of(handles.worker_w) == Some(handles.progman);
    }
    // Classic: DefView may be absent from the returned set only when its host pair was not
    // found; when present it must be a live DefView window.
    handles.shell_dll_defview.0.is_null()
        || window_class_is(handles.shell_dll_defview, "SHELLDLL_DefView")
}

unsafe fn setup_desktop_layer_once() -> Option<DesktopHandles> {
    let progman = FindWindowW(w!("Progman"), PCWSTR::null()).ok()?;
    if progman.0.is_null() {
        return None;
    }

    let ex_style = GetWindowLongPtrW(progman, GWL_EXSTYLE) as u32;
    let is_raised_layered_desktop = (ex_style & WS_EX_NOREDIRECTIONBITMAP.0) != 0;

    // Spawn WorkerW behind desktop icons. A hung Explorer answers at once instead of costing
    // the caller (sometimes the UI thread) the whole timeout.
    let mut result: usize = 0;
    let _ = SendMessageTimeoutW(
        progman,
        WM_SPAWN_WORKERW,
        WPARAM(0xD),
        LPARAM(0x1),
        SMTO_NORMAL | SMTO_ABORTIFHUNG,
        1000,
        Some(&mut result as *mut usize),
    );

    struct FindCtx {
        shell_view: HWND,
        worker_w: HWND,
    }
    let mut ctx = FindCtx {
        shell_view: HWND::default(),
        worker_w: HWND::default(),
    };

    unsafe extern "system" fn enum_proc(top_hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut FindCtx);
        if let Ok(def_view) =
            FindWindowExW(Some(top_hwnd), None, w!("SHELLDLL_DefView"), PCWSTR::null())
        {
            if !def_view.0.is_null() {
                // Reset per candidate and stop at the first *complete* pair: keeping the
                // last match (and a stale worker from an earlier candidate) could pair a
                // DefView host with another top-level window's WorkerW.
                ctx.shell_view = def_view;
                ctx.worker_w = HWND::default();
                if let Ok(next_worker) =
                    FindWindowExW(None, Some(top_hwnd), w!("WorkerW"), PCWSTR::null())
                {
                    if !next_worker.0.is_null() {
                        ctx.worker_w = next_worker;
                        return BOOL(0); // complete pair: stop enumerating
                    }
                }
            }
        }
        BOOL(1)
    }

    let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut FindCtx as isize));
    let mut shell_dll_defview = ctx.shell_view;
    let mut worker_w = ctx.worker_w;

    // Windows 11 24H2 override: WorkerW is a direct child of Progman below SHELLDLL_DefView
    if is_raised_layered_desktop {
        if let Ok(child_worker) = FindWindowExW(Some(progman), None, w!("WorkerW"), PCWSTR::null())
        {
            if !child_worker.0.is_null() {
                worker_w = child_worker;
            }
        }
        // On 24H2 SHELLDLL_DefView is also a direct child of Progman.
        if shell_dll_defview.0.is_null() {
            if let Ok(def_view) =
                FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), PCWSTR::null())
            {
                shell_dll_defview = def_view;
            }
        }
    }

    if worker_w.0.is_null() {
        return None;
    }
    // On 24H2 the wallpaper is ordered below DefView; without it (Explorer still starting) the
    // window would land above the icons. Callers retry.
    if is_raised_layered_desktop && shell_dll_defview.0.is_null() {
        return None;
    }

    Some(DesktopHandles {
        progman,
        shell_dll_defview,
        worker_w,
        is_raised_layered_desktop,
    })
}

/// Attaches a per-monitor wallpaper HWND behind the desktop icons for `monitor_bounds` (in virtual screen coords).
///
/// # Safety
/// `hwnd` must be a window owned by this process; `desktop` must come from a current
/// [`setup_desktop_layer`] call.
pub unsafe fn attach_hwnd_to_desktop(
    hwnd: HWND,
    desktop: &DesktopHandles,
    monitor_bounds: RECT,
) -> bool {
    if !IsWindow(Some(hwnd)).as_bool() {
        return false;
    }
    let width = monitor_bounds.right - monitor_bounds.left;
    let height = monitor_bounds.bottom - monitor_bounds.top;
    if width <= 0 || height <= 0 {
        return false;
    }
    // Snapshot the original placement so a failed attach restores it instead of leaving a
    // child-styled, unparented window believed attached.
    let orig_style = GetWindowLongPtrW(hwnd, GWL_STYLE);
    let orig_ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
    let orig_parent = GetParent(hwnd).ok().filter(|p| !p.0.is_null());
    let fail = |hwnd: HWND| -> bool {
        SetWindowLongPtrW(hwnd, GWL_STYLE, orig_style);
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, orig_ex_style);
        if let Some(parent) = orig_parent {
            let _ = SetParent(hwnd, Some(parent));
        }
        false
    };

    // Map the monitor rectangle (screen coordinates) straight into the parent's client space.
    // Reading the window rect back would be wrong for a window that is already a child: its
    // position is then parent-relative, and every re-attach shifted it by the parent's origin
    // (820 px up with a monitor above the primary).
    let target_parent = if desktop.is_raised_layered_desktop {
        desktop.progman
    } else {
        desktop.worker_w
    };
    let mut pts = [
        POINT {
            x: monitor_bounds.left,
            y: monitor_bounds.top,
        },
        POINT {
            x: monitor_bounds.right,
            y: monitor_bounds.bottom,
        },
    ];
    // `None` = screen coordinates.
    let _ = MapWindowPoints(None, Some(target_parent), &mut pts);

    // 3. Apply parent and Z-order depending on Win11 24H2 vs classic WorkerW
    let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
    let new_style = (style & !WS_POPUP.0) | WS_CHILD.0 | WS_VISIBLE.0;
    SetWindowLongPtrW(hwnd, GWL_STYLE, new_style as isize);

    if desktop.is_raised_layered_desktop {
        // MUST add WS_EX_LAYERED with alpha=255 BEFORE SetParent on 24H2
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, (ex_style | WS_EX_LAYERED.0) as isize);
        if SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA).is_err() {
            return fail(hwnd);
        }

        if SetParent(hwnd, Some(desktop.progman)).is_err() {
            return fail(hwnd);
        }

        // Order hwnd directly beneath SHELLDLL_DefView
        if SetWindowPos(
            hwnd,
            Some(desktop.shell_dll_defview),
            pts[0].x,
            pts[0].y,
            width,
            height,
            SWP_NOACTIVATE,
        )
        .is_err()
        {
            return fail(hwnd);
        }

        // Ensure WorkerW stays at the very bottom of Progman's children. Explorer's window:
        // asynchronous, so a hung Explorer cannot block the calling (often the UI) thread.
        let _ = SetWindowPos(
            desktop.worker_w,
            Some(HWND_BOTTOM),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        );
        // NOTE: never SPI_SETDESKWALLPAPER here; on 24H2 it destroys the child WorkerW.
        // Verify the result actually took (parent + layered style stuck).
        let parent_ok = GetParent(hwnd).is_ok_and(|p| p == desktop.progman);
        let ex_ok = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_LAYERED.0 != 0;
        if !parent_ok || !ex_ok {
            return fail(hwnd);
        }
    } else {
        if SetParent(hwnd, Some(desktop.worker_w)).is_err() {
            return fail(hwnd);
        }
        // Top of WorkerW's children, so a re-attached webview sits above a recreated renderer
        // surface. No SPI_SETDESKWALLPAPER here: with a NULL path it reset the user's Windows
        // wallpaper on every attach.
        if SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            pts[0].x,
            pts[0].y,
            width,
            height,
            SWP_NOACTIVATE,
        )
        .is_err()
        {
            return fail(hwnd);
        }
        if !GetParent(hwnd).is_ok_and(|p| p == desktop.worker_w) {
            return fail(hwnd);
        }
    }

    true
}

/// Moves an attached wallpaper window back over `monitor_bounds` (virtual screen coordinates)
/// when it is no longer there. A child window moves with its parent, and Explorer can move
/// `Progman` / `WorkerW` after the window was attached (while it is still starting at sign-in,
/// or when a display above or left of the primary changes the virtual screen's origin) without
/// any display change: the wallpaper then sat shifted, with the Windows wallpaper showing in
/// the strip it left. Returns whether the window was moved.
///
/// # Safety
/// `hwnd` must be a window owned by this process.
pub unsafe fn keep_over_monitor(
    hwnd: HWND,
    desktop: Option<&DesktopHandles>,
    monitor_bounds: RECT,
) -> bool {
    // With handles, drift is repaired by a full re-attach (parent, layered style and —
    // on 24H2 — the insert-below-DefView ordering, which a rect-only move cannot fix when
    // Explorer recreates WorkerW above the wallpaper): rect match alone is not "fine".
    if let Some(desktop) = desktop {
        let target_parent = if desktop.is_raised_layered_desktop {
            desktop.progman
        } else {
            desktop.worker_w
        };
        let parent_ok = GetParent(hwnd).is_ok_and(|p| p == target_parent);
        let mut current = RECT::default();
        let rect_ok = GetWindowRect(hwnd, &mut current).is_ok() && current == monitor_bounds;
        let layered_ok = !desktop.is_raised_layered_desktop
            || GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_LAYERED.0 != 0;
        let order_ok = if desktop.is_raised_layered_desktop {
            // Sibling order under Progman must be DefView -> hwnd -> WorkerW.
            let mut seen_self = false;
            let mut cur = GetWindow(desktop.shell_dll_defview, GW_HWNDNEXT).ok();
            let mut hops = 0;
            while let Some(h) = cur {
                if h.0.is_null() || hops > 64 {
                    break;
                }
                if h == hwnd {
                    seen_self = true;
                }
                if h == desktop.worker_w {
                    break;
                }
                hops += 1;
                cur = GetWindow(h, GW_HWNDNEXT).ok();
            }
            seen_self
        } else {
            true
        };
        if parent_ok && rect_ok && layered_ok && order_ok {
            return false;
        }
        return attach_hwnd_to_desktop(hwnd, desktop, monitor_bounds);
    }
    let mut current = RECT::default();
    if GetWindowRect(hwnd, &mut current).is_err() || current == monitor_bounds {
        return false;
    }
    let Ok(parent) = GetParent(hwnd) else {
        return false;
    };
    let mut pts = [
        POINT {
            x: monitor_bounds.left,
            y: monitor_bounds.top,
        },
        POINT {
            x: monitor_bounds.right,
            y: monitor_bounds.bottom,
        },
    ];
    let _ = MapWindowPoints(None, Some(parent), &mut pts);
    SetWindowPos(
        hwnd,
        None,
        pts[0].x,
        pts[0].y,
        monitor_bounds.right - monitor_bounds.left,
        monitor_bounds.bottom - monitor_bounds.top,
        SWP_NOZORDER | SWP_NOACTIVATE,
    )
    .is_ok()
}

static TASKBAR_CREATED_MSG: OnceLock<u32> = OnceLock::new();
/// Replaceable sender slot: only installed once the watcher thread has actually created its
/// window, and cleared if startup fails, so a later call can retry (the old OnceLock was
/// poisoned forever by one early failure).
static LIFECYCLE_TX: parking_lot::Mutex<Option<Sender<DesktopLifecycleEvent>>> =
    parking_lot::const_mutex(None);

unsafe extern "system" fn lifecycle_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar_msg = *TASKBAR_CREATED_MSG.get().unwrap_or(&0);
    // WM_DPICHANGED (0x02E0) covers per-monitor DPI changes that leave the work area
    // unchanged; consumers diff geometry, so reporting it is harmless when nothing changed.
    const WM_DPICHANGED: u32 = 0x02E0;
    if taskbar_msg != 0 && msg == taskbar_msg {
        if let Some(tx) = LIFECYCLE_TX.lock().clone() {
            let _ = tx.send(DesktopLifecycleEvent::ExplorerRestarted);
        }
    } else if msg == WM_DISPLAYCHANGE
        || msg == WM_DPICHANGED
        || (msg == WM_SETTINGCHANGE && wparam.0 == SPI_SETWORKAREA.0 as usize)
    {
        crate::display_identity::invalidate_display_identities();
        if let Some(tx) = LIFECYCLE_TX.lock().clone() {
            let _ = tx.send(DesktopLifecycleEvent::DisplayTopologyChanged(
                enumerate_monitors_win32(),
            ));
        }
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Spawns a dedicated Win32 message listener that catches `TaskbarCreated` (explorer.exe crash/restart)
/// and `WM_DISPLAYCHANGE` / `SPI_SETWORKAREA` (monitor hotplug, resolution, or DPI scaling changes).
///
/// The sender is installed only once the watcher thread has created its window (handshake),
/// so a spawn/window failure is returned as an error and a later call can retry.
pub fn spawn_desktop_lifecycle_watcher(tx: Sender<DesktopLifecycleEvent>) -> std::io::Result<()> {
    if LIFECYCLE_TX.lock().is_some() {
        return Ok(());
    }
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<std::io::Result<()>>();
    std::thread::Builder::new()
        .name("truongpaper-lifecycle".into())
        .spawn(move || unsafe {
            let fail = |msg: &str| {
                let _ = ready_tx.send(Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    msg.to_string(),
                )));
            };
            let msg_id = RegisterWindowMessageW(w!("TaskbarCreated"));
            if TASKBAR_CREATED_MSG.set(msg_id).is_err()
                && TASKBAR_CREATED_MSG.get() != Some(&msg_id)
            {
                fail("TaskbarCreated message registration was already taken by another id");
                return;
            }

            let hinstance = GetModuleHandleW(PCWSTR::null()).unwrap_or_default();
            let class_name = w!("TruongPaperLifecycleWatcher");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(lifecycle_wndproc),
                hInstance: hinstance.into(),
                lpszClassName: class_name,
                ..Default::default()
            };
            let atom = RegisterClassExW(&wc);
            if atom == 0 {
                use windows::Win32::Foundation::GetLastError;
                // ERROR_CLASS_ALREADY_EXISTS (1410): a previous watcher in this process.
                if GetLastError().0 != 1410 {
                    fail("RegisterClassExW failed for the lifecycle watcher window");
                    return;
                }
            }

            // Must be a top-level WS_POPUP window (NOT HWND_MESSAGE) to receive TaskbarCreated and WM_DISPLAYCHANGE broadcasts
            match CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class_name,
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance.into()),
                None,
            ) {
                Ok(_hwnd) => {
                    let _ = ready_tx.send(Ok(()));
                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                        let _ = TranslateMessage(&msg);
                        let _ = DispatchMessageW(&msg);
                    }
                }
                Err(err) => {
                    let _ = ready_tx.send(Err(err));
                }
            }
        })?;
    match ready_rx.recv_timeout(std::time::Duration::from_secs(5)) {
        Ok(Ok(())) => {
            let mut slot = LIFECYCLE_TX.lock();
            if slot.is_none() {
                *slot = Some(tx);
            }
            Ok(())
        }
        Ok(Err(err)) => Err(err),
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "lifecycle watcher did not start in time",
        )),
    }
}

/// Names of the GPUs that have displays connected (DXGI adapters with outputs), the one with
/// the most displays first; ties keep DXGI's order, which lists the primary display's GPU
/// first. Drawing on another GPU costs a copy across the PCIe bus every frame.
pub fn display_gpu_names() -> Vec<String> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    // SAFETY: plain DXGI enumeration; every interface is released when dropped.
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return Vec::new();
        };
        let mut found: Vec<(String, u32)> = Vec::new();
        let mut i = 0;
        while let Ok(adapter) = factory.EnumAdapters1(i) {
            i += 1;
            let mut outputs = 0;
            while adapter.EnumOutputs(outputs).is_ok() {
                outputs += 1;
            }
            if outputs == 0 {
                continue;
            }
            let Ok(desc) = adapter.GetDesc1() else {
                continue;
            };
            let len = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            let name = String::from_utf16_lossy(&desc.Description[..len])
                .trim()
                .to_string();
            if !name.is_empty() && !found.iter().any(|(n, _)| n.eq_ignore_ascii_case(&name)) {
                found.push((name, outputs));
            }
        }
        // Stable: equal counts keep DXGI's order.
        found.sort_by(|a, b| b.1.cmp(&a.1));
        found.into_iter().map(|(name, _)| name).collect()
    }
}
