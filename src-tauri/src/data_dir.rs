//! TruongPaper's folder: which old files move where (through the shared `data_home` move), and
//! the stored paths that follow them.
//!
//! `TruongPaper` in Application Support on Mac and in Local AppData on Windows holds
//! `settings.json`, `data/` (database, wallpapers, Steam downloads), `cache/` (rendered
//! previews) and `logs/errors.log`. Earlier builds used the app-id folder (Local, and before
//! that Roaming, on Windows). The database is copied and checked, with the old copy kept 30
//! days; the big folders are renamed in place. The web view's own data and the small files
//! Tauri keeps (window size, update choices) stay in the app-id folder.

use crate::data_home::{self, Home, Item};
use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};

/// The folder's name, the same on Mac and Windows.
pub const HOME_NAME: &str = "TruongPaper";

/// Where TruongPaper's files are this run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// The folder Open data folder shows.
    pub home: PathBuf,
    /// Database, wallpapers, Steam downloads; stored relative paths start here.
    pub data: PathBuf,
    /// Rebuildable files (rendered wallpaper previews).
    pub cache: PathBuf,
    /// Where `auto_update.json` is.
    pub auto_update: PathBuf,
}

/// What a start found: where files are, the old folder when this start moved them, and why a
/// move was undone.
pub struct Opened {
    pub layout: Layout,
    pub moved_from: Option<PathBuf>,
    pub legacy_roots: Vec<PathBuf>,
    pub error: Option<String>,
}

/// The automatic-update switch, in the folder's root where TruongLauncher looks for it.
const AUTO_UPDATE_FILE: &str = "auto_update.json";

/// The old files and where each goes. `old` is the app-id folder that holds the database,
/// `old_local` the one Tauri keeps local files in (the automatic-update switch).
fn items(old: &Path, old_local: &Path, db_name: &str) -> Vec<Item> {
    let mut items = vec![
        Item::copy("db", old.join(db_name), "data/truongpaper.db"),
        Item::copy(
            "autoupdate",
            old_local.join(AUTO_UPDATE_FILE),
            AUTO_UPDATE_FILE,
        ),
    ];
    for (key, name, new) in [
        ("wallpapers", "wallpapers", "data/wallpapers"),
        ("steam", "steam-downloader", "data/steam-downloader"),
        ("core", "we_core_assets", "data/we_core_assets"),
        ("scene", "scene-storage", "data/scene-storage"),
        ("lock", "lock-screen", "data/lock-screen"),
        ("webview", "wallpaper-webview", "data/wallpaper-webview"),
        ("cache", "cache", "cache"),
    ] {
        items.push(Item::rename(key, old.join(name), new));
    }
    items
}

/// Moves the first old folder (in `old_dirs` order) that has a database into `home`, once.
/// `old_local` is Tauri's local app-id folder. Runs before the database opens or any helper
/// starts.
pub fn open(
    home: &Home,
    old_dirs: &[PathBuf],
    old_local: &Path,
    db_name: &str,
) -> std::io::Result<Opened> {
    data_home::recover(home)?;
    let old = old_dirs
        .iter()
        .find(|dir| dir.join(db_name).is_file())
        .or(old_dirs.first())
        .cloned()
        .unwrap_or_else(|| home.root.clone());
    let outcome = data_home::migrate(home, &items(&old, old_local, db_name));
    data_home::prune_backups(home);
    if !outcome.current {
        // A failed rollback must be retried before opening SQLite in an empty folder.
        data_home::recover(home)?;
        return Ok(Opened {
            layout: Layout {
                home: old.clone(),
                data: old.clone(),
                cache: old.join("cache"),
                auto_update: old_local.to_path_buf(),
            },
            moved_from: None,
            legacy_roots: Vec::new(),
            error: outcome.error,
        });
    }
    let moved = !outcome.moved.is_empty();
    // The Mac's wallpaper settings may still point at a lock screen picture by its old path.
    #[cfg(unix)]
    if moved && home.data().join("lock-screen").is_dir() && !old.join("lock-screen").exists() {
        let _ =
            std::os::unix::fs::symlink(home.data().join("lock-screen"), old.join("lock-screen"));
    }
    Ok(Opened {
        layout: Layout {
            home: home.root.clone(),
            data: home.data(),
            cache: home.cache(),
            auto_update: home.root.clone(),
        },
        moved_from: moved.then_some(old),
        legacy_roots: old_dirs.to_vec(),
        error: outcome.error,
    })
}

