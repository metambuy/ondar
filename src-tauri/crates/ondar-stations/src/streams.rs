//! One row per station (0.1.8, M5b): which of radio-browser's rows are streams of one station.
//!
//! The directory lists streams: a station with an MP3 and an AAC stream is two rows. They are
//! joined **only when the match is certain** (Martín, 2026-12-29), so the rule fails towards two
//! rows, never towards one row for two stations. Two rows are one station when all of this holds:
//!
//! - the same country code, and the same name, folded ([`filter::fold`]) and reduced to its letters
//!   and digits (`RFI Afrique`, `RFI-Afrique`);
//! - the same homepage registrable domain (`psl`'s eTLD+1). A row with no usable homepage is a
//!   station of its own, and so is one whose homepage is the stream's own address, which says where
//!   it is hosted and not whose it is (two strangers called Solly on zeno.fm, Egypt);
//! - that domain is used by at most [`MAX_NAMES`] different names in the country: amperwave.net
//!   (561 in the US) or laut.fm hosts many stations, and two called "Rewind 94.3" there are two;
//! - their `state`s do not say otherwise: with two or more different ones, rows join only inside one
//!   state and a row without any stays alone (Radio MARCA's regional stations share all the rest).
//!
//! The stream's own domain joins nothing: a streaming host carries strangers. So France Info stays
//! three rows (three homepages), by decision. Measured on the snapshot of 2026-12-14: the proof
//! below, and ONDAR.md, "0.1.8, part C".
//!
//! Nothing stored changes: the lists and the directory keep every stream, and rows are computed
//! from them where they are answered (the country list, the search, the map's points).

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use crate::filter;
use crate::model::{Codec, Station};
use crate::placeholder::domain_of;

/// A homepage domain used by more different names than this in one country joins nothing.
pub const MAX_NAMES: usize = 100;

/// What the rule reads of a stream: a [`Station`], or the directory index's partial read of one.
pub trait Stream {
    /// Its country code, `""` for none.
    fn country(&self) -> &str;
    /// Its name as listed.
    fn name(&self) -> &str;
    /// Its homepage as listed.
    fn homepage(&self) -> &str;
    /// Its stream's address.
    fn url(&self) -> &str;
    /// Its region as listed.
    fn state(&self) -> &str;
    /// What decides which stream of a row is best ([`quality`]).
    fn quality(&self) -> Quality;
}

/// How good a stream is beside its row's others: the smallest is the best. Audio before a TV
/// feed, a known bitrate before an unknown one, the higher bitrate, then the codec.
pub type Quality = (bool, Reverse<u32>, u8);

/// A stream's [`Quality`]. `AAC+` is not counted as AAC: Ondar decodes its core alone, at half the
/// band (ONDAR.md, "M3c").
pub fn quality(video: bool, bitrate_kbps: Option<u32>, codec: Codec) -> Quality {
    let codec = match codec {
        Codec::Aac => 0,
        Codec::Mp3 => 1,
        Codec::AacPlus | Codec::Ogg | Codec::Flac | Codec::Unknown => 2,
    };
    (video, Reverse(bitrate_kbps.unwrap_or(0)), codec)
}

impl Stream for Station {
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
        quality(self.video, self.bitrate_kbps, self.codec)
    }
}

/// The rows of a ranked list: each is one station, given as its streams' positions in the list, the
/// best first ([`Quality`], then rank). In the order of each row's best-**ranked** stream, so a
/// station keeps the place its most voted stream earned. Every position is in exactly one row.
///
/// Flat: the directory has 65 000 rows, nearly all of one stream.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rows {
    streams: Vec<u32>,
    /// Where each row ends in `streams`.
    ends: Vec<u32>,
}

impl Rows {
    /// How many rows.
    pub fn len(&self) -> usize {
        self.ends.len()
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    /// Row `row`'s streams, the best first; empty past the last row.
    pub fn get(&self, row: usize) -> impl ExactSizeIterator<Item = usize> + Clone + '_ {
        let at = |i: usize| self.ends.get(i).map_or(0, |&e| e as usize);
        let start = row.checked_sub(1).map_or(0, at);
        self.streams
            .get(start..at(row).max(start))
            .unwrap_or_default()
            .iter()
            .map(|&s| s as usize)
    }

