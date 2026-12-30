//! Filter, dedupe, sort — the one place a station is dropped or ordered (G1: locally, never by
//! the server's `limit`, which would cap before the filter) — and `fold`, the one fold of a
//! station's name (the dedupe key; the search's key in M5a). No cap since M5a (2026-12-02): a
//! country's list is stored and listed whole; it was 750 from M3 to 0.1.4 (ONDAR.md, "M3 Step 0:
//! the live data, measured"). At the pinned US list (12 204 rows, 2026-12-11, the optimised
//! bundle) a fresh mount is 58 to 60 ms median: the reply 56 to 57 (the 5.6 MB list; recorded,
//! not a bar), the commit 1 and the paint 1, against B1's render bar of ≤ 10 ms (commit + paint)
//! at any list size.

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use icu_normalizer::DecomposingNormalizerBorrowed;

use crate::model::Station;

/// Drop what cannot play, merge duplicates, order.
///
/// - drop `!last_check_ok` (8.7 % of the census; belt and braces — the request already sends
///   `hidebroken=true`);
/// - drop an empty `url` (210 of 25 236 — nothing to play);
/// - dedupe on (folded name, url), keeping the higher-votes row (1–22 % per country; FR 832
///   rows, mostly the same stream under name variants); the fold is [`fold`]: trimmed, NFD with
///   the marks dropped, `’` and NBSP folded, lower-cased (M5a, 2026-12-02; it was trim + lower);
/// - sort by votes desc, then **known bitrate before unknown** (a zero bitrate is unknown, not
///   broken — kept and sorted last, decided 2026-09-21), then click trend desc, then uuid for a
///   stable order.
///
/// In place (B8, 2026-12-15): the rows stay in the `Vec` they were parsed into, and the dedupe
/// holds their indices and borrows their urls. Moving them through a map into a second `Vec` cost
/// 65 MB on the directory (68 625 rows) at the refresh's peak.
pub fn rank(mut stations: Vec<Station>) -> Vec<Station> {
    let mut keep = vec![false; stations.len()];
    let mut best: HashMap<(String, &str), usize> = HashMap::with_capacity(stations.len());
    for (i, s) in stations.iter().enumerate() {
        if !s.last_check_ok || s.url.is_empty() {
            continue;
        }
        match best.entry((fold(&s.name), s.url.as_str())) {
            Entry::Occupied(kept) if stations[*kept.get()].votes >= s.votes => {}
            Entry::Occupied(mut kept) => {
                keep[kept.insert(i)] = false;
                keep[i] = true;
            }
            Entry::Vacant(slot) => {
                slot.insert(i);
                keep[i] = true;
            }
        }
    }
    drop(best);
    let mut keep = keep.into_iter();
    stations.retain(|_| keep.next().unwrap_or(false));
    // Unstable: no scratch copy. The uuid is the last key and radio-browser's are unique, so no
    // two rows compare equal.
    stations.sort_unstable_by(|a, b| {
        b.votes
            .cmp(&a.votes)
            .then_with(|| a.bitrate_kbps.is_none().cmp(&b.bitrate_kbps.is_none()))
            .then_with(|| b.click_trend.cmp(&a.click_trend))
            .then_with(|| a.uuid.cmp(&b.uuid))
    });
    stations
}

