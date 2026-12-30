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
use crate::model::{Codec, Station};
use crate::normalise;
use crate::streams::{self, Quality, Rows, Stream};

/// Writes a directory file from ranked rows: [`crate::directory_file::build`] in production; the
/// tests hold it open with a gate to show the DB thread answers while it runs.
pub type DirectoryBuilder =
    Arc<dyn Fn(&Path, &[Station], &DirectoryMeta) -> Result<PathBuf, CacheError> + Send + Sync>;

/// The production builder.
pub fn file_builder() -> DirectoryBuilder {
    Arc::new(crate::directory_file::build)
}

/// The fewest kept rows a new directory may have (the review's F5): about half of the 70 246
/// kept on 2026-12-28. Fixed, not relative to the stored directory: a real shrink would then be
/// refused for ever. If radio-browser really falls near it, this constant is what to change.
pub const MIN_DIRECTORY_ROWS: usize = 35_000;

/// Why a fetched directory was not made into a file.
#[derive(Debug, thiserror::Error)]
pub enum PrepareError {
    /// Too few rows are left once the broken ones are dropped: a broken answer, not a directory.
    #[error("only {kept} usable stations of the {received} received (at least {floor} expected)")]
    TooFew {
        /// The rows kept by [`filter::rank`].
        kept: usize,
        /// The rows received.
        received: usize,
        /// The floor.
        floor: usize,
    },
    /// The file could not be written.
    #[error(transparent)]
    Build(#[from] CacheError),
}

/// The folded index of a directory file (P7): one entry per stream in rank order, so an entry's
/// position is its stream's `rank`; the folded name (`filter::fold`, the one fold) and the stored
/// country code (`[0, 0]` for `""`, the no-country code).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryIndex {
    /// The `gen` of the file it was built from.
    pub generation: i64,
    /// (folded name, country code bytes) by rank.
    pub entries: Vec<(String, [u8; 2])>,
    /// The directory's stations, each as its streams' ranks (0.1.8, [`crate::streams`]).
    pub rows: Rows,
}

/// What the index reads of a stored stream, from its `station_json`: the directory file of 0.1.6 has
/// all of it, so one row per station needs no new download.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct IndexStream {
    name: String,
    country_code: String,
    homepage: String,
    url: String,
    #[serde(default)]
    state: String,
    codec: Codec,
    bitrate_kbps: Option<u32>,
    video: bool,
}

impl Stream for IndexStream {
    fn country(&self) -> &str {
        &self.country_code
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn homepage(&self) -> &str {
        &self.homepage
    }
    fn url(&self) -> &str {
        &self.url
    }
    fn state(&self) -> &str {
        &self.state
    }
    fn quality(&self) -> Quality {
        streams::quality(self.video, self.bitrate_kbps, self.codec)
    }
}

/// A stored country code as two bytes; `""` (and anything not two bytes) is `[0, 0]`.
pub fn cc_bytes(cc: &str) -> [u8; 2] {
    match cc.as_bytes() {
        [a, b] => [*a, *b],
        _ => [0, 0],
    }
}

impl DirectoryIndex {
    /// The index of the directory's streams, given in rank order under their stored codes.
    pub fn of<S: Stream>(generation: i64, streams: &[S]) -> DirectoryIndex {
        DirectoryIndex {
            generation,
            entries: streams
                .iter()
                .map(|s| (filter::fold(s.name()), cc_bytes(s.country())))
                .collect(),
            rows: streams::group(streams),
        }
    }

    /// The rows with a stream whose folded name holds `needle` (already folded), in order; with a
    /// `cc` (`""`: the no-country code), only that country's.
    pub fn matches<'a>(
        &'a self,
        needle: &'a str,
        cc: Option<&str>,
    ) -> impl Iterator<Item = usize> + 'a {
        let cc = cc.map(cc_bytes);
        self.rows
            .iter()
            .enumerate()
            .filter(move |(_, row)| {
                row.clone()
                    .filter_map(|rank| self.entries.get(rank))
                    .any(|(folded, code)| {
                        cc.is_none_or(|cc| cc == *code) && folded.contains(needle)
                    })
            })
            .map(|(row, _)| row)
    }

    /// How many rows carry the no-country code (a row's streams share theirs).
    pub fn no_country_count(&self) -> usize {
        self.rows
            .iter()
            .filter_map(|mut row| self.entries.get(row.next()?))
            .filter(|(_, cc)| *cc == [0, 0])
            .count()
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
    /// The fewest kept rows accepted: [`MIN_DIRECTORY_ROWS`] in production.
    pub floor: usize,
}

/// Rank the fetched rows, store each under its country code or `""` (P1), index them and write
/// the staging file. Refused before anything is written when fewer than `floor` rows are kept:
/// `rank` drops the rows marked broken, so a full-size answer can leave none, which no guard on
/// the rows received sees (F5). Runs on a blocking thread.
pub fn prepare(fetched: DirectoryRows, p: &Prepare) -> Result<Built, PrepareError> {
    let t_rank = Instant::now();
    let source_rows = fetched.stations.len();
    let mut ranked = filter::rank(fetched.stations);
    if ranked.len() < p.floor {
        return Err(PrepareError::TooFew {
            kept: ranked.len(),
            received: source_rows,
            floor: p.floor,
        });
    }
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
    let index = DirectoryIndex::of(p.generation, &ranked);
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

    fn stream(name: &str, cc: &str, homepage: &str) -> IndexStream {
        IndexStream {
            name: name.into(),
            country_code: cc.into(),
            homepage: homepage.into(),
            url: String::new(),
            state: String::new(),
            codec: Codec::Mp3,
            bitrate_kbps: None,
            video: false,
        }
    }

    /// A search answers stations: two streams of one are one match, found through either's name
    /// ("franceinfo" is only the second's), at the place of its best-ranked stream. Fails if
    /// `matches` answers streams (two), or reads only the row's first name (none).
    #[test]
    fn a_station_matches_once_through_any_of_its_streams() {
        let home = "https://franceinfo.fr";
        let idx = DirectoryIndex::of(
            1,
            &[
                stream("Radio A", "FR", ""),
                stream("France Info", "FR", home),
                stream("Radio B", "FR", ""),
                stream("FranceInfo", "FR", home),
            ],
        );
        let find = |q: &str| idx.matches(q, Some("FR")).collect::<Vec<_>>();
        assert_eq!(idx.rows.get(1).collect::<Vec<_>>(), [1, 3]);
        assert_eq!(find("franceinfo"), [1]);
        assert_eq!(find("france"), [1]);
        assert_eq!(find("radio"), [0, 2]);
    }

    /// P7: with one stream per station, a row's number is its stream's rank; `matches` answers in order for a folded
    /// needle (`Rádio` found by `radio`); `""` and a malformed code are `[0, 0]`. Fails if the
    /// index folds differently from `filter::fold` or reorders rows.
    #[test]
    fn the_index_is_in_rank_order_and_folds_once() {
        let idx = DirectoryIndex::of(
            3,
            &[
                stream("Jazz FM", "GB", ""),
                stream("Rádio Jazz", "", ""),
                stream("Rock", "FR", ""),
                stream("JAZZ!", "U", ""),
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
