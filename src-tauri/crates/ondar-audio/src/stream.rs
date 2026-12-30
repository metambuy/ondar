//! Opening a radio stream over HTTP.
//!
//! `stream-download` gives us a `Read + Seek` handle backed by a bounded in-memory ring
//! (the writer blocks when it is full, so a live stream never grows memory), with prefetch
//! and its own transient-error retries. We add the ICY request header and read the ICY
//! response headers before handing the reader to the decoder.

use std::error::Error as _;
use std::io::{self, Read, Seek, SeekFrom};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use reqwest::Url;
use stream_download::http::{HttpStream, HttpStreamError};
use stream_download::source::DecodeError;
use stream_download::storage::bounded::BoundedStorageProvider;
use stream_download::storage::memory::MemoryStorageProvider;
use stream_download::{Settings, StreamDownload};
use tokio_util::sync::CancellationToken;

use crate::ring::RING_SECONDS;
use crate::types::ErrorCode;

type Download = StreamDownload<BoundedStorageProvider<MemoryStorageProvider>>;

/// The blocking end of a download: `stream-download`'s reader, whose drop also ends a download
/// parked on a full buffer.
///
/// **Why the drop reads** (2026-12-29, `stream-download` 0.24.4): with no room left the task waits
/// for a read (`source/mod.rs`, `write` → `wait_for_read`) and does not look at its cancellation
/// there. A reader dropped then, as a paused close or a Stop drops it, left the task, its buffer
/// and the HTTP connection alive until the server gave up. So the drop cancels and then reads on
/// until the task has seen it: each read frees room and wakes the task, and the reads end once it
/// has finished (an error, or the end). On a thread of its own, because the task may be inside a
/// reconnect, which the crate does not cancel either (bounded by the client's timeouts), and a
/// session's restart must not wait for that. Re-check at each `stream-download` release.
pub struct Reader(Option<Download>);

impl Reader {
    pub(crate) fn new(download: Download) -> Self {
        Self(Some(download))
    }

    /// The download task's token: cancelling it unblocks a read that waits on the network.
    pub fn cancellation_token(&self) -> CancellationToken {
        self.0
            .as_ref()
            .map(Download::cancellation_token)
            .unwrap_or_default()
    }

    pub fn cancel_download(&self) {
        self.cancellation_token().cancel();
    }

    /// `f` on the download, which is there until the drop takes it.
    fn with<T>(&mut self, f: impl FnOnce(&mut Download) -> io::Result<T>) -> io::Result<T> {
        self.0
            .as_mut()
            .map_or_else(|| Err(io::ErrorKind::NotConnected.into()), f)
    }
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.with(|d| d.read(buf))
    }
}

impl Seek for Reader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.with(|d| d.seek(pos))
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let Some(mut download) = self.0.take() else {
            return;
        };
        download.cancel_download();
        // A refused thread drops the download here: cancelled, and as before this fix otherwise.
        if let Err(e) = std::thread::Builder::new()
            .name("ondar-download-end".into())
            .spawn(move || {
                let mut scrap = [0; 8 * 1024];
                while download.read(&mut scrap).is_ok_and(|n| n > 0) {}
            })
        {
            log::warn!("download end thread refused ({e})");
        }
    }
}

/// The **floor** of the bytes buffered before the decoder is allowed to start: one decoder
/// read. Until M3b commit 6 this was the whole value (32 KB, 2.05 s at 128 kbit/s); now
/// [`prefetch_for`] raises it to the knee when the station record says the bitrate.
///
/// Bounded from both sides, and at 128 kbit/s the two bounds coincide:
///
/// - **Floor: one decoder read.** The decoder asks for 32768 B at a time (see
///   [`crate::icy::MAX_OBSERVED_READ`]). With less prefetch than that, it asks for a full read,
///   `stream-download` holds only part of it, and the decode thread blocks for the remainder at
///   1x while the ring drains. Measured at 16 KB, burst-less: the stream underruns 2.0 s into
///   playback **with no network fault at all**, and again on a cycle — an audible dropout after
///   every station start. This floor is a fixed byte count; it does not scale with bitrate.
/// - **Ceiling: the knee, `RING_SECONDS * byte_rate`.** Where the head start exactly fills the
///   ring. Above it the surplus cannot fit and becomes a standing offset behind the live edge:
///   measured ICY lag +0.194 s at 32 KB against +1.214 s at 48 KB.
///
/// At 128 kbit/s the floor is 32768 B and the knee is 32001 B, so 32 KB is at once the smallest
/// value that does not starve the decoder and the largest that costs no freshness.
///
/// Jitter tolerance is the third axis and it favours more prefetch: measured time from a stall
/// to the underrun is +0.41 s at 32 KB and +1.40 s at 48 KB. 32 KB is the deliberate trade —
/// the knee — not the maximum.
///
/// **The bounds scale differently, so a fixed value cannot be right everywhere:**
///
/// | bitrate | one decoder read | knee | with a fixed 32 KB |
/// |---|---|---|---|
/// | 64 kbit/s | 4.10 s | 16 KB | floor *exceeds* the knee; ~2.1 s of lag is structural |
/// | 128 kbit/s | 2.05 s | 31 KB | they coincide; optimal |
/// | 320 kbit/s | 0.82 s | 78 KB | safe, but only 0.82 s of buffer where the ring holds 2.0 s |
///
/// **Built at M3b commit 6:** radio-browser's station record carries `bitrate`, so
/// `prefetch_bytes = max(one_decoder_read, RING_SECONDS × bitrate / 8)` is computed before
/// `open` ([`prefetch_for`]), **capped at [`PREFETCH_CEILING_BYTES`]** since the review that
/// followed. The `max` matters — the knee alone would starve the decoder at 64 kbit/s; a
/// record with no bitrate (16.8 % of stations, kept and sorted last since M3a) gets the floor.
/// Note the first term is pinned to a dependency's internal behaviour and **must be
/// re-verified on any rodio or symphonia bump**.
///
/// Overridable via `ONDAR_PREFETCH_BYTES` (see [`prefetch_bytes`]) so stall testing can trade
/// startup latency against burst-size realism without a rebuild.
pub const PREFETCH_FLOOR_BYTES: u64 = 32 * 1024;
/// Size of the in-memory ring the HTTP body is written into (~16 s at 128 kbit/s; also the
/// maximum look-back Symphonia can use while probing, which needs only a few KB).
pub const BUFFER_BYTES: usize = 256 * 1024;
/// The **ceiling** of the prefetch: half of [`BUFFER_BYTES`]. The prefetch is met only once the
/// writer holds that many bytes, and the writer holds at most `BUFFER_BYTES`: a prefetch at or
/// over the buffer is met only when the buffer is full, so startup waits for the whole window
/// (~16 s on a stream that really delivers 128 kbit/s) and the decoder then starts against a
/// writer that cannot advance until the reader frees space. Half the buffer is the largest head
/// start that leaves the same amount again for the download to run ahead of the decoder while
/// it starts. The record's `bitrate` is user-entered and the census found it unreliable (16.8 %
/// report 0; nothing bounds the upper end — 1411 for FLAC, 1536, a `128000` typo), so an
/// inflated record must not be able to ask for more (`/code-review` finding 2, 2026-09-23). The
/// knee crosses the ceiling at 525 kbit/s.
pub const PREFETCH_CEILING_BYTES: u64 = BUFFER_BYTES as u64 / 2;
/// `reqwest`'s per-read timeout — also covers the wait for a first connect's response headers
/// (see `PendingRequest::poll` in `reqwest`), not just body reads. A backstop for a reconnect
/// that connects and then never delivers a byte. Overridable via `ONDAR_READ_TIMEOUT_SECS`.
const READ_TIMEOUT_SECS: u64 = 20;
/// `stream-download`'s own idle-reconnect timeout: no new data for this long triggers an
/// internal reconnect (see `Settings::retry_timeout`). Overridable via
/// `ONDAR_RETRY_TIMEOUT_SECS`.
const RETRY_TIMEOUT_SECS: u64 = 5;

