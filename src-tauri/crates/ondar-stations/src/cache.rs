//! The SQLite cache: countries and per-country station lists with their fetch time, plus the
//! favourites and recents tables the store (`store.rs`) uses. One connection, owned by the
//! service's DB thread; never touched from anywhere else.
//!
//! What the cache decides: whether a stored list is **fresh** (within its TTL) or **expired**.
//! What it never does: drop an expired list — an expired list is served while a refresh runs
//! (stale-while-revalidate, plan F5) and with no age ceiling when the network is down (G3).
//! The service orchestrates the fetches; this module reads and writes.
//!
//! TTLs, from the census: radio-browser rechecks every station roughly daily (`lastchecktime`
//! age p50 13–18 h), so 24 h for a list tracks the data's own cadence; the countries list
//! changes by units, so 7 days.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, params};

use crate::directory_file::{self, DirectoryMeta};
use crate::model::{Country, CountryGroup, Station};

/// How long a stored countries list is fresh, seconds: 7 days (`.claude/rules/stations.md`).
pub const TTL_COUNTRIES: i64 = 7 * 24 * 3600;
/// How long a stored station list is fresh, seconds: 24 h; an expired one is still served.
pub const TTL_STATIONS: i64 = 24 * 3600;
/// How long the whole directory is fresh, seconds: 7 days (M5a part 2, decision 3: on demand,
/// at most weekly), counted from its last check (a landing or a 304).
pub const TTL_DIRECTORY: i64 = 7 * 24 * 3600;

/// Unix seconds. Injected so the TTL tests use a fake clock, never `sleep`.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// The wall clock as a [`Clock`]: Unix seconds now, 0 before the epoch.
pub fn system_clock() -> Clock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            // saturates at i64::MAX: a clock past the year 292 billion reads as "far future"
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
    })
}

/// Why a cache read or write failed.
#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    /// SQLite refused the statement or the database.
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// A stored row's JSON did not parse back into a [`Station`].
    #[error("stored station is not valid JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// A directory file could not be written, renamed or removed.
    #[error("directory file: {0}")]
    Io(#[from] std::io::Error),
    /// The directory swap could not run: no directory folder was given, or no staging file.
    #[error("directory swap: {0}")]
    Swap(&'static str),
}

/// A stored list with its age. `expired` is the cache's one judgement: `age_secs >= ttl`.
#[derive(Debug, Clone, PartialEq)]
pub struct Stored<T> {
    /// The stored list.
    pub items: T,
    /// When it was fetched, Unix seconds.
    pub fetched_at: i64,
    /// Its age now, seconds (0 if the clock went back).
    pub age_secs: u64,
    /// Whether its age has reached the TTL; an expired list is served and refreshed behind.
    pub expired: bool,
}

impl<T> Stored<T> {
    /// What a list looks like the moment it was written: age 0, not expired. The service
    /// answers a fetch's waiters from this rather than re-reading what it just stored.
    pub fn just_fetched(items: T, fetched_at: i64) -> Stored<T> {
        Stored {
            items,
            fetched_at,
            age_secs: 0,
            expired: false,
        }
    }
}

/// The SQLite cache and store: the countries list, each country's ranked station list, the
/// favourites and the recents, behind one connection; owned by the service's DB thread.
pub struct Cache {
    conn: Connection,
    clock: Clock,
    /// The folder holding `directory.sqlite` (the app's cache directory), once
    /// [`Cache::open_directory`] was called; `None` runs with no directory.
    directory_dir: Option<PathBuf>,
}

/// Schema steps, applied in order inside one transaction each; `PRAGMA user_version` is the
/// count applied. Append, never edit: an installed database at version n runs steps n.. only.
const MIGRATIONS: &[&str] = &[
    // v1 — M3a. `station_json` is the whole `Station` (the boundary type), so a favourite stays
    // playable after its country list is replaced or it drops out of the cap; the columns beside
    // it are what lists and a local search need without parsing the blob.
    "CREATE TABLE countries (
        code TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        station_count INTEGER NOT NULL,
        fetched_at INTEGER NOT NULL
    );
    CREATE TABLE station_lists (
        cc TEXT PRIMARY KEY,
        fetched_at INTEGER NOT NULL,
        source_rows INTEGER NOT NULL,
        kept_rows INTEGER NOT NULL
    );
    CREATE TABLE stations (
        uuid TEXT NOT NULL,
        cc TEXT NOT NULL,
        rank INTEGER NOT NULL,
        name TEXT NOT NULL,
        url TEXT NOT NULL,
        votes INTEGER NOT NULL,
        station_json TEXT NOT NULL,
        PRIMARY KEY (cc, uuid)
    );
    CREATE INDEX stations_cc_rank ON stations (cc, rank);
    CREATE TABLE favourites (
        uuid TEXT PRIMARY KEY,
        added_at INTEGER NOT NULL,
        station_json TEXT NOT NULL
    );
    CREATE TABLE recents (
        uuid TEXT PRIMARY KEY,
        played_at INTEGER NOT NULL,
        station_json TEXT NOT NULL
    );",
    // v2 — M3b commit 5 (review F3). The click endpoint looks a played station up by uuid alone
    // (the shell has only the id the page handed to `play`); the primary key is `(cc, uuid)`,
    // so without this the lookup on the play path is a scan of every cached list.
    "CREATE INDEX IF NOT EXISTS stations_uuid ON stations (uuid);",
    // v3 — M4c (D3). `Station.state` is new and lists stored before it carry none, so every
    // stored list is **expired, never deleted**: served at once as `Cached` with a refresh, and
    // `state` arrives with the refresh. Favourites and recents keep their rows and read `state`
    // as `""` (its serde default). Runs once: `user_version` 3 skips it.
    "UPDATE station_lists SET fetched_at = 0;",
    // v4 — M5a part 2 (P5 (c)). The directory lives in its own file (`directory_file.rs`); the
    // main file keeps only when it was last checked (a landing or a 304), for the 7-day rule.
    // The directory's `gen` and `ETag` are the directory file's own `meta`.
    "CREATE TABLE directory_check (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        checked_at INTEGER NOT NULL
    );",
];

