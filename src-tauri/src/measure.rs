//! Dev-only measurement harness (M3b commit 1a). `lib.rs` gates this module and its command
//! under `debug_assertions`, so a release binary carries none of it — checked by `strings` on
//! the release binary finding no `measure[` prefix (M3b plan, Verification 4). Everything is
//! env-driven at launch and inert otherwise:
//!
//! - `ONDAR_MEASURE=<mode>[&k=v…]` — the popover loads `panel.html?measure=<value>`; the page
//!   reads the query and runs the measurement the mode names (`fit`: block heights and the rows
//!   that fit, commit 1b; `perf`: mount, show and scroll timing, commit 2). Unset, the URL is the
//!   plain `panel.html` and the page's harness (`src/measure.ts`) does nothing.
//! - `ONDAR_MEASURE_KEEP_OPEN=1` — the resign-key hide is skipped (logged `SUPPRESSED`), so
//!   reaching Terminal or Safari's Web Inspector does not dismiss the popover. M2d Step 0's
//!   `ONDAR_PROBE_KEEP_OPEN`, kept under the harness's name.
//! - `ONDAR_MEASURE_SEQ=show` | `shows:<n>` — a thread drives the **production** show and hide
//!   paths (`tray::rect` + `panel::show_at`, `panel::hide`) with no click: one show at +8 s that
//!   stays, or `n` show/hide cycles from +8 s, 1 s apart. Every step is logged with its offset,
//!   and the `panel show … after_ms=` lines the shows produce are the `LAYOUT_FALLBACK`
//!   distribution the M2d acceptance left at n = 8 (M3b plan, commit 2's m2).
//! - `ONDAR_MEASURE_EXPAND=1` — with a sequence, the first show is followed one second later by
//!   `panel::set_expanded(true)`, the production resize path, so the map band mounts with no hand
//!   on the control (M4b commit 7: the `map` mode's drivers run in the expanded panel).
//! - `ONDAR_MEASURE_EXPANDED_HEIGHT=<pt>` — the expanded layout's nominal height (`panel.rs`,
//!   `expanded_nominal`): `598` lays the panel out as the ANMITE caps it, on any display (the M4b
//!   acceptance's 178 pt band without moving the menu bar). Debug builds only.
//! - `ONDAR_MEASURE_DIRECTORY=refresh@<s>[,every=<s>,times=<n>][,url=http://127.0.0.1:<port>]
//!   [,hold=<ms>][,probe=<cc>]` (M5a part 2, B6 to B9) — forced directory refreshes (`directory_refresh`, whatever the
//!   directory's age) at `s` seconds after launch, then every `every` seconds, `times` in all
//!   (1 by default). `url=` sends every radio-browser request of the launch to a local HTTP
//!   server instead, through the production [`ReqwestTransport`] and with no DNS lookup, so a
//!   refresh runs the real download path on the pinned snapshot without the network (B7, B8);
//!   without it the refresh is radio-browser's (B6). `hold=<ms>` holds each swap on the stations DB thread that long: B7's positive control.
//!   `probe=<cc>` (B7) calls the directory search at "r" and `list_stations(<cc>)` alternately,
//!   back to back, from 10 s before the first refresh to 10 s after the last, and logs each
//!   call's latency; the refresh windows are read from the service's own log lines.
//!   Needs no `ONDAR_MEASURE` mode.
//! - `measure_report`, the page's one command: a log line `measure[<mode>] <kind> <fields>
//!   t_page_ms=… t_ms=…` stamped with this process's clock, so the page's marks and the panel's
//!   own log lines share a timeline (`performance.now()` is a different clock, used only for the
//!   page's own deltas).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use ondar_stations::client::{
    BoxFuture, Client, HostSource, Incoming, RealTiming, Request, ReqwestTransport, Transport,
};
use ondar_stations::{SearchScope, StationsHandle};
use tauri::{AppHandle, Runtime, WebviewUrl};

use crate::panel::{self, HideReason, ShowReason};
use crate::tray;

/// Process start as the harness sees it (set in [`setup`], a few ms after the real start —
/// every `t_ms` is relative to this one instant, so offsets between lines are exact).
static START: OnceLock<Instant> = OnceLock::new();

/// The first show of a sequence, after launch: the tray exists by then, and the launcher's
/// `.meta` capture (`NSScreen` dump, ~1.5 s) is over.
const SEQ_START: Duration = Duration::from_secs(8);
/// Between a show and the hide that follows it, and between that hide and the next show.
const SEQ_STEP: Duration = Duration::from_secs(1);

