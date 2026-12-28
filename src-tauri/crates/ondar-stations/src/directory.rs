//! The whole radio-browser directory as the service holds it (M5a part 2): the folded index it
//! searches, and the step that turns a fetched answer into a built file and its index, off the
//! DB thread (ONDAR.md, "M5a part 2", P5 to P7).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::cache::CacheError;
use crate::client::{DirectoryRows, Received};
use crate::directory_file::DirectoryMeta;
use crate::filter;
use crate::model::Station;
use crate::normalise;

/// Writes a directory file from ranked rows: [`crate::directory_file::build`] in production; the
/// tests hold it open with a gate to show the DB thread answers while it runs.
pub type DirectoryBuilder =
    Arc<dyn Fn(&Path, &[Station], &DirectoryMeta) -> Result<PathBuf, CacheError> + Send + Sync>;

/// The production builder.
pub fn file_builder() -> DirectoryBuilder {
    Arc::new(crate::directory_file::build)
}

/// The folded index of a directory file (P7): one entry per row in rank order, so an entry's
/// position is its row's `rank`; the folded name (`filter::fold`, the one fold) and the stored
/// country code (`[0, 0]` for `""`, the no-country code).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryIndex {
    /// The `gen` of the file it was built from.
    pub generation: i64,
    /// (folded name, country code bytes) by rank.
    pub entries: Vec<(String, [u8; 2])>,
}

/// A stored country code as two bytes; `""` (and anything not two bytes) is `[0, 0]`.
pub fn cc_bytes(cc: &str) -> [u8; 2] {
    match cc.as_bytes() {
        [a, b] => [*a, *b],
        _ => [0, 0],
    }
}

impl DirectoryIndex {
    /// The index of rows given as (name, country code) in rank order.
    pub fn from_rows<'a>(
        generation: i64,
        rows: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> DirectoryIndex {
        DirectoryIndex {
            generation,
            entries: rows
                .into_iter()
                .map(|(name, cc)| (filter::fold(name), cc_bytes(cc)))
                .collect(),
        }
    }

    /// The ranks whose folded name holds `needle` (already folded), in rank order; with a `cc`
    /// (`""`: the no-country code), only that country's.
    pub fn matches<'a>(
        &'a self,
        needle: &'a str,
        cc: Option<&str>,
    ) -> impl Iterator<Item = usize> + 'a {
        let cc = cc.map(cc_bytes);
        self.entries
            .iter()
            .enumerate()
            .filter(move |(_, (folded, code))| {
                cc.is_none_or(|cc| cc == *code) && folded.contains(needle)
            })
            .map(|(rank, _)| rank)
    }

    /// How many rows carry the no-country code.
    pub fn no_country_count(&self) -> usize {
        self.entries.iter().filter(|(_, cc)| *cc == [0, 0]).count()
    }
}

/// A fetched directory, ranked, mapped, indexed and written to the staging file: what the DB
/// thread swaps in (`Msg::DirectoryBuilt`), with the parts of the B6 log line.
#[derive(Debug)]
pub struct Built {
    /// The new file's index, installed in the same handler call as the swap (A1).
    pub index: DirectoryIndex,
    /// The new file's `meta`.
    pub meta: DirectoryMeta,
    /// The stats request and the directory request.
    pub fetch: Duration,
    /// The parse.
    pub parse: Duration,
    /// [`filter::rank`], the country mapping and the index.
    pub rank: Duration,
    /// The staging file's write.
    pub write: Duration,
}

/// How a directory fetch ended, as the fetch task reports it to the DB thread.
#[derive(Debug)]
pub enum DirectoryOutcome {
    /// A 304: the stored directory is current.
    NotModified,
    /// A new file is built and waits to be swapped in.
    Built(Box<Built>),
    /// The fetch, the parse, the guard or the build failed; nothing changed.
    Failed {
        /// The failure, as text.
        error: String,
        /// How much of the directory had arrived: how long the next fetch waits.
        received: Received,
    },
}

/// What the fetch task needs from the DB thread, read before it starts.
pub struct Prepare {
    /// The countries list's codes, if one is stored (P1).
    pub known: Option<HashSet<String>>,
    /// The new file's `gen`: the live one's + 1, or 1.
    pub generation: i64,
    /// When the fetch started, on the cache's clock.
    pub fetched_at: i64,
    /// The directory folder.
    pub dir: PathBuf,
    /// The file writer.
    pub builder: DirectoryBuilder,
}

/// Rank the fetched rows, store each under its country code or `""` (P1), index them and write
/// the staging file. Runs on a blocking thread.
pub fn prepare(fetched: DirectoryRows, p: &Prepare) -> Result<Built, CacheError> {
    let t_rank = Instant::now();
    let source_rows = fetched.stations.len();
    let mut ranked = filter::rank(fetched.stations);
    for s in &mut ranked {
        s.country_code = normalise::no_country(&s.country_code, p.known.as_ref());
    }
    let meta = DirectoryMeta {
        generation: p.generation,
        fetched_at: p.fetched_at,
        etag: fetched.etag,
        source_rows: i64::try_from(source_rows).unwrap_or(i64::MAX),
        kept_rows: i64::try_from(ranked.len()).unwrap_or(i64::MAX),
    };
    let index = DirectoryIndex::from_rows(
        p.generation,
        ranked
            .iter()
            .map(|s| (s.name.as_str(), s.country_code.as_str())),
    );
    let rank = t_rank.elapsed();
    let t_write = Instant::now();
    (p.builder)(&p.dir, &ranked, &meta)?;
    Ok(Built {
        index,
        meta,
        fetch: fetched.fetch,
        parse: fetched.parse,
        rank,
        write: t_write.elapsed(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P7: an entry's position is its rank; `matches` answers ranks in order for a folded
    /// needle (`Rádio` found by `radio`); `""` and a malformed code are `[0, 0]`. Fails if the
    /// index folds differently from `filter::fold` or reorders rows.
    #[test]
    fn the_index_is_in_rank_order_and_folds_once() {
        let idx = DirectoryIndex::from_rows(
            3,
            [
                ("Jazz FM", "GB"),
                ("Rádio Jazz", ""),
                ("Rock", "FR"),
                ("JAZZ!", "U"),
            ],
        );
        let needle = filter::fold("jazz");
        assert_eq!(idx.matches(&needle, None).collect::<Vec<_>>(), [0, 1, 3]);
        assert_eq!(
            idx.matches(&filter::fold("radio"), None)
                .collect::<Vec<_>>(),
            [1]
        );
        assert_eq!(idx.entries[1].1, [0, 0]);
        assert_eq!(idx.entries[3].1, [0, 0]);
        assert_eq!(idx.entries[0].1, *b"GB");
        assert_eq!(idx.no_country_count(), 2);
        assert_eq!(idx.generation, 3);
    }
}
