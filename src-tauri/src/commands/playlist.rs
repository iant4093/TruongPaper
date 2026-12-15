//! `playlist_list` / `playlist_save` / `playlist_delete`.

use crate::commands::monitor::lock_monitor_apply;
use crate::commands::photo::PhotoServiceState;
use crate::db;
use crate::models::{Playlist, PlaylistItem, WallpaperSource};
use crate::state::AppState;
use std::collections::BTreeSet;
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
/// Whether `source` names the deleted playlist under trim-equivalence:
/// a stored source may carry a padded playlist id (`" pl-1 "`) while the
/// deleted-source construction uses the trimmed id — exact equality
/// missed those and left a dangling deleted-playlist source in place.
fn source_is_deleted_playlist(source: &WallpaperSource, deleted: &WallpaperSource) -> bool {
    match (source, deleted) {
        (
            WallpaperSource::Playlist {
                playlist_id: stored,
            },
            WallpaperSource::Playlist {
                playlist_id: target,
            },
        ) => stored.trim() == target.trim(),
        (a, b) => a == b,
    }
}

/// The persisted successor worth queueing a refresh for after a
/// span-shadowed deleted-playlist draw: the drawn entry's persisted
/// source, unless it still names the deleted playlist or is already
/// the PhotoApi fallback (nothing to re-apply in either case).
fn successor_refresh_source(
    persisted: Option<&WallpaperSource>,
    deleted: &WallpaperSource,
) -> Option<WallpaperSource> {
    persisted
        .filter(|successor| {
            !source_is_deleted_playlist(successor, deleted)
                && !crate::scheduler::planned_source_is_current(
                    Some(successor),
                    &WallpaperSource::PhotoApi,
                )
        })
        .cloned()
}

/// Reads the queued-refresh successor for `drawn` under the caller's
/// EXISTING connection (the caller holds the DB lock): this helper
/// never locks `state.db` itself, so the successor arm cannot
/// deadlock re-taking a lock its own hold already owns (the failure
/// mode the old inline re-read had to hand-drop around). A recreated
/// playlist reusing the id returns `Ok(None)` — legitimate, nothing
/// to refresh.
fn read_successor_refresh_source(
    conn: &rusqlite::Connection,
    playlist_id: &str,
    drawn: &str,
    deleted: &WallpaperSource,
) -> Result<Option<WallpaperSource>, String> {
    if db::get_playlist(conn, playlist_id)
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return Ok(None);
    }
    let sources = db::monitor_sources(conn).map_err(|e| e.to_string())?;
    Ok(successor_refresh_source(sources.get(drawn), deleted))
}

