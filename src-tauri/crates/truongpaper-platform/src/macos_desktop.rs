//! macOS desktop integration: one borderless `NSWindow` per `NSScreen` at
//! `kCGDesktopWindowLevel`.
//!
//! Compiled as `crate::mac_desktop` (macOS only). All AppKit calls require a
//! [`MainThreadMarker`].
//!
//! AppKit marks a desktop-level window as occluded as soon as a large window covers it, which makes
//! `WKWebView` suspend `requestAnimationFrame` and `CAMetalLayer` throttle. [`TruongDesktopWindow`]
//! overrides `occlusionState` to always report visible; Smart Pause (`policy.rs`) decides on its
//! own using `CGWindowListCopyWindowInfo`.

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject};
use objc2::{class, define_class, msg_send, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSResponder, NSScreen, NSWindow, NSWindowCollectionBehavior,
    NSWindowOcclusionState, NSWindowStyleMask, NSWorkspace,
};
use objc2_core_graphics::{CGWindowLevelForKey, CGWindowLevelKey};
use objc2_foundation::{NSArray, NSNumber, NSRect, NSString, NSURL};

/// Reveals a still for the user to choose in Wallpaper settings. Applying it through NSWorkspace
/// would change only the current Space and could turn off "Show on all Spaces".
///
/// Returns `false` (and logs an error) when the path cannot be revealed because it is
/// not valid UTF-8. The original `()`-returning [`reveal_system_wallpaper`] is kept for
/// source compatibility with the app crate's lock-screen caller; new callers should use
/// this checked form so they can surface the failure to the user.
pub fn reveal_system_wallpaper_checked(_mtm: MainThreadMarker, path: &std::path::Path) -> bool {
    // Never lossy-convert: a non-UTF-8 path would reveal a substituted, nonexistent path.
    let Some(path_str) = path.to_str() else {
        tracing::error!(
            "cannot reveal non-UTF-8 wallpaper path {}: lock-screen still not applied",
            path.display()
        );
        return false;
    };
    let url = NSURL::fileURLWithPath(&NSString::from_str(path_str));
    NSWorkspace::sharedWorkspace().activateFileViewerSelectingURLs(&NSArray::from_slice(&[&*url]));
    true
}

/// Reveals a still for the user to choose in Wallpaper settings (see
/// [`reveal_system_wallpaper_checked`]). Kept with its original signature so the app
/// crate's existing caller compiles unchanged; a non-UTF-8 path is now logged at
/// `error!` level instead of silently abandoned. The lock-screen caller should switch
/// to the checked form and report the failure to the user.
pub fn reveal_system_wallpaper(mtm: MainThreadMarker, path: &std::path::Path) {
    let _ = reveal_system_wallpaper_checked(mtm, path);
}

define_class!(
    // SAFETY:
    // - NSWindow -> NSResponder -> NSObject is the exact inheritance chain.
    // - TruongDesktopWindow is MainThreadOnly and does not implement Drop.
    #[unsafe(super(NSWindow, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "TruongDesktopWindow"]
    pub struct TruongDesktopWindow;

    impl TruongDesktopWindow {
        /// Always report Visible so macOS never throttles WKWebView requestAnimationFrame
        /// or CAMetalLayer display sync when normal windows cover the desktop.
        #[unsafe(method(occlusionState))]
        fn __occlusion_state(&self) -> NSWindowOcclusionState {
            NSWindowOcclusionState::Visible
        }

        #[unsafe(method(canBecomeKeyWindow))]
        fn __can_become_key_window(&self) -> bool {
            false
        }

        #[unsafe(method(canBecomeMainWindow))]
        fn __can_become_main_window(&self) -> bool {
            false
        }
    }
);

/// Extracts the persistent CoreGraphics `CGDirectDisplayID` (`u32`) for an `NSScreen`.
/// `None` when the screen has no usable number (missing/not an `NSNumber`/0 = null display):
/// callers key windows by this id, so an invalid 0 must never alias real displays.
pub fn screen_display_id(screen: &NSScreen) -> Option<u32> {
    let desc = screen.deviceDescription();
    let key = NSString::from_str("NSScreenNumber");
    desc.objectForKey(&key)
        .and_then(|obj| obj.downcast::<NSNumber>().ok())
        .map(|num| num.unsignedIntValue())
        .filter(|id| *id != 0)
}

/// Creates the desktop-level wallpaper window covering `screen`.
pub fn create_desktop_window_for_screen(
    mtm: MainThreadMarker,
    screen: &NSScreen,
) -> Retained<NSWindow> {
    let frame: NSRect = screen.frame();
    let style = NSWindowStyleMask::Borderless;

    // SAFETY: `initWithContentRect:styleMask:backing:defer:` is NSWindow's designated initializer
    // and TruongDesktopWindow adds no ivars.
    let window: Retained<TruongDesktopWindow> = unsafe {
        msg_send![
            mtm.alloc::<TruongDesktopWindow>(),
            initWithContentRect: frame,
            styleMask: style,
            backing: NSBackingStoreType::Buffered,
            defer: false
        ]
    };

    let ns_window: Retained<NSWindow> = Retained::into_super(window);
    // SAFETY: we keep our own `Retained` and never rely on AppKit releasing it on close.
    unsafe {
        ns_window.setReleasedWhenClosed(false);
    }

    configure_desktop_window(&ns_window, false);
    ns_window
}