/// The one fold of a station's name: trimmed, canonically decomposed (NFD, `icu_normalizer`
/// 2.3.0, already a dependency for `country_table::sort_key`), the combining marks U+0300 to
/// U+036F dropped (where NFD puts every accent of a Latin letter), `’` (U+2019) folded to `'`,
/// NBSP (U+00A0) to a space, then Unicode-lowercased. The dedupe key's name half here, the
/// search's key in M5a: `Rádio`, `RÁDIO` and `radio` fold together, as do `l’électro` and
/// `l'electro`, which is what the census's duplicate pairs and a typed query look like.
pub(crate) fn fold(name: &str) -> String {
    DecomposingNormalizerBorrowed::new_nfd()
        .normalize(name.trim())
        .chars()
        .filter(|c| !('\u{0300}'..='\u{036F}').contains(c))
        .map(|c| match c {
            '\u{2019}' => '\'',
            '\u{a0}' => ' ',
            c => c,
        })
        .collect::<String>()
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Codec;

    fn st(
        uuid: &str,
        name: &str,
        url: &str,
        votes: i64,
        bitrate: Option<u32>,
        trend: i64,
    ) -> Station {
        Station {
            uuid: uuid.into(),
            name: name.into(),
            url: url.into(),
            homepage: String::new(),
            favicon: String::new(),
            country_code: "PT".into(),
            codec: Codec::Mp3,
            codec_raw: "MP3".into(),
            bitrate_kbps: bitrate,
            hls: false,
            video: false,
            votes,
            click_count: 0,
            click_trend: trend,
            geo: None,
            state: String::new(),
            streams: Vec::new(),
            last_check_ok: true,
        }
    }

    #[test]
    fn bitrate_zero_sorts_last_among_equal_votes() {
        // Equal votes, the unknown-bitrate row must come second. Fails if `Option` ordering puts
        // `None` first (its natural `Ord` does) or bitrate is not a sort key at all.
        let out = rank(vec![
            st("a", "A", "http://a", 10, None, 99),
            st("b", "B", "http://b", 10, Some(128), 0),
        ]);
        assert_eq!(
            out.iter().map(|s| s.uuid.as_str()).collect::<Vec<_>>(),
            ["b", "a"]
        );
        // …but votes still win over bitrate.
        let out = rank(vec![
            st("a", "A", "http://a", 11, None, 0),
            st("b", "B", "http://b", 10, Some(128), 0),
        ]);
        assert_eq!(out[0].uuid, "a");
    }

    #[test]
    fn dedupe_keeps_the_higher_votes_row() {
        // Same stream, name differing in case and whitespace: one row, the higher votes — even
        // when the lower-votes row comes first. Fails if the key is not folded or the kept row is
        // the first seen.
        let out = rank(vec![
            st("first", " Rádio X ", "http://x", 3, Some(128), 0),
            st("second", "RÁDIO X", "http://x", 9, Some(128), 0),
        ]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].uuid, "second");
        // A different url is a different station, whatever the name.
        let out = rank(vec![
            st("a", "Same", "http://a", 1, None, 0),
            st("b", "same", "http://b", 1, None, 0),
        ]);
        assert_eq!(out.len(), 2);
    }

    /// Broken and empty-url rows are dropped whatever their votes; the playable row stays.
    #[test]
    fn broken_and_empty_url_rows_are_dropped() {
        let mut broken = st("x", "X", "http://x", 100, Some(128), 0);
        broken.last_check_ok = false;
        let empty = st("y", "Y", "", 100, Some(128), 0);
        let ok = st("z", "Z", "http://z", 1, Some(128), 0);
        let out = rank(vec![broken, empty, ok]);
        assert_eq!(
            out.iter().map(|s| s.uuid.as_str()).collect::<Vec<_>>(),
            ["z"]
        );
    }

    /// No cap (M5a, 2026-12-02; it was 750 from M3 to 0.1.4): 900 distinct playable rows rank
    /// to 900, the highest votes first and the lowest last. Fails with a truncation anywhere
    /// in `rank` (the unfixed code answered 750).
    #[test]
    fn rank_keeps_every_playable_row() {
        let many: Vec<Station> = (0..900)
            .map(|i| {
                st(
                    &format!("u{i:04}"),
                    &format!("N{i}"),
                    &format!("http://{i}"),
                    i,
                    Some(128),
                    0,
                )
            })
            .collect();
        let out = rank(many);
        assert_eq!(out.len(), 900);
        assert_eq!(out[0].votes, 899, "highest votes first");
        assert_eq!(out[899].votes, 0, "the lowest last, kept");
    }

    /// The one fold (the dedupe key here, the search's key in M5a): `Rádio` and `radio`,
    /// `l’électro` and `l'electro`, an NBSP and a space are the same name. Fails if the
    /// combining marks are kept (the unfixed fold answered `rádio comercial` on the left), if
    /// `’` (U+2019) is not folded to `'`, or NBSP (U+00A0) to a space.
    #[test]
    fn fold_drops_accents_apostrophes_and_nbsp() {
        assert_eq!(fold("Rádio Comercial"), fold("radio comercial"));
        assert_eq!(
            fold("FIP autour de l’électro"),
            fold("fip autour de l'electro")
        );
        assert_eq!(fold("La Grosse Radio\u{a0}Métal"), "la grosse radio metal");
    }

    /// Two rows of one stream whose names differ by an accent rank to one row, the higher votes
    /// kept. Fails if the dedupe key stops folding the marks (two rows) or keeps the first seen.
    #[test]
    fn dedupe_folds_accented_variants() {
        let out = rank(vec![
            st("plain", "Radio X", "http://x", 3, Some(128), 0),
            st("accented", "Rádio X", "http://x", 9, Some(128), 0),
        ]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].uuid, "accented");
    }

    /// `rank` as it was before B8 (2026-12-15): the rows moved into a map keyed by owned strings,
    /// then into a second `Vec`. The reference the in-place rank must equal.
    fn rank_by_map(stations: Vec<Station>) -> Vec<Station> {
        let mut best: HashMap<(String, String), Station> = HashMap::new();
        for s in stations {
            if !s.last_check_ok || s.url.is_empty() {
                continue;
            }
            let key = (fold(&s.name), s.url.clone());
            match best.get(&key) {
                Some(kept) if kept.votes >= s.votes => {}
                _ => {
                    best.insert(key, s);
                }
            }
        }
        let mut out: Vec<Station> = best.into_values().collect();
        out.sort_by(|a, b| {
            b.votes
                .cmp(&a.votes)
                .then_with(|| a.bitrate_kbps.is_none().cmp(&b.bitrate_kbps.is_none()))
                .then_with(|| b.click_trend.cmp(&a.click_trend))
                .then_with(|| a.uuid.cmp(&b.uuid))
        });
        out
    }

    /// B8: the ranked rows are the parsed ones, in the buffer they were parsed into; no second
    /// copy of the list exists (65 MB on the directory, in the refresh's peak). The rows include
    /// a duplicate and a broken one, so something is dropped and something moves. Fails on the
    /// rank before B8, which collected the rows into a new `Vec`.
    #[test]
    fn rank_works_in_the_buffer_it_is_given() {
        let mut broken = st("x", "X", "http://x", 100, None, 0);
        broken.last_check_ok = false;
        let rows = vec![
            st("a", "A", "http://a", 1, None, 0),
            broken,
            st("b", "B", "http://b", 9, None, 0),
            st("c", "a", "http://a", 5, None, 0),
        ];
        let buffer = rows.as_ptr();
        let out = rank(rows);
        assert_eq!(
            out.iter().map(|s| s.uuid.as_str()).collect::<Vec<_>>(),
            ["b", "c"]
        );
        assert_eq!(out.as_ptr(), buffer, "the rows were copied elsewhere");
    }

    /// Duplicates with equal votes: the first served is kept, whichever uuid sorts first. The
    /// snapshot of 2026-12-14 has 5 such pairs among 149 and no fixture has one, so this is the
    /// only committed test of the rule. Fails if the dedupe's `>=` becomes `>` (the last one
    /// kept): the lean rank's named mutation.
    #[test]
    fn among_duplicates_with_equal_votes_the_first_served_is_kept() {
        for (first, second) in [("a", "b"), ("b", "a")] {
            let out = rank(vec![
                st(first, "Rádio X", "http://x", 7, Some(64), 1),
                st(second, "radio x", "http://x", 7, Some(128), 2),
            ]);
            assert_eq!(out.len(), 1);
            assert_eq!(out[0].uuid, first);
        }
    }

    /// B8: the in-place rank answers what the map's rank answered, on every station fixture and
    /// on each fixture's rows reversed. Fails if a drop, the dedupe or the order differs.
    #[test]
    fn the_rank_in_place_equals_the_rank_by_map_on_every_fixture() {
        for (name, json, _) in crate::normalise::tests::station_fixtures() {
            let mut rows = crate::normalise::stations(json).expect("parses");
            assert_eq!(rank(rows.clone()), rank_by_map(rows.clone()), "{name}");
            rows.reverse();
            assert_eq!(
                rank(rows.clone()),
                rank_by_map(rows),
                "{name}, rows reversed"
            );
        }
    }

    /// B8's proof on the pinned snapshot: both ranks, serialised, byte for byte, on the whole
    /// directory and on each country code's rows as a list of its own (the per-country lists
    /// share `rank`). Fails on any difference in rows, order or fields.
    #[test]
    #[ignore = "needs ONDAR_SNAPSHOT, the 81 MB directory snapshot"]
    fn the_rank_in_place_equals_the_rank_by_map_on_the_snapshot() {
        let all = crate::normalise::stations(&crate::normalise::tests::snapshot()).unwrap();
        let mut lists: std::collections::BTreeMap<String, Vec<Station>> = Default::default();
        for s in &all {
            let cc = s.country_code.clone();
            lists.entry(cc).or_default().push(s.clone());
        }
        let countries = lists.len();
        lists.insert("(whole directory)".into(), all);
        let mut differ = Vec::new();
        let (mut kept, mut bytes) = (0, 0);
        for (name, rows) in lists {
            let served = rows.len();
            let new = rank(rows.clone());
            let old = serde_json::to_vec(&rank_by_map(rows)).unwrap();
            let json = serde_json::to_vec(&new).unwrap();
            let same = json == old;
            if name.starts_with('(') {
                println!(
                    "{name}: rows={served} kept={} bytes new={} old={} identical={same}",
                    new.len(),
                    json.len(),
                    old.len()
                );
            } else {
                kept += new.len();
                bytes += json.len();
            }
            if !same {
                differ.push(name);
            }
        }
        println!("{countries} country codes as lists: kept={kept} bytes={bytes}");
        println!("lists that differ: {} {differ:?}", differ.len());
        assert_eq!(differ.len(), 0);
    }

    #[test]
    fn the_pt60_fixture_ranks_to_its_playable_rows() {
        let ss = crate::normalise::stations(include_bytes!("../fixtures/stations-PT-60.json"))
            .expect("parses");
        assert_eq!(ss.len(), 56);
        let out = rank(ss);
        // Pinned by an independent Python pass over the fixture (2026-09-22): 56 rows, 6
        // broken (the empty-url row is one of them), 50 playable, 44 distinct
        // (folded name, url) keys among the playable. A drop rule that stops firing, or a dedupe
        // key that stops folding, moves this number.
        assert_eq!(out.len(), 44);
        assert!(out.windows(2).all(|w| w[0].votes >= w[1].votes));
        assert!(out.iter().all(|s| s.last_check_ok && !s.url.is_empty()));
    }
}