/// `ONDAR_MEASURE`'s value, if set and non-empty.
pub fn mode() -> Option<String> {
    std::env::var("ONDAR_MEASURE")
        .ok()
        .filter(|m| !m.is_empty())
}

/// `ONDAR_MEASURE_KEEP_OPEN=1`: the resign-key hide is suppressed (`panel::setup`).
pub fn keep_open() -> bool {
    std::env::var("ONDAR_MEASURE_KEEP_OPEN").is_ok_and(|v| v == "1")
}

/// The popover's URL with the mode appended as its query, or `None` when no mode is set. The
/// value is passed verbatim (`fit&cc=FR` → `panel.html?measure=fit&cc=FR`): it is this Mac's
/// operator's own launch line, not input.
pub fn panel_url() -> Option<WebviewUrl> {
    mode().map(|m| WebviewUrl::App(format!("panel.html?measure={m}").into()))
}

/// The log prefix's mode: the value before any `&` — `fit&cc=FR` is the query, `fit` the mode.
fn prefix() -> String {
    mode().map_or_else(
        || "none".into(),
        |m| m.split('&').next().unwrap_or_default().to_owned(),
    )
}

fn t_ms() -> f64 {
    START
        .get()
        .map_or(0.0, |s| s.elapsed().as_secs_f64() * 1000.0)
}

/// Record the start instant, log what the harness will do, and start the show sequence if one
/// is asked for. Called from `setup` after the panel and the tray exist.
pub fn setup<R: Runtime>(handle: &AppHandle<R>) {
    let _ = START.set(Instant::now());
    // `ONDAR_MEASURE_RESTART=<secs>` (M6-lite commit 4b): `AppHandle::restart` from a task on the
    // async runtime after that many seconds, the thread the updater's command restarts from, so
    // the exit path and its duration are observed without an update. Needs no mode. The
    // variable is rewritten before the call, so the relaunched process does not restart again.
    if let Some(secs) = std::env::var("ONDAR_MEASURE_RESTART")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        let handle = handle.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
            // SAFETY: debug-only harness; no other thread reads the environment at this point
            // of a run that was started for this measurement.
            unsafe { std::env::set_var("ONDAR_MEASURE_RESTART", "done") };
            log::info!(
                "measure restart: AppHandle::restart from thread {:?} at t={:.0} ms",
                thread::current().name(),
                t_ms()
            );
            handle.restart();
        });
    }
    let Some(query) = mode() else {
        return;
    };
    let mode = prefix();
    let seq = std::env::var("ONDAR_MEASURE_SEQ").ok();
    log::info!(
        "measure[{mode}] setup keep_open={} seq={seq:?} url=panel.html?measure={query}",
        keep_open()
    );
    let Some(seq) = seq else {
        return;
    };
    let cycles = match seq.as_str() {
        "show" => None,
        s => {
            if let Some(n) = s.strip_prefix("shows:").and_then(|n| n.parse::<u32>().ok()) {
                Some(n)
            } else {
                log::warn!("measure[{mode}] ONDAR_MEASURE_SEQ={seq:?} not understood; no sequence");
                return;
            }
        }
    };
    let handle = handle.clone();
    // The OS refused a thread: the harness cannot run (.claude/rules/rust.md, the exemption).
    #[allow(clippy::expect_used, reason = "thread spawn; the OS refused a thread")]
    let _seq = thread::Builder::new()
        .name("ondar-measure-seq".into())
        .spawn(move || run_sequence(&handle, &mode, cycles))
        .expect("spawn measure sequence thread");
}

/// `None`: one show that stays. `Some(n)`: `n` show/hide cycles, ending hidden.
fn run_sequence<R: Runtime>(handle: &AppHandle<R>, mode: &str, cycles: Option<u32>) {
    thread::sleep(SEQ_START);
    let show = |i: u32| {
        let Some(rect) = tray::rect(handle) else {
            log::warn!("measure[{mode}] seq show i={i} no tray rect; skipped");
            return;
        };
        log::info!("measure[{mode}] seq show i={i} t_ms={:.1}", t_ms());
        panel::show_at(handle, rect, ShowReason::Toggle);
    };
    let Some(n) = cycles else {
        show(1);
        if std::env::var("ONDAR_MEASURE_EXPAND").is_ok_and(|v| v == "1") {
            thread::sleep(SEQ_STEP);
            log::info!("measure[{mode}] seq expand t_ms={:.1}", t_ms());
            panel::set_expanded(handle, true);
        }
        return;
    };
    for i in 1..=n {
        show(i);
        thread::sleep(SEQ_STEP);
        log::info!("measure[{mode}] seq hide i={i} t_ms={:.1}", t_ms());
        panel::hide(handle, HideReason::Toggle);
        thread::sleep(SEQ_STEP);
    }
    log::info!("measure[{mode}] seq done cycles={n} t_ms={:.1}", t_ms());
}