    /// Every row, in order.
    pub fn iter(
        &self,
    ) -> impl Iterator<Item = impl ExactSizeIterator<Item = usize> + Clone + '_> + '_ {
        (0..self.len()).map(|row| self.get(row))
    }

    /// The row that holds the stream at `stream`, or `None` past the list's end.
    pub fn of(&self, stream: usize) -> Option<usize> {
        let at = self.streams.iter().position(|&s| s as usize == stream)?;
        Some(self.ends.partition_point(|&end| end as usize <= at))
    }

    fn push(&mut self, row: &[usize]) {
        // A list is at most a few hundred thousand rows.
        self.streams
            .extend(row.iter().map(|&s| u32::try_from(s).unwrap_or(u32::MAX)));
        self.ends
            .push(u32::try_from(self.streams.len()).unwrap_or(u32::MAX));
    }
}

/// A name's half of the key: folded, then its letters and digits; the folded name when it has
/// none (`***`).
fn name_key(name: &str) -> String {
    let folded = filter::fold(name);
    let key: String = folded.chars().filter(|c| c.is_alphanumeric()).collect();
    if key.is_empty() { folded } else { key }
}

/// Whether the homepage given is the stream itself, the scheme and a last `/` aside.
fn homepage_is_the_stream(s: &impl Stream) -> bool {
    let bare = |url: &str| {
        let url = url.trim().to_lowercase();
        let rest = url.split_once("://").map_or(url.as_str(), |(_, rest)| rest);
        rest.trim_end_matches('/').to_string()
    };
    bare(s.homepage()) == bare(s.url())
}

/// The rows of `list`, which is in rank order (the module's rule).
pub fn group<S: Stream>(list: &[S]) -> Rows {
    // Each stream's name and domain as numbers: compared often, and most appear once.
    let mut names: HashMap<String, usize> = HashMap::new();
    let mut domains: HashMap<String, usize> = HashMap::new();
    let number = |of: &mut HashMap<String, usize>, key: String| {
        let next = of.len();
        *of.entry(key).or_insert(next)
    };
    let keys: Vec<(usize, Option<usize>)> = list
        .iter()
        .map(|s| {
            let name = number(&mut names, name_key(s.name()));
            let domain = domain_of(s.homepage()).map(|d| number(&mut domains, d));
            (name, domain)
        })
        .collect();
    drop((names, domains));

    let mut names_on: HashMap<(&str, usize), HashSet<usize>> = HashMap::new();
    for (s, &(name, domain)) in list.iter().zip(&keys) {
        if let Some(domain) = domain {
            names_on
                .entry((s.country(), domain))
                .or_default()
                .insert(name);
        }
    }

    // Candidates by key; a stream that can join nothing is a row at once.
    let mut rows: Vec<Vec<usize>> = Vec::with_capacity(list.len());
    let mut candidates: HashMap<(&str, usize, usize), Vec<usize>> = HashMap::new();
    for (i, (s, &(name, domain))) in list.iter().zip(&keys).enumerate() {
        match domain {
            Some(domain)
                if !homepage_is_the_stream(s)
                    && names_on
                        .get(&(s.country(), domain))
                        .is_some_and(|n| n.len() <= MAX_NAMES) =>
            {
                candidates
                    .entry((s.country(), name, domain))
                    .or_default()
                    .push(i);
            }
            _ => rows.push(vec![i]),
        }
    }
    for (_, streams) in candidates {
        by_state(list, streams, &mut rows);
    }

    // Each row's first position is its best rank until its streams are put best first.
    rows.sort_unstable_by_key(|row| row.first().copied());
    let mut out = Rows {
        streams: Vec::with_capacity(list.len()),
        ends: Vec::with_capacity(rows.len()),
    };
    for mut row in rows {
        row.sort_by_key(|&i| (list.get(i).map(Stream::quality), i));
        out.push(&row);
    }
    out
}

