//! Studio, TruongPaper's main window: built from its `tauri.conf.json` entry on first open
//! (`create: false`), so a login start never loads its web view, and the tray's own items.

use tauri::{
    AppHandle, Emitter, Listener, Manager, WebviewWindow, WebviewWindowBuilder, WindowEvent,
};

use crate::tray::Item;

const STUDIO_LABEL: &str = "main";

/// A second launch arrives in WM_COPYDATA on Windows. That callback and the tray menu
/// must return before WebView2 can finish creating the first Studio window.
pub fn request_open(app: &AppHandle) {
    #[cfg(windows)]
    {
        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            // Repeated launches during a cold open should only build one "main" window.
            static OPENING: parking_lot::Mutex<()> = parking_lot::const_mutex(());
            if let Some(_opening) = OPENING.try_lock() {
                crate::main_window::show(&app);
            }
        });
    }
    #[cfg(not(windows))]
    crate::main_window::show(app);
}

/// Studio, built on first use. Closing it hides it: the tray keeps running.
pub fn window(app: &AppHandle) -> Option<WebviewWindow> {
    if let Some(window) = app.get_webview_window(STUDIO_LABEL) {
        return Some(window);
    }
    let config = app
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == STUDIO_LABEL)?
        .clone();
    let window = WebviewWindowBuilder::from_config(app, &config)
        .and_then(|builder| builder.build())
        .map_err(|err| tracing::warn!("studio window: {err}"))
        .ok()?;
    let studio = window.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            crate::main_window::hide_to_tray(&studio);
        }
    });
    Some(window)
}

// WebView2 can report a visible document after its top-level window was
// hidden. Tell Studio about successful native transitions as well.
pub(crate) fn set_visible(window: &WebviewWindow, visible: bool) {
    let result = if visible {
        window.show()
    } else {
        window.hide()
    };
    if result.is_ok() {
        let _ = window.emit_to(STUDIO_LABEL, "studio://visibility", visible);
    }
}

/// Opens Studio without taking focus from what the user is doing.
pub fn show_in_background(app: &AppHandle) {
    if let Some(window) = window(app) {
        set_visible(&window, true);
    }
}

const NEXT_ID: &str = "next_wallpaper";
const PAUSE_ID: &str = "pause_all";
const RESUME_ID: &str = "resume_all";

// A menu that was already open at disconnect must still do exactly what its label says.
fn pause_item(all_paused: bool) -> Item {
    if all_paused {
        Item::new(RESUME_ID, "Resume All Displays")
    } else {
        Item::new(PAUSE_ID, "Pause All Displays")
    }
}

fn all_paused(app: &AppHandle) -> bool {
    let Some(state) = app.try_state::<crate::AppState>() else {
        return false;
    };
    let monitors = crate::commands::monitor::live_monitors(app);
    if monitors.is_empty() {
        state.host.user_paused("")
    } else {
        monitors.iter().all(|m| state.host.user_paused(&m.id))
    }
}

fn tray_items(app: &AppHandle) -> Vec<Item> {
    vec![
        Item::new(NEXT_ID, "Next Wallpaper"),
        pause_item(all_paused(app)),
    ]
}

/// The tray and global hotkeys share the same pause and Next commands, even with Studio closed.
pub fn setup_tray(app: &AppHandle) -> tauri::Result<()> {
    crate::tray::setup(app, &tray_items(app), |app, id| match id {
        NEXT_ID => crate::controls::next_wallpaper(app),
        PAUSE_ID | RESUME_ID => {
            let paused = id == PAUSE_ID;
            let app = app.clone();
            tauri::async_runtime::spawn_blocking(move || {
                if let Some(state) = app.try_state::<crate::AppState>() {
                    if let Err(error) =
                        crate::commands::monitor::apply_user_pause(&app, &state, None, paused)
                    {
                        tracing::warn!("tray pause: {error}");
                    }
                }
            });
        }
        _ => {}
    })?;
    for event in [
        crate::models::EVENT_PLAYBACK_PAUSE_CHANGED,
        crate::desktop_host::EVENT_MONITORS_CHANGED,
    ] {
        let handle = app.clone();
        app.listen(event, move |_| {
            // Do not wait for a main-thread display query from a Tauri event callback.
            let app = handle.clone();
            tauri::async_runtime::spawn_blocking(move || {
                static REFRESH: parking_lot::Mutex<()> = parking_lot::const_mutex(());
                let _refresh = REFRESH.lock();
                let _ = crate::tray::set_items(&app, &tray_items(&app));
            });
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_pause_action_stays_bound_to_the_label_when_a_playing_display_disconnects() {
        let host = crate::host::WallpaperHost::new();
        host.set_user_paused(Some("A"), true);
        let open_menu = pause_item(host.user_paused("A") && host.user_paused("B"));
        assert_eq!(open_menu.label, "Pause All Displays");
        let rebuilt = pause_item(host.user_paused("A"));
        assert_eq!(rebuilt.label, "Resume All Displays");
        assert_eq!(rebuilt.id, RESUME_ID);
        host.set_user_paused(None, open_menu.id == PAUSE_ID);
        assert!(host.user_paused("A"));
        host.set_user_paused(None, rebuilt.id == PAUSE_ID);
        assert!(!host.user_paused("A"));
    }
}
