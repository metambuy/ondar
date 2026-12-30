//! radio-browser's JSON → [`Country`] / [`Station`], with the normalisation rules the M3
//! Step 0 census called for (G5), each with the count that motivated it.

use std::collections::HashSet;
use std::fmt;
use std::hash::BuildHasher;
use std::io::Read;

use serde::Deserialize;
use serde::de::{Deserializer as _, SeqAccess, Visitor};

use crate::model::{Codec, Country, CountryGroup, Station};

/// Why a radio-browser answer could not be read.
#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    /// The body is not the JSON array the endpoint answers.
    #[error("radio-browser JSON: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Deserialize)]
struct RawCountry {
    name: String,
    iso_3166_1: String,
    stationcount: u32,
}

/// `/json/countries` rows → countries. Rules, from the census (250 rows in, 240 out):
///
/// - **9 lowercase codes** (`ch de fr gr nz ru tr us uy`), each one station and a duplicate of
///   its uppercase row's name, are **merged into the uppercase row** (counts added).
/// - **`XX`** (empty name, 1 station) and any code that is not `[A-Z]{2}` after upper-casing
///   are **dropped** — `bycountrycodeexact` could not address them meaningfully.
/// - **A row with no name** is dropped too, unless it merges into a named row of its code
///   (0.1.2: radio-browser now serves `UN` with no name and one station; the list would show
///   a blank option).
/// - Order: as served (by ISO code, not by name: F4); the group, the CLDR name and the order
///   are [`crate::country_table::arrange`]'s, applied where the list leaves the service.
///
/// The dropped codes are logged once per call, at INFO (0.1.1): they are radio-browser's data,
/// served on every refresh, not a fault of ours to warn about.
pub fn countries(json: &[u8]) -> Result<Vec<Country>, ParseError> {
    let (out, dropped) = countries_with_drops(json)?;
    if !dropped.is_empty() {
        log::info!(
            "countries: dropped {} code(s) the directory cannot address: {dropped:?}",
            dropped.len()
        );
    }
    Ok(out)
}

/// [`countries`], with the raw codes it dropped, in the order served.
pub(crate) fn countries_with_drops(json: &[u8]) -> Result<(Vec<Country>, Vec<String>), ParseError> {
    let raw: Vec<RawCountry> = serde_json::from_slice(json)?;
    let mut out: Vec<Country> = Vec::with_capacity(raw.len());
    let mut dropped = Vec::new();
    for r in raw {
        let code = r.iso_3166_1.trim().to_ascii_uppercase();
        if code.len() != 2 || !code.bytes().all(|b| b.is_ascii_uppercase()) || code == "XX" {
            dropped.push(r.iso_3166_1);
            continue;
        }
        if let Some(existing) = out.iter_mut().find(|c| c.code == code) {
            existing.station_count += r.stationcount;
            continue;
        }
        if r.name.trim().is_empty() {
            dropped.push(r.iso_3166_1);
            continue;
        }
        out.push(Country {
            code,
            name: r.name.trim().to_string(),
            group: CountryGroup::Main,
            station_count: r.stationcount,
        });
    }
    Ok((out, dropped))
}

#[derive(Deserialize)]
struct RawStation {
    stationuuid: String,
    name: String,
    #[serde(default)]
    url_resolved: String,
    #[serde(default)]
    homepage: String,
    #[serde(default)]
    favicon: String,
    #[serde(default)]
    countrycode: String,
    #[serde(default)]
    codec: String,
    #[serde(default)]
    bitrate: u32,
    #[serde(default)]
    hls: u8,
    #[serde(default)]
    lastcheckok: u8,
    #[serde(default)]
    votes: i64,
    #[serde(default)]
    clickcount: i64,
    #[serde(default)]
    clicktrend: i64,
    #[serde(default)]
    geo_lat: Option<f64>,
    #[serde(default)]
    geo_long: Option<f64>,
    #[serde(default)]
    state: String,
}

