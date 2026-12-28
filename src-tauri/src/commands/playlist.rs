//! `playlist_list` / `playlist_save` / `playlist_delete`.

use crate::commands::monitor::{fall_back_after_removal, lock_monitor_apply};
use crate::commands::photo::{refill_in_background, resolve_album, PhotoServiceState};
use crate::db;
use crate::models::{Playlist, WallpaperPreset, WallpaperSource};
use crate::state::AppState;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use tauri::{AppHandle, State};
use truongpaper_core::{
    list_saved_albums, now_ms, parse_album_slug, set_album_enabled, upsert_saved_album, SavedAlbum,
    SavedAlbumUpsert,
};

#[tauri::command]
pub async fn playlist_list(state: State<'_, AppState>) -> Result<Vec<Playlist>, String> {
    let conn = state.db.lock();
    db::list_playlists(&conn)
}

/// Creates (empty `playlistId`) or updates a playlist; several playlists may coexist.
#[tauri::command]
pub async fn playlist_save(
    state: State<'_, AppState>,
    playlist: Playlist,
) -> Result<Playlist, String> {
    let saved = {
        let conn = state.db.lock();
        db::save_playlist(&conn, playlist)?
    };
    crate::scheduler::invalidate_playlist_cache();
    Ok(saved)
}

