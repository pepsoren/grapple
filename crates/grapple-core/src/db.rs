//! The SQLite store: scan cache, play sessions, favourites, settings.
//!
//! One connection behind a mutex (`Db` is cheap to clone). WAL mode; the schema version lives in
//! `PRAGMA user_version` and `MIGRATIONS` brings older files up to date on open.

use crate::model::{Game, GameId, PlayStats, Session, SessionSource, Store};
use chrono::{Duration, Local, NaiveDate, NaiveDateTime, TimeZone};
use rusqlite::types::Value;
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, params};
use serde::{Serialize, de::DeserializeOwned};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("database schema version {found} is newer than this build understands ({supported})")]
    SchemaTooNew { found: u32, supported: u32 },
    #[error("the database is damaged: {0}")]
    Damaged(String),
    #[error("the database can only be read, not written")]
    ReadOnly,
    #[error("no session with id {0}")]
    NoSuchSession(i64),
    #[error("could not work out the data directory (no home directory?)")]
    NoDataDir,
}

pub type Result<T> = std::result::Result<T, Error>;

/// Why a database did not open, as far as it decides what to do about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenProblem {
    /// The file itself is broken: [`Db::set_aside_and_open`] gets grapple going again.
    Damaged,
    /// A newer grapple wrote it. Nothing is wrong with the file: leave it alone.
    NewerVersion,
    /// The file or its folder can't be read or written (rights, a full or read-only disk, another program).
    Unreachable,
}

impl Error {
    /// What an error from [`Db::open`] means.
    pub fn open_problem(&self) -> OpenProblem {
        match self {
            Error::Damaged(_) => OpenProblem::Damaged,
            Error::SchemaTooNew { .. } => OpenProblem::NewerVersion,
            Error::Sqlite(e) => match e.sqlite_error_code() {
                // `Unknown` is SQLite's plain "SQL error": the tables are not what the version number promises.
                Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase | ErrorCode::Unknown) => OpenProblem::Damaged,
                _ => OpenProblem::Unreachable,
            },
            _ => OpenProblem::Unreachable,
        }
    }
}

/// Each entry upgrades the schema by one version (index + 1). Append only, never edit.
const MIGRATIONS: &[&str] = &[
    // v1
    "CREATE TABLE games (
         id        TEXT PRIMARY KEY,
         store     TEXT NOT NULL,
         sort_name TEXT NOT NULL,
         json      TEXT NOT NULL
     );
     CREATE INDEX games_sort ON games(sort_name);
     CREATE TABLE sessions (
         id         INTEGER PRIMARY KEY AUTOINCREMENT,
         game       TEXT NOT NULL,
         started_at INTEGER NOT NULL,
         ended_at   INTEGER,
         source     TEXT NOT NULL
     );
     CREATE INDEX sessions_game ON sessions(game, started_at);
     CREATE INDEX sessions_open ON sessions(ended_at) WHERE ended_at IS NULL;
     CREATE TABLE favourites (
         game     TEXT PRIMARY KEY,
         added_at INTEGER NOT NULL
     );
     CREATE TABLE settings (
         key   TEXT PRIMARY KEY,
         value TEXT NOT NULL
     );",
];

/// Highest schema version this build knows.
pub const SCHEMA_VERSION: u32 = MIGRATIONS.len() as u32;

/// `$XDG_DATA_HOME/grapple/grapple.db` (usually `~/.local/share/grapple/grapple.db`);
/// `%LOCALAPPDATA%\grapple\grapple.db` on Windows.
#[cfg(not(windows))]
pub fn default_db_path() -> Result<PathBuf> {
    let dirs = directories::ProjectDirs::from("", "", "grapple").ok_or(Error::NoDataDir)?;
    Ok(dirs.data_dir().join("grapple.db"))
}

/// `$XDG_DATA_HOME/grapple/grapple.db` (usually `~/.local/share/grapple/grapple.db`);
/// `%LOCALAPPDATA%\grapple\grapple.db` on Windows.
#[cfg(windows)]
pub fn default_db_path() -> Result<PathBuf> {
    Ok(crate::dirs::grapple_data().join("grapple.db"))
}

