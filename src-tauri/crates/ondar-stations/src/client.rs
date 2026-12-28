//! The radio-browser client: bounded requests, same-host retries under a wall-clock budget,
//! an explicit limit on every list request and a truncation guard on what comes back.
//!
//! Every rule here is a measured one (M3 Step 0, 2026-09-21; plan F2, F4, F5, F6, G3):
//! one server (same-host retries), a silent default of 1000 rows (explicit limit + guard),
//! `hidebroken=true` is the broken filter, no compression, DNS inside `connect_timeout`.
//! Network I/O goes through [`Transport`] and time through [`Timing`], so the tests inject
//! both. No connection is kept between requests ([`ReqwestTransport::new`], 2026-12-16).
//!
//! The station lists (a country's, the directory) are parsed as their bodies arrive
//! ([`read_rows`], B8, 2026-12-15): the directory's 80.9 MB never sits in memory whole.

use std::future::Future;
use std::io::{BufReader, Read};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::model::{Country, Station};
use crate::normalise::{self, ParseError};
use crate::sync::lock;
use std::fmt::Write as _;

/// The limit sent with every station-list request. Measured to return the whole country
/// (US 8 191 rows); a full page at this size is treated as truncation (rule 1).
pub const STATIONS_LIMIT: u32 = 100_000;
/// What the server returns when no `limit` is sent — silently, as a 200 (measured on six of
/// eight countries). Rule 2 of [`check_complete`].
pub const SERVER_DEFAULT_LIMIT: usize = 1000;
/// Rule 2 fires only when the country is big enough that 1000 rows cannot be its whole
/// `hidebroken` list: 1000 / (1 − 0.146), the largest broken share measured (BR). Below this
/// `station_count`, 1000 rows is plausible and a real 1000-station country must not be refused
/// forever (F6).
pub const RULE2_MIN_EXPECTED: u32 = 1172;
/// Rule 3: fewer than this share of the country's published `station_count` is truncation.
/// The only legitimate gap is the broken share, 4.6–14.6 % measured, so 0.5 sits ≥ 35 points
/// below it and catches any 1000-row truncation of a country above 2 000 stations.
pub const TRUNCATION_FACTOR: f64 = 0.5;
/// Rule 3 applies only from this `station_count` up: `SERVER_DEFAULT_LIMIT / TRUNCATION_FACTOR`,
/// the range its reasoning covered (a 1000-row truncation of a country with ≥ 2 000 stations).
/// Below it the rule's inputs are a count up to seven days old — or older, an expired
/// countries list is kept — against today's `hidebroken` answer, and a small country whose
/// stations went broken since is refused as truncated forever (Malta: `station_count` 3, one
/// working station → `1 < 1.5`). The plan had claimed the rule "cannot fire under 2 000 by
/// construction"; it could (`/code-review` finding 6, 2026-09-22).
// A `const`: evaluated at compile time, 1000 / 1.5 = 666; the casts cannot see a runtime value.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "const-evaluated from two constants"
)]
pub const RULE3_MIN_EXPECTED: u32 = (SERVER_DEFAULT_LIMIT as f64 / TRUNCATION_FACTOR) as u32;
/// Per-request totals sized from the byte count (F4): the countries are ≤ 240 KB;
/// a station list is up to 9.5 MB (US), which a 0.5 Mbit/s line delivers in 152 s.
pub const TOTAL_SMALL: Duration = Duration::from_secs(30);
/// The total for one station-list request (the 9.5 MB case above).
pub const TOTAL_LIST: Duration = Duration::from_secs(180);
/// A click (`/json/url/{uuid}`, M3b commit 5, review F4): a vote nobody reads must not hold
/// the runtime's attention for the list class's 30 s while a list fetch waits. 10 s is ten
/// times the slowest small-request first byte the census measured (971 ms).
pub const TOTAL_CLICK: Duration = Duration::from_secs(10);
/// No bytes for this long → the request fails (F4: bound the stall, not just the total).
/// The slowest first byte measured was 971 ms.
pub const READ_TIMEOUT: Duration = Duration::from_secs(15);
/// The TCP and TLS connect's bound, inside which the system resolver's lookup also runs.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Attempts per fetch, same host (there is one), with `BACKOFF` between them.
pub const ATTEMPTS: u32 = 3;
/// The waits before attempts 2 and 3.
pub const BACKOFF: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(2)];
/// How long each attempt waits for its answer's head, from the send (DNS, TCP and TLS included).
/// Measured 2026-12-16: a new connection now and then gets no first byte, for 3.4 s once and for
/// more than 15 s once in 17 requests, while the others, that one's retry included, were answered
/// whole in under 0.7 s. It grows, so a server that is slow every time is still answered.
pub const FIRST_BYTE: [Duration; ATTEMPTS as usize] =
    [Duration::from_secs(3), Duration::from_secs(8), READ_TIMEOUT];
/// Wall-clock budget for the whole retry sequence (F5): attempts × `TOTAL_LIST` may not add
/// up to ~9 minutes while a usable cached list waits.
pub const RETRY_BUDGET: Duration = Duration::from_secs(200);
/// One whole-directory request (M5a part 2, P4): 80.9 MB measured on 2026-12-14, which 600 s
/// carries down to ≈ 1.1 Mbit/s. Nothing waits on it: the per-country search answers meanwhile.
pub const TOTAL_DIRECTORY: Duration = Duration::from_mins(10);
/// The directory's retry budget (P4): a second attempt runs only when the first failed in under
/// ≈ 10 minutes, so a cut late in a download costs at most one more 81 MB attempt.
pub const DIRECTORY_BUDGET: Duration = Duration::from_mins(20);
/// The directory request's least `limit` (P3); it is raised to twice the stats count when the
/// directory outgrows half of it, so rule 1 of [`check_complete`] keeps its meaning.
pub const DIRECTORY_MIN_LIMIT: u32 = 100_000;

/// A boxed, sendable future: what the [`Transport`], [`HostSource`] and [`Timing`] traits return.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A response as the client sees it: status, body and `ETag`, redirects already followed.
#[derive(Debug, Clone)]
pub struct Response {
    /// The HTTP status.
    pub status: u16,
    /// The whole body.
    pub body: Vec<u8>,
    /// The `ETag` header, when the server sent one (M5a part 2, P3).
    pub etag: Option<String>,
}

/// One GET: the url, and the `If-None-Match` value when the caller holds an `ETag`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// The whole url.
    pub url: String,
    /// Sent as `If-None-Match` when set; a 304 then answers "unchanged".
    pub if_none_match: Option<String>,
    /// How long to wait for the answer's head, from the send ([`FIRST_BYTE`]); `None` leaves it to
    /// the transport's read timeout and the request's total.
    pub first_byte: Option<Duration>,
}

impl Request {
    /// A plain GET of `url`, with no limit of its own on the first byte (the click's).
    pub fn get(url: String) -> Request {
        Request {
            url,
            if_none_match: None,
            first_byte: None,
        }
    }
}

/// How much of the directory a failed fetch had received: what the failure cost, and so how long
/// the next one waits (`service`, the review's F4, 2026-12-28).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Received {
    /// No byte of it: offline, a refused connect, no first byte, a bad status, a failed stats
    /// request.
    Nothing,
    /// Its body began on some attempt, and none arrived whole.
    Part,
    /// It arrived, and could not be used: refused by the parse or a guard, not built, not
    /// swapped in.
    Whole,
}

/// Why the directory could not be had, and what the attempt cost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryFailure {
    /// The failure.
    pub error: ClientError,
    /// How much had arrived.
    pub received: Received,
}

/// A body still arriving, read chunk by chunk.
pub trait Body: Send {
    /// The next bytes, or `None` at the body's end; an error is the transport's text (a cut
    /// connection, `READ_TIMEOUT` without a byte, the request's total).
    fn chunk(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, String>>;
}

/// An answer whose head has arrived and whose body has not been read.
pub struct Incoming {
    /// The HTTP status, redirects already followed.
    pub status: u16,
    /// The `ETag` header, when the server sent one.
    pub etag: Option<String>,
    /// The body.
    pub body: Box<dyn Body>,
}

/// HTTP GET, bounded by `total`. Implemented by reqwest and by the tests' fake.
pub trait Transport: Send + Sync {
    /// GET `req.url` up to the answer's head. `total` bounds the whole exchange, the body's
    /// chunks included; an error is the transport's text.
    fn open(&self, req: Request, total: Duration) -> BoxFuture<'_, Result<Incoming, String>>;

    /// [`Transport::open`], with the whole body read: for the small answers.
    fn get(&self, req: Request, total: Duration) -> BoxFuture<'_, Result<Response, String>> {
        let opened = self.open(req, total);
        Box::pin(async move {
            let incoming = opened.await?;
            let (status, etag) = (incoming.status, incoming.etag);
            let body = read_whole(incoming.body).await?;
            Ok(Response { status, body, etag })
        })
    }
}

async fn read_whole(mut body: Box<dyn Body>) -> Result<Vec<u8>, String> {
    let mut whole = Vec::new();
    while let Some(chunk) = body.chunk().await? {
        whole.extend_from_slice(&chunk);
    }
    Ok(whole)
}

/// The chunks that may wait between the download and the parser: a slow parser holds the
/// download back (the async side awaits, so no runtime worker blocks) instead of the body
/// piling up in memory.
const BODY_CHUNKS: usize = 4;
/// The parser's read buffer: `serde_json` reads a byte at a time.
const PARSE_BUFFER: usize = 64 * 1024;