fn env_duration_secs(var: &str, default_secs: u64) -> Duration {
    Duration::from_secs(
        std::env::var(var)
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(default_secs),
    )
}

/// `read_timeout` must stay strictly greater than `retry_timeout`: `stream-download`'s own
/// idle reconnect (`handle_reconnect`) only runs when its outer `timeout(retry_timeout, ..)`
/// elapses, which requires the read to hang rather than error. If `reqwest`'s `read_timeout`
/// fires first, the body stream yields a fast `Err` on every subsequent poll instead of
/// hanging (`reqwest`'s `ReadTimeoutBody` never resets its sleep on that path), so
/// `stream-download`'s `handle_bytes` logs and retries in a tight loop forever — a real spin,
/// not just a slow reconnect. See docs/DEVELOPMENT.md "Stall testing" (Run A) for the measured case.
/// Resolved and clamped once per process; both `read_timeout()` and `retry_timeout()` read
/// from the same memoized pair so they can never observe different env snapshots.
fn resolved_timeouts() -> (Duration, Duration) {
    static TIMEOUTS: OnceLock<(Duration, Duration)> = OnceLock::new();
    *TIMEOUTS.get_or_init(|| {
        let read = env_duration_secs("ONDAR_READ_TIMEOUT_SECS", READ_TIMEOUT_SECS);
        let retry = env_duration_secs("ONDAR_RETRY_TIMEOUT_SECS", RETRY_TIMEOUT_SECS);
        if read <= retry {
            let clamped = retry * 2;
            log::warn!(
                "read_timeout ({read:?}) <= retry_timeout ({retry:?}); this can never let \
                 stream-download's idle reconnect run and spins instead on a fast read error \
                 (see docs/DEVELOPMENT.md \"Stall testing\"). Clamping read_timeout to {clamped:?}."
            );
            (clamped, retry)
        } else {
            (read, retry)
        }
    })
}

fn read_timeout() -> Duration {
    resolved_timeouts().0
}

pub fn retry_timeout() -> Duration {
    resolved_timeouts().1
}

/// The prefetch for a station whose record says `bitrate_kbps` (or nothing): the knee,
/// `RING_SECONDS × bitrate / 8` — 1 kbit/s is 125 B/s — bounded below by the floor and above
/// by the ceiling. Pure, so the tests pin the numbers; `prefetch_bytes` adds the env override.
pub fn prefetch_for(bitrate_kbps: Option<u32>) -> u64 {
    let knee = bitrate_kbps.map_or(0, |kbps| u64::from(kbps) * 125 * RING_SECONDS as u64);
    // `clamp` panics on floor > ceiling; both are `const` (32 768 < 131 072), and the cap test
    // asserts the order, so it cannot fire.
    knee.clamp(PREFETCH_FLOOR_BYTES, PREFETCH_CEILING_BYTES)
}

/// [`prefetch_for`], unless `ONDAR_PREFETCH_BYTES` overrides it (stall testing).
pub fn prefetch_bytes(bitrate_kbps: Option<u32>) -> u64 {
    prefetch_override(std::env::var("ONDAR_PREFETCH_BYTES").ok(), bitrate_kbps)
}

