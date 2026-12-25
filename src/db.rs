//! Playlists persisted in SQLite (WAL, one transaction per batch).
#![cfg_attr(not(feature = "gui"), allow(dead_code))]

use crate::track::Track;
use anyhow::Result;
use rusqlite::{params, Connection};

pub struct Db {
    conn: Connection,
    /// The highest id of a playlist deleted since the start. SQLite would give it to the next one
    /// made, and tracks still being added to the old one would land there.
    deleted: std::cell::Cell<i64>,
}

impl Db {
    pub fn open() -> Result<Self> {
        let conn = Connection::open(crate::config::data_dir().join("barfoo.db"))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS playlists(id INTEGER PRIMARY KEY, name TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS tracks(
                 id INTEGER PRIMARY KEY,
                 playlist_id INTEGER NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
                 path TEXT NOT NULL, title TEXT, artist TEXT, album TEXT, track_no TEXT, year TEXT,
                 duration REAL, codec TEXT, rate INTEGER, bits INTEGER, channels INTEGER);
             CREATE INDEX IF NOT EXISTS tracks_playlist ON tracks(playlist_id, id);
             CREATE INDEX IF NOT EXISTS tracks_path ON tracks(path);
             CREATE TABLE IF NOT EXISTS settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS art(path TEXT PRIMARY KEY, mtime INTEGER NOT NULL, data BLOB NOT NULL);",
        )?;
        // Columns the CREATE above doesn't have: adding one fails harmlessly when it exists.
        let _ = conn.execute("ALTER TABLE tracks ADD COLUMN subtrack INTEGER NOT NULL DEFAULT 0", []);
        let _ = conn.execute("ALTER TABLE tracks ADD COLUMN start_s REAL NOT NULL DEFAULT 0", []);
        let _ = conn.execute("ALTER TABLE tracks ADD COLUMN end_s REAL NOT NULL DEFAULT 0", []);
        let _ = conn.execute("ALTER TABLE tracks ADD COLUMN disc TEXT NOT NULL DEFAULT ''", []);
        let _ = conn.execute("ALTER TABLE tracks ADD COLUMN album_artist TEXT NOT NULL DEFAULT ''", []);
        let _ = conn.execute("ALTER TABLE tracks ADD COLUMN genre TEXT NOT NULL DEFAULT ''", []);
        let _ = conn.execute("ALTER TABLE tracks ADD COLUMN composer TEXT NOT NULL DEFAULT ''", []);
        let _ = conn.execute("ALTER TABLE tracks ADD COLUMN comment TEXT NOT NULL DEFAULT ''", []);
        let _ = conn.execute("ALTER TABLE tracks ADD COLUMN bitrate INTEGER NOT NULL DEFAULT 0", []);
        let _ = conn.execute("ALTER TABLE tracks ADD COLUMN size INTEGER NOT NULL DEFAULT 0", []);
        let _ = conn.execute("ALTER TABLE tracks ADD COLUMN track_gain TEXT NOT NULL DEFAULT ''", []);
        let _ = conn.execute("ALTER TABLE tracks ADD COLUMN track_peak TEXT NOT NULL DEFAULT ''", []);
        let _ = conn.execute("ALTER TABLE tracks ADD COLUMN album_gain TEXT NOT NULL DEFAULT ''", []);
        let _ = conn.execute("ALTER TABLE tracks ADD COLUMN album_peak TEXT NOT NULL DEFAULT ''", []);
        // Row order within a playlist (sorting); rows added later go after, by id.
        if conn.execute("ALTER TABLE tracks ADD COLUMN pos INTEGER", []).is_ok() {
            conn.execute("UPDATE tracks SET pos=id", [])?;
        }
        Ok(Db { conn, deleted: Default::default() })
    }