/// A crash can occur after layout.json is committed but before opening the DB.
/// Mark the repair in the same transaction as the rewritten paths, including for
/// installs upgraded by older versions which missed verbatim Windows paths.
pub fn repair_moved_paths(
    conn: &Connection,
    roots: &[PathBuf],
    data: &Path,
) -> truongpaper_core::CoreResult<usize> {
    const KEY: &str = "library_paths_repaired_v2";
    if roots.is_empty() || truongpaper_core::get_setting::<bool>(conn, KEY)?.unwrap_or(false) {
        return Ok(0);
    }
    let tx = conn.unchecked_transaction()?;
    let mut changed = 0;
    for root in roots {
        changed += rewrite_moved_paths(&tx, root, data)?;
    }
    truongpaper_core::set_setting(&tx, KEY, &true)?;
    tx.commit()?;
    Ok(changed)
}

/// Points stored absolute paths that start with `old_dir` at `new_dir` (case-insensitive, as
/// Windows paths are). Returns the number of rows changed.
pub fn rewrite_moved_paths(
    conn: &Connection,
    old_dir: &Path,
    new_dir: &Path,
) -> rusqlite::Result<usize> {
    let old = old_dir
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_string();
    let new = new_dir
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_string();
    let mut changed = 0;
    const PREFIX: &str = r"\\?\";
    let old = old.strip_prefix(PREFIX).unwrap_or(&old);
    let new = new.strip_prefix(PREFIX).unwrap_or(&new);
    for prefix in ["", PREFIX] {
        for (table, column) in [
            ("wallpaper_configs", "install_dir"),
            ("wallpaper_configs", "preview_path"),
            // Application wallpapers the user already agreed to run.
            ("application_approvals", "exe_path"),
        ] {
            changed += conn.execute(
                &format!(
                    "UPDATE {table}
                 SET {column} = ?2 || substr({column}, length(?1) + 1)
                 WHERE lower(substr({column}, 1, length(?1))) = lower(?1)
                   AND (length({column}) = length(?1)
                        OR substr({column}, length(?1) + 1, 1) IN ('\\', '/'))"
                ),
                params![format!("{prefix}{old}"), format!("{prefix}{new}")],
            )?;
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tp-datadir-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn old_folder(root: &Path) -> PathBuf {
        let old = root.join("com.iantruong.truongpaper");
        std::fs::create_dir_all(old.join("wallpapers/workshop/1")).unwrap();
        std::fs::write(old.join("wallpapers/workshop/1/project.json"), "{}").unwrap();
        std::fs::create_dir_all(old.join("steam-downloader")).unwrap();
        std::fs::create_dir_all(old.join("cache/wallpaper-previews")).unwrap();
        std::fs::write(old.join("cache/wallpaper-previews/1.jpg"), "jpg").unwrap();
        std::fs::create_dir_all(old.join("EBWebView")).unwrap();
        std::fs::write(old.join("theme.txt"), "nord").unwrap();
        let conn = Connection::open(old.join("truongpaper.db")).unwrap();
        conn.execute_batch("CREATE TABLE t (x INTEGER); INSERT INTO t VALUES (1), (2), (3);")
            .unwrap();
        old
    }

    #[test]
    fn moves_into_the_truongpaper_folder_once() {
        let root = temp("move");
        let old = old_folder(&root);
        let home = Home::at(root.join("TruongPaper"));
        let roaming = root.join("roaming");
        std::fs::write(old.join("auto_update.json"), r#"{"enabled":true}"#).unwrap();
        let opened = open(&home, &[roaming, old.clone()], &old, "truongpaper.db").unwrap();
        assert_eq!(opened.error, None);
        assert_eq!(opened.moved_from.as_deref(), Some(old.as_path()));
        assert_eq!(opened.layout.data, home.data());
        assert!(home
            .data()
            .join("wallpapers/workshop/1/project.json")
            .is_file());
        assert!(home.data().join("steam-downloader").is_dir());
        assert!(home.cache().join("wallpaper-previews/1.jpg").is_file());
        assert!(home.root.join("auto_update.json").is_file());
        assert_eq!(opened.layout.auto_update, home.root);
        let copy = Connection::open(home.data().join("truongpaper.db")).unwrap();
        let rows: i64 = copy
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 3);
        // The web view's data and the small settings files stay.
        assert!(old.join("EBWebView").is_dir());
        assert!(old.join("theme.txt").is_file());
        assert!(!old.join("wallpapers").exists());

        // Next start: nothing moves again.
        let again = open(&home, std::slice::from_ref(&old), &old, "truongpaper.db").unwrap();
        assert_eq!(again.moved_from, None);
        assert_eq!(again.layout.data, home.data());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_failed_move_is_undone_and_the_old_folder_stays_in_use() {
        let root = temp("undo");
        let old = old_folder(&root);
        let home = Home::at(root.join("TruongPaper"));
        // Something already named like the Steam folder blocks that rename.
        std::fs::create_dir_all(home.data().join("steam-downloader")).unwrap();
        std::fs::write(home.data().join("steam-downloader/x"), "in the way").unwrap();
        let opened = open(&home, std::slice::from_ref(&old), &old, "truongpaper.db").unwrap();
        assert!(opened.error.is_some());
        assert_eq!(opened.layout.data, old);
        assert!(old.join("wallpapers/workshop/1/project.json").is_file());
        assert!(old.join("truongpaper.db").is_file());
        assert!(old.join("cache/wallpaper-previews/1.jpg").is_file());
        assert!(!home.data().join("truongpaper.db").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_fresh_install_uses_the_truongpaper_folder() {
        let root = temp("fresh");
        let home = Home::at(root.join("TruongPaper"));
        let old = root.join("com.iantruong.truongpaper");
        let opened = open(&home, std::slice::from_ref(&old), &old, "truongpaper.db").unwrap();
        assert_eq!(opened.layout.data, home.data());
        assert_eq!(opened.moved_from, None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn interrupted_move_chooses_the_restored_database_or_the_committed_one() {
        for committed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let home = Home::at(dir.path().join("TruongPaper"));
            let roaming = old_folder(dir.path());
            let local = dir.path().join("local");
            let db = "truongpaper.db";
            let original = roaming.join(db);
            let backup = dir.path().join("saved.db");
            let dest = home.data().join(db);
            std::fs::create_dir_all(home.data()).unwrap();
            std::fs::rename(&original, &backup).unwrap();
            std::fs::copy(&backup, &dest).unwrap();
            let assets = home.data().join("wallpapers");
            std::fs::rename(roaming.join("wallpapers"), &assets).unwrap();
            let journal = serde_json::json!({
                "copied": [dest], "renamed": [[roaming.join("wallpapers"),assets]],
                "backed_up": [[original,backup]]
            });
            std::fs::write(home.root.join("move-journal.json"), journal.to_string()).unwrap();
            if committed {
                std::fs::write(
                    home.root.join("layout.json"),
                    r#"{"version":1,"moved_at":1}"#,
                )
                .unwrap();
                Connection::open(&dest)
                    .unwrap()
                    .execute("INSERT INTO t VALUES(4)", [])
                    .unwrap();
            }
            let roots = [local.clone(), roaming.clone()];
            let result = open(&home, &roots, &local, db).unwrap();
            assert_eq!(result.error, None);
            assert_eq!(result.moved_from, (!committed).then_some(roaming));
            assert_eq!(result.layout.data, home.data());
            assert!(assets.join("workshop/1/project.json").is_file());
            let count: i64 = Connection::open(&dest)
                .unwrap()
                .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, if committed { 4 } else { 3 });
            assert!(!home.root.join("move-journal.json").exists());
        }
    }

    #[test]
    fn incomplete_paths_are_repaired_after_restart_including_verbatim_and_approvals() {
        let conn = crate::state::test_db();
        let old = PathBuf::from(r"C:\Profile\OLD");
        let new = Path::new(r"C:\Profile\New");
        let base = r"\\?\C:\Profile\old\wallpapers\app";
        conn.execute("INSERT INTO wallpaper_configs (wallpaper_id,title,wallpaper_type,install_dir,preview_path,updated_at) VALUES ('x','App','application',?1,?1 || '\\preview.png',1)",[base]).unwrap();
        conn.execute("INSERT INTO application_approvals (wallpaper_id,exe_path,exe_bytes,exe_modified_ms,approved_at) VALUES ('x',?1 || '\\item.exe',1,2,3)",[base]).unwrap();
        let roots = [old];
        // A failed final update leaves the original paths eligible for retry.
        conn.execute_batch("CREATE TRIGGER interrupt BEFORE UPDATE ON application_approvals BEGIN SELECT RAISE(ABORT,'retry'); END;").unwrap();
        assert!(repair_moved_paths(&conn, &roots, new).is_err());
        let item = crate::db::get_wallpaper(&conn, "x").unwrap().unwrap();
        assert_eq!(item.install_dir, base);
        conn.execute_batch("DROP TRIGGER interrupt;").unwrap();
        assert_eq!(repair_moved_paths(&conn, &roots, new).unwrap(), 3);
        let item = crate::db::get_wallpaper(&conn, "x").unwrap().unwrap();
        assert_eq!(item.install_dir, r"\\?\C:\Profile\New\wallpapers\app");
        assert_eq!(
            item.preview_path.unwrap(),
            format!(r"{}\preview.png", item.install_dir)
        );
        let exe: String = conn
            .query_row(
                "SELECT exe_path FROM application_approvals WHERE wallpaper_id='x'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exe, format!(r"{}\item.exe", item.install_dir));
        assert_eq!(repair_moved_paths(&conn, &roots, new).unwrap(), 0);
    }

    #[test]
    fn stored_paths_follow_the_move() {
        let conn = crate::state::test_db();
        let old = r"C:\Users\me\AppData\Roaming\com.iantruong.truongpaper";
        let new = r"C:\Users\me\AppData\Local\com.iantruong.truongpaper";
        for (id, dir) in [
            ("a", format!(r"{old}\wallpapers\workshop\1")),
            (
                "b",
                r"D:\SteamLibrary\steamapps\workshop\content\431960\2".to_string(),
            ),
            ("c", format!(r"{old}-other\x")),
        ] {
            // Case differs from `old` on purpose: Windows paths ignore case.
            let dir = dir.replace("Roaming", "roaming");
            conn.execute(
                "INSERT INTO wallpaper_configs
                     (wallpaper_id, title, wallpaper_type, install_dir, preview_path, updated_at)
                 VALUES (?1, 't', 'scene', ?2, ?2 || '\\preview.gif', 0)",
                params![id, dir],
            )
            .unwrap();
        }
        let n = rewrite_moved_paths(&conn, Path::new(old), Path::new(new)).unwrap();
        // install_dir and preview_path of row "a".
        assert_eq!(n, 2);
        let get = |id: &str| -> (String, String) {
            conn.query_row(
                "SELECT install_dir, preview_path FROM wallpaper_configs WHERE wallpaper_id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        assert!(get("a").0.starts_with(new), "{:?}", get("a"));
        assert!(get("a").1.ends_with(r"\preview.gif"));
        assert!(get("b").0.starts_with(r"D:\"));
        // A sibling folder that only shares the prefix is untouched.
        assert!(get("c").0.contains("-other"), "{:?}", get("c"));
    }
}