fn prefetch_override(env: Option<String>, bitrate_kbps: Option<u32>) -> u64 {
    env.and_then(|s| s.parse::<u64>().ok())
        .unwrap_or_else(|| prefetch_for(bitrate_kbps))
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct StreamError {
    pub code: ErrorCode,
    pub message: String,
    /// The server answered, and would answer the same way again: a non-HTTP status line
    /// (`ICY 200 OK`) or one of 401/403/404/410. The engine fails the session at once on a
    /// terminal error **on its first open** instead of entering the backoff — decided
    /// 2026-09-22 (M3a acceptance, item 8: the classifier alone left an ICY server in the
    /// reconnect loop for five attempts, 31 s and six requests); on a reconnect nothing is
    /// terminal, since a mount that was playing a minute ago can be 404 while its source
    /// restarts (`/code-review` finding 4, same day). `false` for what a retry can fix: DNS,
    /// TCP, TLS, timeouts, a 5xx, and the 4xx that change with time — 408, 429.
    pub terminal: bool,
    /// The server's `Retry-After`, delta-seconds form only (the HTTP-date form is not worth
    /// parsing for a radio stream). The backoff waits at least this long, capped in the engine.
    pub retry_after: Option<Duration>,
}

/// A `Content-Type`'s essence: the type and subtype without parameters, borrowed as served —
/// `Audio/AAC; charset=x` → `Audio/AAC` (review fixes F4, finding 9: one parser for the HLS
/// dispatch and the ADTS front end's filter). The case is the caller's to fold:
/// `eq_ignore_ascii_case`, or [`starts_with_ignore_ascii_case`] (review 2, finding 7: no
/// `String` per call).
pub(crate) fn mime_essence(content_type: &str) -> &str {
    content_type.split(';').next().unwrap_or("").trim()
}

/// Whether `s` starts with the ASCII `prefix`, case-insensitively. A prefix cut inside a
/// multi-byte character (`s.get` answers `None`) is no match, never a panic — an ASCII prefix
/// cannot match non-ASCII bytes anyway.
pub(crate) fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

/// Which open produced a stream (defect B C4, review P3): the reader over the HTTP body as
/// served (Icecast, Shoutcast v2, plain HTTP), or the HLS source, whose segments
/// `hls::segment` has already normalised. The engine applies the ADTS front end to the first
/// only. Carried because the content type cannot tell them apart: an HLS session reports its
/// first segment's type, `audio/aac` when the segment sends none (`hls::open`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    Http,
    Hls,
}

pub struct OpenedStream {
    pub reader: Reader,
    pub kind: SourceKind,
    pub metaint: Option<usize>,
    pub content_type: Option<String>,
    pub bitrate_kbps: Option<u32>,
    pub station_name: Option<String>,
}

/// The bounded in-memory storage every reader is built on — the Icecast open's and the HLS
/// open's (review 2026-09-25, finding 6: two copies of this construction, and two `.expect`
/// sites `.claude/rules/rust.md` records). The `expect` is the documented site: `BUFFER_BYTES` is a
/// non-zero `const`, so it cannot fire.
pub(crate) fn bounded_storage() -> BoundedStorageProvider<MemoryStorageProvider> {
    // Evaluated at compile time: a zero `BUFFER_BYTES` fails the build, never the app.
    #[allow(
        clippy::expect_used,
        reason = "const-evaluated; a zero constant is a compile error"
    )]
    const BUFFER: NonZeroUsize = NonZeroUsize::new(BUFFER_BYTES).expect("non-zero buffer");
    BoundedStorageProvider::new(MemoryStorageProvider, BUFFER)
}

/// Build the one HTTP client the engine uses for its lifetime.
#[allow(
    clippy::expect_used,
    reason = "static configuration; cannot fail at runtime (rust.md's recorded site)"
)]
pub fn build_client(user_agent: &str) -> reqwest::Client {
    client_builder(user_agent)
        .build()
        .expect("reqwest client with static configuration")
}

/// TCP connect bound. **Measured 2026-09-21 (M3a, G4b): this bound covers DNS resolution
/// too** — with a resolver that never answers, `open` returns `Network` when it elapses
/// (10.01 s at this value; `dns_resolution_is_inside_connect_timeout` pins it at 200 ms).
/// The M3 Step 0 report had derived the opposite from a census-client hang; the derivation
/// was wrong for reqwest 0.13's client, see ONDAR.md "Reconnect ownership and stream
/// timeouts".
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The engine client's configuration, before `build()`, so a test can add a DNS resolver
/// (`ClientBuilder::dns_resolver`) and still exercise the production settings.
pub(crate) fn client_builder(user_agent: &str) -> reqwest::ClientBuilder {
    client_builder_with_connect_timeout(user_agent, CONNECT_TIMEOUT)
}

/// Same, with the connect bound as a parameter: the test that pins "DNS is inside the
/// bound" uses 200 ms rather than waiting out the production 10 s.
pub(crate) fn client_builder_with_connect_timeout(
    user_agent: &str,
    connect_timeout: Duration,
) -> reqwest::ClientBuilder {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "Icy-MetaData",
        reqwest::header::HeaderValue::from_static("1"),
    );
    reqwest::Client::builder()
        .user_agent(user_agent)
        .default_headers(headers)
        .connect_timeout(connect_timeout)
        // Without this, a dead connection that never sends a byte and never resets (common
        // when the network drops mid-stream) leaves the decode thread's read blocked
        // forever, so starvation is detected but the session never reconnects. Also covers
        // the wait for a first connect's response headers, not just body reads.
        .read_timeout(read_timeout())
}

