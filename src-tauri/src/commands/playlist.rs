//! `playlist_list` / `playlist_save` / `playlist_delete`.

use crate::commands::monitor::{apply_source, lock_monitor_apply};
use crate::commands::photo::PhotoServiceState;
use crate::db;
use crate::models::{Playlist, WallpaperSource};
use crate::state::AppState;
use tauri::{AppHandle, State};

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
    // Entry gate: the delete rewrites persisted sources and then applies the Photo API
    // fallback to affected displays — neither may happen in the updater install window.
    crate::commands::updater::ensure_not_updater_shutdown()?;
    let affected = {
        let conn = state.db.lock();
        db::delete_playlist(&conn, &playlist_id)?
    };
    crate::scheduler::invalidate_playlist_cache();
    let mut first_error: Option<String> = None;
    for monitor_id in affected {
        // Per-iteration gate (the entry gate above is not enough): the updater window
        // can open while this delete works through the affected displays, and the
        // PhotoApi fallback below must not spawn a photo/runtime into it. The photo
        // spawn points are gated too; this stops the loop promptly instead.
        if let Err(err) = crate::commands::updater::ensure_not_updater_shutdown() {
            first_error.get_or_insert(err);
            break;
        }
        let res = {
            let _apply = lock_monitor_apply(&monitor_id).await;
            // In-lock updater recheck: the window can open while this delete waits on
            // the apply lock (the per-iteration gate above ran before the wait), and
            // the PhotoApi fallback below must not spawn into it. Recorded and
            // continued: the next iteration's gate then breaks the loop.
            if let Err(err) = crate::commands::updater::ensure_not_updater_shutdown() {
                first_error.get_or_insert(err);
                continue;
            }
            // Re-check under the lock: a user apply that landed after the DB rewrite (while
            // this delete waited on the lock) must not be clobbered with the Photo API.
            let current = {
                let conn = state.db.lock();
                db::monitor_sources(&conn).and_then(|mut s| {
                    Ok((
                        s.remove(&monitor_id),
                        db::get_playlist(&conn, &playlist_id)?.is_some(),
                    ))
                })
            };
            // A DB read failure must surface like any other refresh failure, not be
            // swallowed as "not the fallback" and silently skipped.
            if let Err(err) = &current {
                first_error
                    .get_or_insert_with(|| format!("could not read the display sources: {err}"));
                continue;
            }
            let still_fallback = match &current {
                Ok((cur, _playlist_exists)) => crate::scheduler::planned_source_is_current(
                    cur.as_ref(),
                    &WallpaperSource::PhotoApi,
                ),
                Err(_) => false,
            };
            // An in-flight apply of the playlist being deleted can land after
            // the DB rewrite above (it read the playlist before the delete and
            // persisted/installed `Playlist{deleted}` while this delete waited
            // on the apply lock), resurrecting a dangling source. That is not a
            // newer user choice: the playlist row is gone (a recreated playlist
            // reusing the id is the only legitimate `Playlist{deleted}` source,
            // hence the existence check), so fall back to photos for it exactly
            // as for the still-fallback case. The host runtime is checked too
            // (own and routed entries) in case the resurrecting apply installed
            // its runtime without the DB source surviving the rewrite. The
            // routed entry is the *installed* attribution
            // (`routed_entry_id`: the entry this display actually draws
            // from), not the apply-time `route_apply` decision, which
            // ignores a pinned per-display Web/Video/Application runtime —
            // a spanned secondary that gained such a pinned runtime after
            // the delete would otherwise falsely resurrect via the span
            // source's stale deleted-playlist entry and be overwritten
            // with the Photo API.
            let deleted_source = WallpaperSource::Playlist {
                playlist_id: playlist_id.clone(),
            };
            let resurrects_deleted = match &current {
                Ok((cur, playlist_exists)) if !playlist_exists => {
                    cur.as_ref() == Some(&deleted_source)
                        || state
                            .host
                            .monitor(&monitor_id)
                            .is_some_and(|rt| rt.source == deleted_source)
                        || {
                            let routed = state.host.routed_entry_id(&monitor_id);
                            routed != monitor_id
                                && state
                                    .host
                                    .monitor(&routed)
                                    .is_some_and(|rt| rt.source == deleted_source)
                        }
                }
                _ => false,
            };
            if !still_fallback && !resurrects_deleted {
                continue;
            }
            let res = apply_source(
                &app,
                &state,
                &photo,
                &monitor_id,
                &WallpaperSource::PhotoApi,
            )
            .await;
            // Only a successful refresh restarts the monitor's rotation timer/playlist
            // position; noting a failed one would hide the failure behind a reset.
            // Noted here, inside the `_apply` guard's scope: the scheduler
            // contract requires the generation bump to land before the apply
            // lock is released, or a waiting scheduled draw could recheck the
            // pre-bump generation and overwrite this refresh.
            if res.is_ok() {
                crate::scheduler::note_manual_rotation(Some(&monitor_id), true);
            }
            res
        };
        match res {
            Ok(()) => {}
            Err(err) => {
                tracing::warn!("playlist_delete: cannot refresh {monitor_id}: {err}");
                first_error
                    .get_or_insert_with(|| format!("a display could not switch to photos: {err}"));
            }
        }
    }
    match first_error {
        // The playlist row is already deleted and persisted sources already fall back to
        // photos; surface the refresh failure instead of claiming full success.
        Some(err) => Err(format!("Playlist deleted, but {err}")),
        None => Ok(()),
    }
}