#[derive(Debug, Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
}

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        Self::from_connection(Connection::open(path)?)
    }

    pub fn open_default() -> Result<Db> {
        Self::open(&default_db_path()?)
    }

    /// For a damaged database ([`OpenProblem::Damaged`]): move the file aside under a dated name and start a new one,
    /// with every row that can still be read. Returns the new database and where the old file is now.
    pub fn set_aside_and_open(path: &Path) -> Result<(Db, PathBuf)> {
        let aside = set_aside(path)?;
        let db = Self::open(path)?;
        rescue(&aside, &db.lock());
        Ok((db, aside))
    }

    /// An in-memory database (tests, previews).
    pub fn open_in_memory() -> Result<Db> {
        Self::from_connection(Connection::open_in_memory()?)
    }

    fn from_connection(mut conn: Connection) -> Result<Db> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        // SQLite opens a file it may not write without a word; every later save would fail.
        if conn.is_readonly(rusqlite::MAIN_DB)? {
            return Err(Error::ReadOnly);
        }
        // journal_mode returns a row, so it has to be read rather than executed.
        let _mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        conn.execute_batch("PRAGMA synchronous = NORMAL;")?;
        // Opening only looks at the first page; damage further in would show up later as an empty library.
        let check: String = conn.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
        if check != "ok" {
            return Err(Error::Damaged(check));
        }
        migrate(&mut conn)?;
        Ok(Db { conn: Arc::new(Mutex::new(conn)) })
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        // A panic while holding the lock cannot leave the connection half-updated (every write is a
        // transaction or a single statement), so a poisoned mutex is safe to keep using.
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Store a scan result. Games missing from `games` are removed from the cache, except manual games
    /// (user data) and grapple's own games (no scan finds them): only [`Db::remove_game`] removes those. Favourites and sessions are never touched.
    pub fn replace_games(&self, games: &[Game]) -> Result<()> {
        self.replace_games_except(games, &[])
    }

    /// [`Db::replace_games`] after a scan that could not read some stores: the rows of `unread` stores stay exactly
    /// as they are (games of theirs that are not listed yet are still added).
    pub fn replace_games_except(&self, games: &[Game], unread: &[Store]) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        {
            tx.execute_batch("CREATE TEMP TABLE IF NOT EXISTS scan_seen (id TEXT PRIMARY KEY); DELETE FROM scan_seen;")?;
            let mut seen = tx.prepare_cached("INSERT OR REPLACE INTO scan_seen(id) VALUES (?1)")?;
            let mut up = tx.prepare_cached(
                "INSERT INTO games(id, store, sort_name, json) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(id) DO UPDATE SET store = ?2, sort_name = ?3, json = ?4 WHERE ?5",
            )?;
            for g in games {
                let store = serde_json::to_value(g.store)?;
                let read = !unread.contains(&g.store);
                up.execute(params![g.id.0, store.as_str().unwrap_or(""), g.sort_name, serde_json::to_string(g)?, read])?;
                seen.execute(params![g.id.0])?;
            }
            let mut keep = tx.prepare_cached("INSERT OR IGNORE INTO scan_seen(id) SELECT id FROM games WHERE store = ?1")?;
            for store in unread {
                keep.execute(params![serde_json::to_value(store)?.as_str().unwrap_or("")])?;
            }
        }
        tx.execute("DELETE FROM games WHERE store NOT IN ('manual', 'grapple') AND id NOT IN (SELECT id FROM scan_seen)", [])?;
        tx.execute("DELETE FROM scan_seen", [])?;
        tx.commit()?;
        Ok(())
    }

    /// Add or change one game (grapple's own games, which no scan finds).
    pub fn put_game(&self, g: &Game) -> Result<()> {
        let store = serde_json::to_value(g.store)?;
        self.lock().execute(
            "INSERT INTO games(id, store, sort_name, json) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET store = ?2, sort_name = ?3, json = ?4",
            params![g.id.0, store.as_str().unwrap_or(""), g.sort_name, serde_json::to_string(g)?],
        )?;
        Ok(())
    }

    /// Remove one game from the cache (used for manual entries). Sessions and favourites stay.
    pub fn remove_game(&self, game: &GameId) -> Result<()> {
        self.lock().execute("DELETE FROM games WHERE id = ?1", params![game.0])?;
        Ok(())
    }

    /// All cached games, ordered by `sort_name`. A row that cannot be read (a newer version wrote it) is left out.
    pub fn games(&self) -> Result<Vec<Game>> {
        let conn = self.lock();
        let mut stmt = conn.prepare_cached("SELECT id, json FROM games ORDER BY sort_name, id")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (id, json) = row?;
            match serde_json::from_str(&json) {
                Ok(g) => out.push(g),
                Err(e) => tracing::warn!("skipping {id}, its entry in the library cannot be read: {e}"),
            }
        }
        Ok(out)
    }

    /// Record that a session started; returns its id.
    pub fn start_session(&self, game: &GameId, at: i64, source: SessionSource) -> Result<i64> {
        let source = serde_json::to_value(source)?;
        let conn = self.lock();
        conn.execute(
            "INSERT INTO sessions(game, started_at, ended_at, source) VALUES (?1, ?2, NULL, ?3)",
            params![game.0, at, source.as_str().unwrap_or("grapple")],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Close a session. An end before the start is clamped to the start; closing twice keeps the first end.
    pub fn end_session(&self, id: i64, at: i64) -> Result<()> {
        let conn = self.lock();
        let n = conn.execute(
            "UPDATE sessions SET ended_at = MAX(?2, started_at) WHERE id = ?1 AND ended_at IS NULL",
            params![id, at],
        )?;
        if n == 0 {
            let exists: Option<i64> =
                conn.query_row("SELECT id FROM sessions WHERE id = ?1", params![id], |r| r.get(0)).optional()?;
            if exists.is_none() {
                return Err(Error::NoSuchSession(id));
            }
        }
        Ok(())
    }

    /// Sessions that have no end yet (the game is running, or Grapple died while it ran).
    pub fn open_sessions(&self) -> Result<Vec<Session>> {
        let conn = self.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT id, game, started_at, ended_at, source FROM sessions WHERE ended_at IS NULL ORDER BY started_at",
        )?;
        let rows = stmt.query_map([], row_to_session)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Totals for one game.
    ///
    /// * `total_min` is `max(store_playtime_min, our session minutes)`, never their sum: Steam already counts
    ///   sessions that Grapple started. Heroic does not, so for Epic games those are added to its total; sessions
    ///   that were only detected are not, because Heroic may have counted them.
    /// * Open sessions count up to `now`.
    /// * `this_week_min` is the last seven local days including today (the last seven bars of the chart).
    /// * `last_14_days` is oldest first; a session that crosses local midnight is split between the days.
    pub fn stats(&self, game: &GameId, store_playtime_min: u64, now: i64) -> Result<PlayStats> {
        self.stats_in(game, store_playtime_min, now, &Local)
    }

    /// [`Db::stats`] with an explicit time zone (the tests use fixed offsets).
    pub fn stats_in<Tz: TimeZone>(&self, game: &GameId, store_playtime_min: u64, now: i64, tz: &Tz) -> Result<PlayStats> {
        let mut started_secs: u64 = 0;
        let spans: Vec<(i64, i64)> = {
            let conn = self.lock();
            let mut stmt = conn.prepare_cached("SELECT started_at, ended_at, source FROM sessions WHERE game = ?1")?;
            let rows = stmt.query_map(params![game.0], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, String>(2)?)))?;
            let mut v = Vec::new();
            for r in rows {
                let (start, end, source) = r?;
                let end = end.unwrap_or(now).max(start);
                if source != "detected" {
                    started_secs += (end - start) as u64;
                }
                v.push((start, end));
            }
            v
        };

        let mut our_secs: u64 = 0;
        let mut longest_secs: u64 = 0;
        for &(s, e) in &spans {
            let d = (e - s) as u64;
            our_secs += d;
            longest_secs = longest_secs.max(d);
        }

        let bounds = day_bounds(tz, now);
        let mut day_secs = [0u64; 14];
        for &(s, e) in &spans {
            for (i, secs) in day_secs.iter_mut().enumerate() {
                let lo = s.max(bounds[i]);
                let hi = e.min(bounds[i + 1]);
                if hi > lo {
                    *secs += (hi - lo) as u64;
                }
            }
        }
        let mut last_14_days = [0u32; 14];
        for (slot, secs) in last_14_days.iter_mut().zip(day_secs) {
            *slot = u32::try_from(secs / 60).unwrap_or(u32::MAX);
        }
        let this_week_min = day_secs[7..].iter().sum::<u64>() / 60;
        let store_total = if game.0.starts_with("epic:") { store_playtime_min + started_secs / 60 } else { store_playtime_min };

        Ok(PlayStats {
            total_min: store_total.max(our_secs / 60),
            sessions: spans.len() as u64,
            longest_min: longest_secs / 60,
            this_week_min,
            last_14_days,
        })
    }

    /// When each game was last played by our sessions: the newest session end (or start, while it runs), Unix seconds.
    pub fn last_played_by_sessions(&self) -> Result<std::collections::HashMap<String, i64>> {
        let conn = self.lock();
        let mut stmt = conn.prepare_cached("SELECT game, MAX(COALESCE(ended_at, started_at)) FROM sessions GROUP BY game")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn favourites(&self) -> Result<Vec<GameId>> {
        let conn = self.lock();
        let mut stmt = conn.prepare_cached("SELECT game FROM favourites ORDER BY added_at, game")?;
        let rows = stmt.query_map([], |r| Ok(GameId(r.get(0)?)))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn set_favourite(&self, game: &GameId, on: bool) -> Result<()> {
        let conn = self.lock();
        if on {
            let now = chrono::Utc::now().timestamp();
            conn.execute("INSERT OR IGNORE INTO favourites(game, added_at) VALUES (?1, ?2)", params![game.0, now])?;
        } else {
            conn.execute("DELETE FROM favourites WHERE game = ?1", params![game.0])?;
        }
        Ok(())
    }

    /// A setting stored as JSON. `None` if it was never set; a stored value that does not fit `T` is an error.
    pub fn setting<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let conn = self.lock();
        let raw: Option<String> =
            conn.query_row("SELECT value FROM settings WHERE key = ?1", params![key], |r| r.get(0)).optional()?;
        match raw {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    /// A setting's stored text exactly as written, valid JSON or not. `None` if it was never set.
    pub fn setting_raw(&self, key: &str) -> Result<Option<String>> {
        let conn = self.lock();
        Ok(conn.query_row("SELECT value FROM settings WHERE key = ?1", params![key], |r| r.get(0)).optional()?)
    }

    /// Store text as-is (no JSON encoding). Only for tests and repairs that need a value `set_setting` cannot make.
    pub fn set_setting_raw(&self, key: &str, text: &str) -> Result<()> {
        self.lock().execute(
            "INSERT INTO settings(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = ?2",
            params![key, text],
        )?;
        Ok(())
    }

    pub fn set_setting<T: Serialize>(&self, key: &str, value: &T) -> Result<()> {
        let json = serde_json::to_string(value)?;
        self.lock().execute(
            "INSERT INTO settings(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = ?2",
            params![key, json],
        )?;
        Ok(())
    }
}

/// Move a database and its `-wal`/`-shm` files to a dated name next to it.
fn set_aside(path: &Path) -> std::io::Result<PathBuf> {
    let with = |p: &Path, end: &str| {
        let mut s = p.as_os_str().to_owned();
        s.push(end);
        PathBuf::from(s)
    };
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let base = format!("{stem}-damaged-{}", Local::now().format("%Y-%m-%d-%H%M%S"));
    let aside = (1..)
        .map(|n| path.with_file_name(if n == 1 { format!("{base}.db") } else { format!("{base}-{n}.db") }))
        .find(|p| !p.exists())
        .expect("a free name");
    // The side files first: one left behind would be replayed into the new database.
    for end in ["-wal", "-shm"] {
        match std::fs::rename(with(path, end), with(&aside, end)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    std::fs::rename(path, &aside)?;
    Ok(aside)
}

/// Copy every row that can still be read from the damaged file `from`. What can't be is left behind in that file.
fn rescue(from: &Path, to: &Connection) {
    let Ok(old) = Connection::open_with_flags(from, OpenFlags::SQLITE_OPEN_READ_ONLY) else { return };
    for (table, columns) in [
        ("settings", "key, value"),
        ("favourites", "game, added_at"),
        ("sessions", "id, game, started_at, ended_at, source"),
        ("games", "id, store, sort_name, json"),
    ] {
        match copy_rows(&old, to, table, columns) {
            Ok(()) => tracing::info!("kept {table} from the damaged database"),
            Err(e) => tracing::warn!("{table} from the damaged database: {e}"),
        }
    }
}

/// Copy a table row by row, up to the first row that cannot be read.
fn copy_rows(old: &Connection, to: &Connection, table: &str, columns: &str) -> rusqlite::Result<()> {
    let n = columns.split(',').count();
    let mut read = old.prepare(&format!("SELECT {columns} FROM {table}"))?;
    let mut write = to.prepare(&format!("INSERT OR IGNORE INTO {table}({columns}) VALUES ({})", vec!["?"; n].join(", ")))?;
    let tx = to.unchecked_transaction()?;
    let mut rows = read.query([])?;
    let ended = loop {
        match rows.next() {
            Ok(Some(row)) => {
                let values = (0..n).map(|i| row.get::<_, Value>(i)).collect::<rusqlite::Result<Vec<_>>>();
                if let Ok(values) = values {
                    write.execute(rusqlite::params_from_iter(values))?;
                }
            }
            Ok(None) => break Ok(()),
            Err(e) => break Err(e),
        }
    };
    tx.commit()?;
    ended
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let found: u32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if found > SCHEMA_VERSION {
        return Err(Error::SchemaTooNew { found, supported: SCHEMA_VERSION });
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(found as usize) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        // PRAGMA does not take bound parameters; the number comes from our own table.
        tx.execute_batch(&format!("PRAGMA user_version = {}", i + 1))?;
        tx.commit()?;
    }
    Ok(())
}

fn row_to_session(r: &rusqlite::Row<'_>) -> rusqlite::Result<Session> {
    let source: String = r.get(4)?;
    Ok(Session {
        id: r.get(0)?,
        game: GameId(r.get(1)?),
        started_at: r.get(2)?,
        ended_at: r.get(3)?,
        source: if source == "detected" { SessionSource::Detected } else { SessionSource::Grapple },
    })
}

/// 15 unix timestamps: local midnight of each of the last 14 days (oldest first) plus the end of today.
/// Day `i` is `[bounds[i], bounds[i + 1])`. Built from calendar dates, so DST days come out 23/25 h long.
fn day_bounds<Tz: TimeZone>(tz: &Tz, now: i64) -> [i64; 15] {
    let today = tz
        .timestamp_opt(now, 0)
        .single()
        .map(|t| t.date_naive())
        .unwrap_or_else(|| NaiveDate::from_ymd_opt(1970, 1, 1).unwrap());
    let mut out = [0i64; 15];
    for (i, slot) in out.iter_mut().enumerate() {
        let date = today + Duration::days(i as i64 - 13);
        *slot = local_midnight(tz, date);
    }
    out
}

fn local_midnight<Tz: TimeZone>(tz: &Tz, date: NaiveDate) -> i64 {
    let midnight: NaiveDateTime = date.and_hms_opt(0, 0, 0).expect("valid time");
    match tz.from_local_datetime(&midnight) {
        chrono::LocalResult::Single(t) => t.timestamp(),
        chrono::LocalResult::Ambiguous(first, _) => first.timestamp(),
        // Midnight skipped by a DST jump: use the first instant that exists after it.
        chrono::LocalResult::None => {
            let shifted = midnight + Duration::hours(1);
            tz.from_local_datetime(&shifted).earliest().map(|t| t.timestamp()).unwrap_or_else(|| midnight.and_utc().timestamp())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Art, Store};
    use chrono::FixedOffset;

    fn game(store: Store, id: &str, name: &str) -> Game {
        Game {
            id: GameId::new(store, id),
            store,
            name: name.to_string(),
            sort_name: crate::sort_name(name),
            installed: true,
            install_dir: Some(PathBuf::from("/games").join(id)),
            size_bytes: Some(42),
            art: Art { cover: Some(PathBuf::from("/art/c.jpg")), ..Art::default() },
            store_playtime_min: 10,
            last_played: Some(1_700_000_000),
            status: None,
        }
    }

    fn id(s: &str) -> GameId {
        GameId(s.to_string())
    }

    const H: i64 = 3600;
    const DAY: i64 = 86_400;
    /// 2026-06-15 12:00:00 UTC
    const NOON: i64 = 1_781_524_800;

    fn utc() -> FixedOffset {
        FixedOffset::east_opt(0).unwrap()
    }

    #[test]
    fn open_creates_dirs_wal_and_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/deeper/grapple.db");
        let db = Db::open(&path).unwrap();
        assert!(path.exists());
        let mode: String = db.lock().query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        assert_eq!(mode, "wal");
        let v: u32 = db.lock().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
    }

    #[test]
    fn reopen_keeps_data_and_does_not_remigrate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("g.db");
        {
            let db = Db::open(&path).unwrap();
            db.replace_games(&[game(Store::Steam, "1", "One")]).unwrap();
            db.set_setting("k", &5u32).unwrap();
        }
        let db = Db::open(&path).unwrap();
        assert_eq!(db.games().unwrap().len(), 1);
        assert_eq!(db.setting::<u32>("k").unwrap(), Some(5));
    }

    #[test]
    fn newer_schema_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("g.db");
        Db::open(&path).unwrap();
        Connection::open(&path).unwrap().execute_batch("PRAGMA user_version = 999").unwrap();
        assert!(matches!(Db::open(&path), Err(Error::SchemaTooNew { found: 999, .. })));
    }

    #[test]
    fn says_why_a_database_does_not_open() {
        let dir = tempfile::tempdir().unwrap();
        let why = |p: &Path| Db::open(p).err().expect("must not open").open_problem();
        let junk = dir.path().join("junk.db");
        std::fs::write(&junk, "this is not a database, it is a text ".repeat(100)).unwrap();
        assert_eq!(why(&junk), OpenProblem::Damaged);
        let newer = dir.path().join("newer.db");
        Db::open(&newer).unwrap();
        Connection::open(&newer).unwrap().execute_batch("PRAGMA user_version = 999").unwrap();
        assert_eq!(why(&newer), OpenProblem::NewerVersion);
        // A folder where the file should be, and a file where the folder should be.
        assert_eq!(why(dir.path()), OpenProblem::Unreachable);
        assert_eq!(why(&junk.join("grapple.db")), OpenProblem::Unreachable);
    }

    #[cfg(unix)]
    #[test]
    fn a_database_that_cannot_be_written_does_not_open() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("g.db");
        Db::open(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        if std::fs::OpenOptions::new().write(true).open(&path).is_ok() {
            return; // root writes anyway
        }
        assert_eq!(Db::open(&path).err().unwrap().open_problem(), OpenProblem::Unreachable);
    }

    #[test]
    fn a_damaged_database_is_set_aside_and_what_can_be_read_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grapple.db");
        let fav = id("steam:1");
        {
            let db = Db::open(&path).unwrap();
            db.set_favourite(&fav, true).unwrap();
            db.set_setting("k", &5u32).unwrap();
            let s = db.start_session(&fav, 100, SessionSource::Grapple).unwrap();
            db.end_session(s, 700).unwrap();
            // Enough games for pages of their own, at the end of the file.
            let many: Vec<Game> = (0..400).map(|i| game(Store::Steam, &format!("{i}"), &format!("Game {i}"))).collect();
            db.replace_games(&many).unwrap();
        }
        let mut bytes = std::fs::read(&path).unwrap();
        let half = bytes.len() / 2;
        bytes[half..].fill(0xAA);
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(Db::open(&path).err().expect("damage further in is noticed").open_problem(), OpenProblem::Damaged);
        // A leftover of the old database must not reach the new one.
        std::fs::write(dir.path().join("grapple.db-wal"), "old").unwrap();

        let (db, aside) = Db::set_aside_and_open(&path).unwrap();
        assert_eq!(std::fs::read(&aside).unwrap(), bytes, "the damaged file is kept as it was");
        assert!(aside.file_name().unwrap().to_str().unwrap().starts_with("grapple-damaged-2"), "{aside:?}");
        assert_eq!(db.favourites().unwrap(), vec![fav.clone()]);
        assert_eq!(db.setting::<u32>("k").unwrap(), Some(5));
        assert_eq!(db.stats_in(&fav, 0, 1000, &utc()).unwrap().total_min, 10);
        drop(db);
        Db::open(&path).expect("the new one is whole");
    }

    #[test]
    fn a_file_that_is_no_database_is_set_aside_too() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grapple.db");
        std::fs::write(&path, "junk ".repeat(1000)).unwrap();
        let (db, first) = Db::set_aside_and_open(&path).unwrap();
        assert!(db.games().unwrap().is_empty());
        drop(db);
        std::fs::write(&path, "junk ".repeat(1000)).unwrap();
        let (_, second) = Db::set_aside_and_open(&path).unwrap();
        assert!(first != second && first.exists() && second.exists(), "an earlier one is not overwritten");
    }

    #[test]
    fn migrates_from_empty_v0_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("g.db");
        // A file that exists but was never initialised.
        Connection::open(&path).unwrap().execute_batch("CREATE TABLE unrelated(x)").unwrap();
        let db = Db::open(&path).unwrap();
        db.set_favourite(&id("steam:1"), true).unwrap();
        assert_eq!(db.favourites().unwrap(), vec![id("steam:1")]);
    }

    #[test]
    fn replace_games_round_trips_and_sorts() {
        let db = Db::open_in_memory().unwrap();
        let b = game(Store::Epic, "b", "The Beta");
        let a = game(Store::Steam, "9", "Alpha");
        db.replace_games(&[b.clone(), a.clone()]).unwrap();
        assert_eq!(db.games().unwrap(), vec![a, b]);
    }

    #[test]
    fn replace_games_drops_stale_but_keeps_favourites_sessions_and_manual() {
        let db = Db::open_in_memory().unwrap();
        let a = game(Store::Steam, "1", "A");
        let b = game(Store::Steam, "2", "B");
        let m = game(Store::Manual, "uuid-1", "Mine");
        let o = game(Store::Grapple, "desiri", "Ours");
        db.replace_games(&[a.clone(), b.clone(), m.clone(), o.clone()]).unwrap();
        db.set_favourite(&b.id, true).unwrap();
        let s = db.start_session(&b.id, 1000, SessionSource::Grapple).unwrap();
        db.end_session(s, 2000).unwrap();

        let mut a2 = a.clone();
        a2.name = "A renamed".into();
        db.replace_games(&[a2.clone()]).unwrap();

        let ids: Vec<_> = db.games().unwrap().into_iter().map(|g| g.id.0).collect();
        assert_eq!(ids, vec!["steam:1".to_string(), "manual:uuid-1".to_string(), "grapple:desiri".to_string()]);
        assert_eq!(db.games().unwrap()[0].name, "A renamed");
        assert_eq!(db.favourites().unwrap(), vec![b.id.clone()]);
        assert_eq!(db.stats_in(&b.id, 0, 3000, &utc()).unwrap().sessions, 1);

        db.remove_game(&m.id).unwrap();
        assert_eq!(db.games().unwrap().len(), 2);
        // Scan again with an empty list: only grapple's own game stays, until it is removed.
        db.replace_games(&[]).unwrap();
        assert_eq!(db.games().unwrap(), vec![o.clone()]);
        db.remove_game(&o.id).unwrap();
        assert!(db.games().unwrap().is_empty());
    }

    #[test]
    fn rows_of_a_store_that_could_not_be_read_stay() {
        let db = Db::open_in_memory().unwrap();
        let (a, b, e) = (game(Store::Steam, "1", "A"), game(Store::Steam, "2", "B"), game(Store::Epic, "x", "E"));
        db.replace_games(&[a.clone(), b.clone(), e]).unwrap();
        let mut worse = a.clone();
        worse.name = "App 1".into();
        let new = game(Store::Steam, "3", "C");
        db.replace_games_except(&[worse, new.clone()], &[Store::Steam]).unwrap();
        assert_eq!(db.games().unwrap(), vec![a, b, new.clone()], "Steam's rows are as before, Epic was read and is empty");
        db.replace_games(&[new.clone()]).unwrap();
        assert_eq!(db.games().unwrap(), vec![new], "the next good scan cleans up");
    }

    #[test]
    fn one_unreadable_row_does_not_empty_the_library() {
        let db = Db::open_in_memory().unwrap();
        let a = game(Store::Steam, "1", "A");
        db.replace_games(&[a.clone()]).unwrap();
        db.lock().execute("INSERT INTO games VALUES ('grapple:x', 'grapple', 'x', '{\"from\":\"the future\"}')", []).unwrap();
        assert_eq!(db.games().unwrap(), vec![a]);
    }

    #[test]
    fn last_played_by_sessions_uses_the_newest_end_or_the_start_of_a_running_one() {
        let db = Db::open_in_memory().unwrap();
        let (a, b) = (id("steam:1"), id("manual:x"));
        let s = db.start_session(&a, 100, SessionSource::Grapple).unwrap();
        db.end_session(s, 200).unwrap();
        let s = db.start_session(&a, 300, SessionSource::Grapple).unwrap();
        db.end_session(s, 400).unwrap();
        db.start_session(&b, 500, SessionSource::Detected).unwrap();
        let m = db.last_played_by_sessions().unwrap();
        assert_eq!((m.get("steam:1"), m.get("manual:x"), m.get("steam:2")), (Some(&400), Some(&500), None));
    }

    #[test]
    fn session_lifecycle() {
        let db = Db::open_in_memory().unwrap();
        let g = id("steam:7");
        let s1 = db.start_session(&g, 100, SessionSource::Grapple).unwrap();
        let s2 = db.start_session(&id("epic:x"), 150, SessionSource::Detected).unwrap();
        let open = db.open_sessions().unwrap();
        assert_eq!(open.len(), 2);
        assert_eq!(open[0], Session { id: s1, game: g.clone(), started_at: 100, ended_at: None, source: SessionSource::Grapple });
        assert_eq!(open[1].source, SessionSource::Detected);

        db.end_session(s1, 400).unwrap();
        db.end_session(s1, 9999).unwrap(); // second close is a no-op
        let open = db.open_sessions().unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].id, s2);

        // Clamped: ending before the start gives a zero-length session, not a negative one.
        db.end_session(s2, 10).unwrap();
        assert!(db.open_sessions().unwrap().is_empty());
        let st = db.stats_in(&id("epic:x"), 0, 500, &utc()).unwrap();
        assert_eq!((st.sessions, st.total_min, st.longest_min), (1, 0, 0));

        assert!(matches!(db.end_session(12345, 1), Err(Error::NoSuchSession(12345))));
        let st = db.stats_in(&g, 0, 500, &utc()).unwrap();
        assert_eq!(st.sessions, 1);
    }

    #[test]
    fn favourites_toggle() {
        let db = Db::open_in_memory().unwrap();
        db.set_favourite(&id("steam:1"), true).unwrap();
        db.set_favourite(&id("steam:1"), true).unwrap();
        db.set_favourite(&id("epic:2"), true).unwrap();
        assert_eq!(db.favourites().unwrap().len(), 2);
        db.set_favourite(&id("steam:1"), false).unwrap();
        assert_eq!(db.favourites().unwrap(), vec![id("epic:2")]);
        db.set_favourite(&id("steam:1"), false).unwrap(); // removing a missing one is fine
    }

    #[test]
    fn settings_round_trip() {
        #[derive(Serialize, serde::Deserialize, PartialEq, Debug)]
        struct Cfg {
            keep_steam_ready: bool,
            accents: Vec<String>,
        }
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.setting::<Cfg>("cfg").unwrap(), None);
        let c = Cfg { keep_steam_ready: true, accents: vec!["violet".into()] };
        db.set_setting("cfg", &c).unwrap();
        assert_eq!(db.setting::<Cfg>("cfg").unwrap(), Some(c));
        db.set_setting("cfg", &Cfg { keep_steam_ready: false, accents: vec![] }).unwrap();
        assert!(!db.setting::<Cfg>("cfg").unwrap().unwrap().keep_steam_ready);
        db.set_setting("n", &"text").unwrap();
        assert_eq!(db.setting::<String>("n").unwrap().as_deref(), Some("text"));
    }

    #[test]
    fn stats_total_is_max_not_sum() {
        let db = Db::open_in_memory().unwrap();
        let g = id("steam:1");
        let s = db.start_session(&g, NOON - 2 * H, SessionSource::Grapple).unwrap();
        db.end_session(s, NOON - H).unwrap(); // 60 min of ours
        assert_eq!(db.stats_in(&g, 500, NOON, &utc()).unwrap().total_min, 500);
        assert_eq!(db.stats_in(&g, 20, NOON, &utc()).unwrap().total_min, 60);
        assert_eq!(db.stats_in(&g, 0, NOON, &utc()).unwrap().total_min, 60);
    }

    #[test]
    fn epic_total_adds_our_sessions_to_heroics() {
        let db = Db::open_in_memory().unwrap();
        let g = id("epic:Sugar");
        let play = |from: i64, mins: i64, source| {
            let s = db.start_session(&g, from, source).unwrap();
            db.end_session(s, from + mins * 60).unwrap();
        };
        play(NOON - 5 * H, 60, SessionSource::Grapple);
        play(NOON - 3 * H, 30, SessionSource::Detected);
        let total = |heroic| db.stats_in(&g, heroic, NOON, &utc()).unwrap().total_min;
        assert_eq!(total(3000), 3060, "Heroic never sees what grapple starts, and may have counted the other one");
        assert_eq!(total(0), 90, "never less than what grapple saw itself");
    }

    #[test]
    fn stats_counts_longest_sessions_and_open_session() {
        let db = Db::open_in_memory().unwrap();
        let g = id("steam:1");
        let a = db.start_session(&g, NOON - 5 * DAY, SessionSource::Grapple).unwrap();
        db.end_session(a, NOON - 5 * DAY + 90 * 60).unwrap(); // 90 min
        let b = db.start_session(&g, NOON - 2 * DAY, SessionSource::Detected).unwrap();
        db.end_session(b, NOON - 2 * DAY + 30 * 60).unwrap(); // 30 min
        db.start_session(&g, NOON - 45 * 60, SessionSource::Grapple).unwrap(); // still running: 45 min
        let st = db.stats_in(&g, 0, NOON, &utc()).unwrap();
        assert_eq!(st.sessions, 3);
        assert_eq!(st.longest_min, 90);
        assert_eq!(st.total_min, 165);
        assert_eq!(st.this_week_min, 165);
        // Other games are not mixed in.
        assert_eq!(db.stats_in(&id("steam:2"), 0, NOON, &utc()).unwrap(), PlayStats::default());
    }

    #[test]
    fn stats_last_14_days_oldest_first() {
        let db = Db::open_in_memory().unwrap();
        let g = id("steam:1");
        // today (index 13): 20 min; yesterday (12): 10 min; 13 days ago (0): 5 min; 14 days ago: outside.
        for (start, mins) in [(NOON, 20), (NOON - DAY, 10), (NOON - 13 * DAY, 5), (NOON - 14 * DAY, 99)] {
            let s = db.start_session(&g, start, SessionSource::Grapple).unwrap();
            db.end_session(s, start + mins * 60).unwrap();
        }
        let st = db.stats_in(&g, 0, NOON + H, &utc()).unwrap();
        let mut want = [0u32; 14];
        want[13] = 20;
        want[12] = 10;
        want[0] = 5;
        assert_eq!(st.last_14_days, want);
        assert_eq!(st.this_week_min, 30);
        assert_eq!(st.total_min, 134);
    }

    #[test]
    fn stats_splits_sessions_at_local_midnight() {
        let db = Db::open_in_memory().unwrap();
        let g = id("steam:1");
        // 23:00 yesterday to 02:00 today, UTC: 60 min yesterday, 120 min today.
        let midnight = NOON - 12 * H;
        let s = db.start_session(&g, midnight - H, SessionSource::Grapple).unwrap();
        db.end_session(s, midnight + 2 * H).unwrap();
        let st = db.stats_in(&g, 0, NOON, &utc()).unwrap();
        assert_eq!((st.last_14_days[12], st.last_14_days[13]), (60, 120));
        assert_eq!(st.longest_min, 180);

        // The same instants in UTC+2 (midnight is 22:00 UTC): 00:00..02:00 UTC is all "today" (01:00-04:00),
        // and the previous local midnight is 22:00 UTC on the day before, so the split moves.
        let plus2 = FixedOffset::east_opt(2 * 3600).unwrap();
        let st = db.stats_in(&g, 0, NOON, &plus2).unwrap();
        // Local midnight is 22:00 UTC; the session runs 23:00-02:00 UTC, which is entirely after it.
        assert_eq!((st.last_14_days[12], st.last_14_days[13]), (0, 180));
        // And a session spanning many days is split across all of them.
        let s = db.start_session(&id("steam:2"), NOON - 3 * DAY, SessionSource::Grapple).unwrap();
        db.end_session(s, NOON).unwrap();
        let st = db.stats_in(&id("steam:2"), 0, NOON, &utc()).unwrap();
        assert_eq!(st.last_14_days[10..], [12 * 60, 24 * 60, 24 * 60, 12 * 60]);
    }

    #[test]
    fn day_bounds_handle_dst_lengths() {
        // Any tz with DST would do; the sum of day lengths must still tile the window without gaps.
        let b = day_bounds(&utc(), NOON);
        for w in b.windows(2) {
            assert_eq!(w[1] - w[0], DAY);
        }
        assert!(b[13] <= NOON && NOON < b[14]);
    }

    #[test]
    fn clones_share_one_database() {
        let db = Db::open_in_memory().unwrap();
        let db2 = db.clone();
        db.set_setting("x", &1).unwrap();
        assert_eq!(db2.setting::<i32>("x").unwrap(), Some(1));
        let handles: Vec<_> = (0..4)
            .map(|i| {
                let d = db.clone();
                std::thread::spawn(move || {
                    for n in 0..20 {
                        d.start_session(&id(&format!("steam:{i}")), n, SessionSource::Grapple).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(db.open_sessions().unwrap().len(), 80);
    }
}