    pub fn playlists(&self) -> Result<Vec<(i64, String)>> {
        let mut st = self.conn.prepare("SELECT id, name FROM playlists ORDER BY id")?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn create_playlist(&self, name: &str) -> Result<i64> {
        let next = "INSERT INTO playlists(id, name) SELECT max(ifnull(max(id), 0), ?2) + 1, ?1 FROM playlists";
        self.conn.execute(next, params![name, self.deleted.get()])?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn rename_playlist(&self, id: i64, name: &str) -> Result<()> {
        self.conn.execute("UPDATE playlists SET name=?2 WHERE id=?1", params![id, name])?;
        Ok(())
    }

    pub fn delete_playlist(&self, id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM tracks WHERE playlist_id=?1", [id])?;
        self.conn.execute("DELETE FROM playlists WHERE id=?1", [id])?;
        self.deleted.set(self.deleted.get().max(id));
        Ok(())
    }

    pub fn tracks(&self, playlist: i64) -> Result<Vec<Track>> {
        let mut st = self.conn.prepare(
            "SELECT id, path, title, artist, album, track_no, year, duration, codec, rate, bits, channels, subtrack, start_s, end_s, disc, album_artist,
                    genre, composer, comment, bitrate, size, track_gain, track_peak, album_gain, album_peak
             FROM tracks WHERE playlist_id=?1 ORDER BY pos, id",
        )?;
        let rows = st.query_map([playlist], |r| {
            Ok(Track {
                id: r.get(0)?,
                path: r.get(1)?,
                title: r.get(2)?,
                artist: r.get(3)?,
                album: r.get(4)?,
                track_no: r.get(5)?,
                year: r.get(6)?,
                duration: r.get(7)?,
                codec: r.get(8)?,
                rate: r.get(9)?,
                bits: r.get(10)?,
                channels: r.get(11)?,
                subtrack: r.get(12)?,
                start: r.get(13)?,
                end: r.get(14)?,
                disc: r.get(15)?,
                album_artist: r.get(16)?,
                genre: r.get(17)?,
                composer: r.get(18)?,
                comment: r.get(19)?,
                bitrate: r.get(20)?,
                size: r.get::<_, i64>(21)? as u64,
                track_gain: r.get(22)?,
                track_peak: r.get(23)?,
                album_gain: r.get(24)?,
                album_peak: r.get(25)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Append tracks, filling in their ids.
    pub fn add_tracks(&mut self, playlist: i64, tracks: &mut [Track]) -> Result<()> {
        let tx = self.conn.transaction()?;
        if !tx.prepare("SELECT 1 FROM playlists WHERE id=?1")?.exists([playlist])? {
            anyhow::bail!("the playlist is gone");
        }
        {
            let mut st = tx.prepare(
                "INSERT INTO tracks(playlist_id, path, title, artist, album, track_no, year, duration, codec, rate, bits, channels, subtrack, start_s, end_s, disc, album_artist,
                     genre, composer, comment, bitrate, size, track_gain, track_peak, album_gain, album_peak)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26)",
            )?;
            for t in tracks.iter_mut() {
                st.execute(params![
                    playlist, t.path, t.title, t.artist, t.album, t.track_no, t.year, t.duration, t.codec, t.rate,
                    t.bits, t.channels, t.subtrack, t.start, t.end, t.disc, t.album_artist,
                    t.genre, t.composer, t.comment, t.bitrate, t.size as i64, t.track_gain, t.track_peak, t.album_gain, t.album_peak
                ])?;
                t.id = tx.last_insert_rowid();
                tx.execute("UPDATE tracks SET pos=id WHERE id=?1", [t.id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn remove_tracks(&mut self, ids: &[i64]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut st = tx.prepare("DELETE FROM tracks WHERE id=?1")?;
            for id in ids {
                st.execute([id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn clear_playlist(&self, playlist: i64) -> Result<()> {
        self.conn.execute("DELETE FROM tracks WHERE playlist_id=?1", [playlist])?;
        Ok(())
    }

    /// A file moved: every playlist entry for it follows.
    pub fn move_path(&self, from: &str, to: &str) -> Result<()> {
        self.conn.execute("UPDATE tracks SET path=?2 WHERE path=?1", params![from, to])?;
        Ok(())
    }

    /// Files' tags changed: refresh the cached columns of their entries, in one transaction.
    pub fn update_meta_many(&mut self, tracks: &[Track]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut st = tx.prepare(
                "UPDATE tracks SET title=?2, artist=?3, album=?4, track_no=?5, year=?6, disc=?8, album_artist=?9,
                 genre=?10, composer=?11, comment=?12, track_gain=?13, track_peak=?14, album_gain=?15, album_peak=?16,
                 bitrate=?17, size=?18
                 WHERE path=?1 AND subtrack=?7",
            )?;
            for t in tracks {
                st.execute(params![t.path, t.title, t.artist, t.album, t.track_no, t.year, t.subtrack, t.disc, t.album_artist,
                    t.genre, t.composer, t.comment, t.track_gain, t.track_peak, t.album_gain, t.album_peak,
                    t.bitrate, t.size as i64])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Remembered dialog choices.
    /// The file that a playlist's entry plays.
    pub fn path_of(&self, id: i64) -> Option<String> {
        self.conn.query_row("SELECT path FROM tracks WHERE id=?1", [id], |r| r.get(0)).ok()
    }

    pub fn setting(&self, key: &str) -> Option<String> {
        self.conn.query_row("SELECT value FROM settings WHERE key=?1", [key], |r| r.get(0)).ok()
    }

    pub fn set_setting(&self, key: &str, value: &str) {
        let _ = self.conn.execute("INSERT OR REPLACE INTO settings(key, value) VALUES(?1, ?2)", params![key, value]);
    }

    /// Tidy up (when barfoo closes): drop cached pictures and picture choices of folders no
    /// playlist uses any more, let SQLite refresh its query statistics, fold the write-ahead
    /// log back in, and rewrite the file when over a fifth of it is free space. Returns what
    /// was done, for the log.
    pub fn housekeeping(&self) -> Result<String> {
        use std::collections::HashSet;
        use std::path::Path;
        // The folders whose picture a playlist row shows (a Blu-ray folder's sits beside BDMV/).
        let mut dirs: HashSet<String> = HashSet::new();
        let mut st = self.conn.prepare("SELECT DISTINCT path FROM tracks")?;
        for path in st.query_map([], |r| r.get::<_, String>(0))?.flatten() {
            let dir = if crate::bluray::is_folder_disc(&path) {
                crate::bluray::root(&path)
            } else {
                Path::new(&path).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
            };
            dirs.insert(dir);
        }
        let parent = |p: &str| Path::new(p).parent().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
        let art: Vec<String> = self.conn.prepare("SELECT path FROM art")?.query_map([], |r| r.get(0))?.flatten().collect();
        let stale_art: Vec<&String> = art.iter().filter(|p| !dirs.contains(&parent(p))).collect();
        let picks: Vec<String> = self.conn.prepare("SELECT key FROM settings WHERE key LIKE 'art.%'")?.query_map([], |r| r.get(0))?.flatten().collect();
        let stale_picks: Vec<&String> = picks.iter().filter(|k| !dirs.contains(&k[4..])).collect();
        if !stale_art.is_empty() || !stale_picks.is_empty() {
            let tx = self.conn.unchecked_transaction()?;
            for p in &stale_art {
                tx.execute("DELETE FROM art WHERE path=?1", [p])?;
            }
            for k in &stale_picks {
                tx.execute("DELETE FROM settings WHERE key=?1", [k])?;
            }
            tx.commit()?;
        }
        let mut done = vec![format!("{} unused pictures and {} picture choices removed", stale_art.len(), stale_picks.len())];
        self.conn.execute_batch("PRAGMA optimize;")?;
        let pages: i64 = self.conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
        let free: i64 = self.conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
        if pages > 0 && free * 5 > pages {
            // Another connection busy reading (the picture loader) just means next time.
            match self.conn.execute_batch("VACUUM;") {
                Ok(()) => done.push(format!("rewritten, {} MB freed", free * 4096 / 1_048_576)),
                Err(e) => done.push(format!("rewrite skipped: {e}")),
            }
        }
        let _ = self.conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        Ok(done.join("; "))
    }

    /// A file was deleted: drop its entries from every playlist.
    pub fn delete_path(&self, path: &str) -> Result<()> {
        self.conn.execute("DELETE FROM tracks WHERE path=?1", [path])?;
        Ok(())
    }

    /// Save a playlist's row order (track ids, top to bottom).
    pub fn set_order(&mut self, ids: &[i64]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut st = tx.prepare("UPDATE tracks SET pos=?1 WHERE id=?2")?;
            for (i, id) in ids.iter().enumerate() {
                st.execute(params![i as i64, id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}
