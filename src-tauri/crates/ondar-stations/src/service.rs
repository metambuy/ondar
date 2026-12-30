//! The service: one thread owns the database and answers every request from it **without
//! awaiting the network**; fetches run as tasks on a small runtime and report back through
//! the same channel. Plan F3 (the split) and F5 (stale-while-revalidate, the `stations:updated`
//! event) are implemented here.
//!
//! Read path for a country's list: fresh in the cache → answered at once as `Cached`. Expired
//! → answered at once as `Cached { refreshing: true }` and a refresh started if none is in
//! flight. Missing → the caller waits under the fetch's key; concurrent callers for one
//! country share one fetch. When a fetch lands the list is replaced in one transaction, every
//! waiter gets `Fresh`, and the event sink receives `StationsUpdated` for the page to
//! re-request. When it fails, waiters get the error (they had nothing to fall back on), an
//! expired list stays where it was, with no age ceiling, and the sink receives the same event
//! with `outcome: Failed` — every fetch ends with exactly one event, so the page can clear its
//! `refreshing` flag (2026-09-22, acceptance item 6). A fetch whose list the cache refuses to
//! store ends exactly like a failed one: `Failed`, nothing replaced — the outcome is derived
//! from the write, never assumed from the fetch (`/code-review` finding 1, 2026-09-22).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use crate::cache::{
    Cache, CacheError, Stored, TTL_DIRECTORY, WAIT_DIRECTORY_CUT, WAIT_DIRECTORY_UNUSABLE,
    system_clock,
};
use crate::client::{Client, ClientError, DirectoryFailure, DirectoryFetch, Received};
use crate::directory::{
    self, DirectoryBuilder, DirectoryIndex, DirectoryOutcome, MIN_DIRECTORY_ROWS, Prepare,
    file_builder,
};
use crate::directory_file;
use crate::filter;
use crate::model::{
    CacheSource, Country, CountryGroup, DirectoryState, ListedCountries, ListedStations,
    RefreshOutcome, SearchBasis, SearchResult, SearchScope, Station,
};
use crate::store;
use crate::streams::{self, Rows};

/// What the shell forwards as Tauri events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A background refresh of this country's list ended. `Landed`: the stored list was
    /// replaced — re-request it. `Failed`: nothing changed; the expired list stays.
    StationsUpdated {
        /// The country whose list was refreshed, upper case.
        country_code: String,
        /// Whether the refresh landed or failed.
        outcome: RefreshOutcome,
    },
    /// The same for the countries list.
    CountriesUpdated {
        /// Whether the refresh landed or failed.
        outcome: RefreshOutcome,
    },
    /// A play was recorded (`record_played` succeeded): the recents list changed. Carries
    /// nothing — the page re-requests `list_recents` if it is showing them (M3b commit 4).
    RecentsUpdated,
    /// A directory fetch ended (M5a part 2): exactly one per fetch, carrying the state after it.
    DirectoryState(DirectoryState),
}

/// Where the service sends its [`Event`]s: the shell's emitter, the tests' log.
pub type EventSink = Arc<dyn Fn(Event) + Send + Sync>;

/// Why a call on the stations service failed.
#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum ServiceError {
    /// radio-browser could not be reached, or answered wrongly.
    #[error("{0}")]
    Client(ClientError),
    /// The cache refused a read or a write.
    #[error("cache: {0}")]
    Cache(String),
    /// The code is neither `""` (no country) nor two ASCII letters.
    #[error("invalid country code {0:?}")]
    InvalidCountry(String),
    /// The no-country list was asked for with no directory stored (M5a part 2, P1).
    #[error("no station directory yet")]
    NoDirectory,
    /// The search's query is blank.
    #[error("the query is blank")]
    InvalidQuery,
    /// The service's thread has stopped (or the reply was dropped).
    #[error("the stations service is not running")]
    Closed,
    /// The cache could not be opened even after its file was moved aside, so the service never
    /// started; every call answers this and the app runs without a directory (`/code-review`
    /// finding 2, 2026-09-22).
    #[error("station directory unavailable: {0}")]
    Unavailable(String),
}

/// A call the cache refused, logged here, once, with the technical text: the page shows a sentence
/// and never the text. There is no `From<CacheError>`, so no call can fail unlogged; the two
/// fetches' ends build `ServiceError::Cache` themselves, beside the WARN they already write.
fn refused(what: &str, e: &CacheError) -> ServiceError {
    log::warn!("stations cache: {what} failed: {e}");
    ServiceError::Cache(e.to_string())
}

type Reply<T> = oneshot::Sender<Result<T, ServiceError>>;

enum Msg {
    ListCountries(Reply<ListedCountries>),
    ListStations(String, Reply<ListedStations>),
    /// The stored list as it stands, expired or not; never a fetch (M4c: the map's read).
    CachedStations(String, Reply<Option<Vec<Station>>>),
    ListFavourites(Reply<Vec<Station>>),
    AddFavourite(Box<Station>, Reply<()>),
    RemoveFavourites(Vec<String>, Reply<bool>),
    ListRecents(Reply<Vec<Station>>),
    /// The engine's session reached its first `Playing` (M3b commit 5): record the recent and
    /// send the click. No reply — nothing waits on a vote.
    Started(String),
    CountriesDone(Result<Vec<Country>, ClientError>),
    StationsDone(String, Result<Vec<Station>, ClientError>),
    /// Fetch the directory if there is none or it is 7 days old (`force`: whatever its age, the
    /// measurement harness's refresh); answers the state after the decision.
    DirectoryEnsure(bool, Reply<DirectoryState>),
    DirectoryGet(Reply<DirectoryState>),
    /// The fetch task's end: the built file to swap in (with its index), a 304 or a failure.
    DirectoryBuilt(Box<DirectoryOutcome>),
    /// The attached directory's index, built off this thread, or why it could not be read.
    DirectoryIndexed(Result<Arc<DirectoryIndex>, CacheError>),
    /// The search (M5a part 2, P2): the query as typed, the country (validated; `None`: all), the
    /// most rows to answer.
    Search(String, Option<String>, usize, Reply<SearchResult>),
    /// The measurement harness's positive control for B7: hold the swap this long.
    SetSwapHold(Duration),
}

/// The handle the shell keeps; cloneable, `Send + Sync`. Every method is answered by the DB
/// thread; none blocks the caller's thread. A degraded handle (`unavailable`) has no thread
/// behind it and answers every call with `ServiceError::Unavailable`.
#[derive(Clone)]
pub struct StationsHandle {
    inner: Handle,
}

#[derive(Clone)]
enum Handle {
    Live(mpsc::Sender<Msg>),
    Unavailable(Arc<str>),
}

impl StationsHandle {
    /// A handle with no service behind it: every method answers `Unavailable(reason)`.
    pub fn unavailable(reason: impl Into<String>) -> StationsHandle {
        StationsHandle {
            inner: Handle::Unavailable(Arc::from(reason.into())),
        }
    }

    async fn ask<T>(&self, build: impl FnOnce(Reply<T>) -> Msg) -> Result<T, ServiceError> {
        let sender = match &self.inner {
            Handle::Live(tx) => tx,
            Handle::Unavailable(reason) => {
                return Err(ServiceError::Unavailable(reason.to_string()));
            }
        };
        let (tx, rx) = oneshot::channel();
        let closed = || {
            log::warn!("stations call not answered: the service is not running");
            ServiceError::Closed
        };
        sender.send(build(tx)).map_err(|_| closed())?;
        rx.await.unwrap_or_else(|_| Err(closed()))
    }
    /// The countries list: from the cache while fresh, else fetched; an expired one is served
    /// at once and refreshed behind (`CountriesUpdated` says how it ended).
    pub async fn list_countries(&self) -> Result<ListedCountries, ServiceError> {
        self.ask(Msg::ListCountries).await
    }
    /// One country's ranked station list, the whole of it: from the cache while fresh, else
    /// fetched (coalesced per country); an expired one is served at once and refreshed behind
    /// (`StationsUpdated` says how it ended).
    ///
    /// `""` is the no-country list (M5a part 2, P1): the directory's rows with no country,
    /// `Cached`, never a fetch; `NoDirectory` without a directory.
    pub async fn list_stations(&self, cc: &str) -> Result<ListedStations, ServiceError> {
        let cc = match country_arg(cc)? {
            CountryArg::NoCountry => String::new(),
            CountryArg::Code(cc) => cc,
        };
        self.ask(|r| Msg::ListStations(cc, r)).await
    }
    /// The country's stored list, expired or not, or `None` when nothing is stored. Never starts
    /// a fetch and never waits on one (M4c, the map's dots): the page's `list_stations` is what
    /// fetches, and a landed refresh is announced by `StationsUpdated` as before.
    /// `""` answers `None`: nothing is stored under the no-country code, and the directory is
    /// not a country's stored list (P1).
    pub async fn cached_stations(&self, cc: &str) -> Result<Option<Vec<Station>>, ServiceError> {
        match country_arg(cc)? {
            CountryArg::NoCountry => Ok(None),
            CountryArg::Code(cc) => self.ask(|r| Msg::CachedStations(cc, r)).await,
        }
    }
    /// Where the directory stands, and a fetch started when there is none or it is 7 days old
    /// (M5a part 2, decision 3); the page calls it when the search opens.
    pub async fn directory_ensure(&self) -> Result<DirectoryState, ServiceError> {
        self.ask(|r| Msg::DirectoryEnsure(false, r)).await
    }
    /// A fetch whatever the directory's age (coalesced with one in flight): the measurement
    /// harness's refresh (B6 to B9); the page never calls it.
    pub async fn directory_refresh(&self) -> Result<DirectoryState, ServiceError> {
        self.ask(|r| Msg::DirectoryEnsure(true, r)).await
    }
    /// Where the directory stands; never a fetch.
    pub async fn directory_state(&self) -> Result<DirectoryState, ServiceError> {
        self.ask(Msg::DirectoryGet).await
    }
    /// The search (M5a part 2, P2): the stations with a stream whose folded name holds the folded
    /// `query`, every one counted and the first `limit` of them (1 to [`MAX_SEARCH_ROWS`]) answered whole, in
    /// rank order. Over the directory when there is one, narrowed to the scope's country before
    /// the cut; without one, a country's stored list is searched instead, and `All` and `""` are
    /// `NoDirectory`. Never a fetch. A blank query is `InvalidQuery`.
    pub async fn search(
        &self,
        query: &str,
        scope: &SearchScope,
        limit: usize,
    ) -> Result<SearchResult, ServiceError> {
        let cc = match scope {
            SearchScope::All => None,
            SearchScope::Country { country_code } => Some(match country_arg(country_code)? {
                CountryArg::NoCountry => String::new(),
                CountryArg::Code(cc) => cc,
            }),
        };
        if query.trim().is_empty() {
            return Err(ServiceError::InvalidQuery);
        }
        let limit = limit.clamp(1, MAX_SEARCH_ROWS);
        self.ask(|r| Msg::Search(query.to_string(), cc, limit, r))
            .await
    }
    /// B7's positive control (debug measurement only): the swap holds the DB thread `hold`.
    pub fn set_swap_hold(&self, hold: Duration) {
        if let Handle::Live(tx) = &self.inner {
            let _ = tx.send(Msg::SetSwapHold(hold));
        }
    }
    /// The favourites, most recently added first.
    pub async fn list_favourites(&self) -> Result<Vec<Station>, ServiceError> {
        self.ask(Msg::ListFavourites).await
    }
    /// Add a favourite (or refresh its stored snapshot).
    pub async fn add_favourite(&self, station: Station) -> Result<(), ServiceError> {
        self.ask(|r| Msg::AddFavourite(Box::new(station), r)).await
    }
    /// Remove these favourites (one station's streams); whether there was one.
    pub async fn remove_favourites(&self, uuids: Vec<String>) -> Result<bool, ServiceError> {
        self.ask(|r| Msg::RemoveFavourites(uuids, r)).await
    }
    /// The recently played stations, the latest first.
    pub async fn list_recents(&self) -> Result<Vec<Station>, ServiceError> {
        self.ask(Msg::ListRecents).await
    }
    /// The shell's one call on `EngineEvent::Started`: never blocks, never answers. On a
    /// degraded handle it is a logged no-op.
    pub fn started(&self, station_id: String) {
        match &self.inner {
            Handle::Live(tx) => {
                let _ = tx.send(Msg::Started(station_id));
            }
            Handle::Unavailable(reason) => {
                log::info!(
                    "started station_id={station_id}: directory unavailable ({reason}); no recent, no click"
                );
            }
        }
    }
}

/// A country argument as the handle reads it (M5a part 2, P1, A5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CountryArg {
    /// Exactly `""`: the no-country code.
    NoCountry,
    /// Two ASCII capitals, after trimming and upper-casing (`pt` is `PT`).
    Code(String),
}

/// The one validator of a country argument: exactly `""` (before any trim) is the no-country
/// code; anything else must be two ASCII letters once trimmed and upper-cased; the rest (`P`,
/// `pt1`, `"  "`: whitespace is not the no-country code) is `InvalidCountry`.
pub fn country_arg(cc: &str) -> Result<CountryArg, ServiceError> {
    if cc.is_empty() {
        return Ok(CountryArg::NoCountry);
    }
    let up = cc.trim().to_ascii_uppercase();
    if up.len() == 2 && up.bytes().all(|b| b.is_ascii_uppercase()) {
        Ok(CountryArg::Code(up))
    } else {
        Err(ServiceError::InvalidCountry(up))
    }
}

/// radio-browser's station uuids: 36 characters of lower-case hex and dashes. The presets'
/// `"manual"` is not one, and neither is anything else the page could hand to `play`.
pub fn looks_like_station_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
        && id.bytes().filter(|&b| b == b'-').count() == 4
}

/// The stations service's constructors: it runs on its own DB thread and is reached through a
/// [`StationsHandle`].
pub struct StationsService;

impl StationsService {
    /// Production: the database at `db_path` (created if missing), the live client, real time.
    /// Never fails: a file that cannot be opened or migrated is moved aside and recreated, and
    /// if that fails too the handle is degraded (`ServiceError::Unavailable` on every call), so
    /// the tray, the popover and audio still come up — until 2026-09-22 the error propagated
    /// to `setup` and the whole app refused to launch (`/code-review` finding 2).
    /// `clicks_suppressed`: a measurement run must not vote (M3b F6 review, F1) — the shell
    /// passes whether its harness is active; the recent is still recorded.
    ///
    /// `directory_dir` is the folder of the whole directory's file (M5a part 2: the app's cache
    /// directory, out of Time Machine); `None` runs without a directory (the search stays the
    /// selected country's).
    pub fn start(
        db_path: &Path,
        directory_dir: Option<&Path>,
        user_agent: &str,
        sink: EventSink,
        clicks_suppressed: bool,
    ) -> StationsHandle {
        Self::start_with_client(
            db_path,
            directory_dir,
            Arc::new(Client::production(user_agent)),
            sink,
            clicks_suppressed,
        )
    }