/// The page's report line. `fields` is the page's own `k=v k=v …` text, passed through, so a
/// measurement can add a field without a Rust change; `t_page` is the page's `performance.now()`
/// at the report.
#[tauri::command]
pub fn measure_report(kind: &str, fields: &str, t_page: f64) {
    let mode = prefix();
    log::info!(
        "measure[{mode}] {kind} {fields} t_page_ms={t_page:.1} t_ms={:.1}",
        t_ms()
    );
}

/// `ONDAR_MEASURE_DIRECTORY`, parsed (see the module doc).
#[derive(Debug, Clone, PartialEq)]
pub struct DirectoryMeasure {
    first: Duration,
    every: Duration,
    times: u32,
    /// The local server's `127.0.0.1:<port>`.
    local: Option<String>,
    hold: Option<Duration>,
    probe: Option<String>,
}

/// `ONDAR_MEASURE_DIRECTORY`'s value, parsed; `None` when unset or not understood (logged).
pub fn directory_measure() -> Option<DirectoryMeasure> {
    let raw = std::env::var("ONDAR_MEASURE_DIRECTORY").ok()?;
    let parsed = parse_directory(&raw);
    if parsed.is_none() {
        log::warn!("measure[directory] ONDAR_MEASURE_DIRECTORY={raw:?} not understood; no refresh");
    }
    parsed
}

fn parse_directory(raw: &str) -> Option<DirectoryMeasure> {
    let mut parts = raw.split(',');
    let first = parts
        .next()?
        .strip_prefix("refresh@")?
        .parse::<u64>()
        .ok()?;
    let mut m = DirectoryMeasure {
        first: Duration::from_secs(first),
        every: Duration::from_secs(30),
        times: 1,
        local: None,
        hold: None,
        probe: None,
    };
    for kv in parts {
        let (k, v) = kv.split_once('=')?;
        match k {
            "every" => m.every = Duration::from_secs(v.parse().ok()?),
            "times" => m.times = v.parse().ok()?,
            "url" => m.local = Some(local_authority(v)?),
            "hold" => m.hold = Some(Duration::from_millis(v.parse().ok()?)),
            "probe" if v.len() == 2 => m.probe = Some(v.to_owned()),
            _ => return None,
        }
    }
    Some(m)
}

/// `http://127.0.0.1:<port>` → `127.0.0.1:<port>`; anything else is refused, so the harness can
/// point the app at this Mac and nowhere else.
fn local_authority(url: &str) -> Option<String> {
    let port = url.strip_prefix("http://127.0.0.1:")?;
    let port: u16 = port.parse().ok()?;
    Some(format!("127.0.0.1:{port}"))
}

/// The client of the local server (`url=`), or `None` for the production client.
pub fn directory_client(m: &DirectoryMeasure, user_agent: &str) -> Option<Client> {
    let local = m.local.clone()?;
    log::info!("measure[directory] every radio-browser request goes to http://{local}");
    Some(Client::new(
        Arc::new(LocalTransport(ReqwestTransport::new(user_agent))),
        Arc::new(LocalHost(local)),
        Arc::new(RealTiming),
    ))
}

/// The local server as the one host; nothing is resolved.
struct LocalHost(String);

impl HostSource for LocalHost {
    fn hosts(&self) -> BoxFuture<'_, Vec<String>> {
        let host = self.0.clone();
        Box::pin(async move { vec![host] })
    }
}

/// The production transport with the client's `https://` made `http://`, and nothing else
/// changed: the local server speaks no TLS.
struct LocalTransport(ReqwestTransport);

impl Transport for LocalTransport {
    fn open(&self, mut req: Request, total: Duration) -> BoxFuture<'_, Result<Incoming, String>> {
        req.url = req.url.replacen("https://", "http://", 1);
        self.0.open(req, total)
    }
}

