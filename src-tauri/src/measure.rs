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
//! - `ONDAR_MEASURE_DIRECTORY=refresh@<s>[,every=<s>,times=<n>][,file=<path>,stats=<n>][,hold=<ms>]`
//!   (M5a part 2, B6 to B9) — forced directory refreshes (`directory_refresh`, whatever the
//!   directory's age) at `s` seconds after launch, then every `every` seconds, `times` in all
//!   (1 by default). `file=` serves that file as the directory request's answer and `stats=` as
//!   `/json/stats`' count, so a refresh goes through the whole pipeline (parse, rank, build,
//!   swap) on the pinned snapshot without the network; without it the refresh is radio-browser's
//!   (B6). `hold=<ms>` holds each swap on the stations DB thread that long: B7's positive control.
//!   Needs no `ONDAR_MEASURE` mode.
//! - `measure_report`, the page's one command: a log line `measure[<mode>] <kind> <fields>
//!   t_page_ms=… t_ms=…` stamped with this process's clock, so the page's marks and the panel's
//!   own log lines share a timeline (`performance.now()` is a different clock, used only for the
//!   page's own deltas).

use std::path::PathBuf;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use ondar_stations::StationsHandle;
use ondar_stations::client::{
    BoxFuture, Client, LiveHosts, RealTiming, Request, ReqwestTransport, Response, Transport,
};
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
    file: Option<(PathBuf, u32)>,
    hold: Option<Duration>,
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
        file: None,
        hold: None,
    };
    let mut file = None;
    let mut stats = None;
    for kv in parts {
        let (k, v) = kv.split_once('=')?;
        match k {
            "every" => m.every = Duration::from_secs(v.parse().ok()?),
            "times" => m.times = v.parse().ok()?,
            "file" => file = Some(PathBuf::from(v)),
            "stats" => stats = Some(v.parse::<u32>().ok()?),
            "hold" => m.hold = Some(Duration::from_millis(v.parse().ok()?)),
            _ => return None,
        }
    }
    match (file, stats) {
        (Some(f), Some(n)) => m.file = Some((f, n)),
        (None, None) => {}
        _ => return None,
    }
    Some(m)
}

/// The client that serves the pinned snapshot (`file=`), or `None` for the production client.
pub fn directory_client(m: &DirectoryMeasure, user_agent: &str) -> Option<Client> {
    let (file, stats) = m.file.clone()?;
    log::info!(
        "measure[directory] the directory request is served from {} (stats {stats})",
        file.display()
    );
    Some(Client::new(
        std::sync::Arc::new(SnapshotTransport {
            file,
            stats,
            inner: ReqwestTransport::new(user_agent),
        }),
        std::sync::Arc::new(LiveHosts),
        std::sync::Arc::new(RealTiming),
    ))
}

/// Answers `/json/stats` and the directory request from the pinned snapshot; every other
/// request goes to radio-browser as usual.
struct SnapshotTransport {
    file: PathBuf,
    stats: u32,
    inner: ReqwestTransport,
}

impl Transport for SnapshotTransport {
    fn get(&self, req: Request, total: Duration) -> BoxFuture<'_, Result<Response, String>> {
        if req.url.ends_with("/json/stats") {
            let body = format!(r#"{{"stations":{}}}"#, self.stats).into_bytes();
            return Box::pin(async move {
                Ok(Response {
                    status: 200,
                    body,
                    etag: None,
                })
            });
        }
        if req.url.contains("/json/stations?limit=") {
            let file = self.file.clone();
            return Box::pin(async move {
                let body = std::fs::read(&file).map_err(|e| e.to_string())?;
                Ok(Response {
                    status: 200,
                    body,
                    etag: None,
                })
            });
        }
        self.inner.get(req, total)
    }
}

/// Set the swap hold and run the refresh schedule on a thread of its own.
pub fn directory_setup(m: &DirectoryMeasure, stations: StationsHandle) {
    let (first, every, times) = (m.first, m.every, m.times);
    let _ = START.set(Instant::now());
    if let Some(hold) = m.hold {
        stations.set_swap_hold(hold);
    }
    log::info!("measure[directory] setup {m:?}");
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
        })
        .expect("spawn measure directory thread");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The value's grammar: the schedule, the snapshot (file and stats together), the hold; a
    /// key not known, a file without stats or a malformed number is refused.
    #[test]
    fn the_directory_measure_value_parses() {
        assert_eq!(
            parse_directory("refresh@5"),
            Some(DirectoryMeasure {
                first: Duration::from_secs(5),
                every: Duration::from_secs(30),
                times: 1,
                file: None,
                hold: None
            })
        );
        assert_eq!(
            parse_directory("refresh@5,every=20,times=3,file=/a b/x.json,stats=68625,hold=600"),
            Some(DirectoryMeasure {
                first: Duration::from_secs(5),
                every: Duration::from_secs(20),
                times: 3,
                file: Some((PathBuf::from("/a b/x.json"), 68_625)),
                hold: Some(Duration::from_millis(600))
            })
        );
        for bad in [
            "",
            "refresh",
            "refresh@x",
            "refresh@5,file=/x",
            "refresh@5,nope=1",
        ] {
            assert_eq!(parse_directory(bad), None, "{bad:?}");
        }
    }
}