    /// [`StationsService::start`] with the client given: the measurement harness serves the
    /// pinned directory snapshot through it (debug builds only, the shell's `measure.rs`).
    pub fn start_with_client(
        db_path: &Path,
        directory_dir: Option<&Path>,
        client: Arc<Client>,
        sink: EventSink,
        clicks_suppressed: bool,
    ) -> StationsHandle {
        match open_or_recover(db_path) {
            Ok(mut cache) => {
                if let Some(dir) = directory_dir {
                    match cache.open_directory(dir) {
                        Some(m) => log::info!(
                            "directory at {} gen={} rows={} fetched_at={}",
                            dir.display(),
                            m.generation,
                            m.kept_rows,
                            m.fetched_at
                        ),
                        None => log::info!("directory: none at {}", dir.display()),
                    }
                }
                Self::start_with(cache, client, sink, clicks_suppressed, MIN_DIRECTORY_ROWS)
            }
            Err(reason) => {
                log::error!("stations service not started: {reason}");
                StationsHandle::unavailable(reason)
            }
        }
    }

    /// The pieces injected — the tests' entry point. `directory_floor`: the fewest usable rows a
    /// new directory may have ([`MIN_DIRECTORY_ROWS`] in production; the fixtures hold 292).
    pub fn start_with(
        cache: Cache,
        client: Arc<Client>,
        sink: EventSink,
        clicks_suppressed: bool,
        directory_floor: usize,
    ) -> StationsHandle {
        Self::start_with_builder(
            cache,
            client,
            sink,
            clicks_suppressed,
            file_builder(),
            directory_floor,
        )
    }

    /// [`StationsService::start_with`] with the directory file's writer given (the tests hold
    /// it open to show the DB thread answers while a directory is written).
    pub fn start_with_builder(
        cache: Cache,
        client: Arc<Client>,
        sink: EventSink,
        clicks_suppressed: bool,
        builder: DirectoryBuilder,
        directory_floor: usize,
    ) -> StationsHandle {
        let (tx, rx) = mpsc::channel::<Msg>();
        let mut svc = Service::new(
            cache,
            client,
            sink,
            tx.clone(),
            clicks_suppressed,
            builder,
            directory_floor,
        );
        let handle = StationsHandle {
            inner: Handle::Live(tx),
        };
        // The OS refused a thread: the service cannot run (.claude/rules/rust.md, the exemption).
        #[allow(
            clippy::expect_used,
            reason = "thread spawn at startup; the service cannot run without it"
        )]
        let _db = thread::Builder::new()
            .name("ondar-stations-db".into())
            .spawn(move || {
                svc.load_directory_index();
                while let Ok(msg) = rx.recv() {
                    svc.handle(msg);
                }
                log::info!("stations service stopped");
            })
            .expect("spawn stations db thread");
        handle
    }
}

/// Open the cache; if that fails, move the file (with its `-wal`/`-shm`) aside as
/// `<name>.corrupt-<unix seconds>` and open once more on a fresh file. The error text carries
/// both attempts when the second fails too.
fn open_or_recover(db_path: &Path) -> Result<Cache, String> {
    let first = match Cache::open(db_path, system_clock()) {
        Ok(cache) => {
            log::info!("stations cache at {}", db_path.display());
            return Ok(cache);
        }
        Err(e) => e,
    };
    log::warn!(
        "stations cache at {} cannot be opened ({first}); moving it aside and recreating",
        db_path.display()
    );
    let aside = move_aside(db_path)
        .map_err(|e| format!("{first}; and moving the file aside failed: {e}"))?;
    match Cache::open(db_path, system_clock()) {
        Ok(cache) => {
            log::warn!(
                "stations cache recreated at {} (the old file is {})",
                db_path.display(),
                aside.display()
            );
            Ok(cache)
        }
        Err(second) => Err(format!("{first}; on a recreated file: {second}")),
    }
}

/// Rename `<db>`, `<db>-wal` and `<db>-shm` (those that exist) to `<db>.corrupt-<ts>` and the
/// same with the suffixes; returns the base name they were moved to.
fn move_aside(db_path: &Path) -> std::io::Result<PathBuf> {
    let aside = with_suffix(db_path, &format!(".corrupt-{}", (system_clock())()));
    for suffix in ["", "-wal", "-shm"] {
        let from = with_suffix(db_path, suffix);
        if from.exists() {
            std::fs::rename(&from, with_suffix(&aside, suffix))?;
        }
    }
    Ok(aside)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

struct Service {
    cache: Cache,
    client: Arc<Client>,
    sink: EventSink,
    tx: mpsc::Sender<Msg>,
    runtime: tokio::runtime::Runtime,
    /// A key present means a fetch is in flight; the vector holds the callers waiting for it
    /// (empty for a background refresh).
    pending_stations: HashMap<String, Vec<Reply<ListedStations>>>,
    pending_countries: Option<Vec<Reply<ListedCountries>>>,
    /// The measurement harness is active: record recents, send no click (F1).
    clicks_suppressed: bool,
    /// The lists answered or landed in this process, as the service reads them again: built at
    /// a country's first `list_stations` and at each landing (9 ms at the US), or from the cache for
    /// a country not yet listed here. Always the stored list's.
    held: HashMap<String, HeldList>,
    /// How many times each country's list has landed in this process: the search's `gen` while
    /// there is no directory.
    landings: HashMap<String, i64>,
    /// The attached directory's folded index (P7), replaced in the swap's own handler call (A1).
    directory_index: Option<Arc<DirectoryIndex>>,
    /// The index is being built off this thread.
    index_loading: bool,
    /// The searches that came before it, answered when it is in.
    waiting_searches: Vec<Search>,
    /// When the directory fetch in flight started; `None`: none in flight.
    directory_pending: Option<Instant>,
    /// The last directory fetch's failure, cleared by the next landing or 304.
    directory_error: Option<String>,
    /// Until when no directory fetch starts unless forced, on the cache's clock (F4): set by a
    /// failure that cost a download. In memory: a relaunch asks again.
    directory_wait_until: Option<i64>,
    /// Writes the directory file (the tests' gate holds it).
    builder: DirectoryBuilder,
    /// The fewest usable rows a new directory may have.
    directory_floor: usize,
    /// B7's positive control: the swap sleeps this long on this thread (zero outside it).
    swap_hold: Duration,
}

impl Service {
    fn new(
        cache: Cache,
        client: Arc<Client>,
        sink: EventSink,
        tx: mpsc::Sender<Msg>,
        clicks_suppressed: bool,
        builder: DirectoryBuilder,
        directory_floor: usize,
    ) -> Service {
        #[allow(
            clippy::expect_used,
            reason = "runtime construction at startup; the service cannot run without it"
        )]
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("ondar-stations-fetch")
            .build()
            .expect("stations fetch runtime");
        Service {
            cache,
            client,
            sink,
            tx,
            runtime,
            clicks_suppressed,
            pending_stations: HashMap::new(),
            pending_countries: None,
            held: HashMap::new(),
            landings: HashMap::new(),
            directory_index: None,
            index_loading: false,
            waiting_searches: Vec::new(),
            directory_pending: None,
            directory_error: None,
            directory_wait_until: None,
            builder,
            directory_floor,
            swap_hold: Duration::ZERO,
        }
    }
}

/// The most rows a search answers (M5a part 2, decision 1): B3 failed with every match sent.
pub const MAX_SEARCH_ROWS: usize = 200;

/// A country's stored list as the service reads it again (M5a, 0.1.8): each stream's folded name,
/// by rank, searched while there is no directory; and which streams are one station.
struct HeldList {
    folded: Vec<String>,
    rows: Rows,
}

impl HeldList {
    fn of(items: &[Station]) -> HeldList {
        HeldList {
            folded: items.iter().map(|s| filter::fold(&s.name)).collect(),
            rows: streams::group(items),
        }
    }
}

/// A search as it was asked, and who waits for it.
struct Search {
    query: String,
    cc: Option<String>,
    limit: usize,
    reply: Reply<SearchResult>,
}

/// The first `limit` of the rows `found`, each as its streams' ranks.
fn ranks_of(rows: &Rows, found: &[usize], limit: usize) -> Vec<Vec<usize>> {
    let best = found.iter().take(limit);
    best.map(|&row| rows.get(row).collect()).collect()
}

fn listed_stations(
    cc: &str,
    s: Stored<Vec<Station>>,
    source: CacheSource,
    refreshing: bool,
) -> ListedStations {
    ListedStations {
        country_code: cc.to_string(),
        items: s.items,
        fetched_at: s.fetched_at,
        age_secs: s.age_secs,
        source,
        refreshing,
    }
}

fn listed_countries(
    s: Stored<Vec<Country>>,
    source: CacheSource,
    refreshing: bool,
    no_country: Option<u32>,
) -> ListedCountries {
    let mut items = crate::country_table::arrange(s.items);
    if let Some(station_count) = no_country {
        items.push(Country {
            code: String::new(),
            name: "No country".to_string(),
            group: CountryGroup::NoCountry,
            station_count,
        });
    }
    ListedCountries {
        items,
        fetched_at: s.fetched_at,
        age_secs: s.age_secs,
        source,
        refreshing,
    }
}