#[tauri::command]
pub async fn playlist_delete(
    app: AppHandle,
    state: State<'_, AppState>,
    photo: State<'_, PhotoServiceState>,
    playlist_id: String,
) -> Result<(), String> {
    // Canonicalize the id once (trim): the deleted-source construction,
    // the pending-apply scan, and every source comparison below key off
    // the trimmed spelling, matching how stored playlist ids read back.
    let playlist_id = playlist_id.trim().to_string();
    // Entry gate: the delete rewrites persisted sources and then applies the Photo API
    // fallback to affected displays — neither may happen in the updater install window.
    crate::commands::updater::ensure_not_updater_shutdown()?;
    // Capture the playlist's Workshop items before the row goes: the second
    // pass below visits monitors with an apply for one of those wallpapers
    // still in flight (`pending_apply_monitors_for_wallpapers`), which the
    // DB snapshot inside `delete_playlist` cannot see (a first-time apply
    // that read the playlist before the delete, is still building its
    // runtime, and has persisted/installed nothing yet).
    let pending_item_ids: Vec<String> = {
        let conn = state.db.lock();
        // Fail closed on a DB read error (log + abort BEFORE the row is
        // deleted): `ok().flatten().unwrap_or_default()` masked a failed
        // read as "no Workshop items", so the in-flight-apply pass below
        // would never visit monitors applying those wallpapers and a
        // racing apply could resurrect the deleted playlist unchecked.
        match db::get_playlist(&conn, &playlist_id) {
            Ok(Some(playlist)) => playlist
                .items
                .iter()
                .filter_map(|item| match item {
                    PlaylistItem::Workshop { wallpaper_id } => Some(wallpaper_id.clone()),
                    PlaylistItem::PhotoApiDraw => None,
                })
                .collect(),
            Ok(None) => Vec::new(),
            Err(err) => {
                tracing::warn!(
                    "playlist_delete: could not read playlist {playlist_id} \
                     before deleting it: {err}"
                );
                return Err(format!(
                    "could not read the playlist before deleting it: {err}"
                ));
            }
        }
    };
    let affected = {
        let conn = state.db.lock();
        db::delete_playlist(&conn, &playlist_id)?
    };
    crate::scheduler::invalidate_playlist_cache();
    let deleted_source = WallpaperSource::Playlist {
        playlist_id: playlist_id.clone(),
    };
    let mut first_error: Option<String> = None;
    // Repeated passes over the same per-monitor fallback below: the
    // first visits the DB snapshot `delete_playlist` returned; every
    // later pass re-derives candidates (persisted sources, host
    // runtimes, in-flight pending applies) so a concurrent first-time
    // apply that landed after the snapshot — persisting + installing
    // `Playlist{deleted}` while this delete worked through an earlier
    // list, i.e. inside the install window — is visited too instead
    // of resurrecting after `Ok`. Three passes bound the re-scan
    // while still re-checking pending/live after the first fallback
    // pass; the final persisted claim-check after the loop is the
    // backstop for anything landing during the last pass.
    // Set when the span-shadowed successor arm queued a refresh: the
    // queue is drained after the passes (below) so the delete does
    // not return Ok with the successor merely queued.
    let mut queued_successor_refresh = false;
    let mut pass_monitors: Vec<String> = affected;
    for pass in 0..3 {
        if pass >= 1 {
            let mut candidates: BTreeSet<String> = BTreeSet::new();
            // A sources-read failure must fail closed like the per-monitor
            // reads below: swallowing it here would miss a resurrected
            // deleted source, visit nothing, and return `Ok` while the
            // dangling playlist source stays persisted.
            match db::monitor_sources(&state.db.lock()) {
                Ok(sources) => {
                    for (monitor_id, source) in sources {
                        if source_is_deleted_playlist(&source, &deleted_source) {
                            candidates.insert(monitor_id);
                        }
                    }
                }
                Err(err) => {
                    first_error.get_or_insert_with(|| {
                        format!("could not read the display sources: {err}")
                    });
                }
            }
            for (monitor_id, _) in state.host.monitors_snapshot() {
                // Only the *drawn* entry counts (installed attribution):
                // a span-shadowed own entry carrying a stale deleted
                // source is not what this display shows, and visiting it
                // for a resurrect check would clobber the newer routed
                // apply it actually draws.
                let drawn = state.host.routed_entry_id(&monitor_id);
                if state
                    .host
                    .monitor(&drawn)
                    .is_some_and(|rt| source_is_deleted_playlist(&rt.source, &deleted_source))
                {
                    candidates.insert(monitor_id);
                }
            }
            candidates.extend(
                crate::commands::monitor::pending_apply_monitors_for_wallpapers(&pending_item_ids),
            );
            // First-time playlist applies register at apply start (before
            // the first-playable scan and for PhotoApiDraw items too, which
            // never register a workshop pending guard): those monitors are
            // visited here so locking them waits the apply out instead of
            // the delete returning Ok while it persists a dangling source.
            candidates.extend(
                crate::commands::monitor::pending_apply_monitors_for_playlist(&playlist_id),
            );
            // No visited-exclusion: a monitor visited in an earlier
            // pass that resurrects again (a concurrent apply landing
            // in the install window after its visit) re-derives as a
            // candidate here and MUST be revisited — filtering it out
            // as visited left exactly those resurrections persisted
            // after Ok. The fixed three-pass bound keeps the re-scan
            // finite; revisiting is idempotent (every branch rechecks
            // under the apply + DB locks).
            pass_monitors = candidates.into_iter().collect();
            if pass_monitors.is_empty() {
                break;
            }
        }
        for monitor_id in &pass_monitors {
            // Per-iteration gate (the entry gate above is not enough): the updater window
            // can open while this delete works through the affected displays, and the
            // PhotoApi fallback below must not spawn a photo/runtime into it. The photo
            // spawn points are gated too; this stops the loop promptly instead.
            if let Err(err) = crate::commands::updater::ensure_not_updater_shutdown() {
                first_error.get_or_insert(err);
                break;
            }
            let res = {
                let _apply = lock_monitor_apply(monitor_id).await;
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
                            s.remove(monitor_id),
                            db::get_playlist(&conn, &playlist_id)?.is_some(),
                        ))
                    })
                };
                // A DB read failure must surface like any other refresh failure, not be
                // swallowed as "not the fallback" and silently skipped.
                if let Err(err) = &current {
                    first_error.get_or_insert_with(|| {
                        format!("could not read the display sources: {err}")
                    });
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
                // Only the *drawn* entry's source counts toward the runtime
                // half of this check (installed attribution, as in the
                // second-pass candidate scan above): the monitor's own entry
                // can be a span-shadowed stale `Playlist{deleted}` that this
                // display does not draw — firing on it would clobber the
                // newer routed persisted apply with PhotoApi. When the own
                // entry IS the drawn entry (no span, or pinned per-display),
                // `routed_entry_id` returns it and this checks it exactly as
                // before.
                let drawn_deleted = match &current {
                    Ok((_, playlist_exists)) if !playlist_exists => {
                        let drawn = state.host.routed_entry_id(monitor_id);
                        state.host.monitor(&drawn).is_some_and(|rt| {
                            source_is_deleted_playlist(&rt.source, &deleted_source)
                        })
                    }
                    _ => false,
                };
                let resurrects_deleted = match &current {
                    Ok((cur, playlist_exists)) if !playlist_exists => {
                        let candidate = cur
                            .as_ref()
                            .is_some_and(|s| source_is_deleted_playlist(s, &deleted_source))
                            || drawn_deleted;
                        if !candidate {
                            false
                        } else {
                            // Require the persisted source to *still* be the
                            // deleted playlist, rechecked under a fresh DB
                            // lock (exactly like the disconnected branch
                            // below): the drawn-runtime disjunct alone must
                            // not fire when the persisted source is a newer
                            // non-PhotoApi choice — a backup import writes
                            // the DB only and queues a refresh, so the
                            // display still draws the deleted playlist while
                            // the newer choice already persists; resurrecting
                            // on the stale drawn runtime would apply/persist
                            // PhotoApi over that newer choice in the live
                            // branch below. A DB error here surfaces like
                            // any other refresh failure instead of silently
                            // skipping (or clobbering).
                            let conn = state.db.lock();
                            let still_deleted = db::monitor_sources(&conn)
                                .and_then(|sources| {
                                    Ok(sources.get(monitor_id).is_some_and(|s| {
                                        source_is_deleted_playlist(s, &deleted_source)
                                    }))
                                })
                                .and_then(|is_deleted| {
                                    db::get_playlist(&conn, &playlist_id)
                                        .map(|playlist| (is_deleted, playlist.is_none()))
                                });
                            // Drop the guard before the successor arm
                            // below re-reads under a fresh lock: taking
                            // `state.db.lock()` again while this hold is
                            // live deadlocks the delete.
                            drop(conn);
                            match still_deleted {
                                Ok((true, true)) => true,
                                Ok(_) if drawn_deleted => {
                                    // Span-shadowed successor: the drawn
                                    // entry still shows the deleted
                                    // playlist, but the persisted source
                                    // is a successor choice X (persisted
                                    // DB-only, e.g. by a backup import,
                                    // so it was never drawn). The strict
                                    // still-deleted recheck above reads a
                                    // persisted mismatch as "not the
                                    // fallback" and the delete skipped
                                    // this display entirely, leaving the
                                    // deleted playlist drawn forever.
                                    // Queue a re-apply of X on the drawn
                                    // (span-source) entry instead: the
                                    // refresh drain rechecks under that
                                    // entry's apply lock that X is still
                                    // persisted there before drawing it.
                                    // Successor = the DRAWN entry's
                                    // persisted source (the span source
                                    // this display actually draws), not
                                    // this monitor's own persisted row:
                                    // the queued refresh re-applies X on
                                    // the drawn entry and rechecks that
                                    // X is still persisted THERE.
                                    let drawn = state.host.routed_entry_id(monitor_id);
                                    // Fail closed: a re-read error (or a
                                    // playlist that reappeared) queues
                                    // nothing AND surfaces — the old
                                    // `unwrap_or(false)`/warn-and-None
                                    // silently skipped the display,
                                    // leaving the deleted playlist drawn
                                    // while the delete returned `Ok`.
                                    let successor: Result<Option<WallpaperSource>, String> =
                                        (|| {
                                            let conn = state.db.lock();
                                            read_successor_refresh_source(
                                                &conn,
                                                &playlist_id,
                                                &drawn,
                                                &deleted_source,
                                            )
                                        })();
                                    match successor {
                                        Ok(Some(successor)) => {
                                            crate::commands::backup::queue_pending_monitor_refresh(
                                                vec![(drawn, successor)],
                                            );
                                            queued_successor_refresh = true;
                                        }
                                        Ok(None) => {}
                                        Err(err) => {
                                            let msg = format!(
                                                "could not read the persisted successor source \
                                                 for {monitor_id}: {err}"
                                            );
                                            first_error.get_or_insert_with(|| msg.clone());
                                            tracing::warn!("playlist_delete: {msg}");
                                        }
                                    }
                                    false
                                }
                                Ok(_) => false,
                                Err(err) => {
                                    let msg = format!(
                                        "could not verify the persisted source still names \
                                         the deleted playlist: {err}"
                                    );
                                    first_error.get_or_insert_with(|| msg.clone());
                                    tracing::warn!("playlist_delete: {msg}");
                                    continue;
                                }
                            }
                        }
                    }
                    _ => false,
                };
                if !still_fallback && !resurrects_deleted {
                    continue;
                }
                // Disconnected displays need no host draw: the DB rewrite
                // above already persists the PhotoApi fallback for them,
                // and a real photo draw would only spend download budget
                // and history, create a phantom host entry, and reset the
                // rotation timer for a display that is not there (it
                // restores on reconnect). A racing apply that repersisted
                // the deleted playlist is still rewritten to PhotoApi in
                // the DB, without touching the host.
                let is_live = crate::commands::monitor::live_monitors(&app)
                    .iter()
                    .any(|m| &m.id == monitor_id);
                // Span-shadowed secondaries are DB-only too: this monitor's
                // own persisted source was rewritten to PhotoApi by the
                // delete, but what it *draws* is the span source's entry —
                // a live PhotoApi apply here would route onto that entry
                // and overwrite the spanned wallpaper. The rewrite (for the
                // resurrect case) happens in the DB branch below; the span
                // source's own visit owns the drawn entry.
                let span_shadowed = state.host.routed_entry_id(monitor_id) != *monitor_id;
                if !is_live || span_shadowed {
                    if resurrects_deleted {
                        let conn = state.db.lock();
                        // Only rewrite the persisted source when it is
                        // *still* the deleted playlist (rechecked under
                        // this lock): a newer persisted choice (e.g. a
                        // routed apply that landed after the snapshot
                        // above) must never be overwritten with PhotoApi
                        // on a disconnected display. A DB error on either
                        // read fails closed: surface it instead of
                        // treating "unknown" as "not still deleted" and
                        // returning Ok with the dangling playlist source
                        // persisted (a later restore would fail on it).
                        let still_deleted = db::monitor_sources(&conn)
                            .and_then(|sources| {
                                Ok(sources.get(monitor_id).is_some_and(|s| {
                                    source_is_deleted_playlist(s, &deleted_source)
                                }))
                            })
                            .and_then(|is_deleted| {
                                db::get_playlist(&conn, &playlist_id)
                                    .map(|playlist| (is_deleted, playlist.is_none()))
                            });
                        match still_deleted {
                            Ok((true, true)) => {
                                if let Err(err) = db::set_monitor_source(
                                    &conn,
                                    monitor_id,
                                    &WallpaperSource::PhotoApi,
                                ) {
                                    first_error.get_or_insert_with(|| {
                                        format!(
                                            "could not persist the photo fallback for a disconnected display: {err}"
                                        )
                                    });
                                }
                                Ok(())
                            }
                            Ok(_) => Ok(()),
                            Err(err) => {
                                let msg = format!(
                                    "could not verify the persisted source for a disconnected display: {err}"
                                );
                                first_error.get_or_insert_with(|| msg.clone());
                                Err(msg)
                            }
                        }
                    } else {
                        Ok(())
                    }
                } else {
                    // Final recheck + persist ATOMIC with the apply's
                    // own persist (mirroring the disconnected branch
                    // above, and closing the window the old split left):
                    // the guard closure runs under the same DB-lock hold
                    // that writes PhotoApi inside
                    // `apply_photo_fallback_checked`, so no newer
                    // persisted choice (e.g. a DB-only backup import)
                    // can slip between the check and the write and then
                    // be overwritten by the live apply. (The old form
                    // checked+ persisted here, released the lock, then
                    // applied — a choice landing in that window was
                    // persisted over sight-unseen.) A persisted source
                    // that is neither the deleted playlist nor already
                    // the PhotoApi fallback now is a newer user choice:
                    // the fallback apply returns `Ok(false)` and draws
                    // nothing instead of clobbering it.
                    let applied_res = crate::commands::monitor::apply_photo_fallback_checked(
                        &app,
                        &state,
                        &photo,
                        monitor_id,
                        |conn| {
                            let verified = db::monitor_sources(conn).and_then(|sources| {
                                let cur = sources.get(monitor_id);
                                let is_fallback = crate::scheduler::planned_source_is_current(
                                    cur,
                                    &WallpaperSource::PhotoApi,
                                );
                                let is_deleted = cur.is_some_and(|s| {
                                    source_is_deleted_playlist(s, &deleted_source)
                                });
                                db::get_playlist(conn, &playlist_id)
                                    .map(|p| (is_fallback, is_deleted, p.is_none()))
                            });
                            match verified {
                                Err(err) => Err(format!(
                                    "could not verify the persisted source before the photo fallback for {monitor_id}: {err}"
                                )),
                                Ok((is_fallback, is_deleted, playlist_gone)) => {
                                    Ok(is_fallback || (is_deleted && playlist_gone))
                                }
                            }
                        },
                    )
                    .await;
                    let mut applied = false;
                    let res = match applied_res {
                        Ok(true) => {
                            applied = true;
                            Ok(())
                        }
                        // Superseded by a newer persisted choice at the
                        // persist point: nothing was written or drawn.
                        Ok(false) => Ok(()),
                        Err(msg) => Err(msg),
                    };
                    if res.is_err() {
                        // The failed fallback must not leave the deleted
                        // playlist persisted: `show_photo`'s rollback can
                        // re-persist the previous `Playlist{deleted}`
                        // source over the delete's PhotoApi rewrite,
                        // resurrecting a dangling source (stuck: every
                        // later apply fails "not found"). Persist the
                        // safe PhotoApi fallback instead; the failure
                        // itself is still surfaced below, so a
                        // scheduler/UI retry stays possible.
                        let conn = state.db.lock();
                        // Fail closed on read errors (don't clobber an unknown
                        // newer choice), but log them distinctly instead of
                        // silently skipping the safe-fallback persist.
                        let persisted_deleted = match db::monitor_sources(&conn) {
                            Ok(sources)
                                if sources.get(monitor_id).is_some_and(|s| {
                                    source_is_deleted_playlist(s, &deleted_source)
                                }) =>
                            {
                                match db::get_playlist(&conn, &playlist_id) {
                                    Ok(p) => p.is_none(),
                                    Err(err) => {
                                        tracing::warn!(
                                            "playlist_delete: could not verify the playlist is                                              gone before persisting the photo fallback for                                              {monitor_id}: {err}"
                                        );
                                        false
                                    }
                                }
                            }
                            Ok(_) => false,
                            Err(err) => {
                                tracing::warn!(
                                    "playlist_delete: could not read monitor sources before                                      persisting the photo fallback for {monitor_id}: {err}"
                                );
                                false
                            }
                        };
                        if persisted_deleted {
                            if let Err(err) = db::set_monitor_source(
                                &conn,
                                monitor_id,
                                &WallpaperSource::PhotoApi,
                            ) {
                                tracing::warn!(
                                    "playlist_delete: could not persist the photo fallback \
                                     for {monitor_id} after a failed refresh: {err}"
                                );
                            }
                        }
                    }
                    // Only a successful refresh restarts the monitor's rotation timer/playlist
                    // position; noting a failed one would hide the failure behind a reset.
                    // Noted here, inside the `_apply` guard's scope: the scheduler
                    // contract requires the generation bump to land before the apply
                    // lock is released, or a waiting scheduled draw could recheck the
                    // pre-bump generation and overwrite this refresh.
                    if applied && res.is_ok() {
                        crate::scheduler::note_manual_rotation(Some(monitor_id), true);
                    }
                    res
                }
            };
            match res {
                Ok(()) => {}
                Err(err) => {
                    tracing::warn!("playlist_delete: cannot refresh {monitor_id}: {err}");
                    first_error.get_or_insert_with(|| {
                        format!("a display could not switch to photos: {err}")
                    });
                }
            }
        }
    }
    // Drain any successor refresh queued by the span-shadowed arm
    // BEFORE returning: queued-only left the drawn entry showing the
    // deleted playlist until some unrelated listing/import drain ran.
    // Runs here, after every per-monitor apply guard above has
    // dropped, so the drain's own apply-lock acquisition on the drawn
    // entry cannot deadlock against this delete's held locks.
    if queued_successor_refresh {
        // A failed successor drain surfaces (the entry stays queued
        // for a later drain, but this delete must not report success
        // while the drawn entry still shows the deleted playlist).
        if let Err(err) =
            crate::commands::backup::drain_pending_monitor_refresh(&app, &state, &[]).await
        {
            let msg =
                format!("the successor source queued by the delete could not be shown: {err}");
            first_error.get_or_insert_with(|| msg.clone());
            tracing::warn!("playlist_delete: {msg}");
        }
    }
    // Final claim-check (the backstop for applies landing during the
    // last pass's install window, after its candidate scan): under one
    // DB-lock hold, no persisted source may still name the deleted
    // playlist (while the playlist stays gone — a recreated playlist
    // reusing the id is legitimate). A dangling source found here is
    // REWRITTEN to the PhotoApi fallback under this same lock hold
    // (still-dangling at this point means an apply raced the passes;
    // leaving it persisted would wedge every later apply on the dead
    // playlist) — a failed rewrite surfaces as a failure instead. The
    // claim-check runs even when an earlier pass already recorded a
    // failure: skipping it left a resurrected dangling source persisted
    // (wedging every later apply on the dead playlist) behind the
    // first error.
    let mut claim_rewritten: Vec<String> = Vec::new();
    {
        let conn = state.db.lock();
        let dangling = db::monitor_sources(&conn).and_then(|sources| {
            let ids: Vec<String> = sources
                .iter()
                .filter(|(_, s)| source_is_deleted_playlist(s, &deleted_source))
                .map(|(id, _)| id.clone())
                .collect();
            db::get_playlist(&conn, &playlist_id).map(|p| (ids, p.is_none()))
        });
        match dangling {
            Ok((ids, true)) => {
                for monitor_id in &ids {
                    match db::set_monitor_source(&conn, monitor_id, &WallpaperSource::PhotoApi) {
                        Ok(()) => {
                            tracing::warn!(
                                "playlist_delete: rewrote the dangling deleted-playlist \
                                 source on {monitor_id} to the photo fallback"
                            );
                            claim_rewritten.push(monitor_id.clone());
                        }
                        Err(err) => {
                            let msg = format!(
                                "a display source still names the deleted playlist and \
                                 could not be rewritten to photos: {err}"
                            );
                            first_error.get_or_insert_with(|| msg.clone());
                            tracing::warn!("playlist_delete: {msg}");
                            break;
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(err) => {
                let msg = format!(
                    "could not verify no display source still names the deleted playlist: {err}"
                );
                first_error.get_or_insert_with(|| msg.clone());
                tracing::warn!("playlist_delete: {msg}");
            }
        }
    }
    // The claim rewrite above is DB-only: a live display whose dangling
    // source was rewritten still DRAWS the deleted playlist from its
    // host runtime. Live-fallback each rewritten monitor now (under
    // its apply lock, with the persisted-still-ours recheck inside the
    // fallback's own persist, mirroring the passes' live branch) and
    // replan its rotation on success. Disconnected and span-shadowed
    // monitors stay DB-only: the former restores on reconnect, the
    // latter draws the span source's entry, whose own visit/apply
    // owns what is drawn.
    for monitor_id in &claim_rewritten {
        let _apply = lock_monitor_apply(monitor_id).await;
        if crate::commands::updater::ensure_not_updater_shutdown().is_err() {
            first_error.get_or_insert_with(|| {
                "the updater shutdown began before a rewritten display could switch to photos"
                    .to_string()
            });
            continue;
        }
        let is_live = crate::commands::monitor::live_monitors(&app)
            .iter()
            .any(|m| &m.id == monitor_id);
        let span_shadowed = state.host.routed_entry_id(monitor_id) != *monitor_id;
        if !is_live || span_shadowed {
            continue;
        }
        let applied_res = crate::commands::monitor::apply_photo_fallback_checked(
            &app,
            &state,
            &photo,
            monitor_id,
            |conn| {
                let verified = db::monitor_sources(conn).and_then(|sources| {
                    let cur = sources.get(monitor_id);
                    let is_fallback = crate::scheduler::planned_source_is_current(
                        cur,
                        &WallpaperSource::PhotoApi,
                    );
                    let is_deleted = cur.is_some_and(|s| {
                        source_is_deleted_playlist(s, &deleted_source)
                    });
                    db::get_playlist(conn, &playlist_id)
                        .map(|p| (is_fallback, is_deleted, p.is_none()))
                });
                match verified {
                    Err(err) => Err(format!(
                        "could not verify the persisted source before the photo fallback for {monitor_id}: {err}"
                    )),
                    Ok((is_fallback, is_deleted, playlist_gone)) => {
                        Ok(is_fallback || (is_deleted && playlist_gone))
                    }
                }
            },
        )
        .await;
        match applied_res {
            Ok(true) => {
                crate::scheduler::note_manual_rotation(Some(monitor_id), true);
            }
            Ok(false) => {}
            Err(err) => {
                let msg = format!("a rewritten display could not switch to photos: {err}");
                first_error.get_or_insert_with(|| msg.clone());
                tracing::warn!("playlist_delete: {msg}");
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::PlaylistMode;

    fn deleted() -> WallpaperSource {
        WallpaperSource::Playlist {
            playlist_id: "pl-1".into(),
        }
    }

    #[test]
    fn successor_refresh_source_filters_deleted_and_photo_fallback() {
        // A real successor choice is queued for refresh on the drawn entry.
        let workshop = WallpaperSource::Workshop {
            wallpaper_id: "workshop:7".into(),
        };
        assert_eq!(
            successor_refresh_source(Some(&workshop), &deleted()),
            Some(workshop)
        );
        let other_playlist = WallpaperSource::Playlist {
            playlist_id: "pl-2".into(),
        };
        assert_eq!(
            successor_refresh_source(Some(&other_playlist), &deleted()),
            Some(other_playlist)
        );
        // Still naming the deleted playlist (trim-equivalent included):
        // nothing to refresh — the fallback passes own that display.
        assert_eq!(successor_refresh_source(Some(&deleted()), &deleted()), None);
        let padded = WallpaperSource::Playlist {
            playlist_id: " pl-1 ".into(),
        };
        assert_eq!(successor_refresh_source(Some(&padded), &deleted()), None);
        // Already the PhotoApi fallback: nothing to re-apply.
        assert_eq!(
            successor_refresh_source(Some(&WallpaperSource::PhotoApi), &deleted()),
            None
        );
        assert_eq!(successor_refresh_source(None, &deleted()), None);
    }

    #[test]
    fn successor_read_never_relocks_the_db() {
        // Deadlock leg: the successor read runs under the caller's
        // already-held DB lock (the helper takes the connection, it
        // does not lock `state.db` itself) — holding the lock here
        // and calling it would deadlock a re-locking implementation.
        let state = AppState::new(
            crate::state::test_db(),
            std::env::temp_dir(),
            reqwest::Client::new(),
        );
        {
            let conn = state.db.lock();
            db::save_playlist(
                &conn,
                Playlist {
                    playlist_id: "pl-2".into(),
                    name: "P".into(),
                    mode: PlaylistMode::Mixed,
                    interval_seconds: 900,
                    transition: None,
                    items: vec![PlaylistItem::PhotoApiDraw],
                },
            )
            .unwrap();
            db::set_monitor_source(
                &conn,
                "SRC",
                &WallpaperSource::Playlist {
                    playlist_id: "pl-2".into(),
                },
            )
            .unwrap();
            // Playlist still exists (pl-2's own id differs from the
            // deleted pl-1): reading the successor for pl-1's delete
            // on SRC under the held lock returns its persisted source.
            let successor =
                read_successor_refresh_source(&conn, "pl-1", "SRC", &deleted()).unwrap();
            assert_eq!(
                successor,
                Some(WallpaperSource::Playlist {
                    playlist_id: "pl-2".into()
                })
            );
            // A recreated playlist reusing the deleted id: no refresh.
            db::save_playlist(
                &conn,
                Playlist {
                    playlist_id: "pl-1".into(),
                    name: "P".into(),
                    mode: PlaylistMode::Mixed,
                    interval_seconds: 900,
                    transition: None,
                    items: vec![PlaylistItem::PhotoApiDraw],
                },
            )
            .unwrap();
            assert_eq!(
                read_successor_refresh_source(&conn, "pl-1", "SRC", &deleted()).unwrap(),
                None,
                "a recreated playlist reusing the id is legitimate — nothing queued"
            );
        }
    }

    #[test]
    fn deleted_playlist_match_is_trim_equivalent() {
        let padded = WallpaperSource::Playlist {
            playlist_id: "  pl-1 ".into(),
        };
        assert!(source_is_deleted_playlist(&padded, &deleted()));
        assert!(source_is_deleted_playlist(&deleted(), &padded));
        let other = WallpaperSource::Playlist {
            playlist_id: "pl-2".into(),
        };
        assert!(!source_is_deleted_playlist(&other, &deleted()));
        assert!(!source_is_deleted_playlist(
            &WallpaperSource::PhotoApi,
            &deleted()
        ));
    }
}
