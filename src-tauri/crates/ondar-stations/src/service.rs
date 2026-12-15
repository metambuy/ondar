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

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;

use tokio::sync::oneshot;

use crate::cache::{Cache, CacheError, Stored, system_clock};
use crate::client::{Client, ClientError};
use crate::filter;
use crate::model::{
    CacheSource, Country, ListedCountries, ListedStations, RefreshOutcome, SearchHits, Station,
};
use crate::store;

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
    /// The code is not two ASCII letters.
    #[error("invalid country code {0:?}")]
    InvalidCountry(String),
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

impl From<CacheError> for ServiceError {
    fn from(e: CacheError) -> Self {
        ServiceError::Cache(e.to_string())
    }
}

type Reply<T> = oneshot::Sender<Result<T, ServiceError>>;

enum Msg {
    ListCountries(Reply<ListedCountries>),
    ListStations(String, Reply<ListedStations>),
    /// The stored list as it stands, expired or not; never a fetch (M4c: the map's read).
    CachedStations(String, Reply<Option<Vec<Station>>>),
    Search(String, Reply<Vec<Station>>),
    /// The search within a country (M5a): the code (validated), the query as typed.
    SearchCountry(String, String, Reply<SearchHits>),
    ListFavourites(Reply<Vec<Station>>),
    AddFavourite(Box<Station>, Reply<()>),
    RemoveFavourite(String, Reply<bool>),
    ListRecents(Reply<Vec<Station>>),
    /// The engine's session reached its first `Playing` (M3b commit 5): record the recent and
    /// send the click. No reply — nothing waits on a vote.
    Started(String),
    CountriesDone(Result<Vec<Country>, ClientError>),
    StationsDone(String, Result<Vec<Station>, ClientError>),
    SearchDone(
        String,
        Result<Vec<Station>, ClientError>,
        Reply<Vec<Station>>,
    ),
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
        sender.send(build(tx)).map_err(|_| ServiceError::Closed)?;
        rx.await.unwrap_or(Err(ServiceError::Closed))
    }
    /// The countries list: from the cache while fresh, else fetched; an expired one is served
    /// at once and refreshed behind (`CountriesUpdated` says how it ended).
    pub async fn list_countries(&self) -> Result<ListedCountries, ServiceError> {
        self.ask(Msg::ListCountries).await
    }
    /// One country's ranked station list, the whole of it: from the cache while fresh, else
    /// fetched (coalesced per country); an expired one is served at once and refreshed behind
    /// (`StationsUpdated` says how it ended).
    pub async fn list_stations(&self, cc: &str) -> Result<ListedStations, ServiceError> {
        let cc = cc.trim().to_ascii_uppercase();
        if cc.len() != 2 || !cc.bytes().all(|b| b.is_ascii_uppercase()) {
            return Err(ServiceError::InvalidCountry(cc));
        }
        self.ask(|r| Msg::ListStations(cc, r)).await
    }
    /// The country's stored list, expired or not, or `None` when nothing is stored. Never starts
    /// a fetch and never waits on one (M4c, the map's dots): the page's `list_stations` is what
    /// fetches, and a landed refresh is announced by `StationsUpdated` as before.
    pub async fn cached_stations(&self, cc: &str) -> Result<Option<Vec<Station>>, ServiceError> {
        let cc = cc.trim().to_ascii_uppercase();
        if cc.len() != 2 || !cc.bytes().all(|b| b.is_ascii_uppercase()) {
            return Err(ServiceError::InvalidCountry(cc));
        }
        self.ask(|r| Msg::CachedStations(cc, r)).await
    }
    /// The search across countries: radio-browser's search by name, the cache's stored lists
    /// when the server cannot answer.
    pub async fn search_stations(&self, query: &str) -> Result<Vec<Station>, ServiceError> {
        self.ask(|r| Msg::Search(query.to_string(), r)).await
    }
    /// The search within a country (M5a): every row of `cc`'s stored list whose folded name
    /// holds the folded `query` (`filter::fold`: trimmed, lower, NFD with the marks dropped),
    /// as uuids in the list's rank order, and their count; never a fetch, and a country with
    /// nothing stored answers no hits. A blank query is `InvalidQuery`.
    pub async fn search_country(&self, cc: &str, query: &str) -> Result<SearchHits, ServiceError> {
        let cc = cc.trim().to_ascii_uppercase();
        if cc.len() != 2 || !cc.bytes().all(|b| b.is_ascii_uppercase()) {
            return Err(ServiceError::InvalidCountry(cc));
        }
        if query.trim().is_empty() {
            return Err(ServiceError::InvalidQuery);
        }
        self.ask(|r| Msg::SearchCountry(cc, query.to_string(), r))
            .await
    }
    /// The favourites, most recently added first.
    pub async fn list_favourites(&self) -> Result<Vec<Station>, ServiceError> {
        self.ask(Msg::ListFavourites).await
    }
    /// Add a favourite (or refresh its stored snapshot).
    pub async fn add_favourite(&self, station: Station) -> Result<(), ServiceError> {
        self.ask(|r| Msg::AddFavourite(Box::new(station), r)).await
    }
    /// Remove a favourite; whether there was one.
    pub async fn remove_favourite(&self, uuid: &str) -> Result<bool, ServiceError> {
        self.ask(|r| Msg::RemoveFavourite(uuid.to_string(), r))
            .await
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
    pub fn start(
        db_path: &Path,
        user_agent: &str,
        sink: EventSink,
        clicks_suppressed: bool,
    ) -> StationsHandle {
        match open_or_recover(db_path) {
            Ok(cache) => Self::start_with(
                cache,
                Arc::new(Client::production(user_agent)),
                sink,
                clicks_suppressed,
            ),
            Err(reason) => {
                log::error!("stations service not started: {reason}");
                StationsHandle::unavailable(reason)
            }
        }
    }

    /// The pieces injected — the tests' entry point.
    pub fn start_with(
        cache: Cache,
        client: Arc<Client>,
        sink: EventSink,
        clicks_suppressed: bool,
    ) -> StationsHandle {
        let (tx, rx) = mpsc::channel::<Msg>();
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
        let handle = StationsHandle {
            inner: Handle::Live(tx.clone()),
        };
        // The OS refused a thread: the service cannot run (.claude/rules/rust.md, the exemption).
        #[allow(
            clippy::expect_used,
            reason = "thread spawn at startup; the service cannot run without it"
        )]
        let _db = thread::Builder::new()
            .name("ondar-stations-db".into())
            .spawn(move || {
                let mut svc = Service {
                    cache,
                    client,
                    sink,
                    tx,
                    runtime,
                    clicks_suppressed,
                    pending_stations: HashMap::new(),
                    pending_countries: None,
                    folded: HashMap::new(),
                };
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
    /// The folded names of the last list answered or landed per country, (uuid, folded) in
    /// rank order (M5a, the search within a country): built at `list_stations` and on a
    /// landing (0.9 ms at the US), read from the cache only for a country not yet listed here.
    folded: HashMap<String, Vec<(String, String)>>,
}

/// The folded index of a list: (uuid, `filter::fold(name)`) in the list's order.
fn folded_of(items: &[Station]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|s| (s.uuid.clone(), filter::fold(&s.name)))
        .collect()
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
) -> ListedCountries {
    ListedCountries {
        items: crate::country_table::arrange(s.items),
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
                let _ = reply.send(stored.map_err(ServiceError::from));
            }
            Msg::StationsDone(cc, result) => self.stations_done(cc, result),
            Msg::ListCountries(reply) => self.list_countries(reply),
            Msg::CountriesDone(result) => self.countries_done(result),
            Msg::SearchCountry(cc, query, reply) => self.search_country(&cc, &query, reply),
            Msg::Search(query, reply) => {
                let client = self.client.clone();
                let tx = self.tx.clone();
                self.runtime.spawn(async move {
                    let result = client.search(&query).await;
                    let _ = tx.send(Msg::SearchDone(query, result, reply));
                });
            }
            Msg::SearchDone(query, result, reply) => {
                let out = match result {
                    Ok(rows) => Ok(rows),
                    Err(e) => {
                        log::warn!("search {query:?} failed ({e}); answering from the cache");
                        self.cache
                            .search_local(&query, crate::client::SEARCH_LIMIT as usize)
                            .map_err(ServiceError::from)
                    }
                };
                let _ = reply.send(out);
            }
            Msg::ListFavourites(reply) => {
                let _ = reply.send(store::list_favourites(&self.cache).map_err(ServiceError::from));
            }
            Msg::AddFavourite(station, reply) => {
                let _ = reply
                    .send(store::add_favourite(&self.cache, &station).map_err(ServiceError::from));
            }
            Msg::RemoveFavourite(uuid, reply) => {
                let _ = reply
                    .send(store::remove_favourite(&self.cache, &uuid).map_err(ServiceError::from));
            }
            Msg::ListRecents(reply) => {
                let _ = reply.send(store::list_recents(&self.cache).map_err(ServiceError::from));
            }
            Msg::Started(station_id) => self.started(station_id),
        }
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
        match self.cache.stations(cc) {
            Err(e) => {
                let _ = reply.send(Err(e.into()));
            }
            Ok(Some(stored)) if !stored.expired => {
                self.folded.insert(cc.to_string(), folded_of(&stored.items));
                let refreshing = self.pending_stations.contains_key(cc);
                let _ = reply.send(Ok(listed_stations(
                    cc,
                    stored,
                    CacheSource::Cached,
                    refreshing,
                )));
            }
            Ok(Some(stored)) => {
                // Expired: serve it now, refresh behind it (F5).
                self.folded.insert(cc.to_string(), folded_of(&stored.items));
                let _ = reply.send(Ok(listed_stations(cc, stored, CacheSource::Cached, true)));
                self.ensure_stations_fetch(cc, None);
            }
            Ok(None) => self.ensure_stations_fetch(cc, Some(reply)),
        }
    }

    /// The search within a country, answered from the folded index (built from the cache when
    /// this process has not listed `cc` yet); a country with nothing stored answers no hits.
    fn search_country(&mut self, cc: &str, query: &str, reply: Reply<SearchHits>) {
        if !self.folded.contains_key(cc) {
            match self.cache.stations(cc) {
                Ok(Some(stored)) => {
                    self.folded.insert(cc.to_string(), folded_of(&stored.items));
                }
                Ok(None) => {}
                Err(e) => {
                    let _ = reply.send(Err(e.into()));
                    return;
                }
            }
        }
        let needle = filter::fold(query);
        let uuids: Vec<String> = self.folded.get(cc).map_or_else(Vec::new, |index| {
            index
                .iter()
                .filter(|(_, folded)| folded.contains(&needle))
                .map(|(uuid, _)| uuid.clone())
                .collect()
        });
        let total = u32::try_from(uuids.len()).unwrap_or(u32::MAX);
        let _ = reply.send(Ok(SearchHits { uuids, total }));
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
                        self.folded.insert(cc.clone(), folded_of(&ranked));
                        log::info!(
                            "stations fetched cc={cc} source=fresh rows={source_rows} kept={} write_ms={:.1}",
                            ranked.len(),
                            t_write.elapsed().as_secs_f64() * 1e3
                        );
                        Ok(Stored::just_fetched(ranked, fetched_at))
                    }
                    Err(e) => {
                        log::warn!(
                            "stations fetched cc={cc} rows={source_rows} but the cache refused \
                             the list: {e} (nothing replaced)"
                        );
                        Err(ServiceError::from(e))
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
                let _ = reply.send(Err(e.into()));
            }
            Ok(Some(stored)) if !stored.expired => {
                let refreshing = self.pending_countries.is_some();
                let _ = reply.send(Ok(listed_countries(
                    stored,
                    CacheSource::Cached,
                    refreshing,
                )));
            }
            Ok(Some(stored)) => {
                let _ = reply.send(Ok(listed_countries(stored, CacheSource::Cached, true)));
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
                        Err(ServiceError::from(e))
                    }
                }
            }
            Err(e) => {
                log::warn!("countries fetch failed: {e}");
                Err(ServiceError::Client(e))
            }
        };
        let outcome = finish(
            waiters,
            &stored.map(|s| listed_countries(s, CacheSource::Fresh, false)),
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
    use crate::model::Codec;

    const T0: i64 = 1_800_000_000;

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
            StationsService::start_with(cache, client, sink, false),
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
            StationsService::start_with(cache, client, sink, clicks_suppressed),
            log,
        )
    }

    fn service_with(
        cache: Cache,
        transport: Arc<FakeTransport>,
    ) -> (StationsHandle, Arc<Mutex<Vec<Event>>>) {
        let (sink, log) = events();
        let client = Arc::new(client(transport, FakeHosts::new(&["h"]), FakeTiming::new()));
        (StationsService::start_with(cache, client, sink, false), log)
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

    // ---- M5a commit 6: the search within a country ----

    /// With the PT-60 fixture's ranked rows stored, `rádio` and ` Radio ` answer the same hits:
    /// the uuids of every row whose folded name holds "radio" (8 of 44: the raw fixture has 10, the
    /// rank drops `Fama Rádio`, lastcheckok 0, and one `FUTURA` duplicate), in the stored list's
    /// rank order, `total` their count; no transport call (never a fetch). Fails before the
    /// commit (no `search_country`), if the fold is skipped (the accented query finds fewer),
    /// if the uuids come in another order (sorted by name), or if a limit cuts them.
    #[test]
    fn search_country_folds_and_answers_uuids_in_rank_order_with_the_total() {
        let ranked = filter::rank(
            crate::normalise::stations(include_bytes!("../fixtures/stations-PT-60.json")).unwrap(),
        );
        let (clock, _) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        cache.put_stations("PT", &ranked, 56, T0).unwrap();
        let transport = FakeTransport::new(vec![]);
        let (h, _) = service_with(cache, transport.clone());
        block_on(async {
            let a = within(1000, h.search_country("pt", "rádio")).await.unwrap();
            let b = within(1000, h.search_country("PT", " Radio "))
                .await
                .unwrap();
            assert_eq!(a, b, "the fold");
            let expected: Vec<String> = ranked
                .iter()
                .filter(|s| filter::fold(&s.name).contains("radio"))
                .map(|s| s.uuid.clone())
                .collect();
            assert_eq!(expected.len(), 8, "the fixture's radios");
            assert_eq!(a.uuids, expected, "every match, in rank order");
            assert_eq!(a.total, 8);
            assert_eq!(transport.calls(), 0, "never a fetch");
        });
    }

    /// A blank query is refused (`InvalidQuery`), a bad code too (`InvalidCountry`), before any
    /// message reaches the service. Fails if a blank query answers every row.
    #[test]
    fn a_blank_query_and_a_bad_code_are_refused() {
        let (h, _, _, _) = service(FakeTransport::new(vec![]), T0);
        block_on(async {
            assert_eq!(
                h.search_country("PT", "  ").await,
                Err(ServiceError::InvalidQuery)
            );
            assert_eq!(
                h.search_country("P", "x").await,
                Err(ServiceError::InvalidCountry("P".into()))
            );
        });
    }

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
            let before = within(1000, h.search_country("PT", "station old"))
                .await
                .unwrap();
            assert_eq!(before.uuids, ["old"]);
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
            let after = within(1000, h.search_country("PT", "station 3"))
                .await
                .unwrap();
            assert_eq!(
                (after.uuids.clone(), after.total),
                (vec!["u3".to_string()], 1)
            );
            assert_eq!(
                h.search_country("PT", "old").await.unwrap().uuids,
                [] as [String; 0]
            );
        });
    }

    /// A country never listed in this process is searched from the cache (the index built on
    /// the first search), and a country with nothing stored answers no hits and starts no
    /// fetch. Fails if the search needs a prior `list_stations`, or fetches.
    #[test]
    fn a_country_never_listed_is_searched_from_the_cache() {
        let (clock, _) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        cache.put_stations("PT", &[st("a", 1)], 1, T0).unwrap();
        let transport = FakeTransport::new(vec![]);
        let (h, _) = service_with(cache, transport.clone());
        block_on(async {
            let hits = within(1000, h.search_country("PT", "STATION A"))
                .await
                .unwrap();
            assert_eq!((hits.uuids.clone(), hits.total), (vec!["a".to_string()], 1));
            let none = within(1000, h.search_country("US", "x")).await.unwrap();
            assert_eq!((none.uuids.len(), none.total), (0, 0));
            assert_eq!(transport.calls(), 0);
        });
    }

    // ---- M5a: placeholder points are the map's alone ----

    /// Three broadcasters on one point (a placeholder: `placeholder::map_geo` gives them no geo)
    /// stay whole everywhere else: `list_stations` answers all three with their `geo`, and
    /// `search_country` finds all three. Fails if the rule is applied to the stored or listed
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
            let hits = within(1000, h.search_country("PT", "radio")).await.unwrap();
            assert_eq!(hits.total, 3);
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

    /// Offline search falls back to the cache (the hit's codec intact); a country code that is
    /// not two letters is `InvalidCountry`, upper-cased.
    #[test]
    fn search_falls_back_to_the_cache_when_offline_and_invalid_codes_are_refused() {
        let (clock, _) = fake_clock(T0);
        let mut cache = Cache::in_memory(clock).unwrap();
        let mut a = st("a", 5);
        a.name = "Rádio Comercial".into();
        a.codec = Codec::Aac;
        cache.put_stations("PT", &[a], 1, T0).unwrap();
        let transport = FakeTransport::new(vec![Err("connect refused".into())]);
        let (h, _) = service_with(cache, transport);
        block_on(async {
            let hits = within(3000, h.search_stations("comercial")).await.unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].codec, Codec::Aac);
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
        let h = StationsService::start(&db, "Ondar/test", sink, false);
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

    #[test]
    fn an_unopenable_path_degrades_the_handle_instead_of_aborting() {
        // The second half of finding 2: when even a fresh file cannot be created, `start`
        // still returns — a handle that answers `Unavailable` at once. Fails if `start` panics
        // or a call hangs (the 500 ms guard).
        let db = temp_dir("missing").join("no-such-dir").join("ondar.sqlite");
        let (sink, _) = events();
        let h = StationsService::start(&db, "Ondar/test", sink, false);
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
}
