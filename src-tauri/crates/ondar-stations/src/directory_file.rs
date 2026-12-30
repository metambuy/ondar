//! The station directory's own SQLite file (M5a part 2, P5 (c); ONDAR.md, "M5a part 2").
//!
//! The whole radio-browser directory (68 625 stations, 51 MB stored, 2026-12-14) lives apart
//! from `ondar.sqlite`, in the app's cache directory (`~/Library/Caches/<identifier>`, out of
//! Time Machine; Martín, 2026-12-15). Each refresh **builds a fresh file** beside the live one,
//! `directory-next.sqlite`, on its own connection, off the stations DB thread; the DB thread then
//! swaps it in by DETACH, an atomic `rename(2)` and ATTACH ([`crate::cache::Cache::swap_directory`]).
//!
//! Why a file of its own, written fresh, and not a table in the main file swapped by RENAME: the
//! main file sets no `auto_vacuum`, so the old table's pages stay on SQLite's freelist; measured
//! on 2026-12-15, one stage-swap-drop cycle grew a 50.9 MB file to 93.7 MB with 12 428 free
//! pages, flat after (≈ 2 × the directory for good). A file written fresh and replaced whole
//! has no freed pages, and the 68 k-row write never holds the DB thread.
//!
//! The build writes with `journal_mode = OFF` and `synchronous = OFF`: a crash mid-build leaves
//! a corrupt staging file, which nothing reads and the next open or build deletes. The file is
//! closed and `fsync`ed before the rename.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, params};

use crate::cache::CacheError;
use crate::directory::IndexStream;
use crate::model::Station;

/// The live directory's file name, in the directory folder.
pub const LIVE: &str = "directory.sqlite";
/// The staging file a build writes and the swap renames over [`LIVE`].
pub const STAGING: &str = "directory-next.sqlite";

/// What a directory file says about itself (its `meta` row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryMeta {
    /// The swap counter `gen` (A3): the live file's + 1 at each build, never moved by a 304.
    /// (`gen` is a reserved word in Rust 2024; the column is `gen`.)
    pub generation: i64,
    /// When the rows were fetched, Unix seconds.
    pub fetched_at: i64,
    /// The answer's `ETag`, for the next request's `If-None-Match`.
    pub etag: Option<String>,
    /// The rows radio-browser served.
    pub source_rows: i64,
    /// The rows kept after [`crate::filter::rank`].
    pub kept_rows: i64,
}

/// The live file in `dir`.
pub fn live_path(dir: &Path) -> PathBuf {
    dir.join(LIVE)
}

/// The staging file in `dir`.
pub fn staging_path(dir: &Path) -> PathBuf {
    dir.join(STAGING)
}

