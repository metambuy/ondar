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

/// The search within one country (M5a): the uuids of the stored list's rows whose folded name
/// holds the folded query, in the list's rank order, every match, and their count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SearchHits {
    /// The matching stations' uuids, in the stored list's rank order.
    pub uuids: Vec<String>,
    /// How many matched (every match is in `uuids`).
    pub total: u32,
}

/// One country's station list with its provenance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ListedStations {
    /// The country the list is for, upper case: the page's wrong-source guard keys on it.
    pub country_code: String,
    /// The ranked rows, the whole list (no cap since M5a).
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