/// Why an answer with a good status gave nothing.
enum ReadError {
    /// The body did not arrive whole: the attempt failed, and is retried like a refused connect.
    Transport(String),
    /// The body is not what the endpoint answers: returned at once, never retried.
    Answer(ClientError),
}

/// A station list parsed as it arrived.
struct ParsedRows {
    stations: Vec<Station>,
    /// The parser's own time, without its waits for bytes.
    parse: Duration,
    /// From the body's last byte to the parser's end.
    tail: Duration,
}

/// The parser's end of the chunk channel, as a [`Read`].
struct ChunkReader {
    chunks: tokio::sync::mpsc::Receiver<Vec<u8>>,
    current: std::io::Cursor<Vec<u8>>,
    waited: Duration,
}

impl Read for ChunkReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let n = self.current.read(buf)?;
            if n > 0 || buf.is_empty() {
                return Ok(n);
            }
            let t = Instant::now();
            let next = self.chunks.blocking_recv();
            self.waited += t.elapsed();
            match next {
                Some(chunk) => self.current = std::io::Cursor::new(chunk),
                None => return Ok(0),
            }
        }
    }
}

/// Parse a station list while it downloads (B8): the chunks go through a channel of
/// [`BODY_CHUNKS`] to [`normalise::stations_reader`] on a blocking thread, so neither the body
/// nor a second copy of it is ever held. A body that breaks off is a transport failure whatever
/// the parser made of its start, and its rows are dropped here; a parser that refuses the bytes
/// ends the download. Returns only once the parser has ended, so a retry never runs beside it.
/// `began` is set at the body's first chunk.
async fn read_rows(
    mut body: Box<dyn Body>,
    expected: usize,
    began: &AtomicBool,
) -> Result<ParsedRows, ReadError> {
    let (tx, rx) = tokio::sync::mpsc::channel(BODY_CHUNKS);
    let parser = tokio::task::spawn_blocking(move || {
        let start = Instant::now();
        let mut reader = ChunkReader {
            chunks: rx,
            current: std::io::Cursor::default(),
            waited: Duration::ZERO,
        };
        let rows = normalise::stations_reader(
            BufReader::with_capacity(PARSE_BUFFER, &mut reader),
            expected,
        );
        (rows, start.elapsed().saturating_sub(reader.waited))
    });
    let mut broke_off = None;
    loop {
        match body.chunk().await {
            Ok(Some(chunk)) => {
                began.store(true, Ordering::Relaxed);
                if tx.send(chunk).await.is_err() {
                    break; // the parser refused the bytes and ended
                }
            }
            Ok(None) => break,
            Err(e) => {
                broke_off = Some(e);
                break;
            }
        }
    }
    drop(tx);
    let last_byte = Instant::now();
    let joined = parser.await;
    if let Some(e) = broke_off {
        return Err(ReadError::Transport(e));
    }
    let (rows, parse) = joined.map_err(|e| {
        ReadError::Answer(ClientError::Parse(format!(
            "the station list's parse did not finish: {e}"
        )))
    })?;
    Ok(ParsedRows {
        stations: rows.map_err(|e| ReadError::Answer(e.into()))?,
        parse,
        tail: last_byte.elapsed(),
    })
}

/// The hosts to try, re-resolved between attempts 1 and 2. Implemented by [`crate::discover`] and by
/// the tests' fake (which records how often it was asked).
pub trait HostSource: Send + Sync {
    /// The API hosts to try, in order.
    fn hosts(&self) -> BoxFuture<'_, Vec<String>>;
}

/// Monotonic time and sleeping, so the retry budget is testable without waiting.
pub trait Timing: Send + Sync {
    /// Now, on a monotonic clock.
    fn now(&self) -> Instant;
    /// Wait `d`.
    fn sleep(&self, d: Duration) -> BoxFuture<'_, ()>;
}

/// Why a request to radio-browser failed, after the retries it is allowed.
#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// The server answered with a status that is not retried (a 4xx other than 429).
    #[error("radio-browser answered {status}")]
    Http {
        /// The status answered.
        status: u16,
    },
    /// Every attempt failed, or the budget ran out first.
    #[error("radio-browser unreachable after {attempts} attempt(s) in {elapsed:?}: {last}")]
    Exhausted {
        /// The last attempt's failure, as text.
        last: String,
        /// The attempts made.
        attempts: u32,
        /// The time spent on them.
        elapsed: Duration,
    },
    /// The click's one request got no answer — a transport error: connect, TLS, its own
    /// timeout (`TOTAL_CLICK`). A click is never retried, so there is no attempt count and no
    /// budget to report; its own shape because `Exhausted`'s "after N attempt(s) in T" would
    /// be a fabricated number in the one log line a click gets (`/code-review` finding 7,
    /// 2026-09-23 — the log is evidence, and evidence must not invent).
    #[error("the click's one request got no answer: {0}")]
    Unanswered(String),
    /// The list came back shorter than the country: rule 1, 2 or 3 of [`check_complete`].
    #[error("station list truncated: got {got} rows (expected {expected:?}) — {reason}")]
    Truncated {
        /// The rows that came back.
        got: usize,
        /// The country's published `station_count`, if known.
        expected: Option<u32>,
        /// Which rule fired, in words.
        reason: &'static str,
    },
    /// The body was not the JSON the endpoint answers.
    #[error("{0}")]
    Parse(String),
    /// `/json/countries` answered `200 []` (or nothing that survives normalisation). The
    /// directory has ~240 countries; an empty answer is a broken server, not data — stored as a
    /// list it would be re-fetched on every `landed` event (`/code-review` finding 3).
    #[error("the countries list came back empty")]
    EmptyCountries,
}

impl From<ParseError> for ClientError {
    fn from(e: ParseError) -> Self {
        ClientError::Parse(e.to_string())
    }
}

/// The three truncation rules, on the quantity that moved in the census: the server ignoring
/// our limit and answering with its default.
pub fn check_complete(
    rows: usize,
    requested_limit: u32,
    expected: Option<u32>,
) -> Result<(), ClientError> {
    let truncated = |reason| {
        Err(ClientError::Truncated {
            got: rows,
            expected,
            reason,
        })
    };
    if rows >= requested_limit as usize {
        return truncated("full page");
    }
    if requested_limit as usize > SERVER_DEFAULT_LIMIT
        && rows == SERVER_DEFAULT_LIMIT
        && expected.is_none_or(|e| e >= RULE2_MIN_EXPECTED)
    {
        return truncated("server default 1000");
    }
    if let Some(e) = expected
        && e >= RULE3_MIN_EXPECTED
        // a row count past u32 is not "far below" anything: the rule does not fire
        && u32::try_from(rows).is_ok_and(|r| f64::from(r) < f64::from(e) * TRUNCATION_FACTOR)
    {
        return truncated("far below station_count");
    }
    Ok(())
}

/// Percent-encode a query value (RFC 3986 unreserved kept; UTF-8 bytes otherwise).
pub fn qenc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            // writing to a String cannot fail; the Result is the trait's, not an outcome
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

/// The countries list's path, its station counts without the broken stations (`hidebroken`).
pub fn countries_path() -> String {
    "/json/countries?hidebroken=true".to_string()
}

/// `bycountrycodeexact` — the endpoint measured returning a whole > 1000 country (F1). Always
/// carries an explicit `limit`; dropping it would reinstate the silent 1000.
pub fn stations_path(cc: &str) -> String {
    format!(
        "/json/stations/bycountrycodeexact/{}?hidebroken=true&limit={STATIONS_LIMIT}",
        qenc(&cc.to_ascii_uppercase())
    )
}

/// radio-browser's statistics (M5a part 2, P3): its `stations` count is the directory's size,
/// read before the directory request to size its `limit` and to check what comes back.
pub fn stats_path() -> String {
    "/json/stats".to_string()
}

/// The whole directory (P3): `limit` and nothing else. No `hidebroken`, `order`, `reverse` or
/// `offset`: this is the complete-list request as radio-browser's docs describe it, the one
/// their prepared file and `ETag` are promised for. The broken rows it carries (53 of 68 678 on
/// 2026-12-14) are [`crate::filter::rank`]'s to drop.
pub fn directory_path(limit: u32) -> String {
    format!("/json/stations?limit={limit}")
}

/// The directory request's `limit` for a stats count `s`: `max(DIRECTORY_MIN_LIMIT, 2 s)`.
pub fn directory_limit(stats_stations: u32) -> u32 {
    DIRECTORY_MIN_LIMIT.max(stats_stations.saturating_mul(2))
}

/// What the directory request answered (M5a part 2).
#[derive(Debug)]
pub enum DirectoryFetch {
    /// A 304 to `If-None-Match`: the stored directory is current.
    NotModified,
    /// The whole directory, parsed, not ranked.
    Rows(DirectoryRows),
}

/// The directory's rows and what the B6 log line reports about them.
#[derive(Debug)]
pub struct DirectoryRows {
    /// Every row served, normalised, in the served order (not ranked).
    pub stations: Vec<Station>,
    /// The answer's `ETag`, kept for the next request's `If-None-Match`.
    pub etag: Option<String>,
    /// The stats count the answer was checked against.
    pub stats_stations: u32,
    /// The stats request and the directory request, start to last byte.
    pub fetch: Duration,
    /// The parser's own time, without its waits for bytes. The rows are parsed as they arrive, so
    /// it overlaps `fetch`: the two do not add up to the request's wall time.
    pub parse: Duration,
}

/// The click counter: one GET per play (M3b commit 5).
pub fn click_path(uuid: &str) -> String {
    format!("/json/url/{}", qenc(uuid))
}