/// The idle stretch the prober covers before the first refresh, and after the last one.
const PROBE_MARGIN: Duration = Duration::from_secs(10);
/// The search's row limit (the plan's top N).
const PROBE_LIMIT: usize = 200;

/// One probed call, as the caller saw it.
#[derive(Debug, Clone, PartialEq)]
struct Probed {
    call: &'static str,
    latency: Duration,
    /// The rows answered, or the service's refusal (`NoDirectory` before the first landing).
    rows: Result<usize, String>,
}

/// B7's prober: the directory search at "r" and `list_stations(cc)`, alternately, the next call
/// made as soon as the last is answered, until `stop`. Nothing waits between two calls, so a
/// hold of the DB thread always has a call behind it, whatever its length or phase.
fn probe(stations: &StationsHandle, cc: &str, stop: &AtomicBool, mut each: impl FnMut(Probed)) {
    while !stop.load(Ordering::Relaxed) {
        let t = Instant::now();
        let found =
            tauri::async_runtime::block_on(stations.search("r", &SearchScope::All, PROBE_LIMIT));
        each(Probed {
            call: "search",
            latency: t.elapsed(),
            rows: found.map(|f| f.rows.len()).map_err(|e| e.to_string()),
        });
        let t = Instant::now();
        let listed = tauri::async_runtime::block_on(stations.list_stations(cc));
        each(Probed {
            call: "list",
            latency: t.elapsed(),
            rows: listed.map(|l| l.items.len()).map_err(|e| e.to_string()),
        });
    }
}

/// Run [`probe`] on a thread of its own, `PROBE_MARGIN` before the first refresh, one log line
/// a call.
fn spawn_prober(stations: StationsHandle, cc: String, first: Duration, stop: Arc<AtomicBool>) {
    // The OS refused a thread: the harness cannot run (.claude/rules/rust.md, the exemption).
    #[allow(clippy::expect_used, reason = "thread spawn; the OS refused a thread")]
    let _t = thread::Builder::new()
        .name("ondar-measure-probe".into())
        .spawn(move || {
            thread::sleep(first.saturating_sub(PROBE_MARGIN));
            log::info!("measure[directory] probe start cc={cc}");
            let mut calls = 0_u32;
            probe(&stations, &cc, &stop, |p| {
                calls += 1;
                log::info!(
                    "measure[directory] probe call={} ms={:.3} rows={:?}",
                    p.call,
                    p.latency.as_secs_f64() * 1e3,
                    p.rows
                );
            });
            log::info!("measure[directory] probe done calls={calls}");
        })
        .expect("spawn measure probe thread");
}

