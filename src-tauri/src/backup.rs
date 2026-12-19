//! Backing up and restoring everything the user made: playlists, liked
//! songs, the library list, download records, saved lyrics, listening
//! history and the page's settings. A backup is one file: a consistent
//! SQLite copy of the database (made with `VACUUM INTO`) plus a
//! `backup_meta` table. Downloaded audio is left out because it can be
//! gigabytes; on the same PC it simply stays.

use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::Serialize;

/// Marks a file as a Cadence backup.
const MAGIC: &str = "cadence-backup-1";
/// Tables copied back on restore, parents before children.
const TABLES: &[&str] = &["folders", "tracks", "liked", "playlists", "playlist_tracks", "downloads", "lyrics", "plays"];
/// Safety copies made before a restore that are kept.
const KEEP_SAFETY_COPIES: usize = 5;

/// What a backup holds, shown before restoring it.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    /// Seconds since 1970.
    pub created_at: i64,
    pub app_version: String,
    pub playlists: i64,
    pub liked: i64,
    pub library_tracks: i64,
    pub downloads: i64,
}

type Res<T> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn table_exists(conn: &Connection, schema: &str, table: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        &format!("SELECT 1 FROM {schema}.sqlite_master WHERE type = 'table' AND name = ?1"),
        params![table],
        |_| Ok(()),
    )
    .optional()
    .map(|r| r.is_some())
}

fn count(conn: &Connection, table: &str) -> i64 {
    if !table_exists(conn, "main", table).unwrap_or(false) {
        return 0;
    }
    conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0)).unwrap_or(0)
}

fn meta(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT value FROM backup_meta WHERE key = ?1", params![key], |r| r.get(0))
        .optional()
}