/// A row as it is answered: its best stream's record, naming the others. `None` for no streams.
pub fn row_of(streams: impl IntoIterator<Item = Station>) -> Option<Station> {
    let mut streams = streams.into_iter();
    let mut best = streams.next()?;
    best.streams = streams.map(|s| s.uuid).collect();
    Some(best)
}

/// The list as it is answered: `list`'s `rows`, one record each ([`row_of`]).
pub fn stations(list: Vec<Station>, rows: &Rows) -> Vec<Station> {
    let mut list: Vec<Option<Station>> = list.into_iter().map(Some).collect();
    rows.iter()
        .filter_map(|row| row_of(row.filter_map(|i| list.get_mut(i).and_then(Option::take))))
        .collect()
}

/// The state's veto: one row unless the streams name two or more different states; then one row per
/// state, and a stream without one is a row of its own. Positions stay in rank order.
fn by_state<S: Stream>(list: &[S], streams: Vec<usize>, rows: &mut Vec<Vec<usize>>) {
    if streams.len() == 1 {
        rows.push(streams);
        return;
    }
    let mut states: HashMap<String, Vec<usize>> = HashMap::new();
    for &i in &streams {
        let state = list
            .get(i)
            .map_or_else(String::new, |s| filter::fold(s.state()));
        states.entry(state).or_default().push(i);
    }
    let without = states.remove("").unwrap_or_default();
    if states.len() < 2 {
        rows.push(streams);
        return;
    }
    rows.extend(states.into_values());
    rows.extend(without.into_iter().map(|i| vec![i]));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::tests::st;

    /// A stream: name, homepage, state, on FR, mp3 at 128.
    fn s(name: &str, homepage: &str, state: &str) -> Station {
        Station {
            name: name.into(),
            homepage: homepage.into(),
            state: state.into(),
            country_code: "FR".into(),
            codec: Codec::Mp3,
            bitrate_kbps: Some(128),
            video: false,
            ..st("x", 1)
        }
    }

    fn rows(list: &[Station]) -> Vec<Vec<usize>> {
        group(list).iter().map(Iterator::collect).collect()
    }

    /// The certain match: one name under punctuation, case and accents, one homepage domain under
    /// two hosts. Fails if the name keeps its punctuation, if hosts are compared instead of
    /// registrable domains, or if nothing is joined.
    #[test]
    fn one_name_on_one_homepage_is_one_row() {
        let list = [
            s("RFI Afrique", "https://www.rfi.fr/fr/", ""),
            s("Other", "https://www.rfi.fr/", ""),
            s("rfi-áfrique", "http://afrique.rfi.fr", ""),
        ];
        assert_eq!(rows(&list), [vec![0, 2], vec![1]]);
    }

    /// Each half of the key alone joins nothing: another homepage, another name, another country,
    /// or no usable homepage at all (twice, on one stream host). Fails if any of them is dropped
    /// from the key, or if two rows without a homepage meet on an empty domain.
    #[test]
    fn anything_less_than_certain_stays_apart() {
        let mut abroad = s("France Info", "https://franceinfo.fr", "");
        abroad.country_code = "BE".into();
        let list = [
            s("France Info", "https://franceinfo.fr", ""),
            s("France Info", "https://radiofrance.fr", ""),
            s("France Inter", "https://franceinfo.fr", ""),
            abroad,
            s("France Info", "", ""),
            s("France Info", "", ""),
            s("France Info", "not a url", ""),
        ];
        assert_eq!(rows(&list).len(), list.len());
    }

    /// A homepage that is the stream's own address joins nothing: two stations called Solly, each
    /// "at home" at its own zeno.fm stream (they were one row, found reading 40 random groups). It
    /// still counts among its domain's names, so a host stays over the cap. Two streams that name a
    /// real page still join. Fails without the exclusion, if the scheme or a last `/` hides it, or if
    /// the row is left out of the cap's count.
    #[test]
    fn a_homepage_that_is_the_stream_itself_joins_nothing() {
        let own = |name: &str, homepage: &str, url: &str| Station {
            url: url.into(),
            ..s(name, homepage, "")
        };
        let two = [
            own(
                "S_O_L_L_Y",
                "http://stream.zeno.fm/a",
                "https://stream.zeno.fm/a",
            ),
            own(
                "Solly",
                "https://stream.zeno.fm/b",
                "http://stream.zeno.fm/b",
            ),
        ];
        assert_eq!(rows(&two).len(), 2, "but for the scheme");
        let slash = ["a", "b"].map(|x| {
            let url = format!("https://stream.zeno.fm/{x}");
            own("Solly", &format!("{url}/"), &url)
        });
        assert_eq!(rows(&slash).len(), 2, "but for a last /");
        let page =
            ["a", "b"].map(|x| own("Solly", "https://zeno.fm/solly", &format!("https://{x}/")));
        assert_eq!(rows(&page).len(), 1);
        let mut host: Vec<Station> = (0..100)
            .map(|i| format!("https://stream.zeno.fm/{i}"))
            .map(|url| own(&format!("Station {url}"), &url, &url))
            .collect();
        host.extend(page);
        assert_eq!(rows(&host).len(), 102, "101 names on zeno.fm");
    }

    /// The domain cap, at its edge: a homepage with 100 different names in the country still joins,
    /// with 101 it joins nothing; the names of another country do not count. Fails with `<` for
    /// `<=`, or if the names are counted over every country.
    #[test]
    fn a_domain_of_more_than_100_names_joins_nothing() {
        let host = |names: usize| {
            let mut list: Vec<Station> = (0..names)
                .map(|i| s(&format!("Station {i}"), "https://laut.fm/x", ""))
                .collect();
            list.push(s("Station 0", "https://laut.fm/y", ""));
            list
        };
        assert_eq!(rows(&host(100)).len(), 100, "joined");
        assert_eq!(rows(&host(101)).len(), 102, "not joined");
        let mut two = host(100);
        two.extend(host(100).into_iter().map(|mut x| {
            x.country_code = "DE".into();
            x.name = format!("DE {}", x.name);
            x
        }));
        assert_eq!(rows(&two).len(), 200, "each country's own count");
    }

    /// The state's veto: two different states make two rows, each with its own streams, and the
    /// stream without a state stays alone; one state beside streams without one is one row. Fails
    /// if the veto is absent (one row of five), or if a missing state counts as a state (the
    /// second list would be two rows).
    #[test]
    fn two_states_are_two_stations() {
        let u = "https://marca.com";
        let list = [
            s("Radio MARCA", u, "Madrid"),
            s("Radio MARCA", u, "Barcelona"),
            s("Radio MARCA", u, ""),
            s("Radio MARCA", u, "MADRID "),
            s("Radio MARCA", u, "barcelona"),
        ];
        assert_eq!(rows(&list), [vec![0, 3], vec![1, 4], vec![2]]);
        let list = [s("A", u, ""), s("A", u, "Madrid"), s("A", u, "")];
        assert_eq!(rows(&list), [vec![0, 1, 2]]);
    }

    /// A row's streams, best first: audio before video, the highest known bitrate, an unknown one
    /// last, AAC before MP3 before AAC+ at one bitrate, then rank; and the row stands where its
    /// best-ranked stream does, not its best. Fails if any key is dropped or moved, or if rows are
    /// ordered by their first stream.
    #[test]
    fn the_best_stream_leads_and_the_best_rank_places() {
        let u = "https://a.fr";
        let of = |codec, bitrate_kbps, video| Station {
            codec,
            bitrate_kbps,
            video,
            ..s("A", u, "")
        };
        let list = [
            of(Codec::Mp3, None, false),
            s("B", "https://b.fr", ""),
            of(Codec::Mp3, Some(128), false),
            of(Codec::Aac, Some(320), true),
            of(Codec::AacPlus, Some(128), false),
            of(Codec::Aac, Some(128), false),
            of(Codec::Mp3, Some(192), false),
            of(Codec::Mp3, Some(128), false),
        ];
        assert_eq!(rows(&list), [vec![6, 5, 2, 7, 4, 0, 3], vec![1]]);
    }

    /// Every position is in exactly one row, on every station fixture ranked as the service ranks
    /// it, and two runs agree (the candidates come out of a hash map). Fails if a stream is lost or
    /// doubled, or if the order of a row or of the rows depends on the map's.
    #[test]
    fn every_stream_is_in_one_row_and_the_order_is_fixed() {
        for (name, json, _) in crate::normalise::tests::station_fixtures() {
            let list = filter::rank(crate::normalise::stations(json).unwrap());
            let rows = group(&list);
            let mut all: Vec<usize> = rows.iter().flatten().collect();
            all.sort_unstable();
            assert_eq!(all, (0..list.len()).collect::<Vec<_>>(), "{name}");
            assert_eq!(rows, group(&list), "{name}");
            let places: Vec<usize> = rows.iter().filter_map(Iterator::min).collect();
            assert!(places.is_sorted(), "{name}");
            assert_eq!(rows.get(rows.len()).len(), 0, "{name}: past the end");
        }
    }

    /// The rule on the whole pinned snapshot, against the chat's own count of 2026-12-29 (4.4 % of
    /// the rows removed, 2 617 groups, its domains cut roughly). **Fails above 6 % removed: the rule
    /// joins too much**; and below 3 %, when it hardly joins. `ONDAR_GROUPS_OUT=<file>` writes 40
    /// random groups to read by eye.
    #[test]
    #[ignore = "needs ONDAR_SNAPSHOT, the 81 MB directory snapshot"]
    fn the_rule_removes_about_one_row_in_twenty_on_the_snapshot() {
        use std::fmt::Write as _;
        let list =
            filter::rank(crate::normalise::stations(&crate::normalise::tests::snapshot()).unwrap());
        let t = std::time::Instant::now();
        let rows = group(&list);
        let ms = t.elapsed().as_secs_f64() * 1e3;
        let joined: Vec<Vec<usize>> = rows
            .iter()
            .filter(|r| r.len() > 1)
            .map(Iterator::collect)
            .collect();
        let share = |of: usize, n: usize| 100.0 * (of - n) as f64 / of as f64;
        let removed = share(list.len(), rows.len());
        println!(
            "streams={} rows={} removed={removed:.2}% groups={} largest={:?} ms={ms:.1}",
            list.len(),
            rows.len(),
            joined.len(),
            joined.iter().map(Vec::len).max()
        );
        for cc in ["FR", "DE", "US", "GB", "ES", "PT", "BR", "IT"] {
            let own: Vec<Station> = list
                .iter()
                .filter(|s| s.country_code == cc)
                .cloned()
                .collect();
            let t = std::time::Instant::now();
            let n = group(&own).len();
            let ms = t.elapsed().as_secs_f64() * 1e3;
            println!(
                "{cc} streams={} rows={n} removed={:.1}% ms={ms:.1}",
                own.len(),
                share(own.len(), n)
            );
        }
        if let Ok(path) = std::env::var("ONDAR_GROUPS_OUT") {
            // A fixed walk with a step prime to the count: spread over the list, the same each run;
            // `ONDAR_GROUPS_FROM` starts it elsewhere, for 40 others.
            let from = std::env::var("ONDAR_GROUPS_FROM").map_or(13, |n| n.parse().unwrap());
            let mut out = String::new();
            for k in 0..40.min(joined.len()) {
                let row = &joined[(k * 7919 + from) % joined.len()];
                writeln!(
                    out,
                    "{}. {} {}",
                    k + 1,
                    list[row[0]].country_code,
                    list[row[0]].name
                )
                .unwrap();
                for &i in row {
                    let s = &list[i];
                    writeln!(
                        out,
                        "     {:<40} {:<8} {:>4} {:<18} {:<44} {}",
                        s.name,
                        s.codec_raw,
                        s.bitrate_kbps.unwrap_or(0),
                        s.state,
                        s.homepage,
                        s.url
                    )
                    .unwrap();
                }
            }
            std::fs::write(path, out).unwrap();
        }
        assert!((3.0..=6.0).contains(&removed), "{removed:.2} % removed");
    }
}