/// Station rows → stations. This maps and flags; it drops nothing — dropping (broken, empty
/// URL, duplicates) is [`crate::filter::rank`]'s job so every rule has one home.
///
/// Element by element (M5a part 2, P6): each row is deserialised and mapped to its [`Station`]
/// before the next is read, so no `Vec<RawStation>` of the whole answer exists beside the result
/// (the directory is 68 678 rows; Step 0 measured two whole parsed copies at 378 MB).
pub fn stations(json: &[u8]) -> Result<Vec<Station>, ParseError> {
    let mut de = serde_json::Deserializer::from_slice(json);
    let out = (&mut de).deserialize_seq(StationRows { capacity: 0 })?;
    de.end()?;
    Ok(out)
}

/// The most rows [`stations_reader`] reserves up front, whatever the caller expects: the count is
/// the server's, and a wrong one must not reserve without bound. Past it the `Vec` grows.
pub const MAX_ROWS_HINT: usize = 100_000;

/// [`stations`] from a reader (B8, 2026-12-15): the rows are parsed as the body arrives, so the
/// body never exists whole (80.9 MB for the directory). `expected` sizes the `Vec` up front (at
/// most [`MAX_ROWS_HINT`]), which spares the doubling's second copy. Reads to the reader's end:
/// anything but whitespace after the array is an error, as it is for the slice.
pub fn stations_reader(reader: impl Read, expected: usize) -> Result<Vec<Station>, ParseError> {
    let mut de = serde_json::Deserializer::from_reader(reader);
    let out = (&mut de).deserialize_seq(StationRows {
        capacity: expected.min(MAX_ROWS_HINT),
    })?;
    de.end()?;
    Ok(out)
}

/// The array visitor behind [`stations`] and [`stations_reader`]: one [`RawStation`] at a time,
/// mapped at once.
struct StationRows {
    capacity: usize,
}

impl<'de> Visitor<'de> for StationRows {
    type Value = Vec<Station>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("an array of radio-browser station rows")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<Station>, A::Error> {
        let mut out = Vec::with_capacity(self.capacity);
        while let Some(raw) = seq.next_element::<RawStation>()? {
            out.push(station(raw));
        }
        Ok(out)
    }
}

#[derive(Deserialize)]
struct RawStats {
    stations: u32,
}

/// `/json/stats` → its `stations` count, the directory's size (M5a part 2, P3).
pub fn stats_stations(json: &[u8]) -> Result<u32, ParseError> {
    let raw: RawStats = serde_json::from_slice(json)?;
    Ok(raw.stations)
}

/// The country code a directory row is stored under (M5a part 2, P1): its own code when that is
/// two ASCII capitals and, when a countries list is known, one of its codes; otherwise `""`, the
/// no-country code. On 2026-12-14 that was 1 133 empty codes and 2 `UN` (the countries list drops
/// `UN`, nameless since 0.1.2), 1 135 stations no country list ever reached. With no countries
/// list stored (`known` `None`), only the shape rule applies.
pub fn no_country<H: BuildHasher>(code: &str, known: Option<&HashSet<String, H>>) -> String {
    let shaped = code.len() == 2 && code.bytes().all(|b| b.is_ascii_uppercase());
    if shaped && known.is_none_or(|k| k.contains(code)) {
        code.to_string()
    } else {
        String::new()
    }
}

fn station(r: RawStation) -> Station {
    let (codec, video) = codec(&r.codec);
    Station {
        uuid: r.stationuuid,
        name: r.name.trim().to_string(),
        url: r.url_resolved.trim().to_string(),
        homepage: r.homepage,
        favicon: r.favicon,
        country_code: r.countrycode.to_ascii_uppercase(),
        codec,
        codec_raw: r.codec,
        bitrate_kbps: (r.bitrate > 0).then_some(r.bitrate),
        hls: r.hls == 1,
        video,
        votes: r.votes,
        click_count: r.clickcount,
        click_trend: r.clicktrend,
        geo: match (r.geo_lat, r.geo_long) {
            (Some(lat), Some(lng)) if !(lat == 0.0 && lng == 0.0) => Some((lat, lng)),
            _ => None,
        },
        state: r.state.trim().to_string(),
        streams: Vec::new(),
        last_check_ok: r.lastcheckok == 1,
    }
}