/// Writes a backup of `conn`'s database, with the page's `settings` (JSON),
/// to `dest`. Goes through a temporary file, so a failure never leaves a
/// half-written backup behind.
pub fn create(conn: &Connection, dest: &Path, settings: &str) -> Res<Summary> {
    let tmp = dest.with_extension("part");
    let _ = std::fs::remove_file(&tmp);
    let result = (|| {
        conn.execute("VACUUM INTO ?1", params![tmp.to_string_lossy()]).map_err(err)?;
        let copy = Connection::open(&tmp).map_err(err)?;
        copy.execute_batch("CREATE TABLE backup_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
            .map_err(err)?;
        let created_at = now_secs();
        for (key, value) in [
            ("magic", MAGIC.to_string()),
            ("app_version", env!("CARGO_PKG_VERSION").to_string()),
            ("created_at", created_at.to_string()),
            ("settings", settings.to_string()),
        ] {
            copy.execute("INSERT INTO backup_meta(key, value) VALUES (?1, ?2)", params![key, value])
                .map_err(err)?;
        }
        let summary = summarize(&copy)?;
        drop(copy);
        // Replaces an existing file the user chose to overwrite.
        std::fs::rename(&tmp, dest).map_err(err)?;
        Ok(summary)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn summarize(conn: &Connection) -> Res<Summary> {
    let bad = || "That file isn't a Cadence backup.".to_string();
    if !table_exists(conn, "main", "backup_meta").map_err(|_| bad())? || meta(conn, "magic").map_err(err)?.as_deref() != Some(MAGIC) {
        return Err(bad());
    }
    Ok(Summary {
        created_at: meta(conn, "created_at").map_err(err)?.and_then(|v| v.parse().ok()).unwrap_or(0),
        app_version: meta(conn, "app_version").map_err(err)?.unwrap_or_default(),
        playlists: count(conn, "playlists"),
        liked: count(conn, "liked"),
        library_tracks: count(conn, "tracks"),
        downloads: count(conn, "downloads"),
    })
}

/// Reads a backup's summary and settings without changing anything.
pub fn peek(path: &Path) -> Res<(Summary, String)> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| "Couldn't open that file.".to_string())?;
    let summary = summarize(&conn).map_err(|_| "That file isn't a Cadence backup.".to_string())?;
    let settings = meta(&conn, "settings").map_err(err)?.unwrap_or_else(|| "{}".into());
    Ok((summary, settings))
}

fn columns(conn: &Connection, schema: &str, table: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA {schema}.table_info({table})"))?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
    rows.collect()
}

/// Replaces the data in `conn` with the backup's. A safety copy of the
/// current data (with `current_settings`) goes into `safety_dir` first.
/// Returns the backup's summary and its settings for the page to apply.
pub fn restore(conn: &Connection, path: &Path, safety_dir: &Path, current_settings: &str) -> Res<(Summary, String, PathBuf)> {
    let (summary, settings) = peek(path)?;
    std::fs::create_dir_all(safety_dir).map_err(err)?;
    let safety = safety_dir.join(format!("before-restore-{}.cadence-backup", now_secs()));
    create(conn, &safety, current_settings)?;
    prune(safety_dir);

    conn.execute("ATTACH DATABASE ?1 AS b", params![path.to_string_lossy()]).map_err(err)?;
    let copied = (|| -> rusqlite::Result<()> {
        let tx = conn.unchecked_transaction()?;
        for table in TABLES {
            tx.execute(&format!("DELETE FROM main.{table}"), [])?;
            if !table_exists(&tx, "b", table)? {
                continue;
            }
            // Only columns both sides know, so older and newer backups work.
            let theirs = columns(&tx, "b", table)?;
            let shared: Vec<String> = columns(&tx, "main", table)?
                .into_iter()
                .filter(|c| theirs.contains(c))
                .map(|c| format!("\"{c}\""))
                .collect();
            let list = shared.join(", ");
            tx.execute(&format!("INSERT INTO main.{table} ({list}) SELECT {list} FROM b.{table}"), [])?;
        }
        tx.execute("INSERT INTO tracks_fts(tracks_fts) VALUES ('rebuild')", [])?;
        tx.commit()
    })();
    let _ = conn.execute("DETACH DATABASE b", []);
    copied.map_err(|e| format!("Restoring failed, nothing was changed: {e}"))?;
    Ok((summary, settings, safety))
}

/// Keeps only the newest few safety copies.
fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut copies: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("before-restore-")))
        .collect();
    // The names end in a timestamp, so they sort oldest first.
    copies.sort();
    let excess = copies.len().saturating_sub(KEEP_SAFETY_COPIES);
    for old in copies.into_iter().take(excess) {
        let _ = std::fs::remove_file(old);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db, Track};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cadence-backup-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn song(id: &str) -> Track {
        Track { id: id.into(), title: format!("Song {id}"), artist: "Band".into(), ..Default::default() }
    }

    #[test]
    fn backup_and_restore_round_trip() {
        let dir = temp_dir("round");
        let conn = db::open(&dir.join("cadence.db")).unwrap();
        db::set_liked(&conn, &song("yt:a"), true).unwrap();
        db::create_playlist(&conn, "Mix", None, &[song("yt:a"), song("yt:b")]).unwrap();
        conn.execute(
            "INSERT INTO tracks(path, folder, title, artist, mtime) VALUES ('f/x.mp3', 'f', 'Blue Tone', 'Act', 0)",
            [],
        )
        .unwrap();

        let file = dir.join("my.cadence-backup");
        let made = create(&conn, &file, r#"{"cadence.volume":"0.5"}"#).unwrap();
        assert_eq!((made.playlists, made.liked, made.library_tracks), (1, 1, 1));
        assert!(!dir.join("my.part").exists());

        // Change everything after the backup.
        db::set_liked(&conn, &song("yt:a"), false).unwrap();
        db::create_playlist(&conn, "Later", None, &[]).unwrap();
        conn.execute("DELETE FROM tracks", []).unwrap();

        let (summary, settings, safety) = restore(&conn, &file, &dir.join("safety"), "{}").unwrap();
        assert_eq!(summary, made);
        assert_eq!(settings, r#"{"cadence.volume":"0.5"}"#);
        assert_eq!(db::liked(&conn).unwrap().len(), 1);
        let lists = db::playlists(&conn).unwrap();
        assert_eq!(lists.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["Mix"]);
        assert_eq!(db::playlist(&conn, lists[0].id).unwrap().unwrap().tracks.len(), 2);
        // The search index is rebuilt for the restored library.
        assert_eq!(db::tracks(&conn, Some("blue")).unwrap().len(), 1);
        // The data replaced by the restore was kept.
        let (before, _) = peek(&safety).unwrap();
        assert_eq!((before.playlists, before.liked, before.library_tracks), (2, 0, 0));
        // Windows won't delete a database that is still open.
        drop(conn);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Every row of every table a restore brings back, in stored order.
    fn contents(conn: &Connection) -> Vec<(String, Vec<String>)> {
        TABLES
            .iter()
            .chain(&["podcasts", "episodes"])
            .map(|table| {
                let mut stmt = conn.prepare(&format!("SELECT * FROM {table} ORDER BY rowid")).unwrap();
                let width = stmt.column_count();
                let rows = stmt
                    .query_map([], |r| {
                        let cells: Vec<String> = (0..width).map(|i| format!("{:?}", r.get::<_, rusqlite::types::Value>(i).unwrap())).collect();
                        Ok(cells.join("|"))
                    })
                    .unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .unwrap();
                (table.to_string(), rows)
            })
            .collect()
    }

    /// Some of everything: likes, a playlist in its order, a library song,
    /// saved lyrics, listening history and a download.
    fn fill(conn: &Connection) {
        db::set_liked(conn, &song("yt:a"), true).unwrap();
        db::set_liked(conn, &song("yt:c"), true).unwrap();
        db::create_playlist(conn, "Mix", None, &[song("yt:c"), song("yt:a"), song("yt:b")]).unwrap();
        conn.execute("INSERT INTO tracks(path, folder, title, artist, mtime) VALUES ('f/x.mp3', 'f', 'Blue Tone', 'Act', 0)", [])
            .unwrap();
        let words = crate::lyrics::Lyrics { synced: None, plain: Some("la la".into()), instrumental: false };
        db::store_lyrics(conn, "yt:a", Some(&words)).unwrap();
        db::store_lyrics(conn, "yt:b", None).unwrap();
        let play = db::add_play(conn, &song("yt:a"), 30).unwrap();
        db::set_play_seconds(conn, play, 200).unwrap();
        db::add_play(conn, &song("yt:b"), 45).unwrap();
        conn.execute("INSERT INTO downloads(id, data, file, size, added_at) VALUES ('yt:a', '{}', 'd/a.m4a', 10, 1)", [])
            .unwrap();
    }

    #[test]
    fn restore_brings_back_exactly_what_was_saved() {
        let dir = temp_dir("exact");
        let conn = db::open(&dir.join("cadence.db")).unwrap();
        fill(&conn);
        let saved = contents(&conn);
        let file = dir.join("all.cadence-backup");
        create(&conn, &file, "{}").unwrap();

        // Change every table after the backup.
        db::set_liked(&conn, &song("yt:c"), false).unwrap();
        let id = db::playlists(&conn).unwrap()[0].id;
        db::set_playlist_tracks(&conn, id, &[song("yt:b"), song("yt:a")]).unwrap();
        db::create_playlist(&conn, "Later", None, &[song("yt:z")]).unwrap();
        conn.execute_batch("DELETE FROM tracks; DELETE FROM lyrics; DELETE FROM downloads;").unwrap();
        db::add_play(&conn, &song("yt:z"), 99).unwrap();
        let changed = contents(&conn);
        assert_ne!(changed, saved);

        let (_, _, safety) = restore(&conn, &file, &dir.join("safety"), "{}").unwrap();
        assert_eq!(contents(&conn), saved);
        assert_eq!(db::tracks(&conn, Some("blue")).unwrap().len(), 1);
        let order: Vec<String> = db::playlist(&conn, id).unwrap().unwrap().tracks.into_iter().map(|t| t.id).collect();
        assert_eq!(order, ["yt:c", "yt:a", "yt:b"]);

        // The safety copy holds exactly the data the restore replaced.
        let copy = db::open(&safety).unwrap();
        assert_eq!(contents(&copy), changed);
        drop(copy);
        drop(conn);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_restore_that_fails_partway_changes_nothing() {
        let dir = temp_dir("partway");
        let conn = db::open(&dir.join("cadence.db")).unwrap();
        fill(&conn);
        let file = dir.join("bad.cadence-backup");
        create(&conn, &file, "{}").unwrap();
        // Spoil a table late in the copy: an early one is already replaced
        // when this one fails.
        let bad = Connection::open(&file).unwrap();
        bad.execute_batch(
            "DROP TABLE lyrics; CREATE TABLE lyrics (id TEXT, data TEXT, fetched_at INTEGER);
             INSERT INTO lyrics VALUES ('yt:q', NULL, NULL);",
        )
        .unwrap();
        drop(bad);

        db::set_liked(&conn, &song("yt:new"), true).unwrap();
        let before = contents(&conn);
        let failed = restore(&conn, &file, &dir.join("safety"), "{}");
        assert!(failed.unwrap_err().contains("nothing was changed"));
        assert_eq!(contents(&conn), before);
        assert_eq!(db::tracks(&conn, Some("blue")).unwrap().len(), 1);
        drop(conn);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Today a restore leaves podcasts as they are on the phone: the backup's
    /// followed shows and episode progress are not brought back. Whether they
    /// should be is an open question (docs/claude-cadence-reliability.md).
    #[test]
    fn restore_leaves_podcasts_as_they_are() {
        let dir = temp_dir("pods");
        let conn = db::open(&dir.join("cadence.db")).unwrap();
        fill(&conn);
        conn.execute_batch(
            "INSERT INTO podcasts(id, data, followed_at) VALUES ('show1', '{}', 5);
             INSERT INTO episodes(id, show_id, data, position) VALUES ('ep1', 'show1', '{}', 120.5);",
        )
        .unwrap();
        let file = dir.join("pods.cadence-backup");
        create(&conn, &file, "{}").unwrap();

        // Meanwhile: a new show followed, the episode finished and another half heard.
        conn.execute_batch(
            "INSERT INTO podcasts(id, data, followed_at) VALUES ('show2', '{}', 9);
             UPDATE episodes SET position = 0, played = 1 WHERE id = 'ep1';
             INSERT INTO episodes(id, show_id, data, position) VALUES ('ep2', 'show2', '{}', 30);",
        )
        .unwrap();
        let pods = |c: &Connection| contents(c).into_iter().filter(|(t, _)| t == "podcasts" || t == "episodes").collect::<Vec<_>>();
        let now = pods(&conn);
        restore(&conn, &file, &dir.join("safety"), "{}").unwrap();
        assert_eq!(pods(&conn), now);

        // An older backup, from before podcasts, restores too.
        let old = dir.join("old.cadence-backup");
        create(&conn, &old, "{}").unwrap();
        Connection::open(&old).unwrap().execute_batch("DROP TABLE episodes; DROP TABLE podcasts;").unwrap();
        restore(&conn, &old, &dir.join("safety"), "{}").unwrap();
        assert_eq!(pods(&conn), now);
        drop(conn);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_other_files() {
        let dir = temp_dir("reject");
        std::fs::write(dir.join("notes.txt"), "hello").unwrap();
        assert!(peek(&dir.join("notes.txt")).is_err());
        // A plain database that isn't a backup.
        let conn = db::open(&dir.join("other.db")).unwrap();
        drop(conn);
        assert!(peek(&dir.join("other.db")).is_err());
        assert!(peek(&dir.join("missing.cadence-backup")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn keeps_only_recent_safety_copies() {
        let dir = temp_dir("prune");
        for i in 0..8 {
            std::fs::write(dir.join(format!("before-restore-{}.cadence-backup", 1000 + i)), "x").unwrap();
        }
        std::fs::write(dir.join("mine.cadence-backup"), "x").unwrap();
        prune(&dir);
        let mut left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left.len(), KEEP_SAFETY_COPIES + 1);
        assert!(left.contains(&"before-restore-1007.cadence-backup".to_string()));
        assert!(!left.contains(&"before-restore-1000.cadence-backup".to_string()));
        assert!(left.contains(&"mine.cadence-backup".to_string()));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
