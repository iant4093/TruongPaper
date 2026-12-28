//! Deterministic Photography checks for the two disposable native runners.
use std::path::Path;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};
use truongpaper_core::{
    assign_photo_to_monitor, classify_candidate, open_and_initialize_db, save_photo_filter,
    set_album_enabled, set_setting, upsert_cached_photo, upsert_saved_album, AppSettings,
    CandidateStatus, FilterMode, NewCachedPhoto, SavedAlbumUpsert,
};
use truongpaper_lib::{
    commands::photo::PhotoServiceState, desktop_host::shows_system_wallpaper, home,
    host::ActiveRuntime, models::WallpaperSource, state::persist_settings, AppState, DB_FILE_NAME,
};

fn cache(conn: &rusqlite::Connection, root: &Path, id: &str, slug: &str, color: [u8; 3]) {
    let rel_path = format!("wallpapers/photos/{id}.jpg");
    let path = root.join(&rel_path);
    image::RgbImage::from_pixel(640, 360, image::Rgb(color))
        .save(&path)
        .unwrap();
    upsert_cached_photo(
        conn,
        &NewCachedPhoto {
            id: id.into(),
            rel_path,
            album_slug: slug.into(),
            album_url: format!("https://iantruongphotography.com/album/{slug}"),
            width: 640,
            height: 360,
            bytes: path.metadata().unwrap().len(),
            featured: true,
            fallback_used: false,
            downloaded_at: 1,
        },
    )
    .unwrap();
}

pub fn prepare() {
    let root = home().data();
    std::fs::create_dir_all(root.join("wallpapers/photos")).unwrap();
    let conn = open_and_initialize_db(&root.join(DB_FILE_NAME)).unwrap();
    persist_settings(
        &conn,
        &AppSettings {
            rotation_interval_seconds: 0,
            skip_mismatched_orientation: false,
            pause_on_fullscreen: false,
            pause_on_maximized: false,
            ..Default::default()
        },
    )
    .unwrap();
    set_setting(&conn, "photo_camera_settings_refreshed", &true).unwrap();
    save_photo_filter(&conn, FilterMode::Albums, false).unwrap();
    for (slug, title) in [("ci-peaks", "CI Peaks"), ("ci-forest", "CI Forest")] {
        upsert_saved_album(
            &conn,
            &SavedAlbumUpsert {
                album_slug: slug.into(),
                title: title.into(),
                album_url: format!("https://iantruongphotography.com/album/{slug}"),
                description: None,
                category: None,
                cover_thumbnail_url: None,
                cover_blurhash: None,
                image_count: None,
                added_at: 1,
            },
        )
        .unwrap();
        set_album_enabled(&conn, slug, false).unwrap();
    }
    cache(&conn, &root, "peak-a", "ci-peaks", [20, 90, 190]);
    cache(&conn, &root, "peak-b", "ci-peaks", [210, 70, 60]);
    cache(&conn, &root, "forest", "ci-forest", [10, 170, 64]);
    // Simulate a disconnected display left pointing at a hidden photo by v2.1.307.
    assign_photo_to_monitor(&conn, "old-display", "old-photo").unwrap();
    conn.execute(
        "INSERT INTO photos_blacklist VALUES ('old-photo','ci-peaks',1)",
        [],
    )
    .unwrap();
}

pub fn check(app: &AppHandle, step: &str) {
    let photos = app.state::<PhotoServiceState>();
    let state = app.state::<AppState>();
    if step == "photo-restore" {
        let conn = photos.db.lock();
        for id in ["peak-a", "peak-b", "old-photo"] {
            assert_eq!(
                classify_candidate(&conn, id, None, None, None, &[]).unwrap(),
                CandidateStatus::UniqueAndUnseen
            );
        }
        // Simulate the next download. The app must be able to draw the previously hidden ID.
        cache(
            &conn,
            &photos.app_data_dir,
            "peak-a",
            "ci-peaks",
            [20, 90, 190],
        );
        // Only this disconnected display has the sole offline candidate assigned.
        // Next on the live display must still be able to use it.
        assign_photo_to_monitor(&conn, "offline-panel", "peak-a").unwrap();
        return;
    }
    let until = Instant::now() + Duration::from_secs(18);
    loop {
        let status = photos.status().unwrap();
        let displays = state.host.monitors_snapshot();
        let ready = displays.iter().any(|(id, rt)| {
            if !matches!(
                rt.source,
                WallpaperSource::PhotoApi | WallpaperSource::Playlist { .. }
            ) {
                return false;
            }
            let photo = status
                .current_photo_by_monitor
                .get(id)
                .and_then(Option::as_ref);
            match (&rt.active, photo) {
                (ActiveRuntime::Photo { path: Some(path) }, Some(item)) => {
                    step == "photo-presented"
                        && path == Path::new(&item.file_path)
                        && path.is_file()
                        && rt.generation == rt.presented_generation
                }
                (ActiveRuntime::Photo { path: None }, None) => {
                    step == "photo-system" && shows_system_wallpaper(Some(rt))
                }
                _ => false,
            }
        });
        if ready {
            if step == "photo-system" {
                assert!(
                    truongpaper_core::list_displayed_photo_ids(&photos.db.lock())
                        .unwrap()
                        .is_empty()
                );
                assert!(status
                    .current_photo_by_monitor
                    .values()
                    .all(Option::is_none));
                for id in ["peak-a", "peak-b"] {
                    assert!(!photos
                        .app_data_dir
                        .join(format!("wallpapers/photos/{id}.jpg"))
                        .exists());
                }
            }
            println!("Photography E2E {step} verified by native renderer state");
            return;
        }
        assert!(
            Instant::now() < until,
            "{step} timed out. Attached: {}, displays: {displays:?}",
            state.host.live_renderer_attached()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}