/// Parse a station URL; only `http` and `https` are playable. Anything else (`mms://`,
/// `rtsp://` — legacy Windows Media rows exist in radio-browser, and `normalise` keeps any
/// non-empty string) is `InvalidUrl` here, before a request: reqwest rejects the scheme as a
/// builder error that the classifier could only read as `Network`, and the session then ran
/// the whole 31 s backoff for an answer that could not change (`/code-review` finding 5,
/// 2026-09-22).
pub fn parse_url(url: &str) -> Result<Url, StreamError> {
    let invalid = |message: String| StreamError {
        code: ErrorCode::InvalidUrl,
        message,
        terminal: true,
        retry_after: None,
    };
    let parsed = Url::parse(url).map_err(|e| invalid(format!("invalid stream URL: {e}")))?;
    match parsed.scheme() {
        "http" | "https" => Ok(parsed),
        other => Err(invalid(format!(
            "unsupported URL scheme {other:?} (http or https only)"
        ))),
    }
}

/// Connect and return a reader whose first read waits for `prefetch_bytes` (the caller
/// computed them from the station's bitrate, [`prefetch_bytes`]). `open` itself does **not**
/// wait for them: stream-download 0.24.4's `from_stream` spawns the download and returns
/// (`lib.rs:343`), and the downloaded range is published only once the prefetch completes
/// (`source/mod.rs:323`), so the wait is inside the decoder's build — which is why the build
/// bound counts from the first byte (defect B review fixes F1, finding 2). `reconnect_count` is
/// advanced every time `stream-download` reconnects internally (idle `retry_timeout`, not one
/// of our own external retries) — see `Settings::on_reconnect` below and `SessionCtx` in
/// `engine.rs`, which is what actually surfaces it as an event. `arrivals` is this open's
/// network-arrival clock (review 2, G1), stamped by `Settings::on_progress` from the download
/// task on every chunk written — on the HLS path too.
pub(crate) async fn open(
    client: &reqwest::Client,
    url: Url,
    reconnect_count: Arc<AtomicU64>,
    arrivals: Arc<crate::build::Arrivals>,
    prefetch_bytes: u64,
) -> Result<OpenedStream, StreamError> {
    let stream = match HttpStream::new(client.clone(), url.clone()).await {
        Ok(s) => s,
        Err(e) => return Err(classify_open_error(e).await),
    };

    let metaint = stream
        .header("icy-metaint")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&m| m > 0);
    let bitrate_kbps = stream
        .header("icy-br")
        .and_then(|v| v.trim().parse::<u32>().ok());
    let station_name = stream.header("icy-name").map(|s| s.trim().to_string());
    let content_type = stream
        .content_type()
        .as_ref()
        .map(|ct| format!("{}/{}", ct.r#type, ct.subtype));

    // HLS (M3c): decided by the response, never by the station record's `hls` flag. The
    // playlist just fetched is dropped and `hls::open` fetches it again itself — `HttpStream`
    // keeps the URL it was *given*, not the final one after redirects, and the playlist's
    // relative URIs must join against the final one. So every HLS open is two requests for the
    // first playlist (plan review R1); the tests pin the count.
    if content_type
        .as_deref()
        .is_some_and(crate::hls::is_hls_content_type)
    {
        drop(stream);
        return crate::hls::open(client, url, reconnect_count, arrivals, prefetch_bytes).await;
    }

    let storage = bounded_storage();
    let settings = Settings::default()
        .prefetch_bytes(prefetch_bytes)
        .retry_timeout(retry_timeout())
        .on_reconnect(
            move |_stream: &HttpStream<reqwest::Client>, _token: &CancellationToken| {
                let n = reconnect_count.fetch_add(1, Ordering::Relaxed) + 1;
                log::debug!("stream-download internal reconnect (session count now {n})");
            },
        )
        .on_progress(crate::build::on_progress(arrivals));

    let reader = match StreamDownload::from_stream(stream, storage, settings).await {
        Ok(r) => r,
        Err(e) => {
            let message = e.decode_error().await;
            return Err(classify_http_error(message));
        }
    };

    Ok(OpenedStream {
        reader: Reader::new(reader),
        kind: SourceKind::Http,
        metaint,
        content_type,
        bitrate_kbps,
        station_name,
    })
}

/// Classify a failed open. The `reqwest::Error` is inspected **as a type**, not through its
/// `Display`: reqwest renders a rejected status line as "error sending request for url (…)"
/// and keeps the cause — hyper's parse error — in the `source()` chain, so classifying the
/// top-level string (what this did until M3a) reported a Shoutcast v1 `ICY 200 OK` server as
/// `Network` and sent the session into the reconnect loop (measured 2026-09-21, M3 Step 0
/// P5, against a synthetic ICY server). The rule, in order:
///
/// - `ResponseFailure` (a status the server did send, 4xx/5xx after `into_result`) → `Http`,
///   **terminal for 401, 403, 404 and 410** (the resource is not there for us; asking again
///   changes nothing), retriable for every other status — 5xx (an overloaded relay may
///   recover) and the 4xx that describe a moment, 408 and 429, whose `Retry-After` is carried;
/// - a `hyper::Error` anywhere in the chain with `is_parse()` (the legacy `ICY` status line,
///   or any other non-HTTP answer) → `Http`, **terminal** (the server will not become HTTP/1.1
///   on the next attempt);
/// - a root message with the non-HTTP wording (`NON_HTTP_WORDING`: the fallback if a reqwest
///   bump changes the chain's shape so the hyper error is no longer reachable) → `Http`,
///   terminal;
/// - everything else (DNS, TCP, TLS, timeouts) → `Network`, retriable.
///
/// The message carried to the UI is the whole chain, root last, so a log line shows the
/// cause and not just "error sending request"; for a status the server sent with a declared
/// length of at most `ERROR_BODY_MAX`, the first `BODY_EXCERPT` chars of its body follow — `<h2>Mount point not found</h2>` is what tells a
/// mislabelled mount from a dead host (`/code-review` finding 10, 2026-09-22: `3ab7ec2` had
/// dropped it for `e.to_string()`).
async fn classify_open_error(err: HttpStreamError<reqwest::Client>) -> StreamError {
    match err {
        // `into_result` already ran `error_for_status`: the server answered, with a status we
        // cannot play. `FetchError` wraps the reqwest error and the response.
        HttpStreamError::ResponseFailure(e) => {
            // The response is kept on the error: the status and headers are read from it
            // before `decode_error` consumes it for the body.
            let response = e.response();
            let terminal = status_is_terminal(response.status());
            let retry_after = retry_after(response.headers());
            let head = e.to_string();
            // `decode_error` is `response.text()`: the whole body, unbounded. It is read only
            // when the server declared a length within `ERROR_BODY_MAX` — hyper stops at a
            // declared length, so that is a bound; a chunked or larger body is not read
            // (review 2, 2026-09-25, the bound sweep: on `fe120a2` an endless chunked 404 kept
            // `open` reading — 14 GB sent in the test's 5 s).
            let declared = response.content_length();
            let message = if declared.is_some_and(|n| n <= ERROR_BODY_MAX) {
                // "{source}: {body}" (or "{source}. Error decoding …"), while `head` is
                // "Failed to fetch: {source}": the prefix to strip is the source's text, not
                // `head` (defect B Step 0, S5: stripping `head` never matched, so the message
                // said its head twice).
                let source = e.source().to_string();
                let full = e.decode_error().await;
                let tail = full.strip_prefix(&source).unwrap_or(full.as_str());
                format!("{head}{}", excerpt(tail, BODY_EXCERPT))
            } else {
                head
            };
            StreamError {
                code: ErrorCode::Http,
                terminal,
                retry_after,
                message,
            }
        }
        HttpStreamError::FetchFailure(e) => {
            let parse = chain_has_parse_error(&e) || root_looks_like_parse(&e);
            let (code, terminal) = if parse {
                (ErrorCode::Http, true)
            } else if e.is_status() {
                (ErrorCode::Http, is_client_error(&e))
            } else {
                (ErrorCode::Network, false)
            };
            StreamError {
                code,
                message: chain_message(&e),
                terminal,
                retry_after: None,
            }
        }
    }
}

/// How much of an error response's body the message keeps.
const BODY_EXCERPT: usize = 200;
/// An error response's body is read for its excerpt only when its declared `Content-Length`
/// is at most this. Error pages are a few KB; an Icecast 404 is under 1 KB.
const ERROR_BODY_MAX: u64 = 64 * 1024;

/// The first `max` chars of `s`, whitespace collapsed, with an ellipsis if cut.
fn excerpt(s: &str, max: usize) -> String {
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = collapsed.chars().take(max).collect();
    if collapsed.chars().count() > max {
        out.push('…');
    }
    out
}

/// The statuses that mean "not for you, not now, not later": no stream at this URL for us.
/// Everything else — 5xx, 408, 429, the rest of 4xx — may read differently on the next
/// attempt, so it keeps the backoff.
pub(crate) fn status_is_terminal(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 401 | 403 | 404 | 410)
}

