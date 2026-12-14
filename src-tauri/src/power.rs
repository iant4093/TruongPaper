//! OS Sleep, Display Off, and Session Lock observer (`system-power` event).
//!
//! Besides emitting `system-power`, every event updates process-wide flags that the Smart Pause
//! loop (`smart_pause.rs`) reads as `SystemPowerState::display_asleep`.

use crate::models::EVENT_SYSTEM_POWER;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use tauri::{AppHandle, Emitter};

static APP: OnceLock<AppHandle> = OnceLock::new();

static SYSTEM_ASLEEP: AtomicBool = AtomicBool::new(false);
static DISPLAY_ASLEEP: AtomicBool = AtomicBool::new(false);
static SESSION_LOCKED: AtomicBool = AtomicBool::new(false);
/// Console session disconnected (user switch / fast user switching on Windows): the desktop
/// is hidden, but the session is not locked — unlocking must not clear this, only the
/// matching reconnect does.
static CONSOLE_DISCONNECTED: AtomicBool = AtomicBool::new(false);
/// Session taken over by a Remote Desktop client: likewise hidden, cleared only by the
/// matching remote disconnect.
static REMOTE_DISCONNECTED: AtomicBool = AtomicBool::new(false);
static WAKE_GENERATION: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct PowerEvent {
    pub kind: &'static str,   // "pause" | "resume"
    pub reason: &'static str, // "sleep" | "display" | "lock" | "console_disconnect" | "remote_disconnect"
}

/// Flag affected by a `reason`, or `None` for unknown reasons.
fn flag_for(reason: &str) -> Option<&'static AtomicBool> {
    match reason {
        "sleep" => Some(&SYSTEM_ASLEEP),
        "display" => Some(&DISPLAY_ASLEEP),
        "lock" => Some(&SESSION_LOCKED),
        "console_disconnect" => Some(&CONSOLE_DISCONNECTED),
        "remote_disconnect" => Some(&REMOTE_DISCONNECTED),
        _ => None,
    }
}