/// Set the swap hold and run the refresh schedule on a thread of its own.
pub fn directory_setup(m: &DirectoryMeasure, stations: StationsHandle) {
    let (first, every, times) = (m.first, m.every, m.times);
    let _ = START.set(Instant::now());
    if let Some(hold) = m.hold {
        stations.set_swap_hold(hold);
    }
    log::info!("measure[directory] setup {m:?}");
    let stop = Arc::new(AtomicBool::new(false));
    if let Some(cc) = m.probe.clone() {
        spawn_prober(stations.clone(), cc, first, stop.clone());
    }
    // The OS refused a thread: the harness cannot run (.claude/rules/rust.md, the exemption).
    #[allow(clippy::expect_used, reason = "thread spawn; the OS refused a thread")]
    let _t = thread::Builder::new()
        .name("ondar-measure-directory".into())
        .spawn(move || {
            thread::sleep(first);
            for n in 1..=times {
                let state = tauri::async_runtime::block_on(stations.directory_refresh());
                log::info!(
                    "measure[directory] refresh n={n} t_ms={:.1} state={state:?}",
                    t_ms()
                );
                if n < times {
                    thread::sleep(every);
                }
            }
            thread::sleep(PROBE_MARGIN);
            stop.store(true, Ordering::Relaxed);
        })
        .expect("spawn measure directory thread");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The value's grammar: the schedule, the local server, the hold, the prober; a key not known,
    /// a malformed number or a server that is not this Mac's loopback is refused.
    #[test]
    fn the_directory_measure_value_parses() {
        assert_eq!(
            parse_directory("refresh@5"),
            Some(DirectoryMeasure {
                first: Duration::from_secs(5),
                every: Duration::from_secs(30),
                times: 1,
                local: None,
                hold: None,
                probe: None
            })
        );
        assert_eq!(
            parse_directory(
                "refresh@5,every=20,times=3,url=http://127.0.0.1:8123,hold=600,probe=US"
            ),
            Some(DirectoryMeasure {
                first: Duration::from_secs(5),
                every: Duration::from_secs(20),
                times: 3,
                local: Some("127.0.0.1:8123".into()),
                hold: Some(Duration::from_millis(600)),
                probe: Some("US".into())
            })
        );
        for bad in [
            "",
            "refresh",
            "refresh@x",
            "refresh@5,url=http://127.0.0.1",
            "refresh@5,url=http://example.org:80",
            "refresh@5,url=http://127.0.0.1:80/x",
            "refresh@5,nope=1",
            "refresh@5,probe=USA",
        ] {
            assert_eq!(parse_directory(bad), None, "{bad:?}");
        }
    }

    /// A local HTTP server for `conns` connections: `/json/stats` counts the slice's 295 rows,
    /// everything else answers `body`.
    fn serve(body: Vec<u8>, conns: usize) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = listener.local_addr().unwrap().to_string();
        thread::spawn(move || {
            for _ in 0..conns {
                let (mut s, _) = listener.accept().unwrap();
                let mut head = Vec::new();
                let mut byte = [0];
                while !head.ends_with(b"\r\n\r\n") && s.read(&mut byte).unwrap() == 1 {
                    head.push(byte[0]);
                }
                let answer: &[u8] = if head.starts_with(b"GET /json/stats ") {
                    br#"{"stations":295}"#
                } else {
                    &body
                };
                write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    answer.len()
                )
                .unwrap();
                s.write_all(answer).unwrap();
            }
        });
        at
    }

    /// B7's instrument cannot miss a hold: with the swap held 300 ms on the DB thread of a real
    /// service (the directory slice from a local server, through `url=`'s client), the prober's calls
    /// alternate search and list, and one of them waited at least 200 ms. Fails if anything
    /// paces the prober (a sleep between two calls: the 1 Hz page samples that voided the first
    /// instrument on 2026-12-15), because the hold then passes with no call behind it.
    #[test]
    fn the_prober_always_has_a_call_behind_a_held_swap() {
        use ondar_stations::cache::{Cache, system_clock};
        use ondar_stations::{Event, StationsService};

        let dir = std::env::temp_dir().join(format!("ondar-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let slice = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("crates/ondar-stations/fixtures/directory-slice.json"),
        )
        .unwrap();
        let rows = ondar_stations::normalise::stations(&slice).unwrap();
        let listed_rows = ondar_stations::streams::group(&rows).len();
        let mut cache = Cache::in_memory(system_clock()).unwrap();
        let now = system_clock()();
        cache.put_stations("US", &rows, rows.len(), now).unwrap();
        assert!(cache.open_directory(&dir).is_none());
        let value = format!("refresh@0,url=http://{}", serve(slice, 2));
        let client = directory_client(&parse_directory(&value).unwrap(), "Ondar/test").unwrap();
        // The sink runs inside the swap's handler call, so `stop` is set while the held call
        // still waits: the prober records it, then ends.
        let stop = Arc::new(AtomicBool::new(false));
        let on_event = stop.clone();
        let sink = Arc::new(move |e: Event| {
            if matches!(e, Event::DirectoryState(_)) {
                on_event.store(true, Ordering::Relaxed);
            }
        });
        let stations = StationsService::start_with(cache, Arc::new(client), sink, true, 100);
        stations.set_swap_hold(Duration::from_millis(300));
        tauri::async_runtime::block_on(stations.directory_refresh()).unwrap();

        let mut seen: Vec<Probed> = Vec::new();
        probe(&stations, "US", &stop, |p| seen.push(p));
        let _ = std::fs::remove_dir_all(&dir);

        for (i, p) in seen.iter().enumerate() {
            assert_eq!(
                p.call,
                if i % 2 == 0 { "search" } else { "list" },
                "call {i}"
            );
        }
        let listed: Vec<_> = seen.iter().filter(|p| p.call == "list").collect();
        assert!(
            listed.iter().all(|p| p.rows == Ok(listed_rows)),
            "{listed:?}"
        );
        let max = seen.iter().map(|p| p.latency).max().unwrap();
        assert!(
            max >= Duration::from_millis(200),
            "no call waited behind the 300 ms hold: max {max:?} over {} calls",
            seen.len()
        );
    }
}