impl Service {
    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::ListStations(cc, reply) => self.list_stations(&cc, reply),
            Msg::CachedStations(cc, reply) => {
                let stored = self.cache.stations(&cc).map(|o| o.map(|s| s.items));
                let _ =
                    reply.send(stored.map_err(|e| refused(&format!("stored list cc={cc}"), &e)));
            }
            Msg::StationsDone(cc, result) => self.stations_done(cc, result),
            Msg::ListCountries(reply) => self.list_countries(reply),
            Msg::CountriesDone(result) => self.countries_done(result),
            Msg::ListFavourites(reply) => {
                let stored = store::list_favourites(&self.cache);
                let _ =
                    reply.send(self.name_streams(stored.map_err(|e| refused("favourites", &e))));
            }
            Msg::AddFavourite(station, reply) => {
                let _ = reply.send(
                    store::add_favourite(&self.cache, &station)
                        .map_err(|e| refused("add favourite", &e)),
                );
            }
            Msg::RemoveFavourites(uuids, reply) => {
                let _ = reply.send(
                    store::remove_favourites(&self.cache, &uuids)
                        .map_err(|e| refused("remove favourite", &e)),
                );
            }
            Msg::ListRecents(reply) => {
                let stored = store::list_recents(&self.cache);
                let _ = reply.send(self.name_streams(stored.map_err(|e| refused("recents", &e))));
            }
            Msg::Started(station_id) => self.started(station_id),
            Msg::DirectoryEnsure(force, reply) => {
                let state = self.directory_ensure(force);
                let _ = reply.send(Ok(state));
            }
            Msg::DirectoryGet(reply) => {
                let _ = reply.send(Ok(self.directory_state()));
            }
            Msg::DirectoryBuilt(outcome) => self.directory_built(*outcome),
            Msg::DirectoryIndexed(index) => self.directory_indexed(index),
            Msg::Search(query, cc, limit, reply) => self.search_or_wait(Search {
                query,
                cc,
                limit,
                reply,
            }),
            Msg::SetSwapHold(hold) => self.swap_hold = hold,
        }
    }

    /// The directory's state now: a fetch in flight, else the last failure, else the attached
    /// directory, else none.
    fn directory_state(&self) -> DirectoryState {
        let meta = match self.cache.directory_meta() {
            Ok(m) => m,
            Err(e) => {
                return DirectoryState::Failed {
                    error: e.to_string(),
                    has_directory: false,
                };
            }
        };
        let has_directory = meta.is_some();
        if self.directory_pending.is_some() {
            return DirectoryState::Fetching { has_directory };
        }
        if let Some(error) = &self.directory_error {
            return DirectoryState::Failed {
                error: error.clone(),
                has_directory,
            };
        }
        match meta {
            None => DirectoryState::None,
            Some(m) => {
                let checked = self
                    .cache
                    .directory_checked_at()
                    .ok()
                    .flatten()
                    .unwrap_or(m.fetched_at);
                DirectoryState::Ready {
                    generation: m.generation,
                    age_secs: u64::try_from(self.cache.now() - checked).unwrap_or(0),
                    rows: u64::try_from(m.kept_rows).unwrap_or(0),
                }
            }
        }
    }

    /// Decision 3: fetch when there is no directory or its last check is 7 days old (`force`:
    /// whatever its age); never two fetches at once. Sends `If-None-Match` with the stored
    /// `ETag`. After a failure that cost a download, none starts for a while unless forced
    /// ([`Service::directory_failed`]). Answers the state after the decision.
    fn directory_ensure(&mut self, force: bool) -> DirectoryState {
        if self.directory_pending.is_some() {
            return self.directory_state();
        }
        let Some(dir) = self.cache.directory_dir().map(Path::to_path_buf) else {
            log::warn!("directory not fetched: no folder for it");
            self.directory_error = Some("no folder for the station directory".to_string());
            return self.directory_state();
        };
        let meta = match self.cache.directory_meta() {
            Ok(m) => m,
            Err(e) => {
                log::warn!("directory not fetched: {e}");
                self.directory_error = Some(e.to_string());
                return self.directory_state();
            }
        };
        let now = self.cache.now();
        if let Some(m) = &meta {
            let checked = self
                .cache
                .directory_checked_at()
                .ok()
                .flatten()
                .unwrap_or(m.fetched_at);
            if !force && now - checked < TTL_DIRECTORY {
                return self.directory_state();
            }
        }
        if !force && self.directory_wait_until.is_some_and(|until| now < until) {
            return self.directory_state();
        }
        let known: Option<HashSet<String>> = match self.cache.countries() {
            Ok(Some(c)) => Some(c.items.into_iter().map(|c| c.code).collect()),
            _ => None,
        };
        let etag = meta.as_ref().and_then(|m| m.etag.clone());
        let prepare = Prepare {
            known,
            generation: meta.as_ref().map_or(1, |m| m.generation + 1),
            fetched_at: now,
            dir,
            builder: self.builder.clone(),
            floor: self.directory_floor,
        };
        log::info!(
            "directory fetch start force={force} has_directory={} etag={etag:?}",
            meta.is_some()
        );
        self.directory_pending = Some(Instant::now());
        let client = self.client.clone();
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            let outcome = match client.directory(etag).await {
                Err(DirectoryFailure { error, received }) => DirectoryOutcome::Failed {
                    error: error.to_string(),
                    received,
                },
                Ok(DirectoryFetch::NotModified) => DirectoryOutcome::NotModified,
                Ok(DirectoryFetch::Rows(rows)) => {
                    log::info!("directory build start rows={}", rows.stations.len());
                    let built =
                        tokio::task::spawn_blocking(move || directory::prepare(rows, &prepare))
                            .await;
                    match built {
                        Ok(Ok(b)) => {
                            log::info!(
                                "directory build done rank_ms={:.1} write_ms={:.1}",
                                b.rank.as_secs_f64() * 1e3,
                                b.write.as_secs_f64() * 1e3
                            );
                            DirectoryOutcome::Built(Box::new(b))
                        }
                        Ok(Err(e)) => DirectoryOutcome::Failed {
                            error: e.to_string(),
                            received: Received::Whole,
                        },
                        Err(e) => DirectoryOutcome::Failed {
                            error: format!("the build did not finish: {e}"),
                            received: Received::Whole,
                        },
                    }
                }
            };
            let _ = tx.send(Msg::DirectoryBuilt(Box::new(outcome)));
        });
        self.directory_state()
    }

    /// A directory fetch ended: the swap, its index in the same call (A1), the check stamp,
    /// then exactly one `DirectoryState` event (and `CountriesUpdated` after a swap, so the
    /// select re-asks and gains or keeps "No country").
    fn directory_built(&mut self, outcome: DirectoryOutcome) {
        let started = self.directory_pending.take();
        let mut swapped = false;
        match outcome {
            DirectoryOutcome::Failed { error, received } => {
                log::warn!("directory fetch failed: {error} (the stored directory, if any, stays)");
                self.directory_failed(error, received);
            }
            DirectoryOutcome::NotModified => {
                if let Err(e) = self.cache.touch_directory_check(self.cache.now()) {
                    log::warn!("directory: the check stamp not written: {e}");
                }
                log::info!("directory not modified (304)");
                self.directory_error = None;
                self.directory_wait_until = None;
            }
            DirectoryOutcome::Built(b) => {
                let t_swap = Instant::now();
                log::info!("directory swap start gen={}", b.meta.generation);
                if !self.swap_hold.is_zero() {
                    thread::sleep(self.swap_hold);
                }
                match self.cache.swap_directory() {
                    Ok(meta) => {
                        // (e): the index swaps with the file, before this call returns to the
                        // queue, so no message sees the new file with the old index (A1).
                        self.directory_index = Some(Arc::new(b.index));
                        if let Err(e) = self.cache.touch_directory_check(self.cache.now()) {
                            log::warn!("directory: the check stamp not written: {e}");
                        }
                        self.directory_error = None;
                        self.directory_wait_until = None;
                        swapped = true;
                        let ms = |d: Duration| d.as_secs_f64() * 1e3;
                        log::info!("directory swap done swap_ms={:.1}", ms(t_swap.elapsed()));
                        log::info!(
                            "directory fetched rows={} kept={} fetch_ms={:.1} parse_ms={:.1} rank_ms={:.1} write_ms={:.1} swap_ms={:.1} total_ms={:.1} gen={}",
                            meta.source_rows,
                            meta.kept_rows,
                            ms(b.fetch),
                            ms(b.parse),
                            ms(b.rank),
                            ms(b.write),
                            ms(t_swap.elapsed()),
                            started.map_or(0.0, |s| ms(s.elapsed())),
                            meta.generation
                        );
                    }
                    Err(e) => {
                        log::warn!("directory swap failed: {e}");
                        if !self.cache.directory_attached().unwrap_or(false) {
                            self.directory_index = None;
                        }
                        self.directory_failed(e.to_string(), Received::Whole);
                    }
                }
            }
        }
        (self.sink)(Event::DirectoryState(self.directory_state()));
        if swapped {
            (self.sink)(Event::CountriesUpdated {
                outcome: RefreshOutcome::Landed,
            });
        }
    }

    /// The state after a failed fetch, and how long the next one waits (F4): by what this one
    /// cost, so a failure that received nothing (offline) waits for nothing and the next ask after
    /// reconnecting fetches at once.
    fn directory_failed(&mut self, error: String, received: Received) {
        self.directory_error = Some(error);
        let wait = match received {
            Received::Nothing => None,
            Received::Part => Some(WAIT_DIRECTORY_CUT),
            Received::Whole => Some(WAIT_DIRECTORY_UNUSABLE),
        };
        self.directory_wait_until = wait.map(|w| self.cache.now() + w);
        if let Some(w) = wait {
            log::info!("directory: the next fetch waits {w} s (received {received:?})");
        }
    }

    /// Build the attached directory's index off this thread, unless one is being built: at launch,
    /// and again for a search that finds none.
    fn load_directory_index(&mut self) {
        if self.index_loading {
            return;
        }
        let Some(dir) = self.cache.directory_dir() else {
            return;
        };
        if !self.cache.directory_attached().unwrap_or(false) {
            return;
        }
        let live = directory_file::live_path(dir);
        let tx = self.tx.clone();
        self.index_loading = true;
        self.runtime.spawn_blocking(move || {
            let t = Instant::now();
            let read = directory_file::read_index_streams(&live);
            let index = read.map(|(generation, streams)| {
                let index = DirectoryIndex::of(generation, &streams);
                log::info!(
                    "directory index loaded gen={generation} streams={} rows={} ms={:.1}",
                    index.entries.len(),
                    index.rows.len(),
                    t.elapsed().as_secs_f64() * 1e3
                );
                Arc::new(index)
            });
            let _ = tx.send(Msg::DirectoryIndexed(index));
        });
    }

    /// The index built off this thread, kept only if it is still the attached file's and none is
    /// installed (a swap since then installed its own); then the searches that waited for it.
    fn directory_indexed(&mut self, index: Result<Arc<DirectoryIndex>, CacheError>) {
        self.index_loading = false;
        let waiting = std::mem::take(&mut self.waiting_searches);
        let index = match index {
            Ok(index) => index,
            Err(e) => {
                let error = refused("search index", &e);
                for search in waiting {
                    let _ = search.reply.send(Err(error.clone()));
                }
                return;
            }
        };
        let current = self
            .cache
            .directory_meta()
            .ok()
            .flatten()
            .map(|m| m.generation);
        if self.directory_index.is_none() && current == Some(index.generation) {
            self.directory_index = Some(index);
        }
        for search in waiting {
            self.search_or_wait(search);
        }
    }

    /// Answers a search, or keeps it until the directory's index is in: with a directory attached
    /// and no index yet, one is being built or is started here, never on this thread (0.1.8: it
    /// reads every stored stream whole).
    fn search_or_wait(&mut self, search: Search) {
        if self.directory_index.is_none() {
            match self.cache.directory_meta() {
                Err(e) => {
                    let _ = search.reply.send(Err(refused("search index", &e)));
                    return;
                }
                Ok(Some(_)) => {
                    self.waiting_searches.push(search);
                    self.load_directory_index();
                    return;
                }
                Ok(None) => {}
            }
        }
        let answer = self.search(&search.query, search.cc.as_deref(), search.limit);
        let _ = search.reply.send(answer);
    }

    fn search(
        &mut self,
        query: &str,
        cc: Option<&str>,
        limit: usize,
    ) -> Result<SearchResult, ServiceError> {
        let needle = filter::fold(query);
        // Each row found, as its streams' ranks.
        let (generation, basis, total, best) = match (&self.directory_index, cc) {
            (Some(index), cc) => {
                let found: Vec<usize> = index.matches(&needle, cc).collect();
                let best = ranks_of(&index.rows, &found, limit);
                (index.generation, SearchBasis::Directory, found.len(), best)
            }
            (None, Some(cc)) if !cc.is_empty() => {
                self.ensure_held(cc)?;
                let (total, best) = self.held.get(cc).map_or_else(Default::default, |list| {
                    let matches =
                        |i: usize| list.folded.get(i).is_some_and(|f| f.contains(&needle));
                    let found: Vec<usize> = (0..list.rows.len())
                        .filter(|&row| list.rows.get(row).any(matches))
                        .collect();
                    (found.len(), ranks_of(&list.rows, &found, limit))
                });
                let landings = self.landings.get(cc).copied().unwrap_or(0);
                (landings, SearchBasis::Country, total, best)
            }
            (None, _) => return Err(ServiceError::NoDirectory),
        };
        let mut rows = Vec::with_capacity(best.len());
        for ranks in best {
            let streams = match (basis, cc) {
                (SearchBasis::Country, Some(cc)) => self.cache.stations_by_rank(cc, &ranks),
                _ => self.cache.directory_rows_by_rank(&ranks),
            }
            .map_err(|e| refused("search rows", &e))?;
            rows.extend(streams::row_of(streams));
        }
        Ok(SearchResult {
            generation,
            basis,
            total: u32::try_from(total).unwrap_or(u32::MAX),
            rows,
        })
    }

    /// Favourites or recents, each with the names of its station's other streams, so the page knows
    /// the station whichever of them plays. The stored record itself is untouched.
    fn name_streams(
        &mut self,
        stored: Result<Vec<Station>, ServiceError>,
    ) -> Result<Vec<Station>, ServiceError> {
        let mut stations = stored?;
        for s in &mut stations {
            s.streams = self.other_streams(&s.country_code, &s.uuid);
        }
        Ok(stations)
    }

    /// The other streams of the station that has `uuid`, the best first: as its country's list has
    /// them if this process has listed it, else as the directory does, else from the stored list.
    /// None when no list has it; a failed read is one WARN and none, never a list refused.
    fn other_streams(&mut self, cc: &str, uuid: &str) -> Vec<String> {
        let found = self
            .streams_in_list(cc, uuid)
            .and_then(|found| match found {
                None => match self.streams_in_directory(uuid)? {
                    None if !cc.is_empty() && !self.held.contains_key(cc) => {
                        self.ensure_held(cc)?;
                        self.streams_in_list(cc, uuid)
                    }
                    other => Ok(other),
                },
                found => Ok(found),
            });
        // The WARN is `refused`'s, where the read failed.
        let mut uuids = found.ok().flatten().unwrap_or_default();
        uuids.retain(|u| u != uuid);
        uuids
    }

    /// The streams of `uuid`'s station in `cc`'s list, if this process holds it and it has it.
    fn streams_in_list(&self, cc: &str, uuid: &str) -> Result<Option<Vec<String>>, ServiceError> {
        let failed = |e: CacheError| refused("a station's streams", &e);
        let Some(list) = self.held.get(cc) else {
            return Ok(None);
        };
        let rank = self.cache.station_rank(cc, uuid).map_err(failed)?;
        let Some(row) = rank.and_then(|rank| list.rows.of(rank)) else {
            return Ok(None);
        };
        let ranks: Vec<usize> = list.rows.get(row).collect();
        let streams = self.cache.stations_by_rank(cc, &ranks).map_err(failed)?;
        Ok(Some(streams.into_iter().map(|s| s.uuid).collect()))
    }

    /// The same in the directory, once its index is in.
    fn streams_in_directory(&self, uuid: &str) -> Result<Option<Vec<String>>, ServiceError> {
        let failed = |e: CacheError| refused("a station's streams", &e);
        let Some(index) = &self.directory_index else {
            return Ok(None);
        };
        let rank = self.cache.directory_rank(uuid).map_err(failed)?;
        let Some(row) = rank.and_then(|rank| index.rows.of(rank)) else {
            return Ok(None);
        };
        let ranks: Vec<usize> = index.rows.get(row).collect();
        let streams = self.cache.directory_rows_by_rank(&ranks).map_err(failed)?;
        Ok(Some(streams.into_iter().map(|s| s.uuid).collect()))
    }

    /// Holds `cc`'s stored list, read from the cache when this process has not listed it yet;
    /// a country with nothing stored gets none.
    fn ensure_held(&mut self, cc: &str) -> Result<(), ServiceError> {
        if !self.held.contains_key(cc)
            && let Some(stored) = self
                .cache
                .stations(cc)
                .map_err(|e| refused(&format!("search in cc={cc}"), &e))?
        {
            self.held
                .insert(cc.to_string(), HeldList::of(&stored.items));
        }
        Ok(())
    }

    /// `stored` as it is answered, one row per station. What is held for `cc` is its stored list's:
    /// computed here once, then at each landing.
    fn one_row_per_station(
        &mut self,
        cc: &str,
        mut stored: Stored<Vec<Station>>,
    ) -> Stored<Vec<Station>> {
        let list = self
            .held
            .entry(cc.to_string())
            .or_insert_with(|| HeldList::of(&stored.items));
        stored.items = streams::stations(stored.items, &list.rows);
        stored
    }

    /// The no-country entry's count for the countries list, or `None` with no directory.
    fn no_country_count(&self) -> Option<u32> {
        if !self.cache.directory_attached().unwrap_or(false) {
            return None;
        }
        let n = match &self.directory_index {
            Some(index) => index.no_country_count(),
            None => self
                .cache
                .directory_no_country()
                .map_or(0, |v| streams::group(&v).len()),
        };
        Some(u32::try_from(n).unwrap_or(u32::MAX))
    }

    /// `list_stations("")`: the directory's no-country rows, `Cached`, the directory's age.
    fn list_no_country(&mut self, reply: Reply<ListedStations>) {
        let answer = (|| {
            let failed = |e: CacheError| refused("no-country list", &e);
            let Some(meta) = self.cache.directory_meta().map_err(failed)? else {
                return Err(ServiceError::NoDirectory);
            };
            let items = self.cache.directory_no_country().map_err(failed)?;
            let rows = streams::group(&items);
            let items = streams::stations(items, &rows);
            let age = (self.cache.now() - meta.fetched_at).max(0);
            Ok(ListedStations {
                country_code: String::new(),
                items,
                fetched_at: meta.fetched_at,
                age_secs: u64::try_from(age).unwrap_or(0),
                source: CacheSource::Cached,
                refreshing: self.directory_pending.is_some(),
            })
        })();
        let _ = reply.send(answer);
    }

    /// The first `Playing` of a session (M3b commit 5): the recent, from the cached snapshot
    /// of the station, then one click on the fetch runtime. Neither can reach back: the click
    /// task sends nothing to this thread and emits no event; its outcome is one log line.
    fn started(&mut self, station_id: String) {
        match self.cache.station_by_uuid(&station_id) {
            Ok(Some(station)) => match store::record_played(&self.cache, &station) {
                Ok(()) => (self.sink)(Event::RecentsUpdated),
                Err(e) => log::warn!("started station_id={station_id}: recent not recorded: {e}"),
            },
            Ok(None) => {
                log::info!("started station_id={station_id}: not a directory station; no recent");
            }
            Err(e) => log::warn!("started station_id={station_id}: lookup failed: {e}"),
        }
        if !looks_like_station_uuid(&station_id) {
            log::info!("click station_id={station_id}: not a station uuid; no click");
            return;
        }
        if self.clicks_suppressed {
            log::info!("click uuid={station_id} suppressed=measurement");
            return;
        }
        let client = self.client.clone();
        self.runtime.spawn(async move {
            match client.click(&station_id).await {
                Ok(ack) => log::info!(
                    "click uuid={station_id} status={} body={:?}",
                    ack.status,
                    ack.body_excerpt
                ),
                Err(e) => log::warn!("click uuid={station_id} failed: {e}"),
            }
        });
    }

    fn list_stations(&mut self, cc: &str, reply: Reply<ListedStations>) {
        if cc.is_empty() {
            self.list_no_country(reply);
            return;
        }
        match self.cache.stations(cc) {
            Err(e) => {
                let _ = reply.send(Err(refused(&format!("list cc={cc}"), &e)));
            }
            Ok(Some(stored)) if !stored.expired => {
                let refreshing = self.pending_stations.contains_key(cc);
                let stored = self.one_row_per_station(cc, stored);
                let _ = reply.send(Ok(listed_stations(
                    cc,
                    stored,
                    CacheSource::Cached,
                    refreshing,
                )));
            }
            Ok(Some(stored)) => {
                // Expired: serve it now, refresh behind it (F5).
                let stored = self.one_row_per_station(cc, stored);
                let _ = reply.send(Ok(listed_stations(cc, stored, CacheSource::Cached, true)));
                self.ensure_stations_fetch(cc, None);
            }
            Ok(None) => self.ensure_stations_fetch(cc, Some(reply)),
        }
    }

    /// Coalesce onto a fetch in flight, or start one. A `waiter` is only added when the caller
    /// had no list to be answered with.
    fn ensure_stations_fetch(&mut self, cc: &str, waiter: Option<Reply<ListedStations>>) {
        if let Some(waiters) = self.pending_stations.get_mut(cc) {
            waiters.extend(waiter);
            return;
        }
        self.pending_stations
            .insert(cc.to_string(), waiter.into_iter().collect());
        let expected = self.cache.station_count(cc).unwrap_or(None);
        let client = self.client.clone();
        let tx = self.tx.clone();
        let cc = cc.to_string();
        log::info!("stations fetch cc={cc} expected={expected:?}");
        self.runtime.spawn(async move {
            let result = client.stations(&cc, expected).await;
            let _ = tx.send(Msg::StationsDone(cc, result));
        });
    }

    fn stations_done(&mut self, cc: String, result: Result<Vec<Station>, ClientError>) {
        let waiters = self.pending_stations.remove(&cc).unwrap_or_default();
        let stored = match result {
            Ok(rows) => {
                let source_rows = rows.len();
                let ranked = filter::rank(rows);
                let fetched_at = self.cache.now();
                // B6 (M5a): the cache write at the largest country, on this thread, ≤ 50 ms
                let t_write = std::time::Instant::now();
                match self
                    .cache
                    .put_stations(&cc, &ranked, source_rows, fetched_at)
                {
                    Ok(()) => {
                        let write = t_write.elapsed();
                        self.held.insert(cc.clone(), HeldList::of(&ranked));
                        *self.landings.entry(cc.clone()).or_default() += 1;
                        log::info!(
                            "stations fetched cc={cc} source=fresh rows={source_rows} kept={} write_ms={:.1}",
                            ranked.len(),
                            write.as_secs_f64() * 1e3
                        );
                        let stored = Stored::just_fetched(ranked, fetched_at);
                        Ok(self.one_row_per_station(&cc, stored))
                    }
                    Err(e) => {
                        log::warn!(
                            "stations fetched cc={cc} rows={source_rows} but the cache refused \
                             the list: {e} (nothing replaced)"
                        );
                        Err(ServiceError::Cache(e.to_string()))
                    }
                }
            }
            Err(e) => {
                log::warn!(
                    "stations fetch failed cc={cc}: {e}{}",
                    if waiters.is_empty() {
                        " (expired list stays)"
                    } else {
                        " (no cache)"
                    }
                );
                Err(ServiceError::Client(e))
            }
        };
        let outcome = finish(
            waiters,
            &stored.map(|s| listed_stations(&cc, s, CacheSource::Fresh, false)),
        );
        (self.sink)(Event::StationsUpdated {
            country_code: cc,
            outcome,
        });
    }

    fn list_countries(&mut self, reply: Reply<ListedCountries>) {
        match self.cache.countries() {
            Err(e) => {
                let _ = reply.send(Err(refused("countries", &e)));
            }
            Ok(Some(stored)) if !stored.expired => {
                let refreshing = self.pending_countries.is_some();
                let _ = reply.send(Ok(listed_countries(
                    stored,
                    CacheSource::Cached,
                    refreshing,
                    self.no_country_count(),
                )));
            }
            Ok(Some(stored)) => {
                let _ = reply.send(Ok(listed_countries(
                    stored,
                    CacheSource::Cached,
                    true,
                    self.no_country_count(),
                )));
                self.ensure_countries_fetch(None);
            }
            Ok(None) => self.ensure_countries_fetch(Some(reply)),
        }
    }

    fn ensure_countries_fetch(&mut self, waiter: Option<Reply<ListedCountries>>) {
        if let Some(waiters) = self.pending_countries.as_mut() {
            waiters.extend(waiter);
            return;
        }
        self.pending_countries = Some(waiter.into_iter().collect());
        let client = self.client.clone();
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            let result = client.countries().await;
            let _ = tx.send(Msg::CountriesDone(result));
        });
    }

    fn countries_done(&mut self, result: Result<Vec<Country>, ClientError>) {
        let waiters = self.pending_countries.take().unwrap_or_default();
        let stored = match result {
            Ok(items) => {
                let fetched_at = self.cache.now();
                match self.cache.put_countries(&items, fetched_at) {
                    Ok(()) => {
                        log::info!("countries fetched source=fresh rows={}", items.len());
                        Ok(Stored::just_fetched(items, fetched_at))
                    }
                    Err(e) => {
                        log::warn!(
                            "countries fetched rows={} but the cache refused the list: {e} \
                             (nothing replaced)",
                            items.len()
                        );
                        Err(ServiceError::Cache(e.to_string()))
                    }
                }
            }
            Err(e) => {
                log::warn!("countries fetch failed: {e}");
                Err(ServiceError::Client(e))
            }
        };
        let no_country = self.no_country_count();
        let outcome = finish(
            waiters,
            &stored.map(|s| listed_countries(s, CacheSource::Fresh, false, no_country)),
        );
        (self.sink)(Event::CountriesUpdated { outcome });
    }
}