fn record(kind: &str, reason: &str) {
    if let Some(flag) = flag_for(reason) {
        let was_suspended = rendering_suspended();
        flag.store(kind == "pause", Ordering::Relaxed);
        if kind == "resume" && was_suspended && !rendering_suspended() {
            WAKE_GENERATION.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Bumped every time the desktop becomes visible again (wake from sleep, display wake or
/// unlock, once no other suspend reason remains). The rotation scheduler polls it in-process to
/// implement "Rotate on Display Wake / Unlock".
pub fn wake_generation() -> u64 {
    WAKE_GENERATION.load(Ordering::Relaxed)
}

/// `true` while the system is asleep, the display is off, or the session is locked: nothing on
/// the desktop is visible, so every monitor reports `paused_display_sleep`.
pub fn rendering_suspended() -> bool {
    SYSTEM_ASLEEP.load(Ordering::Relaxed)
        || DISPLAY_ASLEEP.load(Ordering::Relaxed)
        || SESSION_LOCKED.load(Ordering::Relaxed)
        || CONSOLE_DISCONNECTED.load(Ordering::Relaxed)
        || REMOTE_DISCONNECTED.load(Ordering::Relaxed)
}

fn emit(kind: &'static str, reason: &'static str) {
    record(kind, reason);
    if let Some(app) = APP.get() {
        let _ = app.emit(EVENT_SYSTEM_POWER, PowerEvent { kind, reason });
    }
}

pub fn start(app: &AppHandle) {
    if APP.set(app.clone()).is_ok() {
        // Seed the flags from the current OS state first: events only fire on *changes*, so
        // starting while the display is asleep, the session is locked or remote would
        // otherwise leave the flags at their defaults until the next transition. Silent: no
        // `system-power` event and no wake.
        platform::seed_initial_state();
        platform::start();
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{emit, CONSOLE_DISCONNECTED, DISPLAY_ASLEEP, SESSION_LOCKED};
    use std::ffi::{c_char, c_void};
    use std::sync::atomic::Ordering;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGSessionCopyCurrentDictionary() -> *mut c_void;
        fn CGDisplayIsAsleep(display: u32) -> u8;
        fn CGMainDisplayID() -> u32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            cstr: *const c_char,
            encoding: u32,
        ) -> *mut c_void;
        fn CFBooleanGetValue(value: *const c_void) -> u8;
        fn CFRelease(value: *const c_void);
    }

    /// Seeds the locked/display/console flags from the current session state
    /// (see [`super::start`]). All states are computed first, then stored
    /// pause-first, so a reseed never transiently clears every flag (a poll
    /// seeing the all-clear would unpause mid-reseed): `true` stores land
    /// before any `false` store that could complete the all-clear.
    pub fn seed_initial_state() {
        // SAFETY: plain CoreGraphics/CoreFoundation queries. The dictionary and key are owned
        // (+1, Copy/create rules) and released here; the value is borrowed (Get rule).
        unsafe {
            let display_asleep = CGDisplayIsAsleep(CGMainDisplayID()) != 0;
            // Absent key/dictionary reads as *not locked* / *on console* and
            // is stored as such: leaving a stale `true` in place when the
            // value vanishes (or cannot be read) would keep rendering
            // suspended after an unlock/switch-back that removed the key.
            // Write the actual current value in both directions: a
            // post-registration reseed must also clear a stale true, not
            // only set.
            let mut locked = false;
            let mut on_console = true;
            let dict = CGSessionCopyCurrentDictionary();
            if !dict.is_null() {
                for (key_bytes, target) in [
                    (b"CGSSessionScreenIsLocked\0".as_slice(), &mut locked),
                    // kCGSSessionOnConsoleKey: this session is the one on the
                    // physical console (fast-user-switching leaves it unset
                    // while another session owns the console).
                    (b"kCGSSessionOnConsoleKey\0".as_slice(), &mut on_console),
                ] {
                    // kCFStringEncodingUTF8
                    let key = CFStringCreateWithCString(
                        std::ptr::null(),
                        key_bytes.as_ptr() as *const c_char,
                        0x0800_0100,
                    );
                    if !key.is_null() {
                        let value = CFDictionaryGetValue(dict, key);
                        if !value.is_null() {
                            *target = CFBooleanGetValue(value) != 0;
                        }
                        CFRelease(key);
                    }
                }
                CFRelease(dict);
            }
            let console_disconnected = !on_console;
            // Pause-first application (see the doc comment above).
            if display_asleep {
                DISPLAY_ASLEEP.store(true, Ordering::Relaxed);
            }
            if locked {
                SESSION_LOCKED.store(true, Ordering::Relaxed);
            }
            if console_disconnected {
                CONSOLE_DISCONNECTED.store(true, Ordering::Relaxed);
            }
            if !display_asleep {
                DISPLAY_ASLEEP.store(false, Ordering::Relaxed);
            }
            if !locked {
                SESSION_LOCKED.store(false, Ordering::Relaxed);
            }
            if !console_disconnected {
                CONSOLE_DISCONNECTED.store(false, Ordering::Relaxed);
            }
        }
    }
    use block2::RcBlock;
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use objc2_foundation::NSString;

    /// # Safety
    /// `center` must be a valid `NSNotificationCenter` (or subclass) instance.
    unsafe fn observe(
        center: *mut AnyObject,
        name: &str,
        kind: &'static str,
        reason: &'static str,
    ) {
        let name = NSString::from_str(name);
        let block = RcBlock::new(move |_note: *mut AnyObject| emit(kind, reason));
        let queue: *mut AnyObject = msg_send![class!(NSOperationQueue), mainQueue];
        let nil: *mut AnyObject = std::ptr::null_mut();
        let token: *mut AnyObject = msg_send![
            center,
            addObserverForName: &*name,
            object: nil,
            queue: queue,
            usingBlock: &*block
        ];
        // Observers live for the rest of the process.
        let _: *mut AnyObject = msg_send![token, retain];
    }

    // Objective-C runtime class creation for the deliver-immediately lock
    // observer below: a selector-based observer needs a real class
    // implementing the selectors, and no existing NSObject method maps to
    // lock/unlock.
    #[link(name = "objc", kind = "dylib")]
    extern "C" {
        fn objc_getClass(name: *const std::ffi::c_char) -> *mut std::ffi::c_void;
        fn objc_allocateClassPair(
            superclass: *mut std::ffi::c_void,
            name: *const std::ffi::c_char,
            extra_bytes: usize,
        ) -> *mut std::ffi::c_void;
        fn class_addMethod(
            cls: *mut std::ffi::c_void,
            name: objc2::runtime::Sel,
            imp: *mut std::ffi::c_void,
            types: *const std::ffi::c_char,
        ) -> u8;
        fn objc_registerClassPair(cls: *mut std::ffi::c_void);
        fn class_createInstance(cls: *mut std::ffi::c_void, extra_bytes: usize) -> *mut AnyObject;
    }

    unsafe extern "C" fn screen_is_locked(
        _this: *mut AnyObject,
        _cmd: objc2::runtime::Sel,
        _note: *mut AnyObject,
    ) {
        emit("pause", "lock");
    }

    unsafe extern "C" fn screen_is_unlocked(
        _this: *mut AnyObject,
        _cmd: objc2::runtime::Sel,
        _note: *mut AnyObject,
    ) {
        emit("resume", "lock");
    }

    /// Process-lifetime lock-observer instance (created once from
    /// [`super::platform::start`]'s single call path; the distributed
    /// center does not retain its selector observers, so the instance is
    /// deliberately leaked like the block-observer tokens above).
    ///
    /// # Safety
    /// Plain libobjc class allocation/registration calls; the methods are
    /// plain C functions taking (self, _cmd, note) as `v@:@` declares.
    unsafe fn lock_observer_instance() -> Option<*mut AnyObject> {
        use std::ffi::c_char;
        let superclass = objc_getClass(b"NSObject\0".as_ptr() as *const c_char);
        if superclass.is_null() {
            return None;
        }
        let cls = objc_allocateClassPair(
            superclass,
            b"TruongPaperLockObserver\0".as_ptr() as *const c_char,
            0,
        );
        if cls.is_null() {
            return None;
        }
        // `v@:@`: void return, self, _cmd, the notification argument.
        let types = b"v@:@\0".as_ptr() as *const c_char;
        let locked_imp = screen_is_locked as *const () as usize as *mut std::ffi::c_void;
        let unlocked_imp = screen_is_unlocked as *const () as usize as *mut std::ffi::c_void;
        if class_addMethod(cls, objc2::sel!(screenIsLocked:), locked_imp, types) == 0
            || class_addMethod(cls, objc2::sel!(screenIsUnlocked:), unlocked_imp, types) == 0
        {
            return None;
        }
        objc_registerClassPair(cls);
        let instance = class_createInstance(cls, 0);
        if instance.is_null() {
            return None;
        }
        let _: *mut AnyObject = msg_send![instance, retain];
        Some(instance)
    }

    /// Registers the distributed lock/unlock observers with
    /// `NSNotificationSuspensionBehaviorDeliverImmediately` (value 4, per
    /// the SDK's `NSDistributedNotificationCenter.h`, which also declares
    /// `addObserver:selector:name:object:suspensionBehavior:`).
    ///
    /// The plain block observers used elsewhere default to suspension
    /// behavior `Coalesce` on the distributed center (the cover-method
    /// default the same header documents), and AppKit automatically
    /// suspends distributed delivery while the app is inactive — the
    /// common state for a wallpaper host — so a lock landing while
    /// inactive could be coalesced away and the locked state missed
    /// until the next transition. There is no local NSWorkspace lock
    /// notification to back these up with (the workspace center carries
    /// sleep/display/session notifications only), so
    /// deliver-immediately — documented as delivered irrespective of
    /// suspension — is the backup. Returns `false` when the observer
    /// class/instance cannot be created, leaving the caller to fall back
    /// to the block observers.
    ///
    /// # Safety
    /// `center` must be a valid `NSDistributedNotificationCenter`.
    unsafe fn observe_lock_unlock_deliver_immediately(center: *mut AnyObject) -> bool {
        let Some(observer) = lock_observer_instance() else {
            return false;
        };
        let nil: *mut AnyObject = std::ptr::null_mut();
        // NSNotificationSuspensionBehaviorDeliverImmediately (NSUInteger).
        const DELIVER_IMMEDIATELY: usize = 4;
        for (name, selector) in [
            ("com.apple.screenIsLocked", objc2::sel!(screenIsLocked:)),
            ("com.apple.screenIsUnlocked", objc2::sel!(screenIsUnlocked:)),
        ] {
            let name = NSString::from_str(name);
            let () = msg_send![
                center,
                addObserver: observer,
                selector: selector,
                name: &*name,
                object: nil,
                suspensionBehavior: DELIVER_IMMEDIATELY
            ];
        }
        true
    }

    pub fn start() {
        // SAFETY: plain AppKit/Foundation class messages with correctly typed arguments; the
        // notification centers copy the blocks.
        unsafe {
            let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
            let center: *mut AnyObject = msg_send![workspace, notificationCenter];
            observe(center, "NSWorkspaceWillSleepNotification", "pause", "sleep");
            observe(center, "NSWorkspaceDidWakeNotification", "resume", "sleep");
            observe(
                center,
                "NSWorkspaceScreensDidSleepNotification",
                "pause",
                "display",
            );
            observe(
                center,
                "NSWorkspaceScreensDidWakeNotification",
                "resume",
                "display",
            );

            let distributed: *mut AnyObject =
                msg_send![class!(NSDistributedNotificationCenter), defaultCenter];
            // Lock/unlock: deliver-immediately selector observers (see
            // `observe_lock_unlock_deliver_immediately`) — the plain block
            // observers coalesce-suspend while this app is inactive and
            // lock state would be missed. Block observers remain only as
            // the fallback when the observer class cannot be created.
            if !observe_lock_unlock_deliver_immediately(distributed) {
                observe(distributed, "com.apple.screenIsLocked", "pause", "lock");
                observe(distributed, "com.apple.screenIsUnlocked", "resume", "lock");
            }
            // Fast-user-switching session-switch notifications. The documented
            // postings are `NSWorkspaceSessionDidResignActiveNotification` /
            // `NSWorkspaceSessionDidBecomeActiveNotification` on the
            // NSWorkspace notification center (AppKit's NSWorkspace.h,
            // "Session notifications"); loginwindow additionally posts
            // `com.apple.sessionDidMoveOffConsole` /
            // `com.apple.sessionDidMoveOnConsole` on the distributed center.
            // Resigning active hides this session's desktop (tracked as
            // console disconnect, so an unlock cannot clear it), becoming
            // active again returns it; both pairs map to the same reason,
            // so whichever the system posts (or both) settles the flag. The
            // seeded `CGSSessionOnConsole` state covers launches that start
            // switched away. (The previously used distributed names
            // `com.apple.sessionDidResignActive`/`…BecomeActive` are posted
            // by nothing and never fired.)
            observe(
                center,
                "NSWorkspaceSessionDidResignActiveNotification",
                "pause",
                "console_disconnect",
            );
            observe(
                center,
                "NSWorkspaceSessionDidBecomeActiveNotification",
                "resume",
                "console_disconnect",
            );
            observe(
                distributed,
                "com.apple.sessionDidMoveOffConsole",
                "pause",
                "console_disconnect",
            );
            observe(
                distributed,
                "com.apple.sessionDidMoveOnConsole",
                "resume",
                "console_disconnect",
            );
        }
        // Post-registration reseed: a display-sleep or lock transition landing
        // between the seed in `super::start` and the observer registration
        // above fires no event we could have caught, so re-read the current
        // state now that the observers are live.
        seed_initial_state();
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use super::{emit, record, CONSOLE_DISCONNECTED, SESSION_LOCKED};
    use std::ffi::c_void;
    use windows::core::{w, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Power::{
        RegisterPowerSettingNotification, RegisterSuspendResumeNotification,
        UnregisterPowerSettingNotification, UnregisterSuspendResumeNotification, HPOWERNOTIFY,
        POWERBROADCAST_SETTING,
    };
    use windows::Win32::System::RemoteDesktop::{
        ProcessIdToSessionId, WTSConnectState, WTSFreeMemory, WTSQuerySessionInformationW,
        WTSRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
    };
    use windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE;
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::WindowsAndMessaging::*;

    unsafe extern "system" fn wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_WTSSESSION_CHANGE if wparam.0 as u32 == WTS_SESSION_LOCK => emit("pause", "lock"),
            WM_WTSSESSION_CHANGE if wparam.0 as u32 == WTS_SESSION_UNLOCK => emit("resume", "lock"),
            // Switching user hides this desktop too, but it is not a lock: tracked under its
            // own reason so an unlock cannot clear it (only the reconnect does).
            WM_WTSSESSION_CHANGE if wparam.0 as u32 == WTS_CONSOLE_DISCONNECT => {
                emit("pause", "console_disconnect")
            }
            WM_WTSSESSION_CHANGE if wparam.0 as u32 == WTS_CONSOLE_CONNECT => {
                // Re-query *first*, emit from the final state — never an
                // unconditional resume up front: the Glass-session
                // fallback in `query_remote_active` may have latched the
                // remote flag while this session was switched away (our
                // session was not the console session then), the session
                // may still be locked, or a remote client may still hold
                // it. Resuming `console_disconnect` before the re-query
                // transiently cleared every flag when it was the last one
                // set (spurious `WAKE_GENERATION` bump + unsuspend of a
                // hidden desktop) until the seed re-paused. The seed
                // applies pause-first through `record` (pauses land before
                // resumes; the wake bump fires only on the resume that
                // completes an all-clear final state), and
                // `seed_all_states_announced` then emits the seeded
                // remote/console/lock snapshot from the final flags:
                // without the emits a seed-cleared remote flag stays in
                // the frontend's reason set forever ("Auto-paused" while
                // playing), and a seed-re-paused console/lock flag never
                // reaches it at all.
                seed_all_states_announced();
            }
            // A Remote Desktop client connecting hides the console desktop the same way;
            // disconnecting returns the session to the console. Own reason, as above.
            WM_WTSSESSION_CHANGE if wparam.0 as u32 == WTS_REMOTE_CONNECT => {
                emit("pause", "remote_disconnect")
            }
            WM_WTSSESSION_CHANGE if wparam.0 as u32 == WTS_REMOTE_DISCONNECT => {
                // Re-query instead of resuming unconditionally: another remote
                // client may still hold the session (still remote → stay
                // suspended), and the console may still be disconnected
                // (fast-user-switching while remote). `seed_all_states`
                // applies the fresh snapshot pause-first, so no transient
                // all-clear/wake bump occurs; the emitted events then reflect
                // the re-queried flags (remote first, as before, plus the
                // console/lock flags the silent seed may also have moved).
                seed_all_states_announced();
            }
            WM_POWERBROADCAST if wparam.0 as u32 == PBT_APMSUSPEND => emit("pause", "sleep"),
            WM_POWERBROADCAST if wparam.0 as u32 == PBT_APMRESUMEAUTOMATIC => {
                emit("resume", "sleep")
            }
            WM_POWERBROADCAST if wparam.0 as u32 == PBT_POWERSETTINGCHANGE && lparam.0 != 0 => {
                let setting = &*(lparam.0 as *const POWERBROADCAST_SETTING);
                if setting.PowerSetting == GUID_CONSOLE_DISPLAY_STATE {
                    // Data[0]: 0 = Display Off, 1 = Display On, 2 = Display Dimmed.
                    // Dimmed is still on (the display is visible, just dimmed):
                    // treating it as neither left a dimmed-then-on sequence
                    // stuck in whichever state preceded it.
                    match setting.Data[0] {
                        0 => emit("pause", "display"),
                        1 | 2 => emit("resume", "display"),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    extern "system" {
        fn WTSGetActiveConsoleSessionId() -> u32;
    }

    /// Whether this session is running over Remote Desktop right now.
    ///
    /// `SM_REMOTESESSION` is the primary signal, but it is unreliable on some
    /// configurations (it can read 0 for a genuinely remote session), so when
    /// it reads local, fall back to the Glass/console-session test: this
    /// process's session is not the session attached to the physical console
    /// (`WTSGetActiveConsoleSessionId`, `u32::MAX` when there is none), so
    /// this desktop is not the one being shown. (`WTSGetActiveConsoleSessionId`
    /// is declared directly like the input-desktop calls below; the vendored
    /// `windows` feature set does not surface it.)
    fn query_remote_active() -> bool {
        // SAFETY: read-only system metric / session-id queries.
        unsafe {
            if GetSystemMetrics(SM_REMOTESESSION) != 0 {
                return true;
            }
            let mut session_id: u32 = 0;
            if ProcessIdToSessionId(GetCurrentProcessId(), &mut session_id).is_ok() {
                let console_session = WTSGetActiveConsoleSessionId();
                if console_session != u32::MAX && session_id != console_session {
                    return true;
                }
            }
            false
        }
    }

    /// Computes every session flag from current OS queries, then applies the
    /// snapshot pause-first through `record`: pauses land before resumes, so
    /// a reseed never transiently clears every flag (which would un-suspend
    /// rendering and bump the wake generation mid-reseed) — the wake bump
    /// fires only when the final applied state is fully clear, and only on
    /// the resume that completes it. Returns the remote flag, for callers
    /// emitting the matching `system-power` event. Re-seeded on every
    /// registration retry and on remote-disconnect/connect events below, so
    /// transitions inside a retry window (or a still-remote session after a
    /// disconnect) are picked up instead of waiting for the next event.
    fn seed_all_states() -> bool {
        let remote = query_remote_active();
        let console_disconnected = query_console_disconnected(remote);
        let locked = query_locked_state();
        if remote {
            record("pause", "remote_disconnect");
        }
        if console_disconnected == Some(true) {
            record("pause", "console_disconnect");
        }
        if locked == Some(true) {
            record("pause", "lock");
        }
        if !remote {
            record("resume", "remote_disconnect");
        }
        if console_disconnected == Some(false) {
            record("resume", "console_disconnect");
        }
        if locked == Some(false) {
            record("resume", "lock");
        }
        remote
    }

    /// [`seed_all_states`] plus a `system-power` emit of the seeded
    /// remote/console/lock snapshot, for the session-change events that
    /// re-seed: the seed applies through `record` only, so any flag it cleared
    /// (a fallback-latched remote flag on console connect, a lock released
    /// while switched away) would never reach the frontend's reason set, and
    /// any flag it re-paused would leave the frontend showing the pre-seed
    /// reasons indefinitely. Emitting the current snapshot is idempotent on
    /// both sides (frontend reasons are a set, `record` re-storing the same
    /// value cannot bump the wake generation twice), and corrects silent
    /// latches from the registration-retry seeds as a side effect. Startup /
    /// retry seeds keep using the silent [`seed_all_states`].
    fn seed_all_states_announced() {
        let remote = seed_all_states();
        // Emit pauses before resumes, mirroring `seed_all_states`' own
        // pause-first application: a resume emitted ahead of a pause for
        // another reason would transiently empty the frontend's reason
        // set (briefly unsuspending a hidden desktop) before the pause
        // landed. Relative order within each kind stays
        // remote/console/lock.
        let snapshot: [(&'static str, &'static str); 3] = [
            (if remote { "pause" } else { "resume" }, "remote_disconnect"),
            (
                if CONSOLE_DISCONNECTED.load(std::sync::atomic::Ordering::Relaxed) {
                    "pause"
                } else {
                    "resume"
                },
                "console_disconnect",
            ),
            (
                if SESSION_LOCKED.load(std::sync::atomic::Ordering::Relaxed) {
                    "pause"
                } else {
                    "resume"
                },
                "lock",
            ),
        ];
        for wanted in ["pause", "resume"] {
            for (kind, reason) in snapshot {
                if kind == wanted {
                    emit(kind, reason);
                }
            }
        }
    }

    /// Queries the console-disconnect flag from this session's WTS connect
    /// state (best available at startup: fast-user-switching may already have
    /// disconnected the console before we launch, and no event fires for a
    /// state that predates us). `None` leaves the flag untouched (query
    /// failed, or the WTSActive-over-remote case below).
    ///
    /// Residual: a locked session still reports `WTSActive` here — the *locked* state is
    /// queried separately by [`query_locked_state`].
    fn query_console_disconnected(remote: bool) -> Option<bool> {
        // SAFETY: plain WTS queries; the returned buffer is freed with `WTSFreeMemory`.
        unsafe {
            let mut session_id: u32 = 0;
            if ProcessIdToSessionId(GetCurrentProcessId(), &mut session_id).is_err() {
                return None;
            }
            let mut buffer = PWSTR::null();
            let mut bytes: u32 = 0;
            if WTSQuerySessionInformationW(
                None,
                session_id,
                WTSConnectState,
                &mut buffer,
                &mut bytes,
            )
            .is_err()
            {
                return None;
            }
            // The buffer holds one `WTS_CONNECTSTATE_CLASS` (i32); 4 = WTSDisconnected.
            let result = if bytes >= 4 && !buffer.is_null() {
                let state = *(buffer.0 as *const i32);
                if state == 4 {
                    Some(true)
                } else if state == 0 && remote {
                    // WTSActive (0) over a Remote Desktop session describes the
                    // *remote* session being active, not the console session
                    // being connected: the console may still be disconnected
                    // (fast-user-switching / remote takeover). Seeding a
                    // resume here would clear a recorded console-disconnect
                    // flag, and the later remote-disconnect resume would then
                    // un-suspend rendering on a desktop nobody is watching.
                    // Leave the console flag untouched (the remote flag,
                    // queried by `query_remote_active`, carries this state).
                    None
                } else {
                    Some(false)
                }
            } else {
                None
            };
            if !buffer.is_null() {
                WTSFreeMemory(buffer.0 as *mut c_void);
            }
            result
        }
    }

    // `OpenInputDesktop` / `GetUserObjectInformationW` / `CloseDesktop` (user32) live in
    // the windows crate behind `Win32_System_StationsAndDesktops`, which this package does
    // not enable — declared directly instead (the same reason the macOS side declares its
    // CoreGraphics queries). Feature-gated alternatives considered: `WTSQuerySession-
    // InformationW` exposes connect state but no lock flag, and `WTSGetActiveConsole-
    // SessionId` only names the session. The input desktop's name is the lock signal:
    // "Default" when unlocked, "Winlogon" when locked.
    extern "system" {
        fn OpenInputDesktop(dw_flags: u32, f_inherit: i32, dw_desired_access: u32) -> *mut c_void;
        fn GetUserObjectInformationW(
            h_obj: *mut c_void,
            n_index: i32,
            pv_info: *mut c_void,
            n_length: u32,
            lpn_length_needed: *mut u32,
        ) -> i32;
        fn CloseDesktop(h_desktop: *mut c_void) -> i32;
    }

    /// Queries the locked flag from `WTSSessionInfoEx` SessionFlags (the
    /// direct signal: `WTS_SESSIONSTATE_LOCK` = 0 locked,
    /// `WTS_SESSIONSTATE_UNLOCK` = 1 unlocked), no desktop-open needed.
    /// Returns `Some(locked)` when a flag was read; any failure leaves the
    /// caller to fall back to the input-desktop name check below.
    fn query_locked_via_session_info() -> Option<bool> {
        use windows::Win32::System::RemoteDesktop::{WTSSessionInfoEx, WTSINFOEXW};
        // SAFETY: plain WTS query; the returned buffer is freed with
        // `WTSFreeMemory`. Level must be 1 for `WTSInfoExLevel1` to be valid.
        unsafe {
            let mut session_id: u32 = 0;
            if ProcessIdToSessionId(GetCurrentProcessId(), &mut session_id).is_err() {
                return None;
            }
            let mut buffer = PWSTR::null();
            let mut bytes: u32 = 0;
            if WTSQuerySessionInformationW(
                None,
                session_id,
                WTSSessionInfoEx,
                &mut buffer,
                &mut bytes,
            )
            .is_err()
            {
                return None;
            }
            let decided =
                if bytes as usize >= std::mem::size_of::<WTSINFOEXW>() && !buffer.is_null() {
                    let info = &*(buffer.0 as *const WTSINFOEXW);
                    if info.Level == 1 {
                        // SAFETY: Level 1 read into the buffer by the query above;
                        // `WTSInfoExLevel1` is the union's only member.
                        match info.Data.WTSInfoExLevel1.SessionFlags {
                            0 => Some(true),
                            1 => Some(false),
                            _ => None,
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
            if !buffer.is_null() {
                WTSFreeMemory(buffer.0 as *mut c_void);
            }
            decided
        }
    }

    /// Queries the locked flag from this session's input desktop name. Any
    /// failure (no desktop, unexpected name) returns `None`, leaving the
    /// flag untouched: the running watcher still receives the next
    /// lock/unlock transition as a WTS event.
    fn query_locked_state() -> Option<bool> {
        if let Some(locked) = query_locked_via_session_info() {
            return Some(locked);
        }
        const UOI_NAME: i32 = 2;
        const DESKTOP_READOBJECTS: u32 = 0x0001;
        const DESKTOP_WRITEOBJECTS: u32 = 0x0080;
        const READ_CONTROL: u32 = 0x0002_0000;
        // Request WRITEOBJECTS as well as READOBJECTS: opening the secure (Winlogon)
        // desktop for a name query is refused with READ_CONTROL/READOBJECTS alone on
        // some configurations. The plainer mask stays as a fallback: an access check
        // requires every requested right, so asking for more can also be the refusal
        // cause where WRITEOBJECTS is not granted — try both before giving up.
        const MASKS: [u32; 2] = [
            DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS | READ_CONTROL,
            DESKTOP_READOBJECTS | READ_CONTROL,
        ];
        // SAFETY: plain user32 queries. The desktop handle is closed on every path; the
        // name buffer is sized from the first (null-buffer) call's needed length.
        unsafe {
            for mask in MASKS {
                let desk = OpenInputDesktop(0, 0, mask);
                if desk.is_null() {
                    continue;
                }
                let mut needed: u32 = 0;
                GetUserObjectInformationW(desk, UOI_NAME, std::ptr::null_mut(), 0, &mut needed);
                if needed == 0 {
                    CloseDesktop(desk);
                    continue;
                }
                let mut buf = vec![0u16; (needed as usize / 2) + 1];
                let ok = GetUserObjectInformationW(
                    desk,
                    UOI_NAME,
                    buf.as_mut_ptr() as *mut c_void,
                    (buf.len() * 2) as u32,
                    &mut needed,
                );
                CloseDesktop(desk);
                if ok == 0 {
                    continue;
                }
                let name = String::from_utf16_lossy(&buf)
                    .trim_end_matches('\0')
                    .trim()
                    .to_ascii_lowercase();
                if name == "winlogon" {
                    return Some(true);
                } else if name == "default" {
                    return Some(false);
                }
                return None;
            }
            tracing::debug!("power watcher: could not open the input desktop to seed lock state");
            None
        }
    }

    pub fn seed_initial_state() {
        // Residual: the display-asleep flag is *not* seeded on Windows. There is no
        // supported query for the console display's current power state (the vendored
        // `windows` 0.62 exposes no `DISPLAYCONFIG_TARGET_POWERTARGET` query, and
        // `RegisterPowerSettingNotification` only reports *changes*), so a launch
        // while the display is already off leaves `DISPLAY_ASLEEP` false until the
        // next display transition. macOS seeds it via `CGDisplayIsAsleep`.
        seed_all_states();
    }

    /// Registers the watcher window for suspend/resume broadcasts
    /// (`PBT_APMSUSPEND` / `PBT_APMRESUMEAUTOMATIC`, handled in `wndproc`):
    /// the GUID_CONSOLE_DISPLAY_STATE power-setting registration only
    /// delivers power-*setting* changes, never suspend/resume. Returns the
    /// registration handle (unregistered at teardown), or `None` on failure
    /// (logged; the independent retry loop in `start` re-attempts it until
    /// it succeeds, even when every other registration succeeded first try).
    fn register_suspend_resume(hwnd: HWND) -> Option<HPOWERNOTIFY> {
        // SAFETY: `hwnd` is the live watcher window created in `start`.
        match unsafe {
            RegisterSuspendResumeNotification(HANDLE(hwnd.0), REGISTER_NOTIFICATION_FLAGS(0))
        } {
            Ok(handle) => Some(handle),
            Err(err) => {
                tracing::warn!("suspend/resume notification registration failed ({err})");
                None
            }
        }
    }

    pub fn start() {
        std::thread::spawn(|| unsafe {
            let hinstance = GetModuleHandleW(PCWSTR::null()).unwrap_or_default();
            let class_name = w!("TruongPaperPowerWatcher");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: hinstance.into(),
                lpszClassName: class_name,
                ..Default::default()
            };
            // Indefinite retries with backoff (200 ms doubling to 8 s): this thread is
            // the only lock/display watcher, so it must never exit permanently on a
            // transient creation failure at login — a bounded retry here silently
            // disabled lock/display detection for the whole session.
            let mut hwnd_opt = None;
            let mut delay = std::time::Duration::from_millis(200);
            let mut attempt: u32 = 0;
            // Registration is inside the retry loop and checked: a failed
            // registration left every CreateWindowExW below failing on an
            // unregistered class forever, and the loop never re-registered.
            // (An already-registered class errors here too, but creation then
            // succeeds on the first attempt, so at most one extra warning.)
            let mut class_registered = false;
            while hwnd_opt.is_none() {
                attempt += 1;
                if !class_registered {
                    // RegisterClassExW returns the class atom (`u16`), not a
                    // `Result` (windows 0.62): 0 means registration failed.
                    match RegisterClassExW(&wc) {
                        0 => {
                            let err = std::io::Error::last_os_error();
                            tracing::warn!(
                                "power watcher window class registration failed \
                                 (attempt {attempt}): {err}; retrying with creation"
                            );
                        }
                        _ => class_registered = true,
                    }
                }
                match CreateWindowExW(
                    WS_EX_TOOLWINDOW,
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
                    Ok(hwnd) => {
                        hwnd_opt = Some(hwnd);
                    }
                    Err(err) => {
                        tracing::error!(
                            "power watcher window creation failed (attempt {attempt}): {err}; \
                             retrying in {delay:?}"
                        );
                        // Reseed on every failed attempt (like the registration
                        // retries below): a connect/disconnect/lock transition
                        // landing while creation keeps failing must still be
                        // picked up instead of waiting for the next registration.
                        seed_all_states();
                        std::thread::sleep(delay);
                        delay = (delay * 2).min(std::time::Duration::from_secs(8));
                    }
                }
            }
            if let Some(hwnd) = hwnd_opt {
                // Register for display-power changes first: it does not depend on Terminal
                // Services, and registering only after the (up to a minute long) session
                // retry below would miss display on/off transitions in that window. A
                // failure is logged and retried on the session-registration retry loop
                // below instead of being silently dropped for the whole session.
                let mut power_handle: Option<HPOWERNOTIFY> = None;
                let mut power_registered = match RegisterPowerSettingNotification(
                    HANDLE(hwnd.0),
                    &GUID_CONSOLE_DISPLAY_STATE,
                    REGISTER_NOTIFICATION_FLAGS(0), // DEVICE_NOTIFY_WINDOW_HANDLE == 0
                ) {
                    Ok(handle) => {
                        power_handle = Some(handle);
                        true
                    }
                    Err(err) => {
                        tracing::warn!(
                            "display-power notification registration failed ({err}); \
                             retrying with the session registration"
                        );
                        false
                    }
                };
                // Alongside the display-state registration: suspend/resume
                // broadcasts (`PBT_APMSUSPEND` / `PBT_APMRESUMEAUTOMATIC`)
                // are a separate registration — without it the sleep
                // pause/resume arms in `wndproc` never fire. Same retry
                // treatment as the display-state registration below.
                let mut suspend_handle = register_suspend_resume(hwnd);
                // At login (autostart) Terminal Services may not be ready yet and this fails
                // (RPC_S_INVALID_BINDING); without it lock/unlock is never seen. Retry until
                // it succeeds — 0.5 s, 1 s, 2 s, 4 s ... capped at 8 s, indefinitely (a
                // minute-long outage at login must not disable lock detection for the whole
                // session). Each attempt re-seeds the remote/console state so a connect
                // inside the retry window is not missed merely because no event could be
                // delivered yet, and messages are pumped while waiting so display-power
                // broadcasts registered above are not queued unhandled behind the retry.
                let mut delay = std::time::Duration::from_millis(500);
                let mut waited = std::time::Duration::ZERO;
                while let Err(err) = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) {
                    if !power_registered {
                        power_registered = match RegisterPowerSettingNotification(
                            HANDLE(hwnd.0),
                            &GUID_CONSOLE_DISPLAY_STATE,
                            REGISTER_NOTIFICATION_FLAGS(0),
                        ) {
                            Ok(handle) => {
                                power_handle = Some(handle);
                                true
                            }
                            Err(err) => {
                                tracing::warn!(
                                    "display-power notification registration still failing ({err})"
                                );
                                false
                            }
                        };
                    }
                    if suspend_handle.is_none() {
                        suspend_handle = register_suspend_resume(hwnd);
                    }
                    seed_all_states();
                    if waited >= std::time::Duration::from_secs(60)
                        && waited < std::time::Duration::from_secs(60) + delay
                    {
                        tracing::warn!(
                            "lock/unlock detection still unavailable after 60s ({err}); \
                             retrying in the background"
                        );
                    }
                    // Pump this thread's messages during the wait instead of sleeping
                    // blind: `WM_POWERBROADCAST` display events must not stall behind the
                    // retry loop.
                    let deadline = std::time::Instant::now() + delay;
                    let mut msg = MSG::default();
                    while std::time::Instant::now() < deadline {
                        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                            let _ = DispatchMessageW(&msg);
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    waited += delay;
                    delay = (delay * 2).min(std::time::Duration::from_secs(8));
                }
                // The WTS loop above already retries the power registration while it
                // waits; if it is *still* unregistered after WTS succeeded, keep
                // retrying here (pumping messages meanwhile, on the same backoff)
                // instead of one final attempt that strands display on/off detection
                // for the whole session.
                {
                    let mut delay = std::time::Duration::from_millis(500);
                    while !power_registered {
                        match RegisterPowerSettingNotification(
                            HANDLE(hwnd.0),
                            &GUID_CONSOLE_DISPLAY_STATE,
                            REGISTER_NOTIFICATION_FLAGS(0),
                        ) {
                            Ok(handle) => {
                                power_handle = Some(handle);
                                power_registered = true;
                            }
                            Err(err) => {
                                tracing::warn!(
                                    "display-power notification registration still \
                                     failing ({err}); retrying in {delay:?}"
                                );
                                // Reseed lock/remote/console like the session loop
                                // above: transitions landing during this retry
                                // window must not wait for the next registration
                                // success to be picked up.
                                seed_all_states();
                                if suspend_handle.is_none() {
                                    suspend_handle = register_suspend_resume(hwnd);
                                }
                                let deadline = std::time::Instant::now() + delay;
                                let mut msg = MSG::default();
                                while std::time::Instant::now() < deadline {
                                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                                        let _ = DispatchMessageW(&msg);
                                    }
                                    std::thread::sleep(std::time::Duration::from_millis(10));
                                }
                                delay = (delay * 2).min(std::time::Duration::from_secs(8));
                            }
                        }
                    }
                    // Independent suspend/resume retry: the loops above only
                    // re-attempt this registration incidentally while *they*
                    // wait, so when the session and display-power
                    // registrations both succeed first try a failed
                    // suspend/resume registration previously got one final
                    // attempt here and then stranded sleep pause/resume
                    // (`PBT_APMSUSPEND` / `PBT_APMRESUMEAUTOMATIC` in
                    // `wndproc`) for the whole session. Retry it on its
                    // own backoff (500 ms doubling to 8 s, pumping
                    // messages meanwhile like the loops above) until it
                    // registers; the watcher thread's lifetime bounds the
                    // loop, and teardown unregisters the handle below.
                    let mut suspend_delay = std::time::Duration::from_millis(500);
                    while suspend_handle.is_none() {
                        suspend_handle = register_suspend_resume(hwnd);
                        if suspend_handle.is_some() {
                            break;
                        }
                        tracing::warn!(
                            "suspend/resume notification registration still \
                             unavailable; retrying in {suspend_delay:?}"
                        );
                        let deadline = std::time::Instant::now() + suspend_delay;
                        let mut msg = MSG::default();
                        while std::time::Instant::now() < deadline {
                            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                                let _ = DispatchMessageW(&msg);
                            }
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        suspend_delay = (suspend_delay * 2).min(std::time::Duration::from_secs(8));
                    }
                }
                seed_all_states();
                let mut msg = MSG::default();
                // GetMessageW returns -1 on error (BOOL as_bool() reads -1 as
                // true, which would dispatch garbage forever): loop only on
                // > 0, 0 is WM_QUIT, -1 is a fatal error worth logging.
                let result = GetMessageW(&mut msg, None, 0, 0);
                let mut result = result;
                while result.0 > 0 {
                    let _ = DispatchMessageW(&msg);
                    result = GetMessageW(&mut msg, None, 0, 0);
                }
                if result.0 < 0 {
                    tracing::warn!(
                        "power watcher message loop error: {}",
                        std::io::Error::last_os_error()
                    );
                }
                // Watcher teardown (message loop ended): unregister the
                // power notifications so no registration outlives the window.
                if let Some(handle) = suspend_handle {
                    let _ = UnregisterSuspendResumeNotification(handle);
                }
                if let Some(handle) = power_handle {
                    let _ = UnregisterPowerSettingNotification(handle);
                }
            }
        });
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod platform {
    pub fn seed_initial_state() {}

    pub fn start() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_flags_track_pause_and_resume() {
        // Single test so the process-wide flags are not raced by another test.
        assert!(!rendering_suspended());
        let wake0 = wake_generation();
        record("pause", "display");
        assert!(rendering_suspended());
        record("pause", "lock");
        record("resume", "display");
        assert!(rendering_suspended());
        assert_eq!(wake_generation(), wake0, "still locked: not awake yet");
        record("resume", "lock");
        assert!(!rendering_suspended());
        assert_eq!(
            wake_generation(),
            wake0 + 1,
            "unlock makes the desktop visible"
        );
        record("resume", "lock");
        assert_eq!(
            wake_generation(),
            wake0 + 1,
            "duplicate resume is not a wake"
        );
        // Lock, console disconnect and remote disconnect are independent flags: clearing
        // one must not clear another (the old shared lock flag let an unlock "resume" a
        // session that was actually disconnected / remote).
        record("pause", "console_disconnect");
        record("pause", "lock");
        record("resume", "lock");
        assert!(rendering_suspended(), "still console-disconnected");
        record("pause", "remote_disconnect");
        record("resume", "console_disconnect");
        assert!(rendering_suspended(), "still remote-disconnected");
        record("resume", "remote_disconnect");
        assert!(!rendering_suspended());
        assert_eq!(
            wake_generation(),
            wake0 + 2,
            "the final resume makes the desktop visible again"
        );
        record("pause", "bogus");
        assert!(!rendering_suspended());
    }

    #[test]
    fn power_event_payload_shape() {
        assert_eq!(
            serde_json::to_value(PowerEvent {
                kind: "pause",
                reason: "sleep"
            })
            .unwrap(),
            serde_json::json!({"kind": "pause", "reason": "sleep"})
        );
    }
}