impl Cache {
    /// Open (or create) the database at `path` and bring it to the current schema.
    pub fn open(path: &Path, clock: Clock) -> Result<Cache, CacheError> {
        let conn = Connection::open(path)?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")?;
        Self::with_connection(conn, clock)
    }

    /// An in-memory database, for tests.
    pub fn in_memory(clock: Clock) -> Result<Cache, CacheError> {
        Self::with_connection(Connection::open_in_memory()?, clock)
    }

    fn with_connection(mut conn: Connection, clock: Clock) -> Result<Cache, CacheError> {
        migrate(&mut conn)?;
        Ok(Cache {
            conn,
            clock,
            directory_dir: None,
        })
    }

    /// The database's `user_version`: the number of migrations applied.
    pub fn schema_version(&self) -> Result<u32, CacheError> {
        Ok(self
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))?)
    }

    pub(crate) fn now(&self) -> i64 {
        (self.clock)()
    }

    /// The store (`store.rs`) shares the connection: favourites and recents live in the same
    /// file, on the same thread.
    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    fn stored<T>(&self, items: T, fetched_at: i64, ttl: i64) -> Stored<T> {
        let age = (self.now() - fetched_at).max(0);
        Stored {
            items,
            fetched_at,
            // a negative age (the clock went back) reads as 0, never as a huge number
            age_secs: u64::try_from(age).unwrap_or(0),
            expired: age >= ttl,
        }
    }

    /// The countries list, if one was ever stored, in the order stored (radio-browser serves it
    /// by ISO code, not by name, F4). Rows read back in the main group: the group and the order
    /// are applied after the cache, by [`crate::country_table::arrange`], so a list stored by an
    /// earlier version comes out grouped too.
    pub fn countries(&self) -> Result<Option<Stored<Vec<Country>>>, CacheError> {
        let fetched_at: Option<i64> = self
            .conn
            .query_row("SELECT MIN(fetched_at) FROM countries", [], |r| r.get(0))
            .optional()?
            .flatten();
        let Some(fetched_at) = fetched_at else {
            return Ok(None);
        };
        let mut stmt = self
            .conn
            .prepare("SELECT code, name, station_count FROM countries ORDER BY rowid")?;
        let items = stmt
            .query_map([], |r| {
                Ok(Country {
                    code: r.get(0)?,
                    name: r.get(1)?,
                    group: CountryGroup::Main,
                    station_count: r.get(2)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Some(self.stored(items, fetched_at, TTL_COUNTRIES)))
    }

    /// Replace the countries list in one transaction.
    pub fn put_countries(&mut self, items: &[Country], fetched_at: i64) -> Result<(), CacheError> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM countries", [])?;
        {
            let mut ins = tx.prepare("INSERT INTO countries (code, name, station_count, fetched_at) VALUES (?1, ?2, ?3, ?4)")?;
            for c in items {
                ins.execute(params![c.code, c.name, c.station_count, fetched_at])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The published `station_count` for a code, for the truncation guard's `expected`.
    pub fn station_count(&self, cc: &str) -> Result<Option<u32>, CacheError> {
        Ok(self
            .conn
            .query_row(
                "SELECT station_count FROM countries WHERE code = ?1",
                [cc],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// One country's ranked list, if stored, in rank order.
    pub fn stations(&self, cc: &str) -> Result<Option<Stored<Vec<Station>>>, CacheError> {
        let fetched_at: Option<i64> = self
            .conn
            .query_row(
                "SELECT fetched_at FROM station_lists WHERE cc = ?1",
                [cc],
                |r| r.get(0),
            )
            .optional()?;
        let Some(fetched_at) = fetched_at else {
            return Ok(None);
        };
        let mut stmt = self
            .conn
            .prepare("SELECT station_json FROM stations WHERE cc = ?1 ORDER BY rank")?;
        let rows = stmt
            .query_map([cc], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let items = rows
            .iter()
            .map(|j| serde_json::from_str::<Station>(j))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Some(self.stored(items, fetched_at, TTL_STATIONS)))
    }

    /// The stored rows of `cc` at `ranks`, in that order; a rank with no row is skipped.
    pub fn stations_by_rank(&self, cc: &str, ranks: &[usize]) -> Result<Vec<Station>, CacheError> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT station_json FROM stations WHERE cc = ?1 AND rank = ?2")?;
        let mut out = Vec::with_capacity(ranks.len());
        for rank in ranks {
            let json: Option<String> = stmt
                .query_row(rusqlite::params![cc, rank], |r| r.get(0))
                .optional()?;
            if let Some(j) = json {
                out.push(serde_json::from_str::<Station>(&j)?);
            }
        }
        Ok(out)
    }

    /// Replace one country's list (already ranked and capped) in one transaction.
    pub fn put_stations(
        &mut self,
        cc: &str,
        ranked: &[Station],
        source_rows: usize,
        fetched_at: i64,
    ) -> Result<(), CacheError> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM stations WHERE cc = ?1", [cc])?;
        {
            let mut ins = tx.prepare(
                "INSERT INTO stations (uuid, cc, rank, name, url, votes, station_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for (rank, s) in ranked.iter().enumerate() {
                ins.execute(params![
                    s.uuid,
                    cc,
                    rank,
                    s.name,
                    s.url,
                    s.votes,
                    serde_json::to_string(s)?
                ])?;
            }
        }
        tx.execute(
            "INSERT INTO station_lists (cc, fetched_at, source_rows, kept_rows) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(cc) DO UPDATE SET fetched_at = excluded.fetched_at, source_rows = excluded.source_rows, kept_rows = excluded.kept_rows",
            params![cc, fetched_at, source_rows, ranked.len()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Local search over every cached list (the offline fallback for `search_stations`): a
    /// substring match on the name, by votes. Case folding is SQLite `LIKE`'s, which is
    /// **ASCII only** (`RÁDIO` does not match `rádio`); proper folding is an M3b decision.
    /// `%`, `_` and `\` in the query are escaped, so they match themselves: until 2026-09-22
    /// they were stripped, `Radio_1` could never be found and a query of `%` became `LIKE '%%'`
    /// — the top 50 of every cached list (`/code-review` finding 9).
    /// A station by uuid from any cached list, else the directory (M5a part 2, P8: a
    /// no-country station, or one newer than its country's list, is recorded too), else the
    /// favourites, else the recents — the snapshot the click endpoint records as a recent (M3b
    /// commit 5). `None` for an id that is not a directory station's.
    pub fn station_by_uuid(&self, uuid: &str) -> Result<Option<Station>, CacheError> {
        let directory = self.directory_attached()?;
        for sql in [
            "SELECT station_json FROM main.stations WHERE uuid = ?1 LIMIT 1",
            "SELECT station_json FROM directory.stations WHERE uuid = ?1 LIMIT 1",
            "SELECT station_json FROM favourites WHERE uuid = ?1",
            "SELECT station_json FROM recents WHERE uuid = ?1",
        ] {
            if !directory && sql.contains("directory.") {
                continue;
            }
            let json: Option<String> = self
                .conn
                .prepare_cached(sql)?
                .query_row([uuid], |r| r.get(0))
                .optional()?;
            if let Some(j) = json {
                return Ok(Some(serde_json::from_str::<Station>(&j)?));
            }
        }
        Ok(None)
    }

    /// Stations stored under any country whose name holds `query` (SQL `LIKE`, case-blind for
    /// ASCII only), the most voted first, at most `limit`: what `search_stations` answers when
    /// the server's search fails.
    pub fn search_local(&self, query: &str, limit: usize) -> Result<Vec<Station>, CacheError> {
        let like = format!("%{}%", like_escape(query.trim()));
        let mut stmt = self.conn.prepare(
            "SELECT station_json FROM stations WHERE name LIKE ?1 ESCAPE '\\' ORDER BY votes DESC LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![like, limit], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .iter()
            .map(|j| serde_json::from_str::<Station>(j))
            .collect::<Result<Vec<_>, _>>()?)
    }
}

/// The directory file (M5a part 2, P5 (c); `directory_file.rs`): attached read-only to this
/// connection as `directory`, swapped by DETACH, rename and ATTACH.
impl Cache {
    /// At open: remember `dir` as the directory folder, delete a leftover staging file, and
    /// attach `directory.sqlite` if it is there. A file that does not attach or whose `meta`
    /// does not read (corrupt, cut) is deleted and the answer is `None`, no directory; so is a
    /// missing file (a purge of the cache folder reads as no directory).
    pub fn open_directory(&mut self, dir: &Path) -> Option<DirectoryMeta> {
        self.directory_dir = Some(dir.to_path_buf());
        if let Err(e) = directory_file::remove_staging(dir) {
            log::warn!(
                "directory: the staging file in {} not removed: {e}",
                dir.display()
            );
        }
        let live = directory_file::live_path(dir);
        if !live.exists() {
            return None;
        }
        match self.attach(&live) {
            Ok(meta) => Some(meta),
            Err(e) => {
                log::warn!(
                    "directory: {} unreadable ({e}); deleted, no directory",
                    live.display()
                );
                if let Err(e) = std::fs::remove_file(&live) {
                    log::warn!("directory: {} not deleted: {e}", live.display());
                }
                None
            }
        }
    }

    /// The directory folder given at open, if any.
    pub fn directory_dir(&self) -> Option<&Path> {
        self.directory_dir.as_deref()
    }

    /// The attached directory's rows at `ranks`, in that order; a rank with no row is skipped.
    pub fn directory_rows_by_rank(&self, ranks: &[usize]) -> Result<Vec<Station>, CacheError> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT station_json FROM directory.stations WHERE rank = ?1")?;
        let mut out = Vec::with_capacity(ranks.len());
        for rank in ranks {
            let json: Option<String> = stmt.query_row([rank], |r| r.get(0)).optional()?;
            if let Some(j) = json {
                out.push(serde_json::from_str::<Station>(&j)?);
            }
        }
        Ok(out)
    }

    /// The attached directory's rows with no country (`cc = ""`), in rank order (P1).
    pub fn directory_no_country(&self) -> Result<Vec<Station>, CacheError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT station_json FROM directory.stations WHERE cc = '' ORDER BY rank",
        )?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .iter()
            .map(|j| serde_json::from_str::<Station>(j))
            .collect::<Result<Vec<_>, _>>()?)
    }

    /// The attached directory's (name, country code) by rank, for building its index on this
    /// thread when the background load has not answered yet.
    pub fn directory_index_rows(&self) -> Result<Vec<(String, String)>, CacheError> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT name, cc FROM directory.stations ORDER BY rank")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Whether a directory file is attached now.
    pub fn directory_attached(&self) -> Result<bool, CacheError> {
        Ok(self
            .conn
            .prepare_cached("SELECT 1 FROM pragma_database_list WHERE name = 'directory'")?
            .query_row([], |_| Ok(()))
            .optional()?
            .is_some())
    }

    /// The attached directory's `meta`, or `None` with no directory.
    pub fn directory_meta(&self) -> Result<Option<DirectoryMeta>, CacheError> {
        if !self.directory_attached()? {
            return Ok(None);
        }
        Ok(Some(self.read_meta()?))
    }

    fn read_meta(&self) -> Result<DirectoryMeta, CacheError> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT gen, fetched_at, etag, source_rows, kept_rows FROM directory.meta WHERE id = 1",
            )?
            .query_row([], |r| {
                Ok(DirectoryMeta {
                    generation: r.get(0)?,
                    fetched_at: r.get(1)?,
                    etag: r.get(2)?,
                    source_rows: r.get(3)?,
                    kept_rows: r.get(4)?,
                })
            })?)
    }

    /// Attach `live` read-only and read its `meta`; on a failed read, detach again.
    fn attach(&self, live: &Path) -> Result<DirectoryMeta, CacheError> {
        self.conn.execute(
            "ATTACH DATABASE ?1 AS directory",
            [directory_file::read_only_uri(live)],
        )?;
        match self.read_meta() {
            Ok(meta) => Ok(meta),
            Err(e) => {
                self.conn.flush_prepared_statement_cache();
                if let Err(d) = self.conn.execute("DETACH DATABASE directory", []) {
                    log::warn!("directory: detach after a failed read: {d}");
                }
                Err(e)
            }
        }
    }

    /// The swap (P5 (c)), steps (a) to (d); the caller installs the folded index (e) and
    /// stamps `checked_at` (f) in the same DB-thread message. (a) flush the statement cache;
    /// (b) DETACH the live file; (c) rename `directory-next.sqlite` over `directory.sqlite`;
    /// (d) ATTACH it and read its `meta`, which is the answer.
    ///
    /// If (b) fails — a statement on `directory.*` mid-iteration or a transaction that read it
    /// (SQLite's `database directory is locked`, measured 2026-12-15) — nothing changes. If (c)
    /// fails, the live file is attached again. If (d) fails, the file is deleted and there is
    /// no directory.
    pub fn swap_directory(&self) -> Result<DirectoryMeta, CacheError> {
        let dir = self
            .directory_dir
            .as_deref()
            .ok_or(CacheError::Swap("no directory folder"))?;
        let next = directory_file::staging_path(dir);
        let live = directory_file::live_path(dir);
        if !next.exists() {
            return Err(CacheError::Swap("no staging file"));
        }
        self.conn.flush_prepared_statement_cache();
        let was_attached = self.directory_attached()?;
        if was_attached {
            self.conn.execute("DETACH DATABASE directory", [])?;
        }
        if let Err(e) = std::fs::rename(&next, &live) {
            if was_attached && let Err(a) = self.attach(&live) {
                log::warn!("directory: re-attach after a failed rename: {a}");
            }
            return Err(e.into());
        }
        match self.attach(&live) {
            Ok(meta) => Ok(meta),
            Err(e) => {
                if let Err(r) = std::fs::remove_file(&live) {
                    log::warn!("directory: {} not deleted: {r}", live.display());
                }
                Err(e)
            }
        }
    }

    /// When the directory was last checked (a landing or a 304), for the 7-day rule.
    pub fn directory_checked_at(&self) -> Result<Option<i64>, CacheError> {
        Ok(self
            .conn
            .query_row(
                "SELECT checked_at FROM directory_check WHERE id = 1",
                [],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Stamp the directory as checked at `at`: after a swap, and alone after a 304 (A3: a 304
    /// moves `checked_at` and nothing else; `gen` and the `ETag` are the file's).
    pub fn touch_directory_check(&self, at: i64) -> Result<(), CacheError> {
        self.conn.execute(
            "INSERT INTO directory_check (id, checked_at) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET checked_at = excluded.checked_at",
            [at],
        )?;
        Ok(())
    }
}

/// Escape SQLite `LIKE`'s metacharacters (and the escape itself) with `\`.
fn like_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Bring `conn` to `MIGRATIONS.len()`: each pending step and the version stamp in one
/// transaction, so a crash mid-step leaves the version untouched and the step reruns whole.
pub fn migrate(conn: &mut Connection) -> Result<(), CacheError> {
    let current: u32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    for (i, step) in MIGRATIONS.iter().enumerate().skip(current as usize) {
        let tx = conn.transaction()?;
        tx.execute_batch(step)?;
        // `MIGRATIONS.len()` is a handful; a count past u32 would be a corrupt table, and
        // `try_from`'s error ends the migration as any other cache error does
        let version = u32::try_from(i + 1)
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        tx.pragma_update(None, "user_version", version)?;
        tx.commit()?;
        log::info!("cache schema migrated to version {}", i + 1);
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::model::Codec;

    /// A settable clock: `(clock, set)`.
    pub fn fake_clock(start: i64) -> (Clock, Arc<Mutex<i64>>) {
        let cell = Arc::new(Mutex::new(start));
        let c = cell.clone();
        (Arc::new(move || *c.lock().unwrap()), cell)
    }

    pub fn st(uuid: &str, votes: i64) -> Station {
        Station {
            uuid: uuid.into(),
            name: format!("Station {uuid}"),
            url: format!("http://{uuid}/"),
            homepage: String::new(),
            favicon: String::new(),
            country_code: "PT".into(),
            codec: Codec::Mp3,
            codec_raw: "MP3".into(),
            bitrate_kbps: Some(128),
            hls: false,
            video: false,
            votes,
            click_count: 0,
            click_trend: 0,
            geo: None,
            state: String::new(),
            last_check_ok: true,
        }
    }

    const T0: i64 = 1_800_000_000;

    #[test]
    fn migrations_are_idempotent_and_versioned() {
        let (clock, _) = fake_clock(T0);
        let cache = Cache::in_memory(clock.clone()).unwrap();
        assert_eq!(cache.schema_version().unwrap(), MIGRATIONS.len() as u32);
        // A v0 database (the version pragma unset) upgrades and is stamped in the same
        // transaction; running again applies nothing (a rerun of step 1 would fail on CREATE
        // TABLE) and keeps the version.
        let mut conn = Connection::open_in_memory().unwrap();
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
                .unwrap(),
            0
        );
        migrate(&mut conn).unwrap();
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
                .unwrap(),
            MIGRATIONS.len() as u32
        );
        migrate(&mut conn).unwrap();
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
                .unwrap(),
            MIGRATIONS.len() as u32
        );
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            tables,
            [
                "countries",
                "directory_check",
                "favourites",
                "recents",
                "station_lists",
                "stations"
            ]
        );
    }

    #[test]
    fn a_stored_list_is_fresh_within_its_ttl_and_expired_one_second_past_it() {
        // The boundary, both sides. Fails if the comparison is inverted, `<=`, or off by the unit.
        let (clock, now) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        cache
            .put_stations("PT", &[st("a", 5), st("b", 3)], 10, T0)
            .unwrap();
        let s = cache.stations("PT").unwrap().unwrap();
        assert_eq!((s.age_secs, s.expired), (0, false));
        assert_eq!(
            s.items.iter().map(|x| x.uuid.as_str()).collect::<Vec<_>>(),
            ["a", "b"],
            "rank order"
        );
        *now.lock().unwrap() = T0 + TTL_STATIONS - 1;
        let s = cache.stations("PT").unwrap().unwrap();
        assert_eq!((s.age_secs, s.expired), ((TTL_STATIONS - 1) as u64, false));
        *now.lock().unwrap() = T0 + TTL_STATIONS;
        assert!(
            cache.stations("PT").unwrap().unwrap().expired,
            "expired at exactly the TTL"
        );
        *now.lock().unwrap() = T0 + TTL_STATIONS + 1;
        let s = cache.stations("PT").unwrap().unwrap();
        assert_eq!((s.age_secs, s.expired), ((TTL_STATIONS + 1) as u64, true));
    }

    #[test]
    fn an_expired_list_is_kept_with_its_true_age_and_no_ceiling() {
        // Nine days old: still there, age reported as nine days. Fails if an age ceiling drops
        // the list or the age is measured from anything but fetched_at.
        let (clock, now) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        cache.put_stations("PT", &[st("a", 1)], 1, T0).unwrap();
        *now.lock().unwrap() = T0 + 9 * 24 * 3600;
        let s = cache.stations("PT").unwrap().expect("no age ceiling");
        assert_eq!(s.age_secs, 9 * 24 * 3600);
        assert!(s.expired);
        assert_eq!(s.fetched_at, T0);
        assert_eq!(s.items.len(), 1);
        assert!(
            cache.stations("ES").unwrap().is_none(),
            "a country never fetched has no list"
        );
    }

    /// Atomic replace: a second `put_stations` replaces the country's rows and its `fetched_at`;
    /// another country's list is untouched.
    #[test]
    fn put_replaces_the_list_atomically_and_updates_the_fetch_time() {
        let (clock, _) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        cache
            .put_stations("PT", &[st("a", 1), st("b", 1)], 2, T0)
            .unwrap();
        cache
            .put_stations("PT", &[st("c", 1)], 5, T0 + 100)
            .unwrap();
        let s = cache.stations("PT").unwrap().unwrap();
        assert_eq!(
            s.items.iter().map(|x| x.uuid.as_str()).collect::<Vec<_>>(),
            ["c"]
        );
        assert_eq!(s.fetched_at, T0 + 100);
        // Another country's list is untouched.
        cache.put_stations("ES", &[st("z", 1)], 1, T0).unwrap();
        cache.put_stations("PT", &[], 0, T0 + 200).unwrap();
        assert_eq!(cache.stations("ES").unwrap().unwrap().items.len(), 1);
    }

    /// Countries round trip: the list with its `station_count` per code (`None` for an unknown
    /// code), absent before a put, fresh after it, expired at `TTL_COUNTRIES`.
    #[test]
    fn countries_round_trip_with_their_ttl_and_station_count() {
        let (clock, now) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        assert!(cache.countries().unwrap().is_none());
        let cs = vec![
            Country {
                code: "PT".into(),
                name: "Portugal".into(),
                group: CountryGroup::Main,
                station_count: 371,
            },
            Country {
                code: "MT".into(),
                name: "Malta".into(),
                group: CountryGroup::Main,
                station_count: 14,
            },
        ];
        cache.put_countries(&cs, T0).unwrap();
        let c = cache.countries().unwrap().unwrap();
        assert_eq!(c.items, cs);
        assert!(!c.expired);
        assert_eq!(cache.station_count("PT").unwrap(), Some(371));
        assert_eq!(cache.station_count("XX").unwrap(), None);
        *now.lock().unwrap() = T0 + TTL_COUNTRIES;
        assert!(cache.countries().unwrap().unwrap().expired);
    }

    #[test]
    fn local_search_matches_like_metacharacters_literally() {
        // Finding 9. Fails on the stripping code: `Radio_1` became `%Radio1%` (no hit), and a
        // bare `%` became `%%` (every row).
        let (clock, _) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        let mut a = st("a", 9);
        a.name = "Radio_1".into();
        let mut b = st("b", 5);
        b.name = "Radio 100% Hits".into();
        let mut c = st("c", 7);
        c.name = "Bay".into();
        cache.put_stations("PT", &[a, b, c], 3, T0).unwrap();
        let ids = |q: &str| {
            cache
                .search_local(q, 10)
                .unwrap()
                .iter()
                .map(|s| s.uuid.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids("Radio_1"), ["a"]);
        assert_eq!(
            ids("_"),
            ["a"],
            "an underscore is a character, not a wildcard"
        );
        assert_eq!(
            ids("%"),
            ["b"],
            "a percent sign is a character, not a wildcard"
        );
        assert_eq!(ids("100%"), ["b"]);
        assert!(
            ids("\\").is_empty(),
            "the escape character matches only itself"
        );
        assert_eq!(ids("radio"), ["a", "b"], "ASCII case folded, by votes");
    }

    /// Local search: a case-insensitive substring match over every cached list, by votes.
    #[test]
    fn local_search_is_a_case_insensitive_substring_over_every_cached_list() {
        let (clock, _) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        let mut a = st("a", 9);
        a.name = "Rádio Comercial".into();
        let mut b = st("b", 3);
        b.name = "RÁDIO Renascença".into();
        let mut c = st("c", 7);
        c.name = "Bay".into();
        cache.put_stations("PT", &[a, b], 2, T0).unwrap();
        cache.put_stations("MT", &[c], 1, T0).unwrap();
        let hits = cache.search_local("comercial", 10).unwrap();
        assert_eq!(
            hits.iter().map(|s| s.uuid.as_str()).collect::<Vec<_>>(),
            ["a"]
        );
        let hits = cache.search_local("r", 10).unwrap();
        assert_eq!(
            hits.iter().map(|s| s.uuid.as_str()).collect::<Vec<_>>(),
            ["a", "b"],
            "by votes, across countries; SQLite LIKE folds ASCII case"
        );
    }

    /// M3b commit 5 (F6 test 13, review F3): v2 adds the uuid index; a v1 database migrates to
    /// it, a second `migrate` is a no-op, and the lookup finds a row under any country. Fails
    /// if the index, the step or the lookup is missing.
    #[test]
    fn migration_v2_adds_the_uuid_index_and_the_lookup_uses_any_country() {
        let (clock, _) = fake_clock(T0);
        let mut conn = Connection::open_in_memory().unwrap();
        // Bring the connection to v1 only, as an installed M3a database is.
        let tx = conn.transaction().unwrap();
        tx.execute_batch(MIGRATIONS[0]).unwrap();
        tx.pragma_update(None, "user_version", 1u32).unwrap();
        tx.commit().unwrap();
        migrate(&mut conn).unwrap();
        let version: u32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, MIGRATIONS.len() as u32);
        let indexed: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'stations_uuid'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(indexed, 1, "the uuid index exists");
        migrate(&mut conn).unwrap();
        let again: u32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(again, MIGRATIONS.len() as u32, "idempotent");

        let mut cache = Cache::with_connection(conn, clock).unwrap();
        cache.put_stations("DE", &[st("u1", 5)], 344, T0).unwrap();
        assert_eq!(
            cache.station_by_uuid("u1").unwrap().map(|s| s.uuid),
            Some("u1".to_string()),
            "found under DE without knowing the country"
        );
        assert_eq!(cache.station_by_uuid("nope").unwrap(), None);
    }

    /// M4c (D3, the chat's amendment 4): v3 **expires** every stored list (`fetched_at = 0`) and
    /// deletes nothing. A v2 database holding a list and a favourite written before `state`
    /// existed (their JSON has no `state` key) migrates to 3: the list is still served, expired,
    /// with its rows in rank order; the stations and the favourite read back with `state == ""`.
    /// A second `migrate` changes nothing: a list stored after v3 keeps its `fetched_at`.
    /// Fails if the step is missing (version 2, the list fresh), deletes lists or rows (`None`,
    /// fewer items), reruns on a v3 database (the later list's `fetched_at` back to 0), or if
    /// `Station.state` loses its serde default (the old JSON no longer parses).
    #[test]
    fn migration_v3_expires_stored_lists_and_keeps_favourites() {
        let (clock, _) = fake_clock(T0);
        let mut conn = Connection::open_in_memory().unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute_batch(MIGRATIONS[0]).unwrap();
        tx.execute_batch(MIGRATIONS[1]).unwrap();
        tx.pragma_update(None, "user_version", 2u32).unwrap();
        tx.commit().unwrap();
        // A station as v2 stored it: today's JSON with the `state` key removed.
        let v2_json = |s: &Station| {
            let mut v = serde_json::to_value(s).unwrap();
            assert!(v.as_object_mut().unwrap().remove("state").is_some());
            v.to_string()
        };
        let fetched = T0 - 3600;
        for (rank, uuid) in ["a", "b"].iter().enumerate() {
            let s = st(uuid, 10 - rank as i64);
            conn.execute(
                "INSERT INTO stations (uuid, cc, rank, name, url, votes, station_json) VALUES (?1, 'PT', ?2, ?3, ?4, ?5, ?6)",
                params![s.uuid, rank as i64, s.name, s.url, s.votes, v2_json(&s)],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO station_lists (cc, fetched_at, source_rows, kept_rows) VALUES ('PT', ?1, 2, 2)",
            [fetched],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO favourites (uuid, added_at, station_json) VALUES ('f', ?1, ?2)",
            params![fetched, v2_json(&st("f", 1))],
        )
        .unwrap();

        let mut cache = Cache::with_connection(conn, clock).unwrap();
        // the latest version (v4 since M5a part 2): v3's step ran, and the later ones after it
        assert_eq!(cache.schema_version().unwrap(), MIGRATIONS.len() as u32);
        let pt = cache.stations("PT").unwrap().expect("the list is kept");
        assert_eq!(pt.fetched_at, 0);
        assert!(pt.expired && pt.age_secs >= TTL_STATIONS as u64);
        assert_eq!(
            pt.items.iter().map(|s| s.uuid.as_str()).collect::<Vec<_>>(),
            ["a", "b"],
            "rows intact, rank order"
        );
        assert!(pt.items.iter().all(|s| s.state.is_empty()));
        let favs = crate::store::list_favourites(&cache).unwrap();
        assert_eq!(
            favs.iter()
                .map(|s| (s.uuid.as_str(), s.state.as_str()))
                .collect::<Vec<_>>(),
            [("f", "")]
        );

        cache.put_stations("ES", &[st("e", 1)], 1, T0).unwrap();
        migrate(&mut cache.conn).unwrap();
        assert_eq!(
            cache.schema_version().unwrap(),
            MIGRATIONS.len() as u32,
            "idempotent"
        );
        assert_eq!(cache.stations("ES").unwrap().unwrap().fetched_at, T0);
    }

    // ---- M5a part 2, commit 2: the directory file (P5 (c), A2, A3, P8) ----

    use crate::directory_file::{self, DirectoryMeta, build, build_cut};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let dir = std::env::temp_dir().join(format!(
            "ondar-directory-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Round `round`'s directory: 40 stations whose rank order differs every round (rotated by
    /// `round`), so a read of the wrong file's rows shows.
    fn directory_rows(round: usize) -> Vec<Station> {
        let mut rows: Vec<Station> = (0..40)
            .map(|i| {
                let mut s = st(&format!("d{i:02}"), 100 - i64::from(i));
                s.country_code = if i % 10 == 0 {
                    String::new()
                } else {
                    "FR".into()
                };
                s
            })
            .collect();
        rows.rotate_left(round * 7 % 40);
        rows
    }

    fn meta(generation: i64) -> DirectoryMeta {
        DirectoryMeta {
            generation,
            fetched_at: T0 + generation,
            etag: Some(format!("\"e{generation}\"")),
            source_rows: 41,
            kept_rows: 40,
        }
    }

    fn uuids(rows: &[Station]) -> Vec<String> {
        rows.iter().map(|s| s.uuid.clone()).collect()
    }

    /// The attached directory's uuids in rank order; empty with no directory.
    fn directory_uuids(cache: &Cache) -> Vec<String> {
        if !cache.directory_attached().unwrap() {
            return Vec::new();
        }
        cache
            .conn()
            .prepare("SELECT uuid FROM directory.stations ORDER BY rank")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }

    /// A2 and P5 (c): three refreshes in a row, each first cut midway (a partial
    /// `directory-next.sqlite`, no `meta`) and then completed, on two folders (the data folder
    /// holding `ondar.sqlite`, the cache folder holding the directory).
    ///
    /// After every cut, a reopen deletes the staging file and the live directory reads whole,
    /// with the previous round's `gen` and rows (none in round 1). After every swap: `gen` is the
    /// round's; the rows are the round's, in its order; the data folder holds `ondar.sqlite`
    /// (and its `-wal`/`-shm`) and nothing of the directory; the cache folder holds
    /// `directory.sqlite` alone; the file has no free page and is the size of a fresh build of
    /// the same rows; the uuid lookup's plan uses `stations_uuid`.
    ///
    /// This is commit 2's named mutation: a build in place into `directory.sqlite` (no staging
    /// file, no rename) leaves a partial live directory after round 2's cut, and the
    /// "whole after the cut" assert fails.
    #[test]
    fn three_refreshes_each_cut_midway_then_completed() {
        let data = temp_dir("data");
        let dir = temp_dir("cache");
        let fresh = temp_dir("fresh");
        let db = data.join("ondar.sqlite");
        let (clock, _) = fake_clock(T0);
        let mut cache = Cache::open(&db, clock.clone()).unwrap();
        assert_eq!(cache.open_directory(&dir), None);
        let mut prev: Option<(DirectoryMeta, Vec<String>)> = None;
        for round in 1..=3_usize {
            let rows = directory_rows(round);
            let m = meta(round as i64);

            build_cut(&dir, &rows, &m, 17).unwrap();
            assert!(directory_file::staging_path(&dir).exists());
            drop(cache);
            cache = Cache::open(&db, clock.clone()).unwrap();
            let reopened = cache.open_directory(&dir);
            assert!(
                !directory_file::staging_path(&dir).exists(),
                "round {round}: the cut staging file is deleted at open"
            );
            assert_eq!(
                (reopened, directory_uuids(&cache)),
                prev.clone()
                    .map_or((None, Vec::new()), |(m, u)| (Some(m), u)),
                "round {round}: the live directory is whole after the cut"
            );

            build(&dir, &rows, &m).unwrap();
            let swapped = cache.swap_directory().unwrap();
            cache.touch_directory_check(T0 + round as i64).unwrap();
            assert_eq!(swapped, m, "round {round}");
            assert_eq!(directory_uuids(&cache), uuids(&rows), "round {round}");
            let data_names = names(&data);
            assert!(data_names.contains(&"ondar.sqlite".to_string()));
            assert!(
                data_names
                    .iter()
                    .all(|n| ["ondar.sqlite", "ondar.sqlite-wal", "ondar.sqlite-shm"]
                        .contains(&n.as_str())),
                "{data_names:?}"
            );
            assert_eq!(names(&dir), [directory_file::LIVE], "round {round}");
            let live = directory_file::live_path(&dir);
            let check = Connection::open(&live).unwrap();
            let free: i64 = check
                .pragma_query_value(None, "freelist_count", |r| r.get(0))
                .unwrap();
            assert_eq!(free, 0, "round {round}: no free page");
            drop(check);
            let fresh_file = build(&fresh, &rows, &m).unwrap();
            assert_eq!(
                std::fs::metadata(&live).unwrap().len(),
                std::fs::metadata(&fresh_file).unwrap().len(),
                "round {round}: the size of a fresh build"
            );
            let plan: Vec<String> = cache
                .conn()
                .prepare("EXPLAIN QUERY PLAN SELECT station_json FROM directory.stations WHERE uuid = ?1")
                .unwrap()
                .query_map(["d01"], |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert!(plan.iter().any(|d| d.contains("stations_uuid")), "{plan:?}");
            prev = Some((m, uuids(&rows)));
        }
        assert_eq!(cache.directory_checked_at().unwrap(), Some(T0 + 3));
    }

    /// The DETACH facts measured on 2026-12-15 (scratch test, rusqlite 0.41.1), pinned. A swap
    /// with a `prepare_cached` statement on `directory.*` idle in the cache succeeds, and the
    /// same cached SQL then reads the new file. A swap attempted while a statement on
    /// `directory.*` is mid-iteration fails with SQLite's "locked" and changes nothing: the
    /// live file, the attachment and `gen` stay, and the staging file is left for the next
    /// build to delete; the swap then succeeds once the statement is gone. Fails if the swap
    /// renames before a successful DETACH (the live file would change under a failed swap).
    #[test]
    fn detach_succeeds_with_idle_cached_statements_and_fails_mid_iteration() {
        let dir = temp_dir("detach");
        let (clock, _) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        assert_eq!(cache.open_directory(&dir), None);
        build(&dir, &directory_rows(1), &meta(1)).unwrap();
        cache.swap_directory().unwrap();
        let read_gen = |c: &Cache| -> i64 {
            c.conn()
                .prepare_cached("SELECT gen FROM directory.meta")
                .unwrap()
                .query_row([], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(read_gen(&cache), 1);

        build(&dir, &directory_rows(2), &meta(2)).unwrap();
        cache
            .swap_directory()
            .expect("idle cached statements do not block DETACH");
        assert_eq!(read_gen(&cache), 2, "the cached SQL reads the new file");

        build(&dir, &directory_rows(3), &meta(3)).unwrap();
        {
            let mut stmt = cache
                .conn()
                .prepare("SELECT uuid FROM directory.stations ORDER BY rank")
                .unwrap();
            let mut rows = stmt.query([]).unwrap();
            let first: String = rows.next().unwrap().unwrap().get(0).unwrap();
            assert_eq!(first, uuids(&directory_rows(2))[0]);
            let err = cache.swap_directory().expect_err("DETACH mid-iteration");
            assert!(err.to_string().contains("locked"), "{err}");
        }
        assert!(cache.directory_attached().unwrap());
        assert_eq!(cache.directory_meta().unwrap(), Some(meta(2)));
        assert_eq!(directory_uuids(&cache), uuids(&directory_rows(2)));
        assert!(directory_file::staging_path(&dir).exists());
        assert_eq!(cache.swap_directory().unwrap(), meta(3));
    }

    /// A3: a 304 stamps `checked_at` and nothing else; `gen` and the `ETag` are the file's and
    /// stay. Fails if the stamp touched the directory's `meta`.
    #[test]
    fn a_304_moves_checked_at_only() {
        let dir = temp_dir("304");
        let (clock, _) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        cache.open_directory(&dir);
        assert_eq!(cache.directory_checked_at().unwrap(), None);
        build(&dir, &directory_rows(1), &meta(1)).unwrap();
        cache.swap_directory().unwrap();
        cache.touch_directory_check(T0).unwrap();
        cache.touch_directory_check(T0 + 7 * 24 * 3600).unwrap();
        assert_eq!(
            cache.directory_checked_at().unwrap(),
            Some(T0 + 7 * 24 * 3600)
        );
        assert_eq!(cache.directory_meta().unwrap(), Some(meta(1)));
    }

    /// A corrupt `directory.sqlite` at open is deleted and reads as no directory, and the cache
    /// opens and works regardless; a file removed between launches (a purge of the cache
    /// folder) reads as no directory too, and a later build lands. Fails if a bad file is kept
    /// attached or fails the open.
    #[test]
    fn a_corrupt_or_purged_directory_reads_as_none() {
        let dir = temp_dir("corrupt");
        let live = directory_file::live_path(&dir);
        std::fs::write(
            &live,
            b"not a database, just bytes long enough to look like a header....",
        )
        .unwrap();
        let (clock, _) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock.clone()).unwrap();
        assert_eq!(cache.open_directory(&dir), None);
        assert!(!live.exists(), "the corrupt file is deleted");
        assert!(!cache.directory_attached().unwrap());
        cache.put_stations("PT", &[st("a", 1)], 1, T0).unwrap();
        assert!(cache.stations("PT").unwrap().is_some(), "the cache works");

        build(&dir, &directory_rows(1), &meta(1)).unwrap();
        cache.swap_directory().unwrap();
        drop(cache);
        std::fs::remove_file(&live).unwrap();
        let mut cache = Cache::in_memory(clock).unwrap();
        assert_eq!(cache.open_directory(&dir), None, "purged: no directory");
        build(&dir, &directory_rows(2), &meta(1)).unwrap();
        assert_eq!(cache.swap_directory().unwrap(), meta(1));
        assert_eq!(directory_uuids(&cache), uuids(&directory_rows(2)));
    }

    /// P8: a station only the directory holds is found by uuid (after the country lists,
    /// before the favourites and recents), and a country list's copy wins over the
    /// directory's. Fails if the directory is not in the chain, or comes first.
    #[test]
    fn station_by_uuid_reads_the_directory_after_the_country_lists() {
        let dir = temp_dir("p8");
        let (clock, _) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        cache.open_directory(&dir);
        assert_eq!(cache.station_by_uuid("d03").unwrap(), None);
        build(&dir, &directory_rows(1), &meta(1)).unwrap();
        cache.swap_directory().unwrap();
        let found = cache
            .station_by_uuid("d03")
            .unwrap()
            .expect("directory-only");
        assert_eq!(
            (found.uuid.as_str(), found.country_code.as_str()),
            ("d03", "FR")
        );
        let mut listed = st("d03", 1);
        listed.name = "From the PT list".into();
        cache.put_stations("PT", &[listed], 1, T0).unwrap();
        assert_eq!(
            cache.station_by_uuid("d03").unwrap().unwrap().name,
            "From the PT list"
        );
    }
}