/// What a click answered, for the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClickAck {
    /// The HTTP status.
    pub status: u16,
    /// The body's first 200 characters, on one line.
    pub body_excerpt: String,
}

/// The first 200 characters of a body, lossily, on one line.
fn excerpt(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let mut out: String = text.chars().take(200).collect();
    out = out.replace(['\n', '\r'], " ");
    out
}

/// The radio-browser client: one host at a time from the [`HostSource`], same-host retries
/// within the [`RETRY_BUDGET`], the truncation guard on every list.
pub struct Client {
    transport: Arc<dyn Transport>,
    hosts: Arc<dyn HostSource>,
    timing: Arc<dyn Timing>,
    current: Mutex<Vec<String>>,
    budget: Duration,
}

impl Client {
    /// A client over its transport, its hosts and its clock.
    pub fn new(
        transport: Arc<dyn Transport>,
        hosts: Arc<dyn HostSource>,
        timing: Arc<dyn Timing>,
    ) -> Client {
        Client {
            transport,
            hosts,
            timing,
            current: Mutex::new(Vec::new()),
            budget: RETRY_BUDGET,
        }
    }

    /// The retry budget as a parameter, for the test that drives it with a fake clock.
    #[must_use]
    pub fn with_budget(mut self, budget: Duration) -> Client {
        self.budget = budget;
        self
    }

    /// The production client: reqwest with the measured timeouts, the live discovery, real time.
    pub fn production(user_agent: &str) -> Client {
        Client::new(
            Arc::new(ReqwestTransport::new(user_agent)),
            Arc::new(LiveHosts),
            Arc::new(RealTiming),
        )
    }

    /// The countries list, normalised. An empty answer is refused (`EmptyCountries`).
    pub async fn countries(&self) -> Result<Vec<Country>, ClientError> {
        let body = self
            .fetch_with_retries(&countries_path(), TOTAL_SMALL, self.budget)
            .await?;
        let items = normalise::countries(&body)?;
        if items.is_empty() {
            return Err(ClientError::EmptyCountries);
        }
        Ok(items)
    }

    /// One country's whole `hidebroken` list, normalised, **not** ranked (the service ranks and
    /// caps, G1). `expected` is the country's published `station_count` for the guard.
    pub async fn stations(
        &self,
        cc: &str,
        expected: Option<u32>,
    ) -> Result<Vec<Station>, ClientError> {
        let hint = expected.map_or(0, |e| e as usize);
        let began = AtomicBool::new(false);
        let rows = self
            .fetch(
                &stations_path(cc),
                TOTAL_LIST,
                self.budget,
                None,
                |incoming| read_rows(incoming.body, hint, &began),
            )
            .await?
            .stations;
        check_complete(rows.len(), STATIONS_LIMIT, expected)?;
        Ok(rows)
    }

    /// radio-browser's click counter, **one request, never retried**: a click is a vote, and a
    /// retry after a counted-but-unanswered first attempt would be a second one. Its own
    /// timeout (`TOTAL_CLICK`); the current host, no re-resolve. The answer is returned for the
    /// log and nothing else (the body's first 200 chars — finding 10's bound).
    pub async fn click(&self, uuid: &str) -> Result<ClickAck, ClientError> {
        let host = self.host(false).await;
        let url = format!("https://{host}{}", click_path(uuid));
        match self.transport.get(Request::get(url), TOTAL_CLICK).await {
            Ok(r) if (200..300).contains(&r.status) => Ok(ClickAck {
                status: r.status,
                body_excerpt: excerpt(&r.body),
            }),
            Ok(r) => Err(ClientError::Http { status: r.status }),
            Err(reason) => Err(ClientError::Unanswered(reason)),
        }
    }

    /// The whole directory (M5a part 2, P3): `/json/stats`, then `/json/stations?limit=<L>`
    /// with `L = max(100 000, 2 × stats)`, under `TOTAL_DIRECTORY` and `DIRECTORY_BUDGET`, with
    /// `If-None-Match` when `etag` is given (a 304 is [`DirectoryFetch::NotModified`]). The rows
    /// are parsed as the body arrives ([`read_rows`]) and checked by [`check_complete`] against
    /// `L` and the stats count. Not ranked: the service ranks. A failure says how much of the
    /// directory had arrived ([`Received`]).
    pub async fn directory(
        &self,
        etag: Option<String>,
    ) -> Result<DirectoryFetch, DirectoryFailure> {
        let began = AtomicBool::new(false);
        self.directory_answer(etag, &began)
            .await
            .map_err(|error| DirectoryFailure {
                received: match error {
                    // Only the directory's own body sets `began`, so a stats answer that does not
                    // parse is `Nothing`: its cost is a hundred bytes.
                    _ if !began.load(Ordering::Relaxed) => Received::Nothing,
                    ClientError::Parse(_) | ClientError::Truncated { .. } => Received::Whole,
                    _ => Received::Part,
                },
                error,
            })
    }

    async fn directory_answer(
        &self,
        etag: Option<String>,
        began: &AtomicBool,
    ) -> Result<DirectoryFetch, ClientError> {
        let start = self.timing.now();
        let stats = self
            .fetch_with_retries(&stats_path(), TOTAL_SMALL, self.budget)
            .await?;
        let stats_stations = normalise::stats_stations(&stats)?;
        let limit = directory_limit(stats_stations);
        let hint = stats_stations as usize;
        let answer = self
            .fetch(
                &directory_path(limit),
                TOTAL_DIRECTORY,
                DIRECTORY_BUDGET,
                etag,
                |incoming| async move {
                    if incoming.status == 304 {
                        return Ok(None);
                    }
                    let rows = read_rows(incoming.body, hint, began).await?;
                    Ok(Some((rows, incoming.etag)))
                },
            )
            .await?;
        let Some((rows, etag)) = answer else {
            return Ok(DirectoryFetch::NotModified);
        };
        let ParsedRows {
            stations,
            parse,
            tail,
        } = rows;
        let fetch = self
            .timing
            .now()
            .saturating_duration_since(start)
            .saturating_sub(tail);
        check_complete(stations.len(), limit, Some(stats_stations))?;
        Ok(DirectoryFetch::Rows(DirectoryRows {
            stations,
            etag,
            stats_stations,
            fetch,
            parse,
        }))
    }

    /// The host to use; resolved on first use and again when `refresh` is set (before attempt
    /// 2). The guard never lives across the await, so the future stays `Send`.
    async fn host(&self, refresh: bool) -> String {
        let known = {
            let current = lock(&self.current);
            if refresh || current.is_empty() {
                None
            } else {
                Some(current[0].clone())
            }
        };
        if let Some(h) = known {
            return h;
        }
        let hosts = self.hosts.hosts().await;
        let hosts = if hosts.is_empty() {
            crate::discover::order(Vec::new())
        } else {
            hosts
        };
        let first = hosts[0].clone();
        *lock(&self.current) = hosts;
        first
    }

    /// G3 + F5: `ATTEMPTS` on the same host with `BACKOFF` between them, the host list
    /// re-resolved before attempt 2, each attempt's head awaited for its [`FIRST_BYTE`], the whole
    /// sequence stopped when the next attempt could not finish inside `budget`. A 4xx other than
    /// 429 is returned at once, not retried. Answers the whole body: for the small requests.
    pub async fn fetch_with_retries(
        &self,
        path_query: &str,
        total: Duration,
        budget: Duration,
    ) -> Result<Vec<u8>, ClientError> {
        self.fetch(path_query, total, budget, None, |incoming| async move {
            read_whole(incoming.body)
                .await
                .map_err(ReadError::Transport)
        })
        .await
    }

    /// The retry loop of [`Client::fetch_with_retries`], each good answer handed to `read`. A
    /// body that does not arrive whole ([`ReadError::Transport`]) fails its attempt like a
    /// refused connect; an answer `read` refuses is returned at once. With `if_none_match` set, a
    /// 304 is a good answer (the caller's copy is current); without it, a 304 is an error like
    /// any other 3xx that redirects did not resolve. Only a good answer's body is read.
    async fn fetch<T, F>(
        &self,
        path_query: &str,
        total: Duration,
        budget: Duration,
        if_none_match: Option<String>,
        read: impl Fn(Incoming) -> F + Send + Sync,
    ) -> Result<T, ClientError>
    where
        F: Future<Output = Result<T, ReadError>> + Send,
    {
        let conditional = if_none_match.is_some();
        let start = self.timing.now();
        let mut last = String::new();
        let mut attempts = 0;
        for attempt in 1..=ATTEMPTS {
            if attempt > 1 {
                let backoff = BACKOFF[(attempt - 2) as usize];
                let spent = self.timing.now().saturating_duration_since(start);
                if spent + backoff + total > budget {
                    log::warn!(
                        "stations fetch {path_query}: budget {budget:?} would be exceeded by attempt {attempt}; giving up after {spent:?}"
                    );
                    break;
                }
                self.timing.sleep(backoff).await;
            }
            let host = self.host(attempt == 2).await;
            let url = format!("https://{host}{path_query}");
            attempts = attempt;
            let first_byte = FIRST_BYTE[(attempt - 1) as usize];
            let req = Request {
                url,
                if_none_match: if_none_match.clone(),
                first_byte: Some(first_byte),
            };
            let failed = |why: &str| {
                log::warn!(
                    "stations fetch {path_query} attempt {attempt} (first byte within {first_byte:?}): {why}"
                );
            };
            match self.transport.open(req, total).await {
                Ok(r) if (200..300).contains(&r.status) || (conditional && r.status == 304) => {
                    match read(r).await {
                        Ok(answer) => return Ok(answer),
                        Err(ReadError::Answer(e)) => return Err(e),
                        Err(ReadError::Transport(e)) => {
                            last = e;
                            failed(&last);
                        }
                    }
                }
                Ok(r) if r.status == 429 || r.status >= 500 => {
                    last = format!("HTTP {}", r.status);
                    failed(&last);
                }
                Ok(r) => return Err(ClientError::Http { status: r.status }),
                Err(e) => {
                    last = e;
                    failed(&last);
                }
            }
        }
        Err(ClientError::Exhausted {
            last,
            attempts,
            elapsed: self.timing.now().saturating_duration_since(start),
        })
    }
}