/// Delete a leftover staging file, if any: what a cut build leaves (at open, and before a
/// build). A missing file is not an error.
pub fn remove_staging(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(staging_path(dir)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Build `directory-next.sqlite` in `dir` from `ranked` (already ranked, in rank order, with
/// their stored country codes) and `meta`, closed and synced; returns its path. Any earlier
/// staging file is deleted first, and `dir` is created if it is gone. Runs off the DB thread: it
/// opens its own connection.
pub fn build(dir: &Path, ranked: &[Station], meta: &DirectoryMeta) -> Result<PathBuf, CacheError> {
    write(dir, ranked, meta, None)
}

/// [`build`], stopped after `rows` rows with no `meta` row and no sync: the file a quit or a
/// crash mid-build leaves, for the cut tests.
#[cfg(test)]
pub(crate) fn build_cut(
    dir: &Path,
    ranked: &[Station],
    meta: &DirectoryMeta,
    rows: usize,
) -> Result<PathBuf, CacheError> {
    write(dir, ranked, meta, Some(rows))
}

fn write(
    dir: &Path,
    ranked: &[Station],
    meta: &DirectoryMeta,
    cut: Option<usize>,
) -> Result<PathBuf, CacheError> {
    // The folder is a cache folder, which may be deleted while the app runs (F8, 2026-12-28).
    std::fs::create_dir_all(dir)?;
    remove_staging(dir)?;
    let path = staging_path(dir);
    let mut conn = Connection::open(&path)?;
    conn.execute_batch(
        "PRAGMA journal_mode = OFF;
         PRAGMA synchronous = OFF;
         CREATE TABLE stations (
             rank INTEGER PRIMARY KEY,
             uuid TEXT NOT NULL,
             cc TEXT NOT NULL,
             name TEXT NOT NULL,
             station_json TEXT NOT NULL
         );
         CREATE INDEX stations_uuid ON stations (uuid);
         CREATE TABLE meta (
             id INTEGER PRIMARY KEY CHECK (id = 1),
             gen INTEGER NOT NULL,
             fetched_at INTEGER NOT NULL,
             etag TEXT,
             source_rows INTEGER NOT NULL,
             kept_rows INTEGER NOT NULL
         );",
    )?;
    let tx = conn.transaction()?;
    {
        let mut ins = tx.prepare(
            "INSERT INTO stations (rank, uuid, cc, name, station_json) VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for (rank, s) in ranked.iter().enumerate() {
            if cut.is_some_and(|k| rank >= k) {
                break;
            }
            ins.execute(params![
                rank,
                s.uuid,
                s.country_code,
                s.name,
                serde_json::to_string(s)?
            ])?;
        }
    }
    if cut.is_some() {
        tx.commit()?;
        return Ok(path);
    }
    tx.execute(
        "INSERT INTO meta (id, gen, fetched_at, etag, source_rows, kept_rows) VALUES (1, ?1, ?2, ?3, ?4, ?5)",
        params![
            meta.generation,
            meta.fetched_at,
            meta.etag,
            meta.source_rows,
            meta.kept_rows
        ],
    )?;
    tx.commit()?;
    conn.close().map_err(|(_, e)| e)?;
    std::fs::File::open(&path)?.sync_all()?;
    Ok(path)
}

/// The live file's `gen` and what the index needs of each stream, by rank, read on a connection of
/// its own (read-only), so the index is always built off the DB thread.
pub fn read_index_streams(live: &Path) -> Result<(i64, Vec<IndexStream>), CacheError> {
    let conn = Connection::open_with_flags(live, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let generation: i64 = conn.query_row("SELECT gen FROM meta WHERE id = 1", [], |r| r.get(0))?;
    let rows = conn
        .prepare("SELECT station_json FROM stations ORDER BY rank")?
        .query_and_then([], |r| {
            Ok(serde_json::from_str(
                r.get_ref(0)?.as_str().map_err(rusqlite::Error::from)?,
            )?)
        })?
        .collect::<Result<Vec<_>, CacheError>>()?;
    Ok((generation, rows))
}

/// `path` as an SQLite URI opened read-only: `file:<path>?mode=ro`, the path percent-encoded
/// except for the RFC 3986 unreserved characters and `/`.
pub fn read_only_uri(path: &Path) -> String {
    let mut out = String::from("file:");
    for b in path.as_os_str().as_encoded_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(char::from(*b));
            }
            _ => {
                use std::fmt::Write as _;
                // writing to a String cannot fail
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out.push_str("?mode=ro");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The URI keeps a plain path and encodes what SQLite's URI parser would misread (a space,
    /// `?`, `#`, `%`). Fails if `?` passes through: the rest of the path would read as a query.
    #[test]
    fn the_read_only_uri_encodes_what_a_uri_would_misread() {
        assert_eq!(
            read_only_uri(Path::new("/a/b-c_d.e~f/directory.sqlite")),
            "file:/a/b-c_d.e~f/directory.sqlite?mode=ro"
        );
        assert_eq!(
            read_only_uri(Path::new("/Application Support/x?y#z%.sqlite")),
            "file:/Application%20Support/x%3Fy%23z%25.sqlite?mode=ro"
        );
    }
}