/// The census's codec strings, verbatim (pooled, 25 236 stations): `MP3` 16 678, `AAC+` 3 982,
/// `AAC` 3 682, `UNKNOWN` 310, `OGG` 308, empty 210, `AAC,H.264` 41, `MP4` 13. Comma-separated
/// lists name every stream in a container; a video codec anywhere in it flags `video`.
fn codec(raw: &str) -> (Codec, bool) {
    let parts: Vec<String> = raw
        .split(',')
        .map(|p| p.trim().to_ascii_uppercase())
        .filter(|p| !p.is_empty())
        .collect();
    let video = parts.iter().any(|p| {
        matches!(
            p.as_str(),
            "H.264" | "H264" | "H.265" | "HEVC" | "AVC" | "VP8" | "VP9" | "MPEG2"
        )
    });
    let audio = parts.iter().find_map(|p| match p.as_str() {
        "MP3" => Some(Codec::Mp3),
        "AAC" | "MP4" | "AAC-LC" => Some(Codec::Aac),
        "AAC+" | "AACP" | "HE-AAC" => Some(Codec::AacPlus),
        "OGG" | "VORBIS" | "OPUS" => Some(Codec::Ogg),
        "FLAC" => Some(Codec::Flac),
        _ => None,
    });
    (audio.unwrap_or(Codec::Unknown), video)
}

#[cfg(test)]
pub(crate) mod tests {
    //! Against the recorded fixtures (`fixtures/`, provenance in `PROVENANCE.md`): counts pinned
    //! to what the census measured, so a rule that stops firing changes a number.

    use super::*;

    const COUNTRIES: &[u8] = include_bytes!("../fixtures/countries.json");
    const PT60: &[u8] = include_bytes!("../fixtures/stations-PT-60.json");
    const MT: &[u8] = include_bytes!("../fixtures/stations-MT.json");
    const PT_GEO: &[u8] = include_bytes!("../fixtures/stations-PT-geo.json");
    const US_GEO: &[u8] = include_bytes!("../fixtures/stations-US-geo.json");
    const BR_GEO: &[u8] = include_bytes!("../fixtures/stations-BR-geo.json");
    const RU_GEO: &[u8] = include_bytes!("../fixtures/stations-RU-geo.json");
    const DIRECTORY: &[u8] = include_bytes!("../fixtures/directory-slice.json");

    /// Every station fixture: its name, its bytes, its row count.
    pub(crate) fn station_fixtures() -> [(&'static str, &'static [u8], usize); 7] {
        [
            ("PT-60", PT60, 56),
            ("MT", MT, 14),
            ("PT-geo", PT_GEO, 68),
            ("US-geo", US_GEO, 169),
            ("BR-geo", BR_GEO, 220),
            ("RU-geo", RU_GEO, 50),
            ("directory", DIRECTORY, 295),
        ]
    }

    /// The pinned directory snapshot (80.9 MB, gitignored), for the `#[ignore]` proofs:
    /// `ONDAR_SNAPSHOT=<file> cargo test -p ondar-stations --release -- --ignored --nocapture`.
    pub(crate) fn snapshot() -> Vec<u8> {
        let path = std::env::var("ONDAR_SNAPSHOT").expect("ONDAR_SNAPSHOT names the snapshot");
        std::fs::read(path).expect("the snapshot reads")
    }

    /// B8: on the whole pinned snapshot, the parse from a reader is the slice parse, whether the
    /// expected count is right, absent or far past the clamp. Fails if either differs in a row.
    #[test]
    #[ignore = "needs ONDAR_SNAPSHOT, the 81 MB directory snapshot"]
    fn the_reader_parse_equals_the_slice_parse_on_the_snapshot() {
        let json = snapshot();
        let want = stations(&json).expect("parses");
        for expected in [want.len(), 0, usize::MAX] {
            let got = stations_reader(std::io::BufReader::new(json.as_slice()), expected);
            assert_eq!(got.expect("parses"), want, "expected={expected}");
        }
        println!("reader parse = slice parse on {} rows", want.len());
    }

