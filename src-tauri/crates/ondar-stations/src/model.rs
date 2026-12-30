//! Types that cross the Rust ↔ TypeScript boundary. `cargo test --workspace` regenerates the
//! `.ts` files in `src/bindings/` (see `.cargo/config.toml` at the repo root).

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// A country row from `/json/countries`, after [`crate::normalise::countries`], with its group
/// and CLDR name from the built table (0.1.2, F4; [`crate::country_table::arrange`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Country {
    /// ISO 3166-1 alpha-2, upper case — the key `list_stations` takes.
    pub code: String,
    /// CLDR 49's English name (radio-browser's own for a code the table does not know).
    pub name: String,
    /// Which part of the select the country is in; the list arrives sorted by it, then by name.
    pub group: CountryGroup,
    /// radio-browser's own count for the code (with `hidebroken=true`, the checked-OK count).
    /// The app lists its own filtered, capped count once a list is cached; this one fills the
    /// dropdown before that.
    pub station_count: u32,
}

/// The country select's three groups (0.1.2, F4), in their order on the page: the main list
/// (sovereign states, and territories of 500 000 people or more), small states (sovereign, under
/// 200 000), territories. Decided once, at build time (`ondar-map-build --countries`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum CountryGroup {
    /// Sovereign states, and territories of 500 000 people or more: first, unheaded.
    Main,
    /// Sovereign states under 200 000 people: "Small states".
    Small,
    /// The other territories: "Territories".
    Territory,
    /// The stations with no country (M5a part 2, decision 6, answer 3): one entry, code `""`,
    /// last, present only while a directory exists.
    NoCountry,
}

/// Where the whole directory stands (M5a part 2): what `directory_ensure`, `directory_state`
/// and the `DirectoryState` event carry. The page's toggle and lines follow `has_directory`,
/// not `ready` (A4): a refresh or a failed one keeps the search across countries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "state", rename_all = "snake_case")]
#[ts(export)]
pub enum DirectoryState {
    /// Never fetched (or deleted, or purged), and no fetch running.
    None,
    /// A fetch is running; `has_directory`: an older one is attached and searched meanwhile.
    Fetching {
        /// An older directory is attached.
        has_directory: bool,
    },
    /// A directory is attached and no fetch is running.
    Ready {
        /// The swap counter (A3): moves only with a new file; the page re-asks on a new one.
        #[serde(rename = "gen")]
        #[ts(type = "number")]
        generation: i64,
        /// Seconds since its last check (a landing or a 304).
        #[ts(type = "number")]
        age_secs: u64,
        /// Its rows.
        #[ts(type = "number")]
        rows: u64,
    },
    /// The last fetch failed; `has_directory`: the older one stays attached and searched.
    Failed {
        /// The failure, as text.
        error: String,
        /// An older directory is attached.
        has_directory: bool,
    },
}

/// How a background refresh ended — carried by `stations:updated` / `countries:updated`, so
/// the page can tell "re-request, the list changed" from "the expired list stays; stop saying
/// refreshing". Added 2026-09-22 (M3a acceptance item 6): before it, a failed refresh emitted
/// nothing and the page's `refreshing…` never cleared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum RefreshOutcome {
    /// The fetch landed and the stored list was replaced.
    Landed,
    /// Every attempt failed; whatever was stored stays as it was.
    Failed,
}

/// The audio codec radio-browser reports, normalised from its free-text `codec` field.
/// `raw` on [`Station`] keeps the original string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum Codec {
    /// `MP3`.
    Mp3,
    /// `AAC`.
    Aac,
    /// `AAC+` (HE-AAC).
    AacPlus,
    /// `OGG`.
    Ogg,
    /// `FLAC`.
    Flac,
    /// `UNKNOWN`, empty, or anything not listed above.
    Unknown,
}