/// Deletes a playlist; displays that used it fall back to the Photo API.
#[tauri::command]
pub async fn playlist_delete(
    app: AppHandle,
    state: State<'_, AppState>,
    photo: State<'_, PhotoServiceState>,
    playlist_id: String,
) -> Result<(), String> {
    let affected = {
        let mut conn = state.db.lock();
        let tx = conn.transaction().map_err(err)?;
        let affected = db::delete_playlist(&tx, &playlist_id)?;
        tx.commit().map_err(err)?;
        affected
    };
    crate::scheduler::invalidate_playlist_cache();
    for monitor_id in affected {
        let res = {
            let _apply = lock_monitor_apply(&monitor_id).await;
            // A new choice may have completed while this deletion was waiting for the lock.
            let still_playing = state.host.monitor(&monitor_id).is_some_and(|rt| {
                matches!(rt.source, WallpaperSource::Playlist { playlist_id: id } if id == playlist_id)
            });
            if !still_playing {
                continue;
            }
            fall_back_after_removal(&app, &state, &photo, &monitor_id).await
        };
        if let Err(err) = res {
            tracing::warn!("playlist_delete: cannot refresh {monitor_id}: {err}");
        }
        crate::scheduler::note_manual_rotation(Some(&monitor_id), true);
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistBundle {
    format: String,
    version: u32,
    playlists: Vec<Playlist>,
    #[serde(default)]
    presets: Vec<WallpaperPreset>,
    #[serde(default)]
    album_slugs: Vec<String>,
    #[serde(default)]
    saved_albums: Vec<SavedAlbum>,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportSummary {
    albums: usize,
    presets: usize,
    skipped_presets: usize,
}

fn err(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn album_ids(conn: &Connection) -> Result<HashSet<String>, String> {
    Ok(list_saved_albums(conn)
        .map_err(err)?
        .into_iter()
        .map(|album| album.album_slug)
        .collect())
}

/// Resolve missing metadata from older files without changing any local rows.
#[tauri::command]
pub async fn playlist_import(
    app: AppHandle,
    state: State<'_, AppState>,
    photo: State<'_, PhotoServiceState>,
    bundle: PlaylistBundle,
) -> Result<ImportSummary, String> {
    if bundle.format != "truongpaper-playlists" || bundle.version != 1 {
        return Err("Unsupported playlist file".into());
    }
    let mut resolved = album_ids(&state.db.lock())?;
    let mut albums = Vec::new();
    for slug in &bundle.album_slugs {
        if parse_album_slug(slug).as_deref() != Some(slug.as_str()) {
            return Err("Invalid album in playlist file".into());
        }
        if !resolved.insert(slug.clone()) {
            continue;
        }
        if let Some(album) = bundle.saved_albums.iter().find(|a| a.album_slug == *slug) {
            albums.push((
                SavedAlbumUpsert {
                    album_slug: slug.clone(),
                    title: album.title.clone(),
                    description: None,
                    category: None,
                    album_url: album.album_url.clone(),
                    cover_thumbnail_url: album.cover_thumbnail_url.clone(),
                    cover_blurhash: None,
                    image_count: album.image_count,
                    added_at: now_ms(),
                },
                album.is_enabled,
            ));
        } else {
            albums.push((resolve_album(&photo, slug, None).await?, true));
        }
    }
    let summary = {
        let _rotating = photo.rotation_mutex.lock().await;
        import_bundle(&mut state.db.lock(), bundle, albums)?
    };
    crate::scheduler::invalidate_playlist_cache();
    if summary.albums > 0 {
        refill_in_background(&app);
    }
    Ok(summary)
}

fn import_bundle(
    conn: &mut Connection,
    bundle: PlaylistBundle,
    albums: Vec<(SavedAlbumUpsert, bool)>,
) -> Result<ImportSummary, String> {
    let tx = conn.transaction().map_err(err)?;
    let mut summary = ImportSummary::default();
    let mut ids: HashSet<_> = db::list_playlists(&tx)?
        .into_iter()
        .map(|p| p.playlist_id)
        .collect();
    for playlist in bundle.playlists {
        // The dialog assigns fresh IDs for confirmed copies. Never upsert over a
        // concurrently saved playlist, or accept a duplicate within the file.
        if !playlist.playlist_id.is_empty() && !ids.insert(playlist.playlist_id.clone()) {
            return Err("A playlist with this ID already exists. Nothing was imported.".into());
        }
        db::save_playlist(&tx, playlist)?;
    }
    let mut known = album_ids(&tx)?;
    for (album, enabled) in albums {
        if known.insert(album.album_slug.clone()) {
            upsert_saved_album(&tx, &album).map_err(err)?;
            set_album_enabled(&tx, &album.album_slug, enabled).map_err(err)?;
            summary.albums += 1;
        }
    }
    for preset in bundle.presets {
        if preset.name.trim().is_empty() || preset.name.len() > 128 || preset.preset_id.is_empty() {
            return Err("Invalid preset in playlist file".into());
        }
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO wallpaper_presets
                (preset_id, wallpaper_id, preset_name, user_properties_json, adjustments_json, created_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6
             WHERE EXISTS (SELECT 1 FROM wallpaper_configs WHERE wallpaper_id = ?2)",
            params![preset.preset_id, preset.wallpaper_id, preset.name,
                serde_json::to_string(&preset.properties).map_err(err)?,
                serde_json::to_string(&preset.adjustments.sanitized()).map_err(err)?, now_ms()],
        ).map_err(err)?;
        summary.presets += inserted;
        summary.skipped_presets += usize::from(inserted == 0);
    }
    tx.commit().map_err(err)?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{PlaylistItem, PlaylistMode};
    use crate::state::test_db;

    fn bundle(ids: &[&str]) -> PlaylistBundle {
        PlaylistBundle {
            format: "truongpaper-playlists".into(),
            version: 1,
            playlists: ids
                .iter()
                .map(|id| Playlist {
                    playlist_id: (*id).into(),
                    name: "Imported".into(),
                    mode: PlaylistMode::PhotosOnly,
                    interval_seconds: 0,
                    items: vec![PlaylistItem::PhotoApiDraw],
                    transition: None,
                })
                .collect(),
            presets: vec![],
            album_slugs: vec![],
            saved_albums: vec![],
        }
    }

    #[test]
    fn failed_import_never_overwrites_an_existing_playlist_or_leaves_partial_rows() {
        let mut conn = test_db();
        let mut original = bundle(&["p1"]).playlists.remove(0);
        original.name = "Newer local edits".into();
        db::save_playlist(&conn, original.clone()).unwrap();
        let mut invalid = bundle(&["copy", "p2"]);
        invalid.playlists[1].name.clear();
        for bad in [invalid, bundle(&["copy", "p1"]), bundle(&["copy", "copy"])] {
            assert!(import_bundle(&mut conn, bad, vec![]).is_err());
            assert_eq!(db::list_playlists(&conn).unwrap(), [original.clone()]);
        }
    }

    #[test]
    fn imports_disabled_albums_and_usable_presets_and_reports_unavailable_ones() {
        let mut conn = test_db();
        conn.execute(
            "INSERT INTO wallpaper_configs (wallpaper_id, title, wallpaper_type, install_dir, updated_at)
             VALUES ('known', 'T', 'scene', '/x', 1)", [],
        ).unwrap();
        let mut file = bundle(&["p1"]);
        for id in ["known", "missing"] {
            file.presets.push(WallpaperPreset {
                preset_id: format!("{id}-night"),
                wallpaper_id: id.into(),
                name: "Night".into(),
                properties: serde_json::Map::from_iter([("opacity".into(), 42.into())]),
                adjustments: Default::default(),
            });
        }
        let album = SavedAlbumUpsert {
            album_slug: "peaks".into(),
            title: "Peaks".into(),
            description: None,
            category: None,
            album_url: "https://iantruongphotography.com/album/peaks".into(),
            cover_thumbnail_url: None,
            cover_blurhash: None,
            image_count: None,
            added_at: 1,
        };
        let result = import_bundle(&mut conn, file, vec![(album, false)]).unwrap();
        assert_eq!(
            (result.albums, result.presets, result.skipped_presets),
            (1, 1, 1)
        );
        assert!(!list_saved_albums(&conn).unwrap()[0].is_enabled);
        assert_eq!(
            db::get_playlist(&conn, "p1")
                .unwrap()
                .unwrap()
                .interval_seconds,
            0
        );
        db::apply_preset(&conn, "known", "known-night").unwrap();
        assert_eq!(
            db::get_wallpaper(&conn, "known")
                .unwrap()
                .unwrap()
                .user_properties()["opacity"],
            42
        );
    }
}