/// Desktop-level settings shared by [`create_desktop_window_for_screen`] and
/// [`attach_window_to_desktop`].
fn configure_desktop_window(ns_window: &NSWindow, webview: bool) {
    // Sit directly above root wallpaper and below Finder desktop icons
    let desktop_level = CGWindowLevelForKey(CGWindowLevelKey::DesktopWindowLevelKey) as isize;
    // Webviews sit above the desktop renderer's still image and below the Finder icons.
    ns_window.setLevel(desktop_level + isize::from(webview));

    // Persist across all Spaces, Stage Manager, and Mission Control
    ns_window.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::IgnoresCycle
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );

    ns_window.setOpaque(!webview);
    if webview {
        ns_window.setBackgroundColor(Some(&NSColor::clearColor()));
    }
    ns_window.setHasShadow(false);
    // Let Finder desktop icons receive direct clicks; forward cursor via global monitor
    ns_window.setIgnoresMouseEvents(true);
    ns_window.setRestorable(false);
    // Cmd+H / "Hide Others" must not take the wallpaper off the desktop.
    ns_window.setCanHide(false);
    ns_window.orderFrontRegardless();
}

/// Moves an existing window (e.g. a Tauri `WebviewWindow` hosting a Web / Video wallpaper) to the
/// desktop level with the same level, collection behavior, click-through and opacity settings as
/// [`create_desktop_window_for_screen`].
///
/// The `occlusionState` override of [`TruongDesktopWindow`] cannot be applied to windows created
/// by another class; Smart Pause never reads `occlusionState` either way (pitfall #2).
pub fn attach_window_to_desktop(_mtm: MainThreadMarker, ns_window: &NSWindow) {
    configure_desktop_window(ns_window, true);
}

/// Creates one desktop window per connected `NSScreen`, keyed by `CGDirectDisplayID`.
pub fn create_desktop_windows_for_all_screens(
    mtm: MainThreadMarker,
) -> Vec<(u32, Retained<NSWindow>)> {
    NSScreen::screens(mtm)
        .iter()
        .filter_map(|screen| {
            let id = screen_display_id(&screen)?;
            Some((id, create_desktop_window_for_screen(mtm, &screen)))
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacScreenEvent {
    /// Fired on NSApplicationDidChangeScreenParametersNotification (monitor hotplug, resolution, HiDPI scale)
    ScreenParametersChanged,
    /// Fired on NSWorkspaceActiveSpaceDidChangeNotification (Space swipe / Full Screen transition)
    ActiveSpaceChanged,
}

/// Registers main-queue observers for display hotplug/resolution changes and macOS Spaces transitions.
///
/// Observers live for the rest of the process (tokens are intentionally retained/leaked).
/// `on_event` runs on the main queue.
pub fn start_screen_and_space_observer(
    _mtm: MainThreadMarker,
    on_event: impl Fn(MacScreenEvent) + Send + Sync + 'static,
) {
    // Idempotent: registration happens inside the Once, so the FIRST call registers
    // exactly once and every later call is a no-op (the previous `call_once_force`
    // flag was inverted: it made the first call a no-op and re-registered on later
    // calls). The first call's handler wins for the process.
    static REGISTERED: std::sync::Once = std::sync::Once::new();
    REGISTERED.call_once(move || {
        let on_event = std::sync::Arc::new(on_event);

        // SAFETY: plain Foundation/AppKit class messages with correctly typed arguments; the
        // notification centers copy the blocks.
        unsafe {
            let queue: *mut AnyObject = msg_send![class!(NSOperationQueue), mainQueue];
            let nil: *mut AnyObject = std::ptr::null_mut();

            // 1. Display hotplug / resolution / arrangement change on NSNotificationCenter.defaultCenter
            let default_center: *mut AnyObject =
                msg_send![class!(NSNotificationCenter), defaultCenter];
            let screen_name =
                NSString::from_str("NSApplicationDidChangeScreenParametersNotification");
            let cb_screen = std::sync::Arc::clone(&on_event);
            let screen_block = RcBlock::new(move |_note: *mut AnyObject| {
                cb_screen(MacScreenEvent::ScreenParametersChanged);
            });
            let token1: *mut AnyObject = msg_send![
                default_center,
                addObserverForName: &*screen_name,
                object: nil,
                queue: queue,
                usingBlock: &*screen_block
            ];
            let _: *mut AnyObject = msg_send![token1, retain];

            // 2. Active Space change on NSWorkspace.sharedWorkspace.notificationCenter
            let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
            let ws_center: *mut AnyObject = msg_send![workspace, notificationCenter];
            let space_name = NSString::from_str("NSWorkspaceActiveSpaceDidChangeNotification");
            let cb_space = std::sync::Arc::clone(&on_event);
            let space_block = RcBlock::new(move |_note: *mut AnyObject| {
                cb_space(MacScreenEvent::ActiveSpaceChanged);
            });
            let token2: *mut AnyObject = msg_send![
                ws_center,
                addObserverForName: &*space_name,
                object: nil,
                queue: queue,
                usingBlock: &*space_block
            ];
            let _: *mut AnyObject = msg_send![token2, retain];
        }
    });
}