/// The same rule read off a `reqwest::Error` that carries a status.
fn is_client_error(e: &reqwest::Error) -> bool {
    e.status().is_some_and(status_is_terminal)
}

/// `Retry-After` in its delta-seconds form; `None` for an absent, HTTP-date or unparsable value.
pub(crate) fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

fn chain_has_parse_error(e: &reqwest::Error) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = cur {
        if let Some(h) = err.downcast_ref::<hyper::Error>()
            && h.is_parse()
        {
            return true;
        }
        cur = err.source();
    }
    false
}

/// What hyper says about an answer that is not HTTP (`invalid HTTP version parsed` for an
/// `ICY 200 OK` line), lower-cased. The one table both classifier stages read, so the same
/// wording cannot be terminal in one and retriable in the other. `"status"` is **not** here:
/// a transport error whose root mentions a status (a TLS certificate status, a future reqwest
/// that folds a 503 into the fetch error) is not a non-HTTP answer, and the review (finding
/// 8, 2026-09-22) found the old stage-1 table matching it and making the 5xx branch below
/// unreachable.
const NON_HTTP_WORDING: [&str; 3] = ["invalid http", "http version", "parse"];

fn non_http_wording(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    NON_HTTP_WORDING.iter().any(|w| lower.contains(w))
}