    /// The parse as it was before M5a part 2 (a whole `Vec<RawStation>`, then mapped): the
    /// reference the element-wise parse must equal.
    fn stations_whole(json: &[u8]) -> Vec<Station> {
        let raw: Vec<RawStation> = serde_json::from_slice(json).expect("parses");
        raw.into_iter().map(station).collect()
    }

    /// P6: the element-wise parse answers exactly what the whole-array parse answered, on every
    /// station fixture (the directory slice included). Fails if the visitor skips, reorders or
    /// maps a row differently; the row count is asserted beside the equality so an empty pair
    /// cannot pass.
    #[test]
    fn the_streamed_parse_equals_the_whole_parse_on_every_fixture() {
        for (name, json, rows) in station_fixtures() {
            let streamed = stations(json).expect("parses");
            assert_eq!(streamed.len(), rows, "{name}");
            assert_eq!(streamed, stations_whole(json), "{name}");
        }
    }

    /// The streamed parse refuses what the whole parse refused: trailing bytes after the array,
    /// and an object where the array should be. Fails if `end()` is dropped (trailing data would
    /// parse) or the visitor accepted a map.
    #[test]
    fn the_streamed_parse_refuses_trailing_bytes_and_a_non_array() {
        assert!(stations(b"[] x").is_err());
        assert!(stations(br#"{"stationuuid":"u"}"#).is_err());
        assert_eq!(stations(b"[]").expect("empty array").len(), 0);
    }

    /// B8: the count that sizes the rows up front is the server's, so it is clamped. Fails
    /// without the clamp: the reservation panics with a capacity overflow, which the release
    /// profile turns into an abort.
    #[test]
    fn an_absurd_expected_count_reserves_no_more_than_the_clamp() {
        let rows = stations_reader(&b"[]"[..], usize::MAX).expect("empty array");
        assert_eq!(rows.len(), 0);
        assert!(rows.capacity() <= MAX_ROWS_HINT, "{}", rows.capacity());
    }

    /// P3: `/json/stats`' `stations` is read from Step 0's recorded answer (68 625 on 2026-12-14).
    #[test]
    fn the_stats_count_is_read() {
        let json = br#"{"supported_version":1,"software_version":"0.8.5","status":"OK","stations":68625,"stations_broken":53,"tags":12095,"countries":234}"#;
        assert_eq!(stats_stations(json).expect("parses"), 68_625);
        assert!(
            stats_stations(b"{}").is_err(),
            "no count is an error, not 0"
        );
    }

    /// P1: the code a directory row is stored under. `""`, `UN` (not in the countries list) and
    /// an unknown or malformed code map to `""`; a listed code is kept. With no countries list,
    /// only the shape rule applies (`UN` kept). On the directory slice the rule names exactly its
    /// 40 empty and 2 `UN` rows. Fails if the list check is dropped (`UN` kept with a list) or
    /// the shape check is (`P`, `pt1` kept).
    #[test]
    fn no_country_maps_empty_un_and_unknown_codes_to_empty() {
        let known: HashSet<String> = countries(COUNTRIES)
            .expect("parses")
            .into_iter()
            .map(|c| c.code)
            .collect();
        assert_eq!(no_country("PT", Some(&known)), "PT");
        for odd in ["", "UN", "ZZ", "P", "PT1", "pt"] {
            assert_eq!(no_country(odd, Some(&known)), "", "{odd:?}");
        }
        assert_eq!(
            no_country("UN", None::<&HashSet<String>>),
            "UN",
            "shape only without a list"
        );
        assert_eq!(no_country("P", None::<&HashSet<String>>), "");
        let rows = stations(DIRECTORY).expect("parses");
        let none = rows
            .iter()
            .filter(|s| no_country(&s.country_code, Some(&known)).is_empty())
            .count();
        assert_eq!(none, 42, "40 empty + 2 UN");
    }

    #[test]
    fn parses_p2_fixture_to_240_countries() {
        let cs = countries(COUNTRIES).expect("parses");
        // 250 rows served: 9 lowercase duplicates merged, XX dropped. Fails if either rule
        // stops firing (249 or 241) or fires too widely.
        assert_eq!(cs.len(), 240);
        assert!(
            cs.iter()
                .all(|c| c.code.len() == 2 && c.code.bytes().all(|b| b.is_ascii_uppercase()))
        );
        assert!(!cs.iter().any(|c| c.code == "XX"));
        assert_eq!(cs.iter().filter(|c| c.code == "DE").count(), 1);
    }

    /// 0.1.1 item 8: the codes the census drops are returned to the caller, which logs them once
    /// per fetch at INFO; a WARN per row made every countries refresh fail the `tauri:dev` gate's
    /// "no WARN line" on radio-browser's own data. **What it pins:** on the recorded list exactly
    /// `XX` is dropped, and the list itself is unchanged. **Fails if** the drop rule widens or
    /// narrows, or the dropped codes stop being reported.
    #[test]
    fn the_dropped_codes_are_reported_once_not_warned_per_row() {
        let (cs, dropped) = countries_with_drops(COUNTRIES).expect("parses");
        assert_eq!(dropped, ["XX"]);
        assert_eq!(cs, countries(COUNTRIES).expect("parses"));
    }

    /// 0.1.2, found by eye in commit 8's check (2026-11-02): radio-browser now serves `UN` with an
    /// empty name and one station, a row the census fixture predates. Sorted, it became a blank
    /// option above Afghanistan (in 0.1.1, a blank one near the U's). **What it pins:** a row with
    /// no name is dropped and reported like `XX` (which also has none), unless it merges into a
    /// named row of its code. **Fails if** an empty name reaches the list.
    #[test]
    fn a_row_with_no_name_is_dropped_and_reported() {
        let json = br#"[
            {"name": "Portugal", "iso_3166_1": "PT", "stationcount": 371},
            {"name": "", "iso_3166_1": "UN", "stationcount": 1},
            {"name": " ", "iso_3166_1": "pt", "stationcount": 1}
        ]"#;
        let (cs, dropped) = countries_with_drops(json).expect("parses");
        assert_eq!(
            cs.iter()
                .map(|c| (c.code.as_str(), c.name.as_str(), c.station_count))
                .collect::<Vec<_>>(),
            [("PT", "Portugal", 372)]
        );
        assert_eq!(dropped, ["UN"]);
    }

    #[test]
    fn lowercase_codes_are_merged_into_the_uppercase_row_with_their_count() {
        let cs = countries(COUNTRIES).expect("parses");
        // Germany was 6410 as `DE` plus 1 as `de` in the recorded list (p2-oddities.txt).
        let de = cs.iter().find(|c| c.code == "DE").expect("DE");
        assert_eq!(de.station_count, 6410 + 1);
        assert_eq!(de.name, "Germany");
    }

    #[test]
    fn parses_pt60_fixture_with_its_edge_rows() {
        let ss = stations(PT60).expect("parses");
        // Counts pinned by an independent pass over the fixture in Python (scripts/fixture-slice.py's
        // data, 2026-09-22): 56 rows; 6 with lastcheckok == 0 (five among the first 50 as
        // served plus the slicer's extras); 8 with bitrate 0; 25 with hls == 1; 1 empty url.
        assert_eq!(
            ss.len(),
            56,
            "50 as served + the extras the slicer appends (dedupes by uuid)"
        );
        assert!(ss.iter().all(|s| s.country_code == "PT"));
        assert_eq!(ss.iter().filter(|s| !s.last_check_ok).count(), 6);
        assert_eq!(
            ss.iter().filter(|s| s.bitrate_kbps.is_none()).count(),
            8,
            "bitrate 0 → None"
        );
        assert_eq!(ss.iter().filter(|s| s.hls).count(), 25);
        assert_eq!(
            ss.iter().filter(|s| s.url.is_empty()).count(),
            1,
            "one empty url_resolved row"
        );
    }

    #[test]
    fn mt_fixture_is_the_whole_country() {
        let ss = stations(MT).expect("parses");
        assert_eq!(ss.len(), 14);
        assert_eq!(ss[0].name, "89.7 Bay");
        assert_eq!(ss[0].bitrate_kbps, Some(256));
        assert_eq!(ss[0].codec, Codec::Mp3);
        assert_eq!(ss[0].geo, None, "geo_lat null → None");
    }

    /// `state` is carried and trimmed: PT-60 serves `Lisboa` 7 times and `"Lisboa "` once, so
    /// 8 after the trim; 29 rows have none and stay empty; no value keeps edge whitespace. Fails
    /// if the field is not read (0 `Lisboa`, 56 empty), or not trimmed (7, and one untrimmed).
    #[test]
    fn state_is_carried_and_trimmed() {
        let ss = stations(PT60).expect("parses");
        assert_eq!(ss.iter().filter(|s| s.state == "Lisboa").count(), 8);
        assert_eq!(ss.iter().filter(|s| s.state.is_empty()).count(), 29);
        assert!(ss.iter().all(|s| s.state.trim() == s.state));
    }

    /// M4c's four geo slices (`fixtures/stations-{PT,US,BR,RU}-geo.json`, PROVENANCE.md) are
    /// what the map tests draw from: each is exactly the census list's rows that survive
    /// `filter::rank` and carry `geo`. So each normalises to its row count (PT 68, US 169,
    /// BR 220, RU 50, the Step 0 seed's figures), every row has a position and its country's
    /// code, and `rank` over the slice drops nothing. Fails on a slice cut without the rank
    /// (PT 79: the served 371 carry 79 positions, `rank` keeps 68) or with a row of no
    /// position, and if the geo rule or `rank`'s drops change.
    #[test]
    fn the_geo_slices_normalise_to_their_row_counts() {
        for (cc, json, rows) in [
            ("PT", PT_GEO, 68),
            ("US", US_GEO, 169),
            ("BR", BR_GEO, 220),
            ("RU", RU_GEO, 50),
        ] {
            let ss = stations(json).expect("parses");
            assert_eq!(ss.len(), rows, "{cc} rows");
            assert!(
                ss.iter().all(|s| s.geo.is_some() && s.country_code == cc),
                "{cc}"
            );
            assert_eq!(
                crate::filter::rank(ss).len(),
                rows,
                "{cc}: rank drops nothing"
            );
        }
    }

    #[test]
    fn codec_strings_map_and_video_is_flagged() {
        assert_eq!(codec("MP3"), (Codec::Mp3, false));
        assert_eq!(codec("AAC+"), (Codec::AacPlus, false));
        assert_eq!(codec("AAC"), (Codec::Aac, false));
        assert_eq!(codec("OGG"), (Codec::Ogg, false));
        assert_eq!(codec("UNKNOWN"), (Codec::Unknown, false));
        assert_eq!(codec(""), (Codec::Unknown, false));
        // The 41 TV feeds in the census: audio AAC, video present.
        assert_eq!(codec("AAC,H.264"), (Codec::Aac, true));
        assert_eq!(codec("aac"), (Codec::Aac, false), "case-insensitive");
    }

    /// The geo rule: `(0, 0)` and a missing half are `None`, a real pair is `Some`; the country
    /// code is upper-cased.
    #[test]
    fn geo_both_zero_is_none() {
        let mk = |lat, lng| {
            station(RawStation {
                stationuuid: "u".into(),
                name: "n".into(),
                url_resolved: "http://x".into(),
                homepage: String::new(),
                favicon: String::new(),
                countrycode: "pt".into(),
                codec: "MP3".into(),
                bitrate: 128,
                hls: 0,
                lastcheckok: 1,
                votes: 0,
                clickcount: 0,
                clicktrend: 0,
                geo_lat: lat,
                geo_long: lng,
                state: String::new(),
            })
        };
        assert_eq!(mk(Some(0.0), Some(0.0)).geo, None);
        assert_eq!(mk(Some(38.7), None).geo, None);
        assert_eq!(mk(Some(38.7), Some(-9.1)).geo, Some((38.7, -9.1)));
        assert_eq!(
            mk(None, None).country_code,
            "PT",
            "country code upper-cased"
        );
    }
}