/// reqwest with the measured bounds: connect 10 s, 15 s without a byte, `total` per request
/// (`RequestBuilder::timeout`, not on the client — a list needs 180 s, the countries 30 s, the
/// directory 600 s), no gzip (Martín, 2026-12-14: ONDAR.md, "M5a part 2").
pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    #[allow(
        clippy::expect_used,
        reason = "static configuration; cannot fail at runtime (rust.md's recorded site)"
    )]
    /// The app's transport: reqwest with `user_agent` (`Ondar/<version>`), the connect and read
    /// timeouts above, at most five redirects, and no idle connection kept: one the other end has
    /// forgotten takes a request and never answers it, and the request waits out its timeout. That
    /// was the suspected cause of B6's 15 s (2026-12-16) and is not shown to be it: new connections
    /// wait too, which [`FIRST_BYTE`] bounds. The cost is a connection and its TLS handshake a
    /// request, and they are few.
    pub fn new(user_agent: &str) -> ReqwestTransport {
        let client = reqwest::Client::builder()
            .user_agent(user_agent)
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .pool_max_idle_per_host(0)
            .redirect(reqwest::redirect::Policy::limited(5))
            .build()
            .expect("reqwest client with static configuration");
        ReqwestTransport { client }
    }
}

impl Transport for ReqwestTransport {
    fn open(&self, req: Request, total: Duration) -> BoxFuture<'_, Result<Incoming, String>> {
        Box::pin(async move {
            let mut builder = self.client.get(&req.url).timeout(total);
            if let Some(tag) = &req.if_none_match {
                builder = builder.header(reqwest::header::IF_NONE_MATCH, tag);
            }
            let sent = builder.send();
            let resp = match req.first_byte {
                Some(limit) => tokio::time::timeout(limit, sent)
                    .await
                    .map_err(|_| format!("timeout: no first byte within {limit:?}"))?,
                None => sent.await,
            }
            .map_err(why)?;
            let status = resp.status().as_u16();
            let etag = resp
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(ToString::to_string);
            Ok(Incoming {
                status,
                etag,
                body: Box::new(ReqwestBody(resp)),
            })
        })
    }
}

/// A request's failure for the log and the error: its kind, reqwest's text and every source under
/// it, without the URL (the retry's line has the path). reqwest's own text is the same for a
/// timeout, a refusal and a reset.
fn why(e: reqwest::Error) -> String {
    let kind = match () {
        () if e.is_connect() && e.is_timeout() => "connect timeout",
        () if e.is_timeout() => "timeout",
        () if e.is_connect() => "connect",
        () if e.is_body() || e.is_decode() => "body",
        () if e.is_redirect() => "redirect",
        () => "request",
    };
    let e = e.without_url();
    let mut text = format!("{kind}: {e}");
    let mut source = std::error::Error::source(&e);
    while let Some(s) = source {
        let _ = write!(text, ": {s}");
        source = s.source();
    }
    text
}

/// reqwest's body: its read timeout and the request's total cover every chunk.
struct ReqwestBody(reqwest::Response);

impl Body for ReqwestBody {
    fn chunk(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, String>> {
        Box::pin(async move {
            let chunk = self.0.chunk().await.map_err(why)?;
            Ok(chunk.map(|bytes| bytes.to_vec()))
        })
    }
}

/// The hosts discovered through the system resolver ([`crate::discover`]).
pub struct LiveHosts;

impl HostSource for LiveHosts {
    fn hosts(&self) -> BoxFuture<'_, Vec<String>> {
        Box::pin(crate::discover::discover())
    }
}

/// The real clock and tokio's sleep.
pub struct RealTiming;

impl Timing for RealTiming {
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn sleep(&self, d: Duration) -> BoxFuture<'_, ()> {
        Box::pin(tokio::time::sleep(d))
    }
}

#[cfg(test)]
pub(crate) mod fakes {
    //! Test doubles shared with the cache/service tests: a scripted transport that records
    //! every URL, a host source that counts resolutions, a clock the transport advances.

    use super::*;

    pub struct FakeTiming {
        pub now: Mutex<Instant>,
        pub slept: Mutex<Vec<Duration>>,
    }

    impl FakeTiming {
        pub fn new() -> Arc<FakeTiming> {
            Arc::new(FakeTiming {
                now: Mutex::new(Instant::now()),
                slept: Mutex::new(Vec::new()),
            })
        }
        pub fn advance(&self, d: Duration) {
            let mut now = self.now.lock().unwrap();
            *now += d;
        }
    }