fn root_looks_like_parse(e: &reqwest::Error) -> bool {
    let mut root: &(dyn std::error::Error + 'static) = e;
    while let Some(next) = root.source() {
        root = next;
    }
    non_http_wording(&root.to_string())
}

/// "top: cause: root" — every link of the `source()` chain, so the UI and the log see the
/// reason and not reqwest's outer wrapper alone.
pub(crate) fn chain_message(e: &reqwest::Error) -> String {
    let mut parts = vec![e.to_string()];
    let mut cur = e.source();
    while let Some(err) = cur {
        parts.push(err.to_string());
        cur = err.source();
    }
    parts.join(": ")
}

/// Best-effort mapping from an error *string* to a user-facing code — the second open
/// stage (`StreamDownload::from_stream`) only exposes its error as text through
/// `decode_error()`. Kept for that path; the first stage classifies the typed error above.
fn classify_http_error(message: String) -> StreamError {
    let parse = non_http_wording(&message);
    let code = if parse || message.to_ascii_lowercase().contains("status") {
        ErrorCode::Http
    } else {
        ErrorCode::Network
    };
    // Only a non-HTTP answer is known to be terminal from text alone; a bare "status" could
    // be a 5xx.
    StreamError {
        code,
        message,
        terminal: parse,
        retry_after: None,
    }
}

#[cfg(test)]
mod tests {
    //! The classifier is pinned against real sockets, not strings: a listener on 127.0.0.1
    //! answers what a Shoutcast v1 server, an HTTP server and a dead port answer, and the
    //! assertion is on the `code` the UI branches on. `icy_status_line_is_http_not_network`
    //! fails if the classifier goes back to reading the top-level `Display` (which says
    //! "error sending request" and classifies as `Network`) — the defect M3 Step 0 measured.

    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;
    use std::time::Duration;

    use super::*;

    /// Review 2, finding 7: the essence is borrowed as served, without parameters, and the case
    /// is folded by the prefix check — `Audio/AAC; charset=x` matches `audio/aac`. A prefix whose
    /// length falls inside a multi-byte character (`audio/aaé` is 10 bytes; `audio/aac` is 9,
    /// the byte inside `é`) is no match and no panic. Fails on a prefix check that slices with
    /// `[..n]` (a char-boundary panic), on a `starts_with` without the fold, or on an essence
    /// that keeps its parameters.
    #[test]
    fn mime_essence_is_borrowed_and_the_prefix_check_folds_case() {
        assert_eq!(mime_essence("Audio/AAC; charset=x"), "Audio/AAC");
        assert_eq!(mime_essence(" audio/aacp ;a=b;c=d"), "audio/aacp");
        assert_eq!(mime_essence(""), "");
        assert_eq!(mime_essence(";"), "");
        for (essence, prefix, expected) in [
            ("Audio/AAC", "audio/aac", true),
            ("AUDIO/X-AAC", "audio/x-aac", true),
            ("audio/aacp", "audio/aac", true),
            ("audio/aa", "audio/aac", false),
            ("audio/x-aiff", "audio/x-aac", false),
            ("audio/aa\u{e9}", "audio/aac", false),
            ("\u{e9}", "a", false),
            ("", "audio/aac", false),
            ("anything", "", true),
        ] {
            assert_eq!(
                starts_with_ignore_ascii_case(essence, prefix),
                expected,
                "{essence:?} vs {prefix:?}"
            );
        }
    }

    /// One-shot server: accept once, read the request head, write `response`, hold the
    /// socket briefly so the client sees a complete answer, close.
    fn serve_once(response: &'static [u8]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf);
            let _ = sock.write_all(response);
            let _ = sock.flush();
            std::thread::sleep(Duration::from_millis(200));
        });
        format!("http://{addr}/stream")
    }

    /// The error `open` returns against a server that cannot be played.
    fn open_err(url: &str) -> StreamError {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let client = build_client("Ondar/test");
        let url = parse_url(url).expect("url");
        match rt.block_on(open(
            &client,
            url,
            Arc::new(AtomicU64::new(0)),
            Arc::new(crate::build::Arrivals::new()),
            PREFETCH_FLOOR_BYTES,
        )) {
            Ok(_) => panic!("open succeeded against a server that cannot be played"),
            Err(e) => e,
        }
    }

    /// `(code, terminal)` — the two things the engine branches on.
    fn open_code(url: &str) -> (ErrorCode, bool) {
        let e = open_err(url);
        (e.code, e.terminal)
    }

    /// A resolver that never answers — a stalled DNS server with no system change.
    struct HangingResolver;
    impl reqwest::dns::Resolve for HangingResolver {
        fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
            Box::pin(std::future::pending())
        }
    }

    /// G4(b), measured rather than assumed: reqwest's `connect_timeout` bounds the DNS
    /// resolution as well as the TCP connect. With a resolver that never answers and a 200 ms
    /// bound, `open` returns `Network` promptly. **Fails if** DNS sits outside the bound (the
    /// call would hang and the outer 5 s guard would elapse) or if a stalled connect were
    /// classified as anything but `Network`. Measured first against the production 10 s:
    /// `open` returned at 10.01 s.
    #[test]
    fn dns_resolution_is_inside_connect_timeout() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let client = client_builder_with_connect_timeout("Ondar/test", Duration::from_millis(200))
            .dns_resolver(std::sync::Arc::new(HangingResolver))
            .build()
            .expect("client");
        let url = parse_url("http://stalled.example.com/stream").expect("url");
        let started = std::time::Instant::now();
        let outcome = rt.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(5),
                open(
                    &client,
                    url,
                    Arc::new(AtomicU64::new(0)),
                    Arc::new(crate::build::Arrivals::new()),
                    PREFETCH_FLOOR_BYTES,
                ),
            )
            .await
        });
        let elapsed = started.elapsed();
        let result = outcome
            .expect("open must return within the 5 s guard: DNS is not inside connect_timeout");
        let err = result
            .err()
            .expect("a stalled resolver cannot yield a stream");
        assert_eq!(err.code, ErrorCode::Network, "{}", err.message);
        assert!(
            elapsed < Duration::from_secs(2),
            "open took {elapsed:?} against a 200 ms connect bound"
        );
    }

    /// An `ICY 200 OK` answer is `Http` and terminal; mutation-checked against the old rule
    /// (the top-level `Display` read alone, which says "error sending request" and classifies
    /// as `Network`).
    #[test]
    fn icy_status_line_is_http_not_network() {
        let url = serve_once(
            b"ICY 200 OK\r\nicy-name: synthetic shoutcast v1\r\nicy-br: 128\r\ncontent-type: audio/mpeg\r\n\r\n\
              0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        );
        assert_eq!(
            open_code(&url),
            (ErrorCode::Http, true),
            "ICY: Http and terminal"
        );
    }

    /// A 500 is `Http` and retriable.
    #[test]
    fn a_5xx_status_is_http() {
        let url = serve_once(
            b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        );
        assert_eq!(
            open_code(&url),
            (ErrorCode::Http, false),
            "5xx: Http, retriable"
        );
    }

    /// A 404 is `Http` and terminal.
    #[test]
    fn a_4xx_status_is_http_and_terminal() {
        let url =
            serve_once(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        assert_eq!(
            open_code(&url),
            (ErrorCode::Http, true),
            "4xx: Http, terminal"
        );
    }

    /// Finding 4: a 429 describes a moment, not the URL. Fails on the "every 4xx is terminal"
    /// rule, and if `Retry-After` is not read off the response.
    #[test]
    fn a_429_is_http_retriable_and_carries_its_retry_after() {
        let url = serve_once(
            b"HTTP/1.1 429 Too Many Requests\r\nretry-after: 7\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        );
        let e = open_err(&url);
        assert_eq!(
            (e.code, e.terminal),
            (ErrorCode::Http, false),
            "{}",
            e.message
        );
        assert_eq!(e.retry_after, Some(Duration::from_secs(7)));
    }

    /// A 403 is `Http` and terminal.
    #[test]
    fn a_403_is_http_and_terminal() {
        let url =
            serve_once(b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        assert_eq!(
            open_code(&url),
            (ErrorCode::Http, true),
            "403: Http, terminal"
        );
    }

    /// Finding 8: the two stages read one table, and "status" is not non-HTTP wording. Fails
    /// if `"status"` is put back in the table (the 503 wording becomes terminal) or if the
    /// hyper wording is dropped from it (the ICY line stops being terminal on the fallback).
    #[test]
    fn status_wording_is_not_a_non_http_answer() {
        assert!(!non_http_wording(
            "HTTP status server error (503 Service Unavailable)"
        ));
        assert!(non_http_wording("invalid HTTP version parsed"));
        let e = classify_http_error("HTTP status server error (503 Service Unavailable)".into());
        assert_eq!((e.code, e.terminal), (ErrorCode::Http, false));
        let e = classify_http_error("invalid HTTP version parsed".into());
        assert_eq!((e.code, e.terminal), (ErrorCode::Http, true));
    }

    /// Finding 5: a non-http scheme is refused before any request. Fails if `parse_url` hands
    /// an `mms://` URL to reqwest (it parses fine as a URL).
    #[test]
    fn a_non_http_scheme_is_invalid_url_not_a_request() {
        let e = parse_url("mms://live.example.com/stream").expect_err("mms is not playable");
        assert_eq!(
            (e.code, e.terminal),
            (ErrorCode::InvalidUrl, true),
            "{}",
            e.message
        );
        assert!(e.message.contains("mms"), "{}", e.message);
        assert!(parse_url("https://example.com/stream").is_ok());
        assert!(parse_url("http://example.com/stream").is_ok());
    }

    /// Finding 10: the server's own explanation reaches the message. Fails on `e.to_string()`
    /// alone (the message ends at the URL) and if the excerpt is unbounded (the 600-char body
    /// would arrive whole).
    #[test]
    fn an_error_response_body_reaches_the_message_bounded() {
        static BODY: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
            let body = format!("<h2>Mount point not found</h2>{}", "x".repeat(600));
            format!(
                "HTTP/1.1 404 Not Found\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        });
        let url = serve_once(BODY.as_slice());
        let e = open_err(&url);
        assert_eq!((e.code, e.terminal), (ErrorCode::Http, true));
        assert!(e.message.contains("Mount point not found"), "{}", e.message);
        let tail = e.message.split("404 Not Found").nth(1).unwrap_or("");
        assert!(
            tail.chars().count() < 300,
            "bounded excerpt, got {} chars",
            tail.chars().count()
        );
        assert!(e.message.ends_with('…'), "{}", e.message);
    }

    /// Defect B Step 0, S5: the message says its head once, then the excerpt. `head` is
    /// `FetchError`'s Display, `"Failed to fetch: {source}"`, while `decode_error` returns
    /// `"{source}: {body}"`, so stripping `head` never matched and the whole `decode_error`
    /// text followed it. Fails on that: `"404"` twice, and the URL followed by `"Failed"`'s
    /// repeat instead of the body.
    #[test]
    fn an_error_message_states_its_head_once() {
        const BODY: &str = "The file you requested could not be found";
        static RESPONSE: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
            format!(
                "HTTP/1.1 404 Not Found\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{BODY}",
                BODY.len()
            )
            .into_bytes()
        });
        let url = serve_once(RESPONSE.as_slice());
        let e = open_err(&url);
        assert_eq!((e.code, e.terminal), (ErrorCode::Http, true));
        assert_eq!(
            e.message.matches("404").count(),
            1,
            "the head once: {}",
            e.message
        );
        assert!(
            e.message.contains(&format!("{url}): {BODY}")),
            "the excerpt follows the URL: {}",
            e.message
        );
    }

    /// Review 2, the widened bound sweep: an error response's body is read only when its
    /// declared `Content-Length` is within [`ERROR_BODY_MAX`]. stream-download's `decode_error`
    /// is `response.text()` — the whole body, unbounded — so a 404 whose chunked body never
    /// ends kept `open` reading (and allocating) for as long as the server sent. Fails with the
    /// body read unbounded: no answer inside the 5 s guard while the server streams on (14.3 GB
    /// sent in the record). The answer is the same code and terminality as with a body,
    /// without an excerpt.
    #[test]
    fn an_error_response_with_an_endless_body_is_not_read() {
        use std::sync::atomic::Ordering;
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let sent = Arc::new(AtomicU64::new(0));
        let sent_by_server = sent.clone();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf);
            let _ = sock.write_all(
                b"HTTP/1.1 404 Not Found\r\ncontent-type: text/html\r\ntransfer-encoding: chunked\r\n\r\n",
            );
            let chunk = vec![b'x'; 64 * 1024];
            let head = format!("{:x}\r\n", chunk.len());
            // Until the client hangs up (or 60 s): a chunked body with no end.
            let until = std::time::Instant::now() + Duration::from_secs(60);
            while std::time::Instant::now() < until {
                if sock.write_all(head.as_bytes()).is_err()
                    || sock.write_all(&chunk).is_err()
                    || sock.write_all(b"\r\n").is_err()
                {
                    break;
                }
                sent_by_server.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            }
        });
        let url = format!("http://{addr}/stream");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(open_err(&url));
        });
        let e = match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(e) => e,
            Err(_) => panic!(
                "open did not answer in 5 s; the server had sent {} bytes of the 404's body",
                sent.load(Ordering::Relaxed)
            ),
        };
        assert_eq!(
            (e.code, e.terminal),
            (ErrorCode::Http, true),
            "{}",
            e.message
        );
        assert!(e.message.contains("404"), "{}", e.message);
        assert!(!e.message.contains("xxxx"), "no excerpt: {}", e.message);
    }

    /// Dropping a reader ends its download by itself, with no cancel before it (a decoder build that
    /// fails drops one so). **What it pins:** on a body with no end, the server's writes fail
    /// after the drop. **Fails if** the drop reads without cancelling: the thread then takes the
    /// stream in for as long as the server sends.
    #[test]
    fn a_dropped_reader_closes_its_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (closed, seen) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf);
            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: audio/mpeg\r\n\r\n");
            let chunk = vec![0u8; 64 * 1024];
            while sock.write_all(&chunk).is_ok() {}
            let _ = closed.send(());
        });
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let opened = rt
            .block_on(open(
                &build_client("Ondar/test"),
                format!("http://{addr}/stream").parse().expect("url"),
                Arc::new(AtomicU64::new(0)),
                Arc::new(crate::build::Arrivals::new()),
                PREFETCH_FLOOR_BYTES,
            ))
            .unwrap_or_else(|e| panic!("open failed: {}", e.message));
        assert!(
            seen.try_recv().is_err(),
            "the server stopped before the drop"
        );
        drop(opened);
        assert!(
            seen.recv_timeout(Duration::from_secs(10)).is_ok(),
            "the dropped reader's connection is still open"
        );
    }

    /// A refused connect is `Network`.
    #[test]
    fn a_refused_connection_is_network() {
        // Bind to learn a free port, then drop the listener so the connect is refused.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        drop(listener);
        assert_eq!(
            open_code(&format!("http://{addr}/stream")),
            (ErrorCode::Network, false)
        );
    }

    /// M3b commit 6: the prefetch is the larger of the floor (one decoder read) and the knee
    /// (`RING_SECONDS × bitrate / 8`). Fails if the `max` is dropped (64 kbit/s would get 16 000,
    /// the value measured to starve the decoder), if an unknown bitrate is not the floor, or if
    /// the knee's arithmetic is off (320 kbit/s is 80 000, not 81 920 or 40 000).
    #[test]
    fn prefetch_is_the_larger_of_the_floor_and_the_knee() {
        assert_eq!(prefetch_for(None), PREFETCH_FLOOR_BYTES);
        assert_eq!(
            prefetch_for(Some(64)),
            PREFETCH_FLOOR_BYTES,
            "the floor wins at 64"
        );
        assert_eq!(
            prefetch_for(Some(128)),
            PREFETCH_FLOOR_BYTES,
            "the knee is 32 000 < 32 768"
        );
        assert_eq!(prefetch_for(Some(192)), 48_000);
        assert_eq!(prefetch_for(Some(320)), 80_000);
        assert_eq!(prefetch_for(Some(0)), PREFETCH_FLOOR_BYTES);
    }

    /// `/code-review` finding 2: the knee is capped at half the buffer, so an
    /// inflated record cannot ask for more than the writer holds. Fails if the `min` is dropped
    /// (the code before this test: 10 000 kbit/s asked for 2 500 000 B against a 262 144 B
    /// buffer, and startup waited for the whole buffer), if the cap is the buffer itself, or at
    /// the boundary — 524 kbit/s is 131 000, under the cap; 525 is 131 250, capped.
    #[test]
    fn prefetch_is_capped_at_half_the_buffer() {
        assert_eq!(PREFETCH_CEILING_BYTES, 131_072);
        // Relations between constants, checked when the test compiles (clippy's
        // `assertions_on_constants`: a runtime `assert!` on them can only ever pass).
        const {
            assert!(PREFETCH_CEILING_BYTES * 2 <= BUFFER_BYTES as u64);
            assert!(
                PREFETCH_FLOOR_BYTES < PREFETCH_CEILING_BYTES,
                "`clamp`'s precondition"
            );
        }
        assert_eq!(prefetch_for(Some(10_000)), PREFETCH_CEILING_BYTES);
        assert_eq!(
            prefetch_for(Some(1411)),
            PREFETCH_CEILING_BYTES,
            "FLAC's 1411, as the directory carries it"
        );
        assert_eq!(prefetch_for(Some(524)), 131_000, "just under the cap");
        assert_eq!(
            prefetch_for(Some(525)),
            PREFETCH_CEILING_BYTES,
            "just over: capped"
        );
        assert_eq!(
            prefetch_for(Some(64)),
            PREFETCH_FLOOR_BYTES,
            "the floor still wins at 64"
        );
    }

    /// The env override replaces the computed value whole; an unparsable one is ignored.
    #[test]
    fn the_env_override_replaces_the_computed_prefetch() {
        assert_eq!(prefetch_override(Some("16384".into()), Some(320)), 16_384);
        assert_eq!(prefetch_override(Some("lots".into()), Some(320)), 80_000);
        assert_eq!(prefetch_override(None, Some(320)), 80_000);
    }
}