/// The one exit of a fetch: every waiter gets the same result, and the outcome the sink
/// announces is derived from it — `Landed` only when the list was stored. Until 2026-09-22 the
/// `Ok` arm announced `Landed` after the `match` on the put regardless of how the put went, so
/// a cache that refused the write (read-only, full disk) made the page's re-request start
/// another full-country fetch, forever (`/code-review` finding 1). The reply is built from
/// what was just written (`Stored::just_fetched`), so there is no re-read and no arm in which
/// a waiter could be dropped without an answer.
fn finish<T: Clone>(waiters: Vec<Reply<T>>, result: &Result<T, ServiceError>) -> RefreshOutcome {
    let outcome = if result.is_ok() {
        RefreshOutcome::Landed
    } else {
        RefreshOutcome::Failed
    };
    for w in waiters {
        let _ = w.send(result.clone());
    }
    outcome
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use super::*;
    use crate::cache::TTL_STATIONS;
    use crate::cache::tests::{fake_clock, st};
    use crate::client::fakes::*;

    const T0: i64 = 1_800_000_000;
    /// The directory floor the tests run with: under the fixture's 292 kept rows.
    const FLOOR: usize = 100;

    fn events() -> (EventSink, Arc<Mutex<Vec<Event>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let l = log.clone();
        (Arc::new(move |e| l.lock().unwrap().push(e)), log)
    }

    /// What `service` hands a test: the handle, the fake clock's time, the event log and a
    /// cache for assertions.
    type Started = (
        StationsHandle,
        Arc<Mutex<i64>>,
        Arc<Mutex<Vec<Event>>>,
        Cache,
    );

    fn service(transport: Arc<FakeTransport>, clock_start: i64) -> Started {
        let (clock, now) = fake_clock(clock_start);
        let cache = Cache::in_memory(clock.clone()).unwrap();
        let (sink, log) = events();
        // A second cache on its own connection cannot see an in-memory database; the tests that
        // need a pre-filled list fill this one before handing it over.
        let client = Arc::new(client(transport, FakeHosts::new(&["h"]), FakeTiming::new()));
        let cache_for_assertions = Cache::in_memory(clock).unwrap();
        (
            StationsService::start_with(cache, client, sink, false, FLOOR),
            now,
            log,
            cache_for_assertions,
        )
    }

    /// A service whose cache already holds one PT list with `UUID`, for the click tests.
    const UUID: &str = "01234567-89ab-cdef-0123-456789abcdef";
    fn service_with_station(
        transport: Arc<FakeTransport>,
        clicks_suppressed: bool,
    ) -> (StationsHandle, Arc<Mutex<Vec<Event>>>) {
        let (clock, _) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        cache.put_stations("PT", &[st(UUID, 3)], 1, T0).unwrap();
        let (sink, log) = events();
        let client = Arc::new(client(transport, FakeHosts::new(&["h"]), FakeTiming::new()));
        (
            StationsService::start_with(cache, client, sink, clicks_suppressed, FLOOR),
            log,
        )
    }

    fn service_with(
        cache: Cache,
        transport: Arc<FakeTransport>,
    ) -> (StationsHandle, Arc<Mutex<Vec<Event>>>) {
        let (sink, log) = events();
        let client = Arc::new(client(transport, FakeHosts::new(&["h"]), FakeTiming::new()));
        (
            StationsService::start_with(cache, client, sink, false, FLOOR),
            log,
        )
    }

    async fn within<T>(ms: u64, f: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_millis(ms), f)
            .await
            .expect("did not complete in time — the reply awaited the fetch")
    }

    /// Wait (≤ 2 s) for the first event, then a beat for a would-be second one.
    async fn settle_events(log: &Mutex<Vec<Event>>) {
        let mut waited = 0;
        while log.lock().unwrap().is_empty() && waited < 2000 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            waited += 10;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    #[test]
    fn a_blocked_fetch_does_not_delay_store_calls() {
        // F3: a held fetch for US must not delay list_favourites. Fails if the handler awaits
        // the fetch inline (the 100 ms guard elapses).
        let transport = FakeTransport::gated(vec![ok(&rows(3))]);
        let (h, _, _, _) = service(transport.clone(), T0);
        block_on(async {
            let h2 = h.clone();
            let us = tokio::spawn(async move { h2.list_stations("US").await });
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(transport.calls(), 1, "the fetch started");
            let favs = within(100, h.list_favourites()).await.unwrap();
            assert_eq!(favs, [] as [crate::model::Station; 0]);
            transport.release();
            let us = within(2000, us).await.unwrap().unwrap();
            assert_eq!(us.source, CacheSource::Fresh);
            assert_eq!(us.items.len(), 3);
            assert!(!us.refreshing);
        });
    }

    /// F6 test 8 (and commit 4's event): the recent is recorded from the cached snapshot,
    /// `RecentsUpdated` is emitted once, and exactly one click goes out to `/json/url/<uuid>`.
    /// Fails if either half is missing.
    #[test]
    fn started_records_the_recent_and_clicks_once() {
        let transport = FakeTransport::new(vec![ok(br#"{"ok":"true"}"#)]);
        let (h, log) = service_with_station(transport.clone(), false);
        block_on(async {
            h.started(UUID.into());
            let recents = within(1000, h.list_recents()).await.unwrap();
            assert_eq!(recents.len(), 1);
            assert_eq!(recents[0].uuid, UUID);
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(log.lock().unwrap().clone(), vec![Event::RecentsUpdated]);
            assert_eq!(transport.calls(), 1, "one click");
            assert!(
                transport.urls.lock().unwrap()[0].ends_with(&format!("/json/url/{UUID}")),
                "{:?}",
                transport.urls.lock().unwrap()
            );
        });
    }

    /// M5a part 2, P8: a station only the directory holds (here one with no country) is
    /// recorded as a recent when it starts, and its click goes out. Fails if `station_by_uuid`
    /// leaves the directory out of its chain: the log reads "not a directory station" and no
    /// recent is recorded.
    #[test]
    fn started_on_a_directory_only_station_records_and_clicks() {
        const DIR_UUID: &str = "11111111-2222-3333-4444-555555555555";
        let dir = temp_dir("p8-started");
        let (clock, _) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        cache.open_directory(&dir);
        let mut only = st(DIR_UUID, 1);
        only.country_code = String::new();
        let meta = crate::directory_file::DirectoryMeta {
            generation: 1,
            fetched_at: T0,
            etag: None,
            source_rows: 1,
            kept_rows: 1,
        };
        crate::directory_file::build(&dir, &[only], &meta).unwrap();
        cache.swap_directory().unwrap();
        let transport = FakeTransport::new(vec![ok(br#"{"ok":"true"}"#)]);
        let (h, log) = service_with(cache, transport.clone());
        block_on(async {
            h.started(DIR_UUID.into());
            let recents = within(1000, h.list_recents()).await.unwrap();
            assert_eq!(recents.len(), 1);
            assert_eq!(recents[0].uuid, DIR_UUID);
            assert_eq!(recents[0].country_code, "");
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(log.lock().unwrap().clone(), vec![Event::RecentsUpdated]);
            assert_eq!(transport.calls(), 1, "one click");
        });
    }

    /// F6 test 9: a click that fails is one log line — the recent stays recorded, nothing is
    /// retried, nothing reaches the sink. Fails if the failure is retried or surfaced.
    #[test]
    fn a_failed_click_changes_nothing_but_the_log() {
        let transport = FakeTransport::new(vec![Err("connection reset".into())]);
        let (h, log) = service_with_station(transport.clone(), false);
        block_on(async {
            h.started(UUID.into());
            let recents = within(1000, h.list_recents()).await.unwrap();
            assert_eq!(recents.len(), 1);
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(transport.calls(), 1, "no retry");
            assert_eq!(log.lock().unwrap().clone(), vec![Event::RecentsUpdated]);
        });
    }

    /// F6 test 10: an id that is not a station uuid (`"manual"`) records nothing and sends
    /// nothing; a uuid the cache does not hold sends the click but records no recent. Fails if
    /// the shape check or the lookup is missing.
    #[test]
    fn a_non_directory_id_neither_records_nor_clicks() {
        let transport = FakeTransport::new(vec![ok(b"{}")]);
        let (h, log) = service_with_station(transport.clone(), false);
        block_on(async {
            h.started("manual".into());
            let recents = within(1000, h.list_recents()).await.unwrap();
            assert_eq!(recents, [] as [crate::model::Station; 0]);
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(transport.calls(), 0);
            assert!(log.lock().unwrap().is_empty());

            h.started("ffffffff-ffff-ffff-ffff-ffffffffffff".into());
            let recents = within(1000, h.list_recents()).await.unwrap();
            assert!(recents.is_empty(), "unknown uuid: no recent");
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(transport.calls(), 1, "unknown uuid: still a click");
        });
    }

    /// F6 test 11: a click held open does not delay a store call (the click runs on the fetch
    /// runtime, the DB thread moves on). Fails if the click is awaited inline.
    #[test]
    fn a_slow_click_does_not_delay_store_calls() {
        let transport = FakeTransport::gated(vec![ok(b"{}")]);
        let (h, _) = service_with_station(transport.clone(), false);
        block_on(async {
            h.started(UUID.into());
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(transport.calls(), 1, "the click started");
            let favs = within(100, h.list_favourites()).await.unwrap();
            assert_eq!(favs, [] as [crate::model::Station; 0]);
            transport.release();
        });
    }

    /// F6 test 12 (review F1): a measurement run records the recent and does not vote. Fails
    /// if the suppression is missing (one call) or if it also drops the recent.
    #[test]
    fn a_measurement_run_records_the_recent_and_does_not_vote() {
        let transport = FakeTransport::new(vec![ok(b"{}")]);
        let (h, log) = service_with_station(transport.clone(), true);
        block_on(async {
            h.started(UUID.into());
            let recents = within(1000, h.list_recents()).await.unwrap();
            assert_eq!(recents.len(), 1);
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(transport.calls(), 0, "no click");
            assert_eq!(log.lock().unwrap().clone(), vec![Event::RecentsUpdated]);
        });
    }

    /// A landed list is stored whole (M5a, the cap lifted): 3 000 distinct playable rows fetched
    /// for PT are answered and stored as 3 000 (`kept_rows` means what it says). Fails if a cap
    /// is put back in `stations_done`'s rank: before M5a commit 5 the code answered 750.
    #[test]
    fn a_landed_list_is_stored_whole() {
        let transport = FakeTransport::new(vec![ok(&rows(3000))]);
        let (h, _, _, _) = service(transport, T0);
        block_on(async {
            let r = within(5000, h.list_stations("PT")).await.unwrap();
            assert_eq!(r.source, CacheSource::Fresh);
            assert_eq!(r.items.len(), 3000);
            let again = within(1000, h.cached_stations("PT"))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(again.len(), 3000, "stored whole");
        });
    }

    // ---- the folded index of a country's stored list ----

    /// The folded index follows a landed refresh: an expired PT list (one row, "Station old")
    /// is served and refreshed behind; once the refresh landed (`StationsUpdated`), a search
    /// finds the new rows ("station 3" → `u3`) and no longer the old one. Fails if the index
    /// is built only at `list_stations` (the old list still answers) or never rebuilt.
    #[test]
    fn the_folded_index_follows_a_landed_refresh() {
        let (clock, now) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        cache.put_stations("PT", &[st("old", 1)], 1, T0).unwrap();
        *now.lock().unwrap() = T0 + 25 * 3600;
        let transport = FakeTransport::new(vec![ok(&rows(4))]);
        let (h, log) = service_with(cache, transport);
        block_on(async {
            let found = async |query: &str| -> Vec<String> {
                let r = within(1000, h.search(query, &within_country("PT"), 200)).await;
                r.unwrap().rows.into_iter().map(|s| s.uuid).collect()
            };
            assert_eq!(found("station old").await, ["old"]);
            let r = within(1000, h.list_stations("PT")).await.unwrap();
            assert!(r.refreshing);
            settle_events(&log).await;
            assert!(matches!(
                log.lock().unwrap().as_slice(),
                [Event::StationsUpdated {
                    outcome: RefreshOutcome::Landed,
                    ..
                }]
            ));
            assert_eq!(found("station 3").await, ["u3"]);
            assert_eq!(found("old").await, [] as [String; 0]);
        });
    }

    // ---- M5a: placeholder points are the map's alone ----

    /// Three broadcasters on one point (a placeholder: `placeholder::map_geo` gives them no geo)
    /// stay whole everywhere else: `list_stations` answers all three with their `geo`, and
    /// the search finds all three. Fails if the rule is applied to the stored or listed
    /// list (in `rank`, the landing or the read) instead of at the map's `points_of`.
    #[test]
    fn placeholder_stations_stay_in_the_list_and_in_search() {
        let at = (38.9072, -77.0369);
        let pile: Vec<Station> = ["a", "b", "c"]
            .iter()
            .map(|d| Station {
                name: format!("Radio {d}"),
                homepage: format!("https://{d}-radio.com/"),
                url: format!("https://stream.{d}-radio.com/live"),
                geo: Some(at),
                ..st(d, 1)
            })
            .collect();
        assert_eq!(
            crate::placeholder::map_geo(&pile),
            vec![None; 3],
            "a placeholder"
        );
        let (clock, _) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        cache.put_stations("PT", &pile, 3, T0).unwrap();
        let (h, _) = service_with(cache, FakeTransport::new(vec![]));
        block_on(async {
            let listed = within(1000, h.list_stations("PT")).await.unwrap();
            assert_eq!(listed.items.len(), 3);
            assert!(listed.items.iter().all(|s| s.geo == Some(at)), "geo kept");
            let hits = within(1000, h.search("radio", &within_country("PT"), 200)).await;
            assert_eq!(hits.unwrap().total, 3);
        });
    }

    #[test]
    fn concurrent_requests_for_one_country_share_one_fetch() {
        // Fails if the pending map is missing (three transport calls).
        let transport = FakeTransport::gated(vec![ok(&rows(2))]);
        let (h, _, _, _) = service(transport.clone(), T0);
        block_on(async {
            let tasks: Vec<_> = (0..3)
                .map(|_| {
                    let h = h.clone();
                    tokio::spawn(async move { h.list_stations("us").await })
                })
                .collect();
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(transport.calls(), 1, "one fetch for three callers");
            transport.release();
            for t in tasks {
                let r = within(2000, t).await.unwrap().unwrap();
                assert_eq!(r.source, CacheSource::Fresh);
                assert_eq!(r.country_code, "US");
            }
            assert_eq!(transport.calls(), 1);
        });
    }

    #[test]
    fn an_expired_list_is_served_before_the_refresh_completes() {
        // F5. Fails if the reply awaits the fetch.
        let (clock, now) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        cache.put_stations("PT", &[st("old", 1)], 1, T0).unwrap();
        *now.lock().unwrap() = T0 + 25 * 3600;
        let transport = FakeTransport::gated(vec![ok(&rows(4))]);
        let (h, _) = service_with(cache, transport.clone());
        block_on(async {
            let r = within(100, h.list_stations("PT")).await.unwrap();
            assert_eq!(r.source, CacheSource::Cached);
            assert!(r.refreshing);
            assert_eq!(r.age_secs, 25 * 3600);
            assert_eq!(r.items[0].uuid, "old");
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(
                transport.calls(),
                1,
                "the refresh started in the background"
            );
            transport.release();
        });
    }

    #[test]
    fn stations_updated_fires_once_when_the_refresh_lands() {
        // F5. Fails if the event fires zero or two times, or the stored list is not the new one.
        let (clock, now) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        cache.put_stations("PT", &[st("old", 1)], 1, T0).unwrap();
        *now.lock().unwrap() = T0 + TTL_STATIONS + 1;
        let transport = FakeTransport::gated(vec![ok(&rows(4))]);
        let (h, log) = service_with(cache, transport.clone());
        block_on(async {
            let first = within(100, h.list_stations("PT")).await.unwrap();
            assert!(first.refreshing);
            transport.release();
            let mut waited = 0;
            while log.lock().unwrap().is_empty() && waited < 2000 {
                tokio::time::sleep(Duration::from_millis(10)).await;
                waited += 10;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(
                *log.lock().unwrap(),
                vec![Event::StationsUpdated {
                    country_code: "PT".into(),
                    outcome: RefreshOutcome::Landed,
                }]
            );
            let again = within(100, h.list_stations("PT")).await.unwrap();
            assert_eq!(again.source, CacheSource::Cached);
            assert!(!again.refreshing);
            assert_eq!(again.age_secs, 0, "fetched_at is the landing time");
            assert_eq!(again.items.len(), 4, "the new list");
            assert_eq!(transport.calls(), 1, "a fresh list is not refetched");
        });
    }

    /// A missing list errors after three attempts (`Exhausted`) and still ends with its
    /// `Failed` event; an expired one is served, its failed refresh announced, and kept.
    #[test]
    fn a_missing_list_returns_the_error_when_every_attempt_fails_and_an_expired_one_is_kept() {
        let transport = FakeTransport::new(vec![Err("connect refused".into())]);
        let (h, _, log, _) = service(transport.clone(), T0);
        block_on(async {
            let err = within(2000, h.list_stations("US")).await.unwrap_err();
            assert!(
                matches!(
                    err,
                    ServiceError::Client(ClientError::Exhausted { attempts: 3, .. })
                ),
                "{err:?}"
            );
            // The sink runs on the DB thread just after the waiter's reply; give it a moment.
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(
                *log.lock().unwrap(),
                vec![Event::StationsUpdated {
                    country_code: "US".into(),
                    outcome: RefreshOutcome::Failed,
                }],
                "a fetch that failed with nothing cached still ends with its event"
            );
        });
        // With an expired list present: served, the refresh fails, the list is still there and
        // the failure was announced (checked before the second request, which starts another
        // refresh).
        let (clock, now) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        cache.put_stations("PT", &[st("old", 1)], 1, T0).unwrap();
        *now.lock().unwrap() = T0 + 9 * 24 * 3600;
        let transport = FakeTransport::new(vec![Err("connect refused".into())]);
        let (h, log) = service_with(cache, transport.clone());
        block_on(async {
            let r = within(100, h.list_stations("PT")).await.unwrap();
            assert!(r.refreshing && r.age_secs == 9 * 24 * 3600);
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(
                *log.lock().unwrap(),
                vec![Event::StationsUpdated {
                    country_code: "PT".into(),
                    outcome: RefreshOutcome::Failed,
                }]
            );
            let r = within(100, h.list_stations("PT")).await.unwrap();
            assert_eq!(r.items[0].uuid, "old", "no age ceiling");
        });
    }

    #[test]
    fn a_failed_refresh_ends_with_one_failed_event() {
        // Acceptance item 6 (2026-09-22): the page's `refreshing…` never cleared because the
        // failure arm emitted nothing. Fails if the failure arm emits nothing (the 2 s wait
        // elapses with an empty log), or emits twice, or reports `Landed`.
        let (clock, now) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        cache.put_stations("PT", &[st("old", 1)], 1, T0).unwrap();
        *now.lock().unwrap() = T0 + TTL_STATIONS + 1;
        let transport = FakeTransport::new(vec![Err("connect refused".into())]);
        let (h, log) = service_with(cache, transport.clone());
        block_on(async {
            let first = within(100, h.list_stations("PT")).await.unwrap();
            assert!(first.refreshing);
            let mut waited = 0;
            while log.lock().unwrap().is_empty() && waited < 2000 {
                tokio::time::sleep(Duration::from_millis(10)).await;
                waited += 10;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(
                *log.lock().unwrap(),
                vec![Event::StationsUpdated {
                    country_code: "PT".into(),
                    outcome: RefreshOutcome::Failed,
                }]
            );
            assert_eq!(transport.calls(), 3, "one fetch, three attempts");
        });
    }

    #[test]
    fn a_refused_cache_write_ends_as_failed_not_landed() {
        // `/code-review` finding 1 (2026-09-22): the fetch landed, `put_stations` failed, and
        // the event still read `Landed` — the page re-requested, the expired row was served, a
        // new fetch started: a full-country GET every few seconds for as long as the disk
        // stayed full. Fails on that code at the event assertion (`Landed`). The write is
        // refused with `PRAGMA query_only`, SQLite's own read-only switch, on the connection
        // the service will own.
        let (clock, now) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        cache.put_stations("PT", &[st("old", 1)], 1, T0).unwrap();
        *now.lock().unwrap() = T0 + TTL_STATIONS + 1;
        cache
            .conn()
            .execute_batch("PRAGMA query_only = ON")
            .unwrap();
        let transport = FakeTransport::new(vec![ok(&rows(4))]);
        let (h, log) = service_with(cache, transport.clone());
        block_on(async {
            let first = within(100, h.list_stations("PT")).await.unwrap();
            assert!(first.refreshing);
            settle_events(&log).await;
            assert_eq!(
                *log.lock().unwrap(),
                vec![Event::StationsUpdated {
                    country_code: "PT".into(),
                    outcome: RefreshOutcome::Failed,
                }]
            );
            assert_eq!(
                transport.calls(),
                1,
                "one fetch; the service never re-fetches by itself"
            );
            let again = within(100, h.list_stations("PT")).await.unwrap();
            assert_eq!(again.items[0].uuid, "old", "nothing replaced");
        });
        // A caller with no list gets the cache's error — not a hang, not `Fresh`.
        let (clock, _) = fake_clock(T0);
        let cache = Cache::in_memory(clock).unwrap();
        cache
            .conn()
            .execute_batch("PRAGMA query_only = ON")
            .unwrap();
        let transport = FakeTransport::new(vec![ok(&rows(4))]);
        let (h, log) = service_with(cache, transport);
        block_on(async {
            let err = within(2000, h.list_stations("US")).await.unwrap_err();
            assert!(matches!(err, ServiceError::Cache(_)), "{err:?}");
            settle_events(&log).await;
            assert_eq!(
                *log.lock().unwrap(),
                vec![Event::StationsUpdated {
                    country_code: "US".into(),
                    outcome: RefreshOutcome::Failed,
                }]
            );
        });
    }

    /// `cached_stations` (M4c, the map's read) answers from the cache alone: a missing list is
    /// `None`, an expired one is served as stored, and neither starts a fetch. The fence is a
    /// missing FR list read through `list_stations`, which fetches and returns only once its fetch
    /// has landed; the request log is read after it, so a fetch the two reads had started (spawned
    /// before FR's, on the same two-worker runtime) has made its request by then. Fails if the
    /// handler fetches on a missing or an expired list (two more URLs, one for ES or PT), or if
    /// the expired list is withheld.
    #[test]
    fn cached_stations_never_starts_a_fetch() {
        let (clock, now) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        cache.put_stations("PT", &[st("old", 1)], 1, T0).unwrap();
        *now.lock().unwrap() = T0 + TTL_STATIONS + 1;
        let transport = FakeTransport::new(vec![ok(&rows(3))]);
        let (h, _) = service_with(cache, transport.clone());
        block_on(async {
            assert_eq!(within(100, h.cached_stations("es")).await, Ok(None));
            let pt = within(100, h.cached_stations("PT")).await.unwrap().unwrap();
            assert_eq!(
                pt.iter().map(|s| s.uuid.as_str()).collect::<Vec<_>>(),
                ["old"]
            );
            assert_eq!(
                h.cached_stations("P1").await,
                Err(ServiceError::InvalidCountry("P1".into()))
            );
            let fr = within(2000, h.list_stations("FR")).await.unwrap();
            assert_eq!(fr.source, CacheSource::Fresh);
            let urls = transport.urls.lock().unwrap().clone();
            assert_eq!(urls.len(), 1, "{urls:?}");
            assert!(urls[0].contains("/FR"), "{urls:?}");
        });
    }

    /// A country code that is not two letters is `InvalidCountry`, upper-cased.
    #[test]
    fn invalid_codes_are_refused() {
        let (h, _, _, _) = service(FakeTransport::new(vec![]), T0);
        block_on(async {
            assert_eq!(
                h.list_stations("P").await.unwrap_err(),
                ServiceError::InvalidCountry("P".into())
            );
            assert_eq!(
                h.list_stations("p1").await.unwrap_err(),
                ServiceError::InvalidCountry("P1".into())
            );
        });
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let dir = std::env::temp_dir().join(format!(
            "ondar-stations-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_corrupt_database_is_moved_aside_and_the_service_starts_on_a_fresh_one() {
        // `/code-review` finding 2 (2026-09-22): a truncated `ondar.sqlite` made `start`
        // return `Err`, `setup` propagated it, and `.build().expect(..)` ended the app on every
        // launch. Fails if `start` gives up on the first open error (`list_favourites` answers
        // `Unavailable`), leaves the garbage in place (no `.corrupt-` sibling), or does not
        // recreate a real database (header check).
        // No stale `-wal` beside it: the bundled SQLite deletes an invalid WAL itself during
        // the failed open (probed 2026-09-22), so that sibling rename is not observable here.
        let dir = temp_dir("corrupt");
        let db = dir.join("ondar.sqlite");
        std::fs::write(&db, [b"not a database\n".as_slice(); 300].concat()).unwrap();
        let (sink, _) = events();
        let h = StationsService::start(&db, None, "Ondar/test", sink, false);
        block_on(async {
            let favs = within(2000, h.list_favourites()).await.unwrap();
            assert!(favs.is_empty(), "a fresh database");
        });
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().any(|n| n.starts_with("ondar.sqlite.corrupt-")),
            "{names:?}"
        );
        assert!(
            std::fs::read(&db)
                .unwrap()
                .starts_with(b"SQLite format 3\0"),
            "the new file is a real database"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// The page shows a sentence for a cache failure, so the technical text must be in the log,
    /// once per failure (0.1.8, part A): a list whose table is gone fails with `Cache` and leaves
    /// one WARN naming the country and SQLite's words. Fails if the read's failure is not logged
    /// (the code before this test), if it is logged twice, or if the WARN drops the cause.
    #[test]
    fn a_refused_read_is_logged_once_with_its_cause() {
        crate::test_log::capture();
        let (clock, _) = fake_clock(T0);
        let cache = Cache::in_memory(clock).unwrap();
        cache
            .conn()
            .execute_batch("DROP TABLE station_lists")
            .unwrap();
        let (h, _) = service_with(cache, FakeTransport::new(vec![ok(&rows(4))]));
        block_on(async {
            let err = within(500, h.list_stations("QX")).await.unwrap_err();
            assert!(matches!(err, ServiceError::Cache(_)), "{err:?}");
        });
        let ours = crate::test_log::warnings_with("cc=QX");
        assert_eq!(ours.len(), 1, "{ours:?}");
        assert!(ours[0].contains("no such table"), "{ours:?}");
    }

    #[test]
    fn an_unopenable_path_degrades_the_handle_instead_of_aborting() {
        // The second half of finding 2: when even a fresh file cannot be created, `start`
        // still returns — a handle that answers `Unavailable` at once. Fails if `start` panics
        // or a call hangs (the 500 ms guard).
        let db = temp_dir("missing").join("no-such-dir").join("ondar.sqlite");
        let (sink, _) = events();
        let h = StationsService::start(&db, None, "Ondar/test", sink, false);
        block_on(async {
            let err = within(500, h.list_favourites()).await.unwrap_err();
            assert!(matches!(err, ServiceError::Unavailable(_)), "{err:?}");
            let err = within(500, h.list_stations("PT")).await.unwrap_err();
            assert!(matches!(err, ServiceError::Unavailable(_)), "{err:?}");
        });
    }

    #[test]
    fn an_empty_countries_answer_is_an_error_for_every_waiter_and_a_failed_refresh() {
        // Finding 3 (2026-09-22): `200 []` wrote no row, the re-read found nothing, the
        // `Ok(None)` arm dropped every waiter's oneshot (`ask` reported "the stations service is
        // not running") and then announced `Landed`, so the page re-requested and re-fetched on
        // every event. Fails on that code at the first assertion (`Closed`), and on a client
        // that accepts the empty list at the outcome (`Landed`).
        let transport = FakeTransport::new(vec![ok(b"[]")]);
        let (h, _, log, _) = service(transport.clone(), T0);
        block_on(async {
            let err = within(2000, h.list_countries()).await.unwrap_err();
            assert_eq!(err, ServiceError::Client(ClientError::EmptyCountries));
            settle_events(&log).await;
            assert_eq!(
                *log.lock().unwrap(),
                vec![Event::CountriesUpdated {
                    outcome: RefreshOutcome::Failed
                }]
            );
            assert_eq!(transport.calls(), 1);
        });
    }

    /// Countries follow the same path: the first call fetches (`Fresh`, 240, one
    /// `CountriesUpdated { Landed }`), the second is `Cached` from the one request.
    #[test]
    fn countries_follow_the_same_path() {
        const COUNTRIES: &[u8] = include_bytes!("../fixtures/countries.json");
        let transport = FakeTransport::new(vec![ok(COUNTRIES)]);
        let (h, _, log, _) = service(transport.clone(), T0);
        block_on(async {
            let c = within(2000, h.list_countries()).await.unwrap();
            assert_eq!(
                (c.source.clone(), c.items.len(), c.refreshing),
                (CacheSource::Fresh, 240, false)
            );
            let c = within(100, h.list_countries()).await.unwrap();
            assert_eq!(c.source, CacheSource::Cached);
            assert_eq!(transport.calls(), 1);
            assert_eq!(
                *log.lock().unwrap(),
                vec![Event::CountriesUpdated {
                    outcome: RefreshOutcome::Landed
                }]
            );
        });
    }

    // ---- M5a part 2, commit 3: the directory service (decision 3, A1, A3, A4, A5, P1) ----

    use crate::client::DirectoryRows;
    use crate::directory_file::DirectoryMeta;

    const DIRECTORY: &[u8] = include_bytes!("../fixtures/directory-slice.json");
    const COUNTRIES_FIXTURE: &[u8] = include_bytes!("../fixtures/countries.json");
    const WEEK: i64 = 7 * 24 * 3600;

    fn stats_body(n: u32) -> Vec<u8> {
        format!(r#"{{"supported_version":1,"status":"OK","stations":{n}}}"#).into_bytes()
    }

    /// A cache with the countries fixture stored and a directory folder (empty), its clock.
    fn directory_cache(tag: &str) -> (Cache, Arc<Mutex<i64>>, PathBuf) {
        let dir = temp_dir(tag);
        let (clock, now) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        let countries = crate::normalise::countries(COUNTRIES_FIXTURE).unwrap();
        cache.put_countries(&countries, T0).unwrap();
        cache.put_stations("PT", &[st("p1", 3)], 1, T0).unwrap();
        assert_eq!(cache.open_directory(&dir), None);
        (cache, now, dir)
    }

    fn directory_events(log: &Mutex<Vec<Event>>) -> Vec<DirectoryState> {
        log.lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                Event::DirectoryState(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    /// The fixture's rows as the landing stores them: 292 kept of 295, the slice's 3
    /// `lastcheckok != 1` rows dropped by `filter::rank` (the slice holds no duplicate).
    const KEPT: u64 = 292;

    /// A5: the one validator. Exactly `""` is the no-country code; `PT` and `pt` (and ` pt `)
    /// pass as `PT`; `P`, `pt1` and `"  "` are refused. Fails if the empty check runs after the
    /// trim (whitespace would become the no-country code) or the shape check is loosened.
    #[test]
    fn country_arg_passes_empty_and_two_letters_and_refuses_the_rest() {
        assert_eq!(country_arg("").unwrap(), CountryArg::NoCountry);
        for ok in ["PT", "pt", " pt "] {
            assert_eq!(
                country_arg(ok).unwrap(),
                CountryArg::Code("PT".into()),
                "{ok:?}"
            );
        }
        for bad in ["P", "pt1", "  ", "P T", "PTT"] {
            assert!(
                matches!(country_arg(bad), Err(ServiceError::InvalidCountry(_))),
                "{bad:?}"
            );
        }
    }

    /// Decision 3 and the event rule: with no directory, `directory_ensure` starts one fetch
    /// (the stats request and the directory request) and a second call while it runs joins it;
    /// both answer `Fetching { has_directory: false }`; the fetch ends with exactly one
    /// `DirectoryState` event, `Ready` with `gen` 1 only after the swap, then
    /// `CountriesUpdated`. Fails if a second call starts a second fetch, or `Ready` is announced
    /// before the swap (the state would be read with nothing attached).
    #[test]
    fn ensure_with_no_directory_fetches_once_and_coalesces() {
        let (cache, _now, _dir) = directory_cache("ensure");
        let transport =
            FakeTransport::gated(vec![ok(&stats_body(295)), ok_tagged(DIRECTORY, "\"e1\"")]);
        let (h, log) = service_with(cache, transport.clone());
        block_on(async {
            let a = within(1000, h.directory_ensure()).await.unwrap();
            let b = within(1000, h.directory_ensure()).await.unwrap();
            let fetching = DirectoryState::Fetching {
                has_directory: false,
            };
            assert_eq!((a, b), (fetching.clone(), fetching));
            assert_eq!(
                within(1000, h.directory_state()).await.unwrap(),
                DirectoryState::Fetching {
                    has_directory: false
                }
            );
            transport.release();
            transport.release();
            settle_events(&log).await;
            assert_eq!(
                transport.calls(),
                2,
                "one stats request, one directory request"
            );
            assert_eq!(
                directory_events(&log),
                [DirectoryState::Ready {
                    generation: 1,
                    age_secs: 0,
                    rows: KEPT
                }]
            );
            assert_eq!(
                log.lock().unwrap().last(),
                Some(&Event::CountriesUpdated {
                    outcome: RefreshOutcome::Landed
                })
            );
        });
    }

    /// Decision 3 and A3: after a landing, a check under 7 days old starts nothing; at 7 days
    /// one fetch goes out with the stored `ETag` as `If-None-Match`, and its 304 ends with one
    /// event, `Ready` with the same `gen` (the page does not re-ask), the age back to 0 (the
    /// check moved), and no `CountriesUpdated`. Commit 3's second named mutation:
    /// `TTL_DIRECTORY` = 24 h starts a fetch at 7 days less a second, and the first assert
    /// after it fails.
    #[test]
    fn a_directory_is_refreshed_at_seven_days_with_its_etag_and_a_304_keeps_gen() {
        let (cache, now, _dir) = directory_cache("ttl");
        let transport = FakeTransport::new(vec![
            ok(&stats_body(295)),
            ok_tagged(DIRECTORY, "\"e1\""),
            ok(&stats_body(295)),
            status(304),
        ]);
        let (h, log) = service_with(cache, transport.clone());
        block_on(async {
            within(1000, h.directory_ensure()).await.unwrap();
            settle_events(&log).await;
            log.lock().unwrap().clear();

            *now.lock().unwrap() = T0 + WEEK - 1;
            let under = within(1000, h.directory_ensure()).await.unwrap();
            assert_eq!(
                under,
                DirectoryState::Ready {
                    generation: 1,
                    age_secs: (WEEK - 1) as u64,
                    rows: KEPT
                },
                "no fetch under 7 days"
            );
            assert_eq!(transport.calls(), 2);

            *now.lock().unwrap() = T0 + WEEK;
            let at = within(1000, h.directory_ensure()).await.unwrap();
            assert_eq!(
                at,
                DirectoryState::Fetching {
                    has_directory: true
                }
            );
            settle_events(&log).await;
            assert_eq!(transport.calls(), 4);
            assert_eq!(
                transport.if_none_match.lock().unwrap().clone(),
                [None, None, None, Some("\"e1\"".to_string())]
            );
            assert_eq!(
                log.lock().unwrap().clone(),
                [Event::DirectoryState(DirectoryState::Ready {
                    generation: 1,
                    age_secs: 0,
                    rows: KEPT
                })],
                "one event, the same gen, no CountriesUpdated"
            );
        });
    }

    /// A4's Rust side: a refresh that fails keeps the stored directory attached and searched;
    /// the state is `Failed { has_directory: true }`, and the event says so. Fails if a failure
    /// detaches or forgets the old directory.
    #[test]
    fn a_failed_refresh_keeps_the_old_directory_searched() {
        let (cache, _now, _dir) = directory_cache("failed");
        let transport = FakeTransport::new(vec![
            ok(&stats_body(295)),
            ok_tagged(DIRECTORY, "\"e1\""),
            status(503),
        ]);
        let (h, log) = service_with(cache, transport.clone());
        block_on(async {
            within(1000, h.directory_ensure()).await.unwrap();
            settle_events(&log).await;
            let before = within(1000, h.search("radio", &SearchScope::All, 200))
                .await
                .unwrap();
            assert_ne!(before.rows.len(), 0);
            log.lock().unwrap().clear();
            within(1000, h.directory_refresh()).await.unwrap();
            settle_events(&log).await;
            let events = directory_events(&log);
            assert_eq!(events.len(), 1, "{events:?}");
            assert!(
                matches!(
                    &events[0],
                    DirectoryState::Failed {
                        has_directory: true,
                        ..
                    }
                ),
                "{events:?}"
            );
            let after = within(1000, h.search("radio", &SearchScope::All, 200))
                .await
                .unwrap();
            assert_eq!(after, before, "the old directory is still searched");
        });
    }

    /// The review's F8 (2026-12-28): the cache folder may be deleted while the app runs (it is in
    /// `~/Library/Caches`), and the next build makes it again: with it gone, a first directory
    /// lands, and with it gone again under an attached directory, so does the refresh. Fails if
    /// the build does not create its folder: both end `Failed` until a relaunch.
    #[test]
    fn a_directory_folder_deleted_while_running_is_made_again() {
        let (cache, _now, dir) = directory_cache("deleted");
        let transport = FakeTransport::new(vec![
            ok(&stats_body(295)),
            ok(DIRECTORY),
            ok(&stats_body(295)),
            ok(DIRECTORY),
        ]);
        let (h, log) = service_with(cache, transport);
        block_on(async {
            for generation in [1, 2] {
                std::fs::remove_dir_all(&dir).unwrap();
                log.lock().unwrap().clear();
                within(1000, h.directory_refresh()).await.unwrap();
                settle_events(&log).await;
                assert_eq!(
                    directory_events(&log),
                    [DirectoryState::Ready {
                        generation,
                        age_secs: 0,
                        rows: KEPT
                    }]
                );
            }
        });
    }

    /// The review's F5 (2026-12-28), judged on the rows KEPT: an answer that passes every guard
    /// and leaves next to nothing to search is refused before the swap, and the old directory is
    /// still searched. Twice: `[]` against a stats count of 0 (no truncation rule applies), and an
    /// answer of full size whose rows are all marked broken (`rank` drops every one). Fails if the
    /// floor is missing (`Ready` with 0 rows, and the search finds nothing for a week), or if it
    /// counts the rows received (the second passes: the named mutation).
    #[test]
    fn a_directory_with_next_to_no_usable_rows_is_refused_and_the_old_one_searched() {
        let text = std::str::from_utf8(DIRECTORY).unwrap();
        let broken = text
            .replace("\"lastcheckok\":1", "\"lastcheckok\":0")
            .replace("\"lastcheckok\": 1", "\"lastcheckok\": 0");
        assert_eq!(
            filter::rank(crate::normalise::stations(broken.as_bytes()).unwrap()),
            []
        );
        for (stats, body) in [(0, b"[]".as_slice()), (295, broken.as_bytes())] {
            let (cache, _now, _dir) = directory_cache("floor");
            let transport = FakeTransport::new(vec![
                ok(&stats_body(295)),
                ok(DIRECTORY),
                ok(&stats_body(stats)),
                ok(body),
            ]);
            let (h, log) = service_with(cache, transport);
            block_on(async {
                assert!(ready(ask_directory(&h, &log, true).await.as_ref()));
                let before = within(1000, h.search("radio", &SearchScope::All, 200))
                    .await
                    .unwrap();
                assert_ne!(before.total, 0);
                let refused = ask_directory(&h, &log, true).await;
                assert!(
                    matches!(
                        refused,
                        Some(DirectoryState::Failed {
                            has_directory: true,
                            ..
                        })
                    ),
                    "stats {stats}: {refused:?}"
                );
                let after = within(1000, h.search("radio", &SearchScope::All, 200))
                    .await
                    .unwrap();
                assert_eq!(
                    after, before,
                    "stats {stats}: the old directory is searched"
                );
            });
        }
    }

    /// The app's own constructor carries the production floor: the fixture's 292 usable rows are
    /// refused by it. Fails if `start_with_client` passes anything the fixture clears.
    #[test]
    fn the_app_starts_with_the_production_floor() {
        let dir = temp_dir("production-floor");
        let transport = FakeTransport::new(vec![ok(&stats_body(295)), ok(DIRECTORY)]);
        let (sink, log) = events();
        let client = client(transport, FakeHosts::new(&["h"]), FakeTiming::new());
        let db = dir.join("ondar.sqlite");
        let h = StationsService::start_with_client(&db, Some(&dir), Arc::new(client), sink, false);
        block_on(async {
            let Some(DirectoryState::Failed { error, .. }) = ask_directory(&h, &log, false).await
            else {
                panic!("292 rows were taken for the directory")
            };
            assert!(
                error.contains("only 292 usable stations of the 295 received (at least 35000"),
                "{error}"
            );
        });
        std::fs::remove_dir_all(dir).ok();
    }

    // ---- The review's F4 (2026-12-28): how long a failed fetch keeps the next one away ----

    /// One ask, to its end: the state the fetch it started ended with, or `None` if it started
    /// none (the state it answered was not `Fetching`).
    async fn ask_directory(
        h: &StationsHandle,
        log: &Mutex<Vec<Event>>,
        force: bool,
    ) -> Option<DirectoryState> {
        log.lock().unwrap().clear();
        let answered = if force {
            within(1000, h.directory_refresh()).await.unwrap()
        } else {
            within(1000, h.directory_ensure()).await.unwrap()
        };
        if !matches!(answered, DirectoryState::Fetching { .. }) {
            return None;
        }
        settle_events(log).await;
        Some(
            directory_events(log)
                .pop()
                .expect("a fetch ends with one event"),
        )
    }

    fn failed(state: Option<&DirectoryState>) -> bool {
        matches!(state, Some(DirectoryState::Failed { .. }))
    }

    fn ready(state: Option<&DirectoryState>) -> bool {
        matches!(state, Some(DirectoryState::Ready { .. }))
    }

    /// A directory whose body began and was cut, on all three attempts, is not asked for again
    /// for 10 minutes: each ask may cost up to 81 MB. A cut before the body's first byte cost
    /// nothing, and the next ask fetches at once. Fails if a cut download sets no wait (the code
    /// before F4), or if a head with no body counts as a download.
    #[test]
    fn a_cut_directory_download_waits_ten_minutes() {
        let cut = |bytes: &[u8]| -> crate::client::fakes::ChunkList {
            let mut chunks: crate::client::fakes::ChunkList = Vec::new();
            if !bytes.is_empty() {
                chunks.push(Ok(bytes.to_vec()));
            }
            chunks.push(Err("connection reset".into()));
            chunks
        };
        for (part, wait) in [(&DIRECTORY[..500], 600), (&DIRECTORY[..0], 0)] {
            let (cache, now, _dir) = directory_cache("cut");
            let transport = ChunkedTransport::new(
                Some(295),
                vec![
                    cut(part),
                    cut(part),
                    cut(part),
                    vec![Ok(DIRECTORY.to_vec())],
                ],
            );
            let (sink, log) = events();
            let client = client(transport.clone(), FakeHosts::new(&["h"]), FakeTiming::new());
            let h = StationsService::start_with(cache, Arc::new(client), sink, false, FLOOR);
            block_on(async {
                assert!(failed(ask_directory(&h, &log, false).await.as_ref()));
                assert_eq!(*transport.lists.lock().unwrap(), 3, "three attempts");
                if wait > 0 {
                    *now.lock().unwrap() = T0 + wait - 1;
                    assert_eq!(ask_directory(&h, &log, false).await, None, "under {wait} s");
                }
                *now.lock().unwrap() = T0 + wait;
                assert!(ready(ask_directory(&h, &log, false).await.as_ref()));
            });
        }
    }

    /// A directory that arrived whole and was not usable is not asked for again for 24 hours,
    /// whatever refused it: the parse, the truncation guard, the file's build, or the swap,
    /// which fails in `directory_built`, outside the fetch. The harness's forced refresh is
    /// exempt. Fails if any of the four sets no wait, or a shorter one (each would download 81 MB
    /// at the next opening of the search), or if a forced refresh waits.
    #[test]
    fn a_directory_that_arrived_and_was_not_usable_waits_a_day() {
        const DAY: i64 = 24 * 3600;
        let refuses: DirectoryBuilder =
            Arc::new(|_, _, _| Err(std::io::Error::other("disk full").into()));
        // Says it wrote the staging file and did not: the swap finds none.
        let writes_nothing: DirectoryBuilder =
            Arc::new(|dir, _, _| Ok(directory_file::staging_path(dir)));
        for (refused_by, stats, body, builder) in [
            ("parse", 295, b"<html>".as_slice(), file_builder()),
            ("guard", 100_000, DIRECTORY, file_builder()),
            ("build", 295, DIRECTORY, refuses),
            ("swap", 295, DIRECTORY, writes_nothing),
        ] {
            let (cache, now, _dir) = directory_cache(refused_by);
            let transport = FakeTransport::new(vec![
                ok(&stats_body(stats)),
                ok(body),
                ok(&stats_body(stats)),
                ok(body),
            ]);
            let (sink, log) = events();
            let client = client(transport.clone(), FakeHosts::new(&["h"]), FakeTiming::new());
            let h = StationsService::start_with_builder(
                cache,
                Arc::new(client),
                sink,
                false,
                builder,
                FLOOR,
            );
            block_on(async {
                let first = ask_directory(&h, &log, false).await;
                assert!(failed(first.as_ref()), "{refused_by}: {first:?}");
                assert_eq!(transport.calls(), 2, "{refused_by}");
                *now.lock().unwrap() = T0 + DAY - 1;
                assert_eq!(
                    ask_directory(&h, &log, false).await,
                    None,
                    "{refused_by}: asked again under a day"
                );
                let forced = ask_directory(&h, &log, true).await;
                assert!(failed(forced.as_ref()), "{refused_by}: {forced:?}");
                assert_eq!(
                    transport.calls(),
                    4,
                    "{refused_by}: a forced refresh waits for none"
                );
                *now.lock().unwrap() = T0 + DAY - 1 + DAY;
                assert!(
                    ask_directory(&h, &log, false).await.is_some(),
                    "{refused_by}"
                );
            });
        }
    }

    /// Offline, then connected again: the next ask fetches at once, on the same second, and
    /// lands. No body was received, so nothing was spent: with the network down (the stats
    /// request fails), and with the stats answered and the directory's request failing or
    /// answered 503. Fails if one wait covers every failure (the brief's constraint on F4: the
    /// review's F6 would then ask on the next show and be refused).
    #[test]
    fn an_offline_failure_waits_for_nothing() {
        let down = || Err("dns error".to_string());
        let stats = || ok(&stats_body(295));
        for first in [
            vec![down(), down(), down()],
            vec![stats(), down(), down(), down()],
            vec![stats(), status(503), status(503), status(503)],
        ] {
            let (cache, _now, _dir) = directory_cache("offline");
            let script = [first, vec![stats(), ok(DIRECTORY)]].concat();
            let calls = script.len();
            let transport = FakeTransport::new(script);
            let (h, log) = service_with(cache, transport.clone());
            block_on(async {
                assert!(failed(ask_directory(&h, &log, false).await.as_ref()));
                assert!(ready(ask_directory(&h, &log, false).await.as_ref()));
                assert_eq!(transport.calls(), calls);
            });
        }
    }

    /// A5 and P1, through the handle: `list_stations("")` is `NoDirectory` with no directory,
    /// then, after a landing, the no-country rows (each with code `""`, `Cached`); the
    /// countries list carries "No country" (code `""`, its own group, last, the count of those
    /// rows) only once a directory exists; `cached_stations("")` is `None` either way;
    /// `PT` and `pt` pass, `P`, `pt1` and `"  "` are `InvalidCountry`. Fails if `""` is refused
    /// again, the list fetches, or "No country" is offered with nothing behind it.
    #[test]
    fn the_no_country_code_lists_the_directory_rows_and_names_its_entry() {
        let (cache, _now, _dir) = directory_cache("nocountry");
        let transport = FakeTransport::new(vec![ok(&stats_body(295)), ok(DIRECTORY)]);
        let (h, log) = service_with(cache, transport.clone());
        block_on(async {
            assert_eq!(
                within(1000, h.list_stations("")).await.unwrap_err(),
                ServiceError::NoDirectory
            );
            assert_eq!(within(1000, h.cached_stations("")).await.unwrap(), None);
            let countries = within(1000, h.list_countries()).await.unwrap();
            assert!(countries.items.iter().all(|c| !c.code.is_empty()));
            for ok in ["PT", "pt"] {
                assert!(within(1000, h.list_stations(ok)).await.is_ok(), "{ok}");
            }
            for bad in ["P", "pt1", "  "] {
                assert!(
                    matches!(
                        within(1000, h.list_stations(bad)).await,
                        Err(ServiceError::InvalidCountry(_))
                    ),
                    "{bad:?}"
                );
            }

            within(1000, h.directory_ensure()).await.unwrap();
            settle_events(&log).await;
            let none = within(1000, h.list_stations("")).await.unwrap();
            assert_eq!(none.country_code, "");
            assert_eq!(none.source, CacheSource::Cached);
            assert_ne!(none.items.len(), 0);
            assert!(none.items.iter().all(|s| s.country_code.is_empty()));
            assert_eq!(within(1000, h.cached_stations("")).await.unwrap(), None);
            let countries = within(1000, h.list_countries()).await.unwrap();
            let last = countries.items.last().unwrap();
            assert_eq!(
                (last.code.as_str(), last.name.as_str(), last.group),
                ("", "No country", CountryGroup::NoCountry)
            );
            assert_eq!(last.station_count as usize, none.items.len());
            assert_eq!(
                countries.items.iter().filter(|c| c.code.is_empty()).count(),
                1
            );
            assert_eq!(transport.calls(), 2, "listing \"\" never fetched");
        });
    }

    // ---- M5a part 2, commit 4: one search, the top N, across or within ----

    fn within_country(cc: &str) -> SearchScope {
        SearchScope::Country {
            country_code: cc.into(),
        }
    }

    /// P2 over a directory, against the ranked fixture itself: `All` answers the first `limit`
    /// matches in rank order and counts them all; a country's scope narrows before the cut, so
    /// its rows are the best of that country and not what it has in the overall top; `""` is the
    /// stations with no country; the basis is the directory and `gen` its own. `rádio` finds what
    /// `radio` does, a limit past 200 is 200 and one of 0 is 1, and nothing is fetched. Fails if
    /// the limit is applied before the scope (the named mutation), if `total` counts the rows
    /// answered, or if the query is not folded.
    #[test]
    fn a_search_answers_the_best_rows_of_its_scope_and_counts_them_all() {
        let (cache, _now, _dir) = directory_cache("top");
        let transport = FakeTransport::new(vec![ok(&stats_body(295)), ok(DIRECTORY)]);
        let (h, log) = service_with(cache, transport.clone());
        let known: HashSet<String> = crate::normalise::countries(COUNTRIES_FIXTURE)
            .unwrap()
            .into_iter()
            .map(|c| c.code)
            .collect();
        let ranked = filter::rank(crate::normalise::stations(DIRECTORY).unwrap());
        let coded: Vec<Station> = ranked
            .iter()
            .map(|s| Station {
                country_code: crate::normalise::no_country(&s.country_code, Some(&known)),
                ..s.clone()
            })
            .collect();
        let rows = streams::group(&coded);
        let matching = |cc: Option<&str>| -> Vec<String> {
            rows.iter()
                .map(|row| row.map(|i| &coded[i]).collect::<Vec<_>>())
                .filter(|row| {
                    let named = |s: &&Station| filter::fold(&s.name).contains("radio");
                    row.iter().any(named) && cc.is_none_or(|cc| cc == row[0].country_code)
                })
                .map(|row| row[0].uuid.clone())
                .collect()
        };
        let uuids = |r: &SearchResult| r.rows.iter().map(|s| s.uuid.clone()).collect::<Vec<_>>();
        block_on(async {
            within(1000, h.directory_ensure()).await.unwrap();
            settle_events(&log).await;
            let all = matching(None);
            assert!(all.len() > 5, "the slice holds {} radios", all.len());
            let top = within(1000, h.search("rádio", &SearchScope::All, 5))
                .await
                .unwrap();
            assert_eq!(uuids(&top), all[..5], "the best five, in rank order");
            assert_eq!(top.total as usize, all.len());
            assert_eq!((top.basis, top.generation), (SearchBasis::Directory, 1));

            // A country whose best match is not in the overall top: the cut must come after.
            let outside = ranked
                .iter()
                .map(|s| s.country_code.as_str())
                .find(|cc| {
                    let own = matching(Some(cc));
                    known.contains(*cc) && !own.is_empty() && !all[..1].contains(&own[0])
                })
                .expect("a country outside the top one");
            let own = matching(Some(outside));
            let one = within(1000, h.search("radio", &within_country(outside), 1))
                .await
                .unwrap();
            assert_eq!(uuids(&one), own[..1], "the best of {outside}");
            assert_eq!(one.total as usize, own.len());
            assert_eq!(one.basis, SearchBasis::Directory);

            let none = within(1000, h.search("radio", &within_country(""), 200))
                .await
                .unwrap();
            assert_eq!(uuids(&none), matching(Some("")));
            assert!(!none.rows.is_empty() && none.rows.iter().all(|s| s.country_code.is_empty()));

            let most = within(1000, h.search("a", &SearchScope::All, 10_000))
                .await
                .unwrap();
            assert!(most.total as usize > MAX_SEARCH_ROWS, "{}", most.total);
            assert_eq!(most.rows.len(), MAX_SEARCH_ROWS);
            let least = within(1000, h.search("a", &SearchScope::All, 0)).await;
            assert_eq!(least.unwrap().rows.len(), 1);
            assert_eq!(transport.calls(), 2, "a search never fetches");
        });
    }

    /// P2 with no directory: a country's stored list is searched instead (`basis: country`), its
    /// rows whole, in rank order, cut at the limit and all counted; its `gen` moves when the list
    /// lands again, so the page asks again. `All` and `""` are `NoDirectory`; a country with
    /// nothing stored has no match; a blank query and a bad code are refused. Fails if the gen
    /// stands still over a landing or the rows are read at another country's ranks.
    #[test]
    fn with_no_directory_a_search_reads_the_countrys_stored_list() {
        let ranked = filter::rank(
            crate::normalise::stations(include_bytes!("../fixtures/stations-PT-60.json")).unwrap(),
        );
        let (clock, now) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        cache.put_stations("PT", &ranked, 56, T0).unwrap();
        cache
            .put_stations("FR", &named(&["Radio Un", "Deux"], "f"), 2, T0)
            .unwrap();
        let transport =
            FakeTransport::new(vec![ok(include_bytes!("../fixtures/stations-PT-60.json"))]);
        let (h, log) = service_with(cache, transport.clone());
        block_on(async {
            let expected: Vec<&Station> = ranked
                .iter()
                .filter(|s| filter::fold(&s.name).contains("radio"))
                .collect();
            let first = within(1000, h.search("Rádio", &within_country("pt"), 3))
                .await
                .unwrap();
            assert_eq!(first.rows.iter().collect::<Vec<_>>(), expected[..3]);
            assert_eq!(first.total, 8, "the fixture's radios");
            assert_eq!(first.basis, SearchBasis::Country);
            let fr = within(1000, h.search("radio", &within_country("FR"), 3))
                .await
                .unwrap();
            assert_eq!((fr.total, fr.rows[0].name.as_str()), (1, "Radio Un"));
            let empty = within(1000, h.search("radio", &within_country("DE"), 3))
                .await
                .unwrap();
            assert_eq!((empty.total, empty.rows.len()), (0, 0));
            for scope in [SearchScope::All, within_country("")] {
                assert_eq!(
                    within(1000, h.search("radio", &scope, 3)).await,
                    Err(ServiceError::NoDirectory),
                    "{scope:?}"
                );
            }
            assert_eq!(
                within(1000, h.search(" ", &within_country("PT"), 3)).await,
                Err(ServiceError::InvalidQuery)
            );
            assert!(matches!(
                within(1000, h.search("radio", &within_country("P"), 3)).await,
                Err(ServiceError::InvalidCountry(_))
            ));
            assert_eq!(transport.calls(), 0, "a search never fetches");

            *now.lock().unwrap() = T0 + 25 * 3600;
            within(1000, h.list_stations("PT")).await.unwrap();
            settle_events(&log).await;
            let again = within(1000, h.search("radio", &within_country("PT"), 3))
                .await
                .unwrap();
            assert_ne!(again.generation, first.generation, "the list landed again");
        });
    }

    /// The write never holds the DB thread: with the directory's file writer held open by a
    /// gate, `list_stations("PT")` is answered within 1 s; the landing follows the gate's
    /// release. Fails if the build runs in the DB thread's handler.
    #[test]
    fn the_db_thread_answers_while_the_directory_is_written() {
        let (cache, _now, _dir) = directory_cache("gated");
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let gate_rx = Mutex::new(gate_rx);
        let entered_tx = Mutex::new(entered_tx);
        let builder: DirectoryBuilder = Arc::new(move |dir, ranked, meta| {
            entered_tx.lock().unwrap().send(()).unwrap();
            gate_rx.lock().unwrap().recv().unwrap();
            directory_file::build(dir, ranked, meta)
        });
        let transport = FakeTransport::new(vec![ok(&stats_body(295)), ok(DIRECTORY)]);
        let (sink, log) = events();
        let client = Arc::new(client(transport, FakeHosts::new(&["h"]), FakeTiming::new()));
        let h = StationsService::start_with_builder(cache, client, sink, false, builder, FLOOR);
        block_on(async {
            within(1000, h.directory_ensure()).await.unwrap();
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("the build started");
            let pt = within(1000, h.list_stations("PT")).await.unwrap();
            assert_eq!(pt.items.len(), 1);
            assert_eq!(
                within(1000, h.directory_state()).await.unwrap(),
                DirectoryState::Fetching {
                    has_directory: false
                }
            );
            gate_tx.send(()).unwrap();
            settle_events(&log).await;
            assert!(matches!(
                directory_events(&log).as_slice(),
                [DirectoryState::Ready { generation: 1, .. }]
            ));
        });
    }

    fn named(names: &[&str], prefix: &str) -> Vec<Station> {
        names
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let mut s = st(&format!("{prefix}{i}"), 100 - i as i64);
                s.name = (*n).to_string();
                s.country_code = "FR".into();
                s
            })
            .collect()
    }

    fn search_names(svc: &mut Service, messages: &mpsc::Receiver<Msg>, query: &str) -> Vec<String> {
        let (r, mut rx) = oneshot::channel();
        svc.handle(Msg::Search(query.into(), None, 200, r));
        // With no index yet it waits for one: the built index is the service's next message.
        if svc.index_loading {
            let built = messages.recv_timeout(Duration::from_secs(5)).unwrap();
            svc.handle(built);
        }
        rx.try_recv()
            .expect("answered in the handler call")
            .expect("searched")
            .rows
            .into_iter()
            .map(|s| s.name)
            .collect()
    }

    /// Two streams of France Info (one homepage), a station between them, and France Inter, as a
    /// ranked list: three stations.
    fn france() -> Vec<Station> {
        let mut list = named(&["France Info", "FIP", "FranceInfo", "France Inter"], "f");
        for i in [0, 2] {
            list[i].homepage = "https://www.franceinfo.fr/".into();
        }
        list[2].bitrate_kbps = Some(192);
        list
    }

    fn row_names(rows: &[Station]) -> Vec<(&str, &[String])> {
        rows.iter()
            .map(|s| (s.uuid.as_str(), s.streams.as_slice()))
            .collect()
    }

    /// One row per station, in the list and in the search over it, from the cache and from a
    /// landing: the better stream (`f2`, 192) in the place of the better-ranked one (`f0`), naming
    /// it. `total` counts stations. Fails if either answers streams, if the search reads only the best
    /// stream's name, if the two disagree, if a
    /// landing's list is answered as it came, or if the stored list lost a stream (the click and the
    /// next version read it).
    #[test]
    fn a_list_and_its_search_answer_one_row_per_station() {
        let (clock, now) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        cache.put_stations("FR", &france(), 4, T0).unwrap();
        let landed = ok(include_bytes!("../fixtures/stations-PT-geo.json"));
        let (h, _) = service_with(cache, FakeTransport::new(vec![landed]));
        let f0 = ["f0".to_string()];
        block_on(async {
            for _ in 0..2 {
                let list = within(1000, h.list_stations("FR")).await.unwrap().items;
                assert_eq!(
                    row_names(&list),
                    [("f2", &f0[..]), ("f1", &[]), ("f3", &[])]
                );
            }
            let found = within(1000, h.search("france", &within_country("FR"), 1))
                .await
                .unwrap();
            assert_eq!(found.total, 2, "stations, not streams");
            assert_eq!(row_names(&found.rows), [("f2", &f0[..])]);
            // Only `f0`, the row's other stream, is written with the space.
            let other = within(1000, h.search("france info", &within_country("FR"), 9))
                .await
                .unwrap();
            assert_eq!(row_names(&other.rows), [("f2", &f0[..])]);
            let stored = h.cached_stations("FR").await.unwrap().unwrap();
            assert_eq!(stored, france_unnamed());
            *now.lock().unwrap() = T0;
            let pt = within(1000, h.list_stations("PT")).await.unwrap();
            assert_eq!(pt.source, CacheSource::Fresh);
            let antena: Vec<_> = pt.items.iter().filter(|s| !s.streams.is_empty()).collect();
            assert_eq!(antena.len(), 1);
            assert_eq!(antena[0].name, "Antena 1 (Portugal)");
        });
    }

    /// `france()` as it must still be stored: every stream, none naming another.
    fn france_unnamed() -> Vec<Station> {
        let list = france();
        assert!(list.iter().all(|s| s.streams.is_empty()));
        list
    }

    /// 0.1.7's favourites, byte for byte as it wrote them, read back as they are, each naming its
    /// station's other streams; a recent too. A favourite is written without those names. Removing
    /// a station's streams removes both favourites of it, and no other. Fails if the new field is
    /// required (0.1.7's row would not parse), if a favourite is swapped for its row's best stream,
    /// if the names are stored, or if only the first uuid is removed.
    #[test]
    fn favourites_of_0_1_7_keep_their_stream_and_know_their_station() {
        const OLD: &str = r#"{"uuid":"f0","name":"France Info","url":"http://f0/","homepage":"https://www.franceinfo.fr/","favicon":"","country_code":"FR","codec":"mp3","codec_raw":"MP3","bitrate_kbps":128,"hls":false,"video":false,"votes":100,"click_count":0,"click_trend":0,"geo":null,"state":"","last_check_ok":true}"#;
        let (clock, _) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        cache.put_stations("FR", &france(), 4, T0).unwrap();
        let add = "INSERT INTO favourites (uuid, added_at, station_json) VALUES ('f0', 1, ?1)";
        cache.conn().execute(add, [OLD]).unwrap();
        store::record_played(&cache, &france()[2]).unwrap();
        let (h, _) = service_with(cache, FakeTransport::new(vec![status(500)]));
        let (f0, f2) = (["f0".to_string()], ["f2".to_string()]);
        block_on(async {
            let old = h.list_favourites().await.unwrap();
            assert_eq!(row_names(&old), [("f0", &f2[..])]);
            let unnamed = Station {
                streams: Vec::new(),
                ..old[0].clone()
            };
            assert_eq!(serde_json::to_string(&unnamed).unwrap(), OLD);
            let recents = h.list_recents().await.unwrap();
            assert_eq!(row_names(&recents), [("f2", &f0[..])]);
            // The recent, as the page holds it, starred; and an unrelated one.
            h.add_favourite(recents[0].clone()).await.unwrap();
            h.add_favourite(france()[1].clone()).await.unwrap();
            assert_eq!(h.list_favourites().await.unwrap().len(), 3);
            let both = vec!["f2".to_string(), "f0".to_string()];
            assert!(h.remove_favourites(both).await.unwrap());
            let left = h.list_favourites().await.unwrap();
            assert_eq!(row_names(&left), [("f1", &[][..])]);
        });
    }

    /// The names of a station's other streams are found again at each read, never written with a
    /// favourite: a stored copy would outlive the list it came from. Fails if `add_favourite` stores
    /// the record as the page sent it.
    #[test]
    fn a_favourite_is_stored_without_its_other_streams() {
        let (clock, _) = fake_clock(T0);
        let cache = Cache::in_memory(clock).unwrap();
        let mut s = st("a", 1);
        s.streams = vec!["b".into()];
        store::add_favourite(&cache, &s).unwrap();
        assert_eq!(
            row_names(&store::list_favourites(&cache).unwrap()),
            [("a", &[][..])]
        );
    }

    /// A directory with `france()` attached, in a service with no thread and no index yet.
    fn unindexed(tag: &str) -> (Service, mpsc::Receiver<Msg>, PathBuf) {
        let dir = temp_dir(tag);
        let (clock, _) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        cache.open_directory(&dir);
        let meta = DirectoryMeta {
            generation: 1,
            fetched_at: T0,
            etag: None,
            source_rows: 4,
            kept_rows: 4,
        };
        directory_file::build(&dir, &france(), &meta).unwrap();
        cache.swap_directory().unwrap();
        let (tx, rx) = mpsc::channel();
        let transport = FakeTransport::new(vec![status(500)]);
        let client = Arc::new(client(transport, FakeHosts::new(&["h"]), FakeTiming::new()));
        let svc = Service::new(cache, client, events().0, tx, false, file_builder(), FLOOR);
        (svc, rx, dir)
    }

    /// A search before the directory's index is in waits for it, and is answered by the index's
    /// arrival, one row per station; two searches start one build. Fails if the search builds the
    /// index on the DB thread (it would be answered in its own call), answers `NoDirectory`
    /// meanwhile, or is never answered.
    #[test]
    fn a_search_before_the_index_waits_for_it() {
        let (mut svc, messages, _dir) = unindexed("waits");
        let ask = |svc: &mut Service| {
            let (r, rx) = oneshot::channel();
            svc.handle(Msg::Search("franceinfo".into(), None, 200, r));
            rx
        };
        let (mut a, mut b) = (ask(&mut svc), ask(&mut svc));
        assert!(a.try_recv().is_err() && b.try_recv().is_err(), "both wait");
        svc.handle(messages.recv_timeout(Duration::from_secs(5)).unwrap());
        for rx in [&mut a, &mut b] {
            let found = rx.try_recv().unwrap().unwrap();
            assert_eq!(found.total, 1);
            assert_eq!(row_names(&found.rows), [("f2", &["f0".to_string()][..])]);
        }
        assert!(messages.try_recv().is_err(), "one build");
        // With the index in, a favourite's station is found in the directory, its country unlisted.
        assert_eq!(svc.other_streams("FR", "f0"), ["f2"]);
        assert_eq!(svc.no_country_count(), Some(0));
    }

    /// An index that cannot be read answers the searches that waited, and the next search tries
    /// again. Fails if they are dropped (the page would show its last result for ever) or if one
    /// failure leaves `index_loading` set.
    #[test]
    fn an_index_that_fails_answers_the_searches_that_waited() {
        let (mut svc, messages, dir) = unindexed("fails");
        // Deleted under the service, whose own connection still reads it.
        std::fs::remove_file(directory_file::live_path(&dir)).unwrap();
        for _ in 0..2 {
            let (r, mut rx) = oneshot::channel();
            svc.handle(Msg::Search("info".into(), None, 200, r));
            svc.handle(messages.recv_timeout(Duration::from_secs(5)).unwrap());
            assert!(matches!(
                rx.try_recv().unwrap(),
                Err(ServiceError::Cache(_))
            ));
        }
    }

    /// A1, driven message by message on a `Service` with no thread. The old directory ranks
    /// its three jazz stations first; the new one ranks them last, so the old index's ranks
    /// 0..2 name pop and rock rows in the new file. A search handled after the build and
    /// before the swap message, and one handled right after it, both return only rows whose
    /// folded name holds `jazz`. This is commit 3's named mutation: installing the index in a
    /// later self-sent message leaves the old index on the new file for the search after the
    /// swap, which then returns "Pop C", "Pop B", "Pop A".
    #[test]
    fn a1_the_index_swaps_with_the_file_in_one_handler_call() {
        let dir = temp_dir("a1");
        let (clock, _) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        cache.open_directory(&dir);
        let old = named(
            &[
                "Jazz One",
                "Jazz Two",
                "Jazz Three",
                "Rock A",
                "Rock B",
                "Pop A",
                "Pop B",
                "Pop C",
            ],
            "o",
        );
        let meta1 = DirectoryMeta {
            generation: 1,
            fetched_at: T0,
            etag: None,
            source_rows: 8,
            kept_rows: 8,
        };
        directory_file::build(&dir, &old, &meta1).unwrap();
        cache.swap_directory().unwrap();
        let (tx, messages) = mpsc::channel();
        let transport = FakeTransport::new(vec![status(500)]);
        let client = Arc::new(client(transport, FakeHosts::new(&["h"]), FakeTiming::new()));
        let (sink, log) = events();
        let mut svc = Service::new(cache, client, sink, tx, false, file_builder(), FLOOR);
        let jazz = |names: &[String]| {
            names.len() == 3 && names.iter().all(|n| filter::fold(n).contains("jazz"))
        };

        let first = search_names(&mut svc, &messages, "jazz");
        assert!(jazz(&first), "{first:?}");

        let new = named(
            &[
                "Pop C",
                "Pop B",
                "Pop A",
                "Rock B",
                "Rock A",
                "Jazz Three",
                "Jazz Two",
                "Jazz One",
            ],
            "n",
        );
        let fetched = DirectoryRows {
            stations: new,
            etag: None,
            stats_stations: 8,
            fetch: Duration::ZERO,
            parse: Duration::ZERO,
        };
        let built = directory::prepare(
            fetched,
            &Prepare {
                known: None,
                generation: 2,
                fetched_at: T0,
                dir: dir.clone(),
                builder: file_builder(),
                floor: 1,
            },
        )
        .unwrap();
        let between = search_names(&mut svc, &messages, "jazz");
        assert!(
            jazz(&between),
            "after the build, before the swap: {between:?}"
        );

        svc.handle(Msg::DirectoryBuilt(Box::new(DirectoryOutcome::Built(
            Box::new(built),
        ))));
        let after = search_names(&mut svc, &messages, "jazz");
        assert!(jazz(&after), "right after the swap: {after:?}");
        assert_eq!(
            after,
            ["Jazz Three", "Jazz Two", "Jazz One"],
            "the new order"
        );
        assert!(matches!(
            directory_events(&log).as_slice(),
            [DirectoryState::Ready { generation: 2, .. }]
        ));
    }
}