    impl Timing for FakeTiming {
        fn now(&self) -> Instant {
            *self.now.lock().unwrap()
        }
        fn sleep(&self, d: Duration) -> BoxFuture<'_, ()> {
            self.slept.lock().unwrap().push(d);
            self.advance(d);
            Box::pin(async {})
        }
    }

    pub struct FakeHosts {
        pub calls: Mutex<u32>,
        pub list: Vec<String>,
    }

    impl FakeHosts {
        pub fn new(list: &[&str]) -> Arc<FakeHosts> {
            Arc::new(FakeHosts {
                calls: Mutex::new(0),
                list: list.iter().map(ToString::to_string).collect(),
            })
        }
    }

    impl HostSource for FakeHosts {
        fn hosts(&self) -> BoxFuture<'_, Vec<String>> {
            *self.calls.lock().unwrap() += 1;
            let list = self.list.clone();
            Box::pin(async move { list })
        }
    }

    /// Answers in order from `script`; the last entry repeats. Each call may advance the fake
    /// clock by `takes` to simulate a slow attempt.
    pub struct FakeTransport {
        pub script: Mutex<Vec<Result<Response, String>>>,
        pub urls: Mutex<Vec<String>>,
        /// Each call's `If-None-Match`, in call order.
        pub if_none_match: Mutex<Vec<Option<String>>>,
        pub totals: Mutex<Vec<Duration>>,
        /// Each call's limit on the first byte, in call order.
        pub first_byte: Mutex<Vec<Option<Duration>>>,
        pub timing: Option<Arc<FakeTiming>>,
        pub takes: Duration,
        /// When set, every call waits for one permit before answering — the service tests hold
        /// a fetch open with it (`release()` lets exactly one call through).
        pub gate: Option<Arc<tokio::sync::Semaphore>>,
    }

    impl FakeTransport {
        pub fn new(script: Vec<Result<Response, String>>) -> Arc<FakeTransport> {
            Arc::new(FakeTransport {
                script: Mutex::new(script),
                urls: Mutex::new(Vec::new()),
                if_none_match: Mutex::new(Vec::new()),
                totals: Mutex::new(Vec::new()),
                first_byte: Mutex::new(Vec::new()),
                timing: None,
                takes: Duration::ZERO,
                gate: None,
            })
        }
        pub fn slow(
            script: Vec<Result<Response, String>>,
            timing: Arc<FakeTiming>,
            takes: Duration,
        ) -> Arc<FakeTransport> {
            Arc::new(FakeTransport {
                script: Mutex::new(script),
                urls: Mutex::new(Vec::new()),
                if_none_match: Mutex::new(Vec::new()),
                totals: Mutex::new(Vec::new()),
                first_byte: Mutex::new(Vec::new()),
                timing: Some(timing),
                takes,
                gate: None,
            })
        }
        pub fn gated(script: Vec<Result<Response, String>>) -> Arc<FakeTransport> {
            Arc::new(FakeTransport {
                script: Mutex::new(script),
                urls: Mutex::new(Vec::new()),
                if_none_match: Mutex::new(Vec::new()),
                totals: Mutex::new(Vec::new()),
                first_byte: Mutex::new(Vec::new()),
                timing: None,
                takes: Duration::ZERO,
                gate: Some(Arc::new(tokio::sync::Semaphore::new(0))),
            })
        }
        pub fn release(&self) {
            self.gate.as_ref().expect("gated transport").add_permits(1);
        }
        pub fn calls(&self) -> usize {
            self.urls.lock().unwrap().len()
        }
    }

    impl Transport for FakeTransport {
        fn open(&self, req: Request, total: Duration) -> BoxFuture<'_, Result<Incoming, String>> {
            self.urls.lock().unwrap().push(req.url);
            self.if_none_match.lock().unwrap().push(req.if_none_match);
            self.totals.lock().unwrap().push(total);
            self.first_byte.lock().unwrap().push(req.first_byte);
            if let Some(t) = &self.timing {
                t.advance(self.takes);
            }
            let answer = {
                let mut script = self.script.lock().unwrap();
                if script.len() > 1 {
                    script.remove(0)
                } else {
                    script[0].clone()
                }
            };
            let gate = self.gate.clone();
            Box::pin(async move {
                if let Some(g) = gate {
                    g.acquire().await.expect("gate open").forget();
                }
                let Response { status, body, etag } = answer?;
                Ok(Incoming {
                    status,
                    etag,
                    body: Chunks::boxed(vec![Ok(body)], Arc::default()),
                })
            })
        }
    }

    /// A body's chunks in order; an `Err` breaks it off.
    pub type ChunkList = Vec<Result<Vec<u8>, String>>;

    /// A body given chunk by chunk, an `Err` breaking it off; counts the chunks taken from it.
    pub struct Chunks {
        pub left: std::vec::IntoIter<Result<Vec<u8>, String>>,
        pub taken: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Chunks {
        pub fn boxed(
            chunks: ChunkList,
            taken: Arc<std::sync::atomic::AtomicUsize>,
        ) -> Box<dyn Body> {
            Box::new(Chunks {
                left: chunks.into_iter(),
                taken,
            })
        }
    }

    impl Body for Chunks {
        fn chunk(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, String>> {
            let next = self.left.next().transpose();
            if matches!(next, Ok(Some(_))) {
                self.taken.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            Box::pin(async move { next })
        }
    }

    /// Answers 200 with each scripted body in turn, chunk by chunk, after `/json/stats`' count
    /// when one is given; records the chunks taken and the list requests made.
    pub struct ChunkedTransport {
        pub stats: Option<u32>,
        pub bodies: Mutex<std::collections::VecDeque<ChunkList>>,
        pub taken: Arc<std::sync::atomic::AtomicUsize>,
        pub lists: Mutex<u32>,
    }

    impl ChunkedTransport {
        pub fn new(stats: Option<u32>, bodies: Vec<ChunkList>) -> Arc<ChunkedTransport> {
            Arc::new(ChunkedTransport {
                stats,
                bodies: Mutex::new(bodies.into()),
                taken: Arc::default(),
                lists: Mutex::new(0),
            })
        }
    }

    impl Transport for ChunkedTransport {
        fn open(&self, req: Request, _: Duration) -> BoxFuture<'_, Result<Incoming, String>> {
            let body = if req.url.ends_with("/json/stats") {
                let n = self.stats.expect("a stats count");
                let json = format!(r#"{{"stations":{n}}}"#).into_bytes();
                Chunks::boxed(vec![Ok(json)], Arc::default())
            } else {
                *self.lists.lock().unwrap() += 1;
                let next = self.bodies.lock().unwrap().pop_front();
                Chunks::boxed(next.expect("a scripted body"), self.taken.clone())
            };
            Box::pin(async move {
                Ok(Incoming {
                    status: 200,
                    etag: None,
                    body,
                })
            })
        }
    }

    pub fn ok(body: &[u8]) -> Result<Response, String> {
        Ok(Response {
            status: 200,
            body: body.to_vec(),
            etag: None,
        })
    }

    /// A 200 carrying an `ETag`.
    pub fn ok_tagged(body: &[u8], etag: &str) -> Result<Response, String> {
        Ok(Response {
            status: 200,
            body: body.to_vec(),
            etag: Some(etag.to_string()),
        })
    }

    pub fn status(code: u16) -> Result<Response, String> {
        Ok(Response {
            status: code,
            body: Vec::new(),
            etag: None,
        })
    }

    /// A JSON array of `n` minimal station rows, all checked-OK and distinct.
    pub fn rows(n: usize) -> Vec<u8> {
        let mut s = String::from("[");
        for i in 0..n {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&format!(
                r#"{{"stationuuid":"u{i}","name":"Station {i}","url_resolved":"http://s{i}/","countrycode":"PT","codec":"MP3","bitrate":128,"hls":0,"lastcheckok":1,"votes":{},"clickcount":0,"clicktrend":0}}"#,
                n - i
            ));
        }
        s.push(']');
        s.into_bytes()
    }

    pub fn client(
        transport: Arc<dyn Transport>,
        hosts: Arc<FakeHosts>,
        timing: Arc<FakeTiming>,
    ) -> Client {
        Client::new(transport, hosts, timing)
    }

    pub fn block_on<F: Future>(f: F) -> F::Output {
        tokio::runtime::Runtime::new().expect("runtime").block_on(f)
    }
}

#[cfg(test)]
mod tests {
    use super::fakes::*;
    use super::*;

    const COUNTRIES: &[u8] = include_bytes!("../fixtures/countries.json");

    #[test]
    fn stations_request_always_carries_an_explicit_limit() {
        // Dropping `limit=` would reinstate the silent 1000 the census measured.
        let path = stations_path("pt");
        assert!(path.contains(&format!("limit={STATIONS_LIMIT}")), "{path}");
        assert!(path.contains("hidebroken=true"));
        assert!(
            path.starts_with("/json/stations/bycountrycodeexact/PT?"),
            "{path}"
        );
    }

    #[test]
    fn a_full_page_is_reported_as_truncated() {
        // Rule 1. Fails if the guard is `>` or absent.
        assert!(matches!(
            check_complete(1000, 1000, None),
            Err(ClientError::Truncated {
                reason: "full page",
                ..
            })
        ));
        assert!(check_complete(999, 1000, None).is_ok());
    }

    #[test]
    fn the_server_default_of_1000_is_reported_as_truncated() {
        // Rule 2, the failure Step 0 measured: the server ignored limit=100000 and sent 1000.
        // Fails against rule 1 alone (1000 < 100 000).
        assert!(matches!(
            check_complete(1000, STATIONS_LIMIT, Some(8190)),
            Err(ClientError::Truncated {
                reason: "server default 1000",
                ..
            })
        ));
        assert!(matches!(
            check_complete(1000, STATIONS_LIMIT, None),
            Err(ClientError::Truncated {
                reason: "server default 1000",
                ..
            })
        ));
    }

    #[test]
    fn a_real_1000_station_country_is_not_truncated() {
        // F6: below RULE2_MIN_EXPECTED, 1000 rows is a plausible whole list. Boundary pair.
        assert!(check_complete(1000, STATIONS_LIMIT, Some(1050)).is_ok());
        assert!(check_complete(1000, STATIONS_LIMIT, Some(1171)).is_ok());
        assert!(matches!(
            check_complete(1000, STATIONS_LIMIT, Some(1172)),
            Err(ClientError::Truncated {
                reason: "server default 1000",
                ..
            })
        ));
    }

    #[test]
    fn far_below_station_count_is_reported_as_truncated() {
        // Rule 3: 1 200 of 8 190 is truncation; 7 235 (US after hidebroken) is not. Fails if the
        // factor is at or above 0.89 or the rule is missing.
        assert!(matches!(
            check_complete(1200, STATIONS_LIMIT, Some(8190)),
            Err(ClientError::Truncated {
                reason: "far below station_count",
                ..
            })
        ));
        assert!(check_complete(7235, STATIONS_LIMIT, Some(8190)).is_ok());
    }

    #[test]
    fn rule_3_does_not_fire_below_its_floor() {
        // Finding 6: a small country whose count drifted is not a truncation. Fails on the
        // unfloored rule (`1 < 1.5` → Truncated) and if the floor is off by one (the 1 999 /
        // 2 000 pair, both far below their count).
        assert_eq!(RULE3_MIN_EXPECTED, 2000, "1000 / 0.5");
        assert!(check_complete(1, STATIONS_LIMIT, Some(3)).is_ok());
        assert!(check_complete(0, STATIONS_LIMIT, Some(1)).is_ok());
        assert!(check_complete(999, STATIONS_LIMIT, Some(1999)).is_ok());
        assert!(matches!(
            check_complete(999, STATIONS_LIMIT, Some(2000)),
            Err(ClientError::Truncated {
                reason: "far below station_count",
                ..
            })
        ));
    }

    /// Three same-host attempts with one re-resolve: a transport that always fails is
    /// `Exhausted { attempts: 3 }` — three requests to the one host, the hosts resolved at first
    /// use and once more before attempt 2, the sleeps exactly `BACKOFF`, the first byte awaited
    /// 3 s, then 8 s, then 15 s.
    #[test]
    fn three_attempts_same_host_then_exhausted() {
        let transport = FakeTransport::new(vec![Err("connect refused".into())]);
        let hosts = FakeHosts::new(&["de1.api.radio-browser.info"]);
        let timing = FakeTiming::new();
        let c = client(transport.clone(), hosts.clone(), timing.clone());
        let err =
            block_on(c.fetch_with_retries("/json/countries", TOTAL_SMALL, c.budget)).unwrap_err();
        assert!(
            matches!(err, ClientError::Exhausted { attempts: 3, .. }),
            "{err:?}"
        );
        let urls = transport.urls.lock().unwrap().clone();
        assert_eq!(urls.len(), 3, "a 4th attempt was made");
        assert!(
            urls.iter()
                .all(|u| u.starts_with("https://de1.api.radio-browser.info/")),
            "a second host was used: {urls:?}"
        );
        assert_eq!(
            *hosts.calls.lock().unwrap(),
            2,
            "resolved at first use and once more before attempt 2"
        );
        assert_eq!(*timing.slept.lock().unwrap(), BACKOFF.to_vec());
        assert_eq!(
            *transport.first_byte.lock().unwrap(),
            [3, 8, 15].map(|s| Some(Duration::from_secs(s))).to_vec()
        );
    }

    #[test]
    fn the_retry_sequence_stops_at_its_wall_clock_budget() {
        // F5: every attempt takes 400 ms of fake time; budget 1 s with total 100 ms → the third
        // attempt (spent 800 ms + backoff 2 s + 100 ms) cannot fit: 2 attempts, not 3. Fails if
        // the budget is not consulted or is applied per attempt.
        let timing = FakeTiming::new();
        let transport = FakeTransport::slow(
            vec![Err("timeout".into())],
            timing.clone(),
            Duration::from_millis(400),
        );
        let hosts = FakeHosts::new(&["de1.api.radio-browser.info"]);
        let c =
            client(transport.clone(), hosts, timing.clone()).with_budget(Duration::from_secs(4));
        let err =
            block_on(c.fetch_with_retries("/json/countries", Duration::from_millis(100), c.budget))
                .unwrap_err();
        // spent after attempt 1: 0.4 s; +1 s backoff +0.1 s = 1.5 s ≤ 4 s → attempt 2 runs (spent 1.8 s);
        // +2 s backoff +0.1 s = 3.9 s ≤ 4 s → attempt 3 runs. So budget 4 s allows all three…
        assert!(
            matches!(err, ClientError::Exhausted { attempts: 3, .. }),
            "{err:?}"
        );
        // …and budget 2 s stops after two.
        let timing = FakeTiming::new();
        let transport = FakeTransport::slow(
            vec![Err("timeout".into())],
            timing.clone(),
            Duration::from_millis(400),
        );
        let hosts = FakeHosts::new(&["de1.api.radio-browser.info"]);
        let c =
            client(transport.clone(), hosts, timing.clone()).with_budget(Duration::from_secs(2));
        let err =
            block_on(c.fetch_with_retries("/json/countries", Duration::from_millis(100), c.budget))
                .unwrap_err();
        assert!(
            matches!(err, ClientError::Exhausted { attempts: 2, .. }),
            "{err:?}"
        );
        assert_eq!(transport.calls(), 2);
    }

    /// A 404 is not retried (`Http { 404 }` after one request); a 503 and a 429 are, and the
    /// third answer's body is returned.
    #[test]
    fn four_xx_does_not_retry_but_five_xx_and_429_do() {
        let transport = FakeTransport::new(vec![status(404)]);
        let c = client(transport.clone(), FakeHosts::new(&["h"]), FakeTiming::new());
        assert_eq!(
            block_on(c.fetch_with_retries("/x", TOTAL_SMALL, c.budget)).unwrap_err(),
            ClientError::Http { status: 404 }
        );
        assert_eq!(transport.calls(), 1);

        let transport = FakeTransport::new(vec![status(503), status(429), ok(b"[]")]);
        let c = client(transport.clone(), FakeHosts::new(&["h"]), FakeTiming::new());
        assert_eq!(
            block_on(c.fetch_with_retries("/x", TOTAL_SMALL, c.budget)).unwrap(),
            b"[]"
        );
        assert_eq!(transport.calls(), 3);
    }

    /// List vs small totals: a station list is requested under `TOTAL_LIST`, the countries
    /// list under `TOTAL_SMALL`.
    #[test]
    fn list_requests_carry_the_long_total_and_small_ones_the_short() {
        let transport = FakeTransport::new(vec![ok(&rows(3))]);
        let c = client(transport.clone(), FakeHosts::new(&["h"]), FakeTiming::new());
        // `expected` None: three rows against a real station_count would trip rule 3, correctly.
        block_on(c.stations("PT", None)).unwrap();
        let transport2 = FakeTransport::new(vec![ok(COUNTRIES)]);
        let c2 = client(
            transport2.clone(),
            FakeHosts::new(&["h"]),
            FakeTiming::new(),
        );
        block_on(c2.countries()).unwrap();
        assert_eq!(*transport.totals.lock().unwrap(), vec![TOTAL_LIST]);
        assert_eq!(*transport2.totals.lock().unwrap(), vec![TOTAL_SMALL]);
    }

    #[test]
    fn stations_applies_the_guard_to_the_parsed_rows() {
        // 1000 rows for a big country through the whole client path → Truncated.
        let transport = FakeTransport::new(vec![ok(&rows(1000))]);
        let c = client(transport, FakeHosts::new(&["h"]), FakeTiming::new());
        let err = block_on(c.stations("US", Some(8190))).unwrap_err();
        assert!(
            matches!(err, ClientError::Truncated { got: 1000, .. }),
            "{err:?}"
        );
    }

    #[test]
    fn an_empty_countries_answer_is_refused() {
        // Finding 3: `200 []` used to parse to an empty Vec that the service stored as nothing
        // and announced as `landed`. Fails if the client hands the empty list back as `Ok`.
        let transport = FakeTransport::new(vec![ok(b"[]")]);
        let c = client(transport.clone(), FakeHosts::new(&["h"]), FakeTiming::new());
        let err = block_on(c.countries()).unwrap_err();
        assert_eq!(err, ClientError::EmptyCountries);
        assert_eq!(transport.calls(), 1, "not retried: the answer was a 200");
    }

    /// The countries fixture through the client: 240 countries from one GET of
    /// `/json/countries?hidebroken=true` on the resolved host.
    #[test]
    fn parses_the_countries_fixture_through_the_client() {
        let transport = FakeTransport::new(vec![ok(COUNTRIES)]);
        let c = client(transport.clone(), FakeHosts::new(&["h"]), FakeTiming::new());
        let cs = block_on(c.countries()).unwrap();
        assert_eq!(cs.len(), 240);
        assert_eq!(
            transport.urls.lock().unwrap()[0],
            "https://h/json/countries?hidebroken=true"
        );
    }

    /// A path's parts keep only RFC 3986's unreserved characters; the rest go as UTF-8 bytes, so
    /// nothing in a uuid or a code can add a segment or a parameter. Fails if a byte is left as is.
    #[test]
    fn path_parts_are_percent_encoded() {
        assert_eq!(
            qenc("Rádio & a/b?c-d_e.f~1"),
            "R%C3%A1dio%20%26%20a%2Fb%3Fc-d_e.f~1"
        );
    }

    fn stats(n: u32) -> Vec<u8> {
        format!(
            r#"{{"supported_version":1,"software_version":"0.8.5","status":"OK","stations":{n}}}"#
        )
        .into_bytes()
    }

    /// M5a part 2, P3: the directory is one `/json/stats`, then `/json/stations?limit=<L>` and
    /// no other parameter, on the resolved host, the first under `TOTAL_SMALL` and the second
    /// under `TOTAL_DIRECTORY`; `L = max(100 000, 2 × stats)`. The rows come back unranked with
    /// the answer's `ETag`. Fails if a parameter is added (`hidebroken`, `order`), the stats
    /// request is skipped, the total is the list's, or the limit ignores the stats count.
    #[test]
    fn the_directory_request_is_stats_then_the_limit_alone() {
        let transport = FakeTransport::new(vec![ok(&stats(3)), ok_tagged(&rows(3), "\"e1\"")]);
        let c = client(transport.clone(), FakeHosts::new(&["h"]), FakeTiming::new());
        let DirectoryFetch::Rows(got) = block_on(c.directory(None)).expect("rows") else {
            panic!("a 200 is rows")
        };
        assert_eq!(
            *transport.urls.lock().unwrap(),
            vec![
                "https://h/json/stats".to_string(),
                "https://h/json/stations?limit=100000".to_string()
            ]
        );
        assert_eq!(
            *transport.totals.lock().unwrap(),
            vec![TOTAL_SMALL, TOTAL_DIRECTORY]
        );
        assert_eq!(got.stations.len(), 3);
        assert_eq!(got.etag.as_deref(), Some("\"e1\""));
        assert_eq!(got.stats_stations, 3);
        assert_eq!(directory_limit(68_625), 137_250, "2 × the 2026-12-14 count");
        assert_eq!(directory_limit(49_999), 100_000);
        assert_eq!(directory_path(137_250), "/json/stations?limit=137250");
    }

    /// P3: with a stored `ETag` the directory request carries `If-None-Match` (the stats
    /// request does not), and a 304 is `NotModified`; without one, no header is sent. This is
    /// commit 1's named mutation: dropping the header from the request fails the first assert.
    #[test]
    fn if_none_match_is_sent_with_an_etag_and_a_304_is_not_modified() {
        let transport = FakeTransport::new(vec![ok(&stats(3)), status(304)]);
        let c = client(transport.clone(), FakeHosts::new(&["h"]), FakeTiming::new());
        let got = block_on(c.directory(Some("\"e1\"".to_string()))).expect("a 304 is success");
        assert_eq!(
            *transport.if_none_match.lock().unwrap(),
            vec![None, Some("\"e1\"".to_string())]
        );
        assert!(matches!(got, DirectoryFetch::NotModified), "{got:?}");
        assert_eq!(transport.calls(), 2, "a 304 is not retried");

        let transport = FakeTransport::new(vec![ok(&stats(3)), ok(&rows(3))]);
        let c = client(transport.clone(), FakeHosts::new(&["h"]), FakeTiming::new());
        block_on(c.directory(None)).expect("rows");
        assert_eq!(*transport.if_none_match.lock().unwrap(), vec![None, None]);
    }

    /// A 304 nobody asked for (no `If-None-Match`) is not success: an empty body must never
    /// read as a list. Fails if `Client::fetch` accepts 304 unconditionally.
    #[test]
    fn an_unconditional_304_is_an_error() {
        let transport = FakeTransport::new(vec![status(304)]);
        let c = client(transport, FakeHosts::new(&["h"]), FakeTiming::new());
        let err = block_on(c.stations("PT", None)).unwrap_err();
        assert_eq!(err, ClientError::Http { status: 304 });
    }

    /// P3: the truncation guard on the directory, against its own limit and the stats count:
    /// rows ≥ L is rule 1, rows < S/2 is rule 3 (here 999 rows against a stats count of 2 000,
    /// through the whole client path). Fails if the directory skips `check_complete` or checks
    /// against the per-country `STATIONS_LIMIT`.
    #[test]
    fn the_directory_is_checked_against_its_limit_and_the_stats_count() {
        let limit = directory_limit(68_625);
        assert!(matches!(
            check_complete(limit as usize, limit, Some(68_625)),
            Err(ClientError::Truncated {
                reason: "full page",
                ..
            })
        ));
        assert!(
            check_complete(68_678, limit, Some(68_625)).is_ok(),
            "Step 0's answer"
        );
        let transport = FakeTransport::new(vec![ok(&stats(2000)), ok(&rows(999))]);
        let c = client(transport, FakeHosts::new(&["h"]), FakeTiming::new());
        let err = block_on(c.directory(None)).unwrap_err().error;
        assert!(
            matches!(
                err,
                ClientError::Truncated {
                    got: 999,
                    expected: Some(2000),
                    reason: "far below station_count"
                }
            ),
            "{err:?}"
        );
    }

    fn in_chunks(body: &[u8], size: usize) -> ChunkList {
        body.chunks(size).map(|c| Ok(c.to_vec())).collect()
    }

    fn directory_rows(c: &Client) -> Result<Vec<Station>, ClientError> {
        match block_on(c.directory(None)).map_err(|f| f.error)? {
            DirectoryFetch::Rows(r) => Ok(r.stations),
            DirectoryFetch::NotModified => panic!("a 200 is rows"),
        }
    }

    /// B8: a list parsed as it arrives is the list the slice parse gives, whatever the chunks:
    /// every station fixture, in chunks of 7 bytes (MT: 1) and 4 096 and whole, as a country's list
    /// and as the directory. Fails if a chunk boundary (inside a string, an escape, a UTF-8
    /// character, a number) loses, repeats or reorders bytes.
    #[test]
    fn a_list_parsed_as_it_arrives_equals_the_slice_parse() {
        for (name, json, count) in normalise::tests::station_fixtures() {
            let want = normalise::stations(json).expect("parses");
            assert_eq!(want.len(), count, "{name}");
            let stats = u32::try_from(count).unwrap();
            // a byte at a time is a thread hand-over per byte: the smallest fixture only
            let least = if name == "MT" { 1 } else { 7 };
            for size in [least, 4096, json.len()] {
                let t = ChunkedTransport::new(
                    Some(stats),
                    vec![in_chunks(json, size), in_chunks(json, size)],
                );
                let c = client(t, FakeHosts::new(&["h"]), FakeTiming::new());
                assert_eq!(
                    block_on(c.stations("PT", None)).unwrap(),
                    want,
                    "{name} as a country, chunks of {size}"
                );
                assert_eq!(
                    directory_rows(&c).unwrap(),
                    want,
                    "{name} as the directory, chunks of {size}"
                );
            }
        }
    }

    /// B8's point, that the body is never held whole: of a 1 000-chunk body whose first chunk is
    /// not JSON, the parser refuses the first and the download ends, with at most the channel,
    /// the refused chunk and the one being sent taken. Fails if the body is collected before it
    /// is parsed (1 000 taken): commit A's named mutation. The answer is `Parse`, on one request.
    #[test]
    fn a_list_is_parsed_while_it_downloads() {
        let body = || -> ChunkList {
            let mut b = vec![Ok(b"<html>".to_vec())];
            b.extend((1..1000).map(|_| Ok(vec![b' '; 64])));
            b
        };
        for directory in [false, true] {
            let t = ChunkedTransport::new(Some(3), vec![body()]);
            let c = client(t.clone(), FakeHosts::new(&["h"]), FakeTiming::new());
            let got = if directory {
                directory_rows(&c)
            } else {
                block_on(c.stations("PT", None))
            };
            assert!(matches!(got, Err(ClientError::Parse(_))), "{got:?}");
            let taken = t.taken.load(std::sync::atomic::Ordering::SeqCst);
            assert!(
                taken <= BODY_CHUNKS + 2,
                "directory={directory}: {taken} chunks of 1 000 taken before the parse refused"
            );
            assert_eq!(*t.lists.lock().unwrap(), 1, "a bad answer is not retried");
        }
    }

    /// A body that breaks off is a failed attempt: retried, and only the whole answer's rows are
    /// returned. Broken off in three places: mid-row, between two rows, and after the closing
    /// `]`, where the parser has seen a complete list and the transport has not. Fails if the
    /// break reads as the body's end (`Parse`, or the third case's rows, after one request).
    #[test]
    fn a_body_that_breaks_off_is_retried_and_its_rows_dropped() {
        let first = rows(5);
        let second = rows(3);
        let comma = first.windows(3).position(|w| w == b"},{").unwrap() + 1;
        for (at, place) in [
            (first.len() / 2, "mid-row"),
            (comma, "between rows"),
            (first.len(), "after the array"),
        ] {
            for directory in [false, true] {
                let mut cut = in_chunks(&first[..at], 50);
                cut.push(Err("connection reset".into()));
                let t = ChunkedTransport::new(Some(3), vec![cut, in_chunks(&second, 50)]);
                let timing = FakeTiming::new();
                let c = client(t.clone(), FakeHosts::new(&["h"]), timing.clone());
                let got = if directory {
                    directory_rows(&c)
                } else {
                    block_on(c.stations("PT", None))
                };
                assert_eq!(
                    got.unwrap(),
                    normalise::stations(&second).unwrap(),
                    "{place}, directory={directory}"
                );
                assert_eq!(*t.lists.lock().unwrap(), 2, "{place}");
                assert_eq!(*timing.slept.lock().unwrap(), vec![BACKOFF[0]], "{place}");
            }
        }
    }

    /// A list that arrives whole and is not the endpoint's JSON is `Parse` on one request: an
    /// array cut short by a clean end, and one with bytes after it. Fails if either is retried,
    /// or if the reader stops at the closing `]`.
    #[test]
    fn a_whole_but_wrong_list_is_not_retried() {
        let good = rows(3);
        let short = good[..good.len() / 2].to_vec();
        let trailing = [good.as_slice(), b"[]"].concat();
        for body in [short, trailing] {
            let t = ChunkedTransport::new(None, vec![in_chunks(&body, 50)]);
            let c = client(t.clone(), FakeHosts::new(&["h"]), FakeTiming::new());
            let got = block_on(c.stations("PT", None));
            assert!(matches!(got, Err(ClientError::Parse(_))), "{got:?}");
            assert_eq!(*t.lists.lock().unwrap(), 1);
        }
    }

    /// One connection answered with `head` and `body`, then held open for `hold`.
    fn serve_once(head: &str, body: &[u8], hold: Duration) -> String {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let answer = [head.as_bytes(), body].concat();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            let mut byte = [0];
            while !seen.ends_with(b"\r\n\r\n") && s.read(&mut byte).unwrap() == 1 {
                seen.push(byte[0]);
            }
            s.write_all(&answer).unwrap();
            std::thread::sleep(hold);
        });
        url
    }

    /// The real transport's body, over a local socket: a whole body is read to its end; one
    /// closed short of its `Content-Length` is an error, not an end; and the request's total
    /// covers the chunks, so a server that stalls mid-body fails it (`READ_TIMEOUT`, 15 s, is far
    /// above this total). Fails if the body is read outside the request's timeout (the 30 s hold
    /// then outlasts the 5 s guard) or a short body reads as complete.
    #[test]
    fn the_real_body_reports_a_cut_and_a_stall() {
        let t = ReqwestTransport::new("Ondar/test");
        let head = "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n";
        let read = |url: String, total| {
            block_on(async {
                let opened = t.open(Request::get(url), total).await.expect("the head");
                tokio::time::timeout(Duration::from_secs(5), read_whole(opened.body)).await
            })
            .expect("no answer within the guard")
        };
        let whole = read(serve_once(head, b"0123456789", Duration::ZERO), TOTAL_SMALL);
        assert_eq!(whole.unwrap(), b"0123456789");
        let cut = read(serve_once(head, b"01234", Duration::ZERO), TOTAL_SMALL);
        assert!(cut.is_err(), "{cut:?}");
        let stalled = read(
            serve_once(head, b"01234", Duration::from_secs(30)),
            Duration::from_millis(300),
        );
        assert!(stalled.is_err(), "{stalled:?}");
    }

    /// A server that answers the first request of every connection, keep-alive, and then goes on
    /// reading that connection without ever answering or closing it: what a server or a router
    /// that has forgotten an idle connection looks like from here. Answers its URL and the count
    /// of connections it has accepted.
    fn serve_then_go_silent() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::Write;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/json/stats", listener.local_addr().unwrap());
        let accepted = Arc::new(AtomicUsize::new(0));
        let count = accepted.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut s = stream.unwrap();
                count.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    let mut head = Vec::new();
                    let mut byte = [0];
                    while !head.ends_with(b"\r\n\r\n") && s.read(&mut byte).unwrap_or(0) == 1 {
                        head.push(byte[0]);
                    }
                    s.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\n{}",
                    )
                    .unwrap();
                    while s.read(&mut byte).unwrap_or(0) == 1 {}
                });
            }
        });
        (url, accepted)
    }

    /// B6's miss (2026-12-16): a request sent on a kept connection the other end had forgotten
    /// waited the whole `READ_TIMEOUT`, 15 s, before its retry. Here the server goes silent on a
    /// connection once it has answered on it, and the second request still succeeds within 2 s,
    /// on a connection of its own. The 200 ms between the two lets a pooling client put the first
    /// connection back, as it would be in use. Fails if the transport keeps idle connections: the
    /// second request is then sent on the silent one and the guard ends it.
    #[test]
    fn a_request_never_waits_on_a_connection_gone_silent() {
        let (url, accepted) = serve_then_go_silent();
        let t = ReqwestTransport::new("Ondar/test");
        let ask = || async {
            let opened = t.open(Request::get(url.clone()), TOTAL_SMALL).await?;
            read_whole(opened.body).await
        };
        let second = block_on(async {
            assert_eq!(ask().await.expect("the first request"), b"{}");
            tokio::time::sleep(Duration::from_millis(200)).await;
            tokio::time::timeout(Duration::from_secs(2), ask()).await
        });
        assert_eq!(
            second.expect("no answer within 2 s: sent on the silent connection"),
            Ok(b"{}".to_vec())
        );
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// A server that reads each request and answers it with its connection's number (`1`, `2`, …),
    /// the first `slow` connections only after `silence`. Answers its address and the count of
    /// connections it has accepted.
    fn serve_numbered(
        slow: usize,
        silence: Duration,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::Write;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let accepted = Arc::new(AtomicUsize::new(0));
        let count = accepted.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut s = stream.unwrap();
                let n = count.fetch_add(1, Ordering::SeqCst) + 1;
                std::thread::spawn(move || {
                    let mut head = Vec::new();
                    let mut byte = [0];
                    while !head.ends_with(b"\r\n\r\n") && s.read(&mut byte).unwrap_or(0) == 1 {
                        head.push(byte[0]);
                    }
                    if n <= slow {
                        std::thread::sleep(silence);
                    }
                    // the client may have given this connection up: that is the test's point
                    let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n{n}");
                });
            }
        });
        (host, accepted)
    }

    /// The real transport, clock and backoff against `host`; the answer and the time it took.
    fn fetch_for_real(host: &str) -> (Result<Vec<u8>, ClientError>, Duration) {
        let c = Client::new(
            Arc::new(PlainHttp(ReqwestTransport::new("Ondar/test"), TOTAL_SMALL)),
            FakeHosts::new(&[host]),
            Arc::new(RealTiming),
        );
        let start = Instant::now();
        let got = block_on(c.fetch_with_retries("/b6/first-byte", TOTAL_SMALL, RETRY_BUDGET));
        (got, start.elapsed())
    }

    /// B6 (2026-12-16): a new connection that gets no first byte is given up after 3 s and asked
    /// again. The first connection is silent for 5 s and the second prompt: the answer is the
    /// second's, after 3 s and the 1 s backoff, sooner than the first would have given it. Fails
    /// if attempt 1 waits longer than the silence (the answer is then `1`, at 5 s).
    #[test]
    fn a_silent_first_connection_is_given_up_and_asked_again() {
        let silence = Duration::from_secs(5);
        let (host, accepted) = serve_numbered(1, silence);
        let (got, took) = fetch_for_real(&host);
        assert_eq!(got, Ok(b"2".to_vec()), "answered by connection 2");
        assert!(took < silence, "{took:?}");
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// The limit grows with the attempt, so a server that is slow every time is still answered: each
    /// connection is silent for 5 s, attempt 1 gives up at 3 s and attempt 2, with 8 s, gets its
    /// answer. Fails with one fixed 3 s limit (`Exhausted` after three connections): the named
    /// mutation; and with the old 15 s on attempt 1 (the answer is then `1`).
    #[test]
    fn a_server_slow_every_time_is_answered_on_the_second_attempt() {
        let (host, accepted) = serve_numbered(usize::MAX, Duration::from_secs(5));
        let (got, _) = fetch_for_real(&host);
        assert_eq!(got, Ok(b"2".to_vec()), "answered by connection 2");
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// The WARN lines of this process's tests; each test finds its own by a path it alone uses.
    struct Warnings(Mutex<Vec<String>>);
    static WARNINGS: Warnings = Warnings(Mutex::new(Vec::new()));

    impl log::Log for Warnings {
        fn enabled(&self, m: &log::Metadata) -> bool {
            m.level() == log::Level::Warn
        }
        fn log(&self, r: &log::Record) {
            if self.enabled(r.metadata()) {
                lock(&self.0).push(r.args().to_string());
            }
        }
        fn flush(&self) {}
    }

    /// The real transport with `https://` made `http://` and a total of its own.
    struct PlainHttp(ReqwestTransport, Duration);

    impl Transport for PlainHttp {
        fn open(&self, mut req: Request, _: Duration) -> BoxFuture<'_, Result<Incoming, String>> {
            req.url = req.url.replacen("https://", "http://", 1);
            self.0.open(req, self.1)
        }
    }

    /// A retry names the error it retries: one WARN an attempt, with the request's path, the
    /// attempt and its limit on the first byte, the kind and the innermost cause, against real failures of the real transport. B6's line said only
    /// "error sending request for url (…)", which a timeout, a refusal and a reset all read as.
    /// Fails if the error's kind or its sources are dropped (reqwest's own text has neither), if
    /// an attempt is not logged, or if its limit is missing or another attempt's.
    #[test]
    fn a_retry_logs_the_kind_and_the_cause_of_the_error_it_retries() {
        log::set_logger(&WARNINGS).expect("the crate's only test logger");
        log::set_max_level(log::LevelFilter::Warn);
        // Accepts in the kernel's queue, and nobody answers; nothing listens on port 1.
        let listening = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let silent = listening.local_addr().unwrap().to_string();
        let refused = "127.0.0.1:1".to_string();
        for (host, path, kind, cause) in [
            (&silent, "/b6/silent", "timeout: ", "operation timed out"),
            (&refused, "/b6/refused", "connect: ", "Connection refused"),
        ] {
            let transport = PlainHttp(
                ReqwestTransport::new("Ondar/test"),
                Duration::from_millis(200),
            );
            let c = Client::new(
                Arc::new(transport),
                FakeHosts::new(&[host]),
                FakeTiming::new(),
            );
            let err = block_on(c.fetch_with_retries(path, TOTAL_SMALL, RETRY_BUDGET)).unwrap_err();
            let lines: Vec<String> = lock(&WARNINGS.0)
                .iter()
                .filter(|l| l.contains(path))
                .cloned()
                .collect();
            assert_eq!(lines.len(), 3, "one line an attempt: {lines:?}");
            for (n, (line, limit)) in lines.iter().zip(["3s", "8s", "15s"]).enumerate() {
                let head = format!(
                    "stations fetch {path} attempt {} (first byte within {limit}): {kind}",
                    n + 1
                );
                assert!(line.starts_with(&head), "{line:?} against {head:?}");
                assert!(line.contains(cause), "{line:?} names no {cause:?}");
            }
            let ClientError::Exhausted { last, .. } = err else {
                panic!("{err:?}");
            };
            assert!(lines[2].ends_with(&last), "{last:?}");
        }
    }

    /// P4: the directory's retries run under `DIRECTORY_BUDGET`, not the lists' 200 s. Each
    /// attempt takes 300 s and fails with a 503: under 1 200 s a second attempt fits
    /// (300 + 1 + 600 ≤ 1 200) and a third does not (601 + 2 + 600 > 1 200), so two attempts;
    /// under `RETRY_BUDGET` there would be one. Fails if the directory passes `self.budget`.
    #[test]
    fn the_directory_retries_under_its_own_budget() {
        let timing = FakeTiming::new();
        let transport = FakeTransport::slow(
            vec![ok(&stats(3)), status(503)],
            timing.clone(),
            Duration::from_secs(300),
        );
        let c = client(transport.clone(), FakeHosts::new(&["h"]), timing);
        let err = block_on(c.directory(None)).unwrap_err().error;
        assert!(
            matches!(err, ClientError::Exhausted { attempts: 2, .. }),
            "{err:?}"
        );
        assert_eq!(transport.calls(), 3, "the stats request and two attempts");
    }

    /// M3b commit 5 (F6 test 7): a click is one request through `transport.get`, never
    /// `fetch_with_retries`. Fails if the retry loop is reused (three calls for the error
    /// script) or the path is wrong. `/code-review` finding 7: a failed click's error is its own
    /// shape and its message names the cause and nothing a click never had — fails if it reads
    /// "after 1 attempt(s) in 0.00s" again (the code before it). It carries no limit of its own on
    /// the first byte: with no retry behind it, 3 s would only lose votes.
    #[test]
    fn click_is_one_request_never_retried() {
        let transport = FakeTransport::new(vec![Err("connection reset".into())]);
        let c = Client::new(transport.clone(), FakeHosts::new(&["h"]), FakeTiming::new());
        let r = block_on(c.click("u1"));
        let message = r.expect_err("the transport error is returned").to_string();
        assert_eq!(
            message,
            "the click's one request got no answer: connection reset"
        );
        assert!(
            !message.contains("attempt") && !message.contains("0.00s"),
            "no attempt count, no elapsed: {message}"
        );
        assert_eq!(transport.calls(), 1, "one attempt");
        assert_eq!(transport.urls.lock().unwrap()[0], "https://h/json/url/u1");
        assert_eq!(transport.totals.lock().unwrap()[0], TOTAL_CLICK);
        assert_eq!(transport.first_byte.lock().unwrap()[0], None);

        let transport = FakeTransport::new(vec![ok(
            br#"{"ok":"true","message":"retrieved station url"}"#,
        )]);
        let c = Client::new(transport.clone(), FakeHosts::new(&["h"]), FakeTiming::new());
        let ack = block_on(c.click("u1")).expect("200");
        assert_eq!(ack.status, 200);
        assert!(ack.body_excerpt.contains("retrieved"));
        assert_eq!(transport.calls(), 1);
    }
}