/// A station as the UI needs it, after [`crate::normalise::stations`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Station {
    /// radio-browser's `stationuuid`: the station's identity everywhere (favourites, recents,
    /// the map's dots, the search's hits).
    pub uuid: String,
    /// Trimmed.
    pub name: String,
    /// `url_resolved` — the playable URL, redirects already followed by radio-browser's checker.
    pub url: String,
    /// The station's homepage as listed, possibly empty (the placeholder rule's broadcaster key).
    pub homepage: String,
    /// The favicon's URL as listed, possibly empty; not fetched by Ondar.
    pub favicon: String,
    /// The ISO 3166-1 code of the country the station is listed under, upper case.
    pub country_code: String,
    /// The codec, normalised from `codec_raw`.
    pub codec: Codec,
    /// The `codec` string as served (`MP3`, `AAC+`, `AAC,H.264`, `UNKNOWN`, the empty string …).
    pub codec_raw: String,
    /// `None` when radio-browser reports 0 — unknown, not broken (decided 2026-09-21).
    pub bitrate_kbps: Option<u32>,
    /// radio-browser's `hls == 1` (kept and flagged; playback is M3c's).
    pub hls: bool,
    /// The codec string names a video codec (`AAC,H.264`, 41 of 25 236 in the census): a TV
    /// feed listed as radio. Kept and flagged; whether to hide it is M3c's decision.
    pub video: bool,
    /// `i64` in Rust; a JSON number on the wire and a `number` in TypeScript — the counts
    /// are far below 2^53 (the census maximum was 10 832 votes).
    #[ts(type = "number")]
    pub votes: i64,
    /// radio-browser's play count (its click counter).
    #[ts(type = "number")]
    pub click_count: i64,
    /// radio-browser's recent change in clicks: the rank's last key.
    #[ts(type = "number")]
    pub click_trend: i64,
    /// `(lat, lng)`; `None` when either is null **or both are 0** (a known default, not a
    /// position — none seen in the census, the rule is a guard).
    pub geo: Option<(f64, f64)>,
    /// radio-browser's `state`, trimmed: a free-text region (`Lisboa`, `New Mexico`), often
    /// empty (29 of PT-60's 56 rows). Added in M4c for the map's hover; a station stored before
    /// cache v3 (a favourite, a recent) has none and reads back as `""` by the serde default.
    #[serde(default)]
    pub state: String,
    /// The uuids of the station's other streams, the best first (0.1.8, one row per station): this
    /// record is the stream a row shows and plays. Absent when it has no other. Filled in where a
    /// list, a search, the favourites or the recents are answered ([`crate::streams`]); never stored.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(as = "Option<Vec<String>>", optional)]
    pub streams: Vec<String>,
    /// `lastcheckok == 1`. With `hidebroken=true` on the request this is always true; kept so a
    /// list from any other source can be filtered the same way.
    pub last_check_ok: bool,
}

/// Where a listed result came from, so the UI can be honest about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CacheSource {
    /// Fetched from the network for this request.
    Fresh,
    /// Served from SQLite. Fresh within its TTL, or expired and being refreshed (see
    /// `refreshing` on the listing). A refresh that failed leaves the list `Cached` with its
    /// age; the `failed` outcome on `stations:updated` is how the page learns of it — there is
    /// no third source (a `StaleAfterFailure` variant nothing constructed was removed on
    /// 2026-09-22, review cleanup: a dead variant in the IPC contract).
    Cached,
}

/// The countries list with its provenance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ListedCountries {
    /// The countries, sorted and grouped as the select shows them.
    pub items: Vec<Country>,
    /// Unix seconds when the network answered.
    #[ts(type = "number")]
    pub fetched_at: i64,
    /// The list's age, seconds.
    #[ts(type = "number")]
    pub age_secs: u64,
    /// Whether it was fetched for this request or served from the cache.
    pub source: CacheSource,
    /// A background refresh is in flight for this list (stale-while-revalidate); a
    /// `stations:updated` event follows when it lands.
    pub refreshing: bool,
}

/// Where a search looks (M5a part 2, P2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[ts(export)]
pub enum SearchScope {
    /// Every country, and the stations with none: needs a directory.
    All,
    /// One country (`""`: the stations with no country), from the directory when there is one,
    /// else from the country's stored list.
    Country {
        /// The code, any case.
        country_code: String,
    },
}

/// What a search searched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum SearchBasis {
    /// The whole directory.
    Directory,
    /// One country's stored list, while there is no directory.
    Country,
}

/// A search's answer: the best rows, whole, and how many matched.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SearchResult {
    /// Which data was searched: the directory's `gen`, or how many times the country's list has
    /// landed in this process. A new one means the rows may have changed.
    #[serde(rename = "gen")]
    #[ts(type = "number")]
    pub generation: i64,
    /// What was searched.
    pub basis: SearchBasis,
    /// Every station that matched, `rows` being the first of them (stations, not streams).
    pub total: u32,
    /// The best matches in rank order, at most the limit asked for.
    pub rows: Vec<Station>,
}

/// One country's station list with its provenance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ListedStations {
    /// The country the list is for, upper case: the page's wrong-source guard keys on it.
    pub country_code: String,
    /// The ranked rows, the whole list (no cap since M5a), one per station ([`crate::streams`]).
    pub items: Vec<Station>,
    /// Unix seconds when the network answered.
    #[ts(type = "number")]
    pub fetched_at: i64,
    /// The list's age, seconds.
    #[ts(type = "number")]
    pub age_secs: u64,
    /// Whether it was fetched for this request or served from the cache.
    pub source: CacheSource,
    /// A background refresh is in flight; a `stations:updated` event follows when it ends.
    pub refreshing: bool,
}
