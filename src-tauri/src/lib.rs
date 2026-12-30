//! Tauri shell for Ondar. Owns the audio engine and forwards its events to the webview.
//! No business logic lives here or in the webview; see `crates/ondar-audio`.
// Tests assert by panicking and print what they measured; the lib build still checks every
// non-test line against the workspace table (src-tauri/Cargo.toml).
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::float_cmp,
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss,
        clippy::cast_possible_wrap,
        clippy::print_stdout,
        clippy::print_stderr,
        clippy::items_after_statements,
        clippy::match_wildcard_for_single_variants,
        clippy::match_wild_err_arm,
        clippy::case_sensitive_file_extension_comparisons,
        clippy::format_push_string,
        clippy::manual_let_else,
        clippy::similar_names,
        clippy::unreadable_literal,
        clippy::unnecessary_wraps,
        clippy::format_collect,
        clippy::default_trait_access
    )
)]

mod commands;
mod error;
mod log_rate_limit;
mod log_sink;
mod map;
mod media;
mod now_playing;
mod sync;
// The dev-only measurement harness: debug builds only, so a release binary has no trace of it.
#[cfg(debug_assertions)]
mod measure;
mod panel;
mod tray;
mod updater;

use std::thread;

use tauri::Emitter;

use ondar_audio::{AudioEngine, EngineEvent, PlaybackState};
use ondar_stations::model::RefreshOutcome;
use ondar_stations::{Event as StationsEvent, StationsHandle, StationsService};
use tauri::Manager;

pub struct AppState {
    pub engine: AudioEngine,
    /// The station directory (`ondar-stations`): every method answered by its own DB thread,
    /// none blocking the caller. Started in `setup`, once the data directory is known.
    pub stations: StationsHandle,
    /// The station playing (M5e1, decision 5): the last one a play named, beside the engine.
    pub now_playing: now_playing::NowPlaying,
}

/// Event names — the only strings the webview needs to know.
pub mod events {
    pub const STATE: &str = "playback:state";
    pub const STREAM_INFO: &str = "playback:stream_info";
    pub const METADATA: &str = "playback:metadata";
    pub const RECONNECT: &str = "playback:reconnect";
    /// The station playing (M5e1): payload `Station`, emitted on every play through
    /// `now_playing::play`, the page's or a media key's. Never "cleared": after Stop the
    /// popover's Play replays it. The page asks `get_station` on mount for the same value.
    pub const STATION: &str = "playback:station";
    /// What the popover page renders (`panel::PanelLayout`: pane, height state, size in points,
    /// expandable) — emitted on every effective show and every resize, so the page mirrors it and
    /// never decides it. The page asks `get_panel_layout` on mount for the same value. M2d;
    /// supersedes M2c's `panel:view`.
    pub const PANEL_LAYOUT: &str = "panel:layout";
    /// A background refresh of one country's station list ended (stale-while-revalidate,
    /// M3a F5). Payload `StationsUpdated { country_code, outcome }`: `landed` — the page
    /// re-requests `list_stations`; `failed` — the expired list stays, the page clears its
    /// `refreshing` flag and does not re-request (a re-request would start another refresh).
    pub const STATIONS_UPDATED: &str = "stations:updated";
    /// The same for the countries list. Payload `CountriesUpdated { outcome }`.
    pub const COUNTRIES_UPDATED: &str = "countries:updated";
    /// A play was recorded in the recents (M3b commit 4). No payload: the page showing the
    /// recents re-requests `list_recents`; any other page ignores it.
    pub const RECENTS_UPDATED: &str = "recents:updated";
    /// A fetch of the whole directory ended (M5a part 2): exactly one per fetch, payload
    /// `DirectoryState`, the state after it. The page asks `directory_state` on mount.
    pub const DIRECTORY_STATE: &str = "directory:state";
    /// The selected country's dots were installed (M4c): after a `map_select`, or after a refresh
    /// of its list landed. No payload: the page pulls, and the frame comes at the view it has.
    pub const MAP_CHANGED: &str = "map:changed";
    /// An update check (at launch, then daily) found a newer version (M6-lite commit 4b). Payload
    /// `UpdateAvailable { version, notes }`; the page shows the line and, on a click, calls
    /// `update_install`. Never emitted when the check fails or finds nothing.
    pub const UPDATE_AVAILABLE: &str = "update:available";
}

/// Payload of `stations:updated`.
#[derive(Clone, serde::Serialize, ts_rs::TS)]
#[ts(export)]
pub struct StationsUpdated {
    pub country_code: String,
    pub outcome: RefreshOutcome,
}

/// Payload of `countries:updated`.
#[derive(Clone, serde::Serialize, ts_rs::TS)]
#[ts(export)]
pub struct CountriesUpdated {
    pub outcome: RefreshOutcome,
}

/// A stations event as the page receives it: the event's name and its payload.
fn forwarded(ev: StationsEvent) -> serde_json::Result<(&'static str, serde_json::Value)> {
    Ok(match ev {
        StationsEvent::StationsUpdated {
            country_code,
            outcome,
        } => (
            events::STATIONS_UPDATED,
            serde_json::to_value(StationsUpdated {
                country_code,
                outcome,
            })?,
        ),
        StationsEvent::CountriesUpdated { outcome } => (
            events::COUNTRIES_UPDATED,
            serde_json::to_value(CountriesUpdated { outcome })?,
        ),
        StationsEvent::RecentsUpdated => (events::RECENTS_UPDATED, serde_json::Value::Null),
        StationsEvent::DirectoryState(state) => {
            (events::DIRECTORY_STATE, serde_json::to_value(state)?)
        }
    })
}

/// A measurement run must not vote (M3b F6 review, F1): with the harness active the stations
/// service records recents and sends no click. Release builds have no harness.
fn clicks_suppressed() -> bool {
    #[cfg(debug_assertions)]
    {
        measure::mode().is_some()
    }
    #[cfg(not(debug_assertions))]
    {
        false
    }
}

pub fn run() {
    // `stream-download` logs via `tracing`, not `log`; `tracing_subscriber::fmt`'s `init()`
    // installs a `LogTracer` itself (its default `tracing-log` feature), which is what lets
    // `ondar_audio`'s own `log::` call sites still show up here too — one `RUST_LOG` drives
    // both. Same default filter `env_logger` used, so behaviour when `RUST_LOG` is unset is
    // unchanged. Two sinks, stderr and the daily file (`log_sink`), behind that filter and the
    // rate limit. The context is generated once, here, for the identifier the log dir is keyed
    // on (`eu.ondar.radio`, or `.dev` under `pnpm tauri:dev`), and handed to `build` below.
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::util::SubscriberInitExt;
    let context = tauri::generate_context!();
    let log_dir = log_sink::dir(&context.config().identifier);
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,ondar_audio=debug"));
    log_sink::subscriber(log_dir.as_deref(), filter).init();
    log_sink::startup(log_dir.as_deref());

    let user_agent = format!("Ondar/{}", env!("CARGO_PKG_VERSION"));
    let (engine, engine_events) = AudioEngine::start(user_agent.clone());

    // Runs once at startup, before a command or the audio thread exists; the context comes from
    // `generate_context!()` (.claude/rules/rust.md's recorded site).
    #[allow(
        clippy::expect_used,
        reason = "startup; the app cannot run without the builder"
    )]
    let app = tauri::Builder::default()
        // Registered first, as the plugin's own docs require: its setup is where a second
        // process notifies the first and exits, before anything else is built. The callback
        // runs on a tokio worker (`async_runtime::spawn`, plugin 2.4.4 `macos.rs:100`), and
        // everything it does to the panel or tray hops to the main thread — `PanelHandle` is
        // `Send`, but its operations are not safe off main (M2c Step 0, R6).
        .plugin(tauri_plugin_single_instance::init(|app, argv, cwd| {
            log::info!(
                "single-instance callback thread={:?} argv={argv:?} cwd={cwd:?}",
                std::thread::current().name()
            );
            let on_main = app.clone();
            if let Err(e) = app.run_on_main_thread(move || {
                if let Some(rect) = tray::rect(&on_main) {
                    panel::show_at(&on_main, rect, panel::ShowReason::SecondInstance);
                }
            }) {
                log::warn!("single-instance: main-thread hop failed: {e}");
            }
        }))
        // Manages the panel store `PanelBuilder::build()` registers into; without it the
        // builder's internal `to_panel` panics on missing state.
        .plugin(tauri_nspanel::init())
        // The in-app update (commit 4b): the plugin reads `plugins.updater` from the config; the
        // check and the install are Rust's (`updater.rs`), so no capability names it.
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(commands::page::PageErrors::default())
        // Tray menu items. Listeners run in the event loop, on the main thread
        // (tauri 2.11.5 `app.rs:2588-2598`).
        .on_menu_event(tray::on_menu_event)
        .setup(move |app| {
            // The log dir was derived before the app existed (`log_sink::dir`); Tauri's own
            // answer must match it, or the file is not where a tester is told to look.
            match app.path().app_log_dir() {
                Ok(tauri_dir) if Some(&tauri_dir) != log_dir.as_ref() => log::warn!(
                    "log dir {:?} differs from Tauri's app_log_dir {}",
                    log_dir,
                    tauri_dir.display()
                ),
                Ok(_) => {}
                Err(e) => log::warn!("app_log_dir unresolved: {e}"),
            }
            // The station directory lives under the identifier-keyed data directory —
            // `~/Library/Application Support/eu.ondar.radio/` for the bundle, `….dev/` for
            // `pnpm tauri:dev` (its own file, so dev and bundle never share a cache). Its
            // events are forwarded as Tauri events; the sink runs on the service's DB thread,
            // and `emit` is thread-safe. Nothing here can stop the launch: a database that
            // will not open is moved aside and recreated by the service, and if the directory
            // itself is unusable the handle is degraded (every command answers
            // `code: "stations"`) while the tray, the popover and audio come up as usual
            // (`/code-review` finding 2, 2026-09-22).
            let sink_handle = app.handle().clone();
            let sink: ondar_stations::EventSink = std::sync::Arc::new(move |ev| {
                // The map regathers the selected country's dots in a spawned task, never here:
                // this is the DB thread, and that task's read is answered by it.
                if let StationsEvent::StationsUpdated {
                    country_code,
                    outcome: RefreshOutcome::Landed,
                } = &ev
                {
                    map::on_landed(&sink_handle, country_code.clone());
                }
                let result = forwarded(ev)
                    .map_err(tauri::Error::from)
                    .and_then(|(name, payload)| sink_handle.emit(name, payload));
                if let Err(e) = result {
                    log::warn!("failed to emit stations event: {e}");
                }
            });
            // The whole directory's file (M5a part 2) lives in the cache folder,
            // `~/Library/Caches/eu.ondar.radio[.dev]/`, out of Time Machine: it is
            // re-downloadable (Martín, 2026-12-15). Without the folder the app runs with no
            // directory, and the search stays the selected country's.
            let directory_dir = match app.path().app_cache_dir() {
                Ok(dir) => match std::fs::create_dir_all(&dir) {
                    Ok(()) => Some(dir),
                    Err(e) => {
                        log::warn!("cannot create {}: {e}; no station directory", dir.display());
                        None
                    }
                },
                Err(e) => {
                    log::warn!("no cache directory ({e}); no station directory");
                    None
                }
            };
            #[cfg(debug_assertions)]
            let directory_measure = measure::directory_measure();
            #[cfg(debug_assertions)]
            let local_client = directory_measure
                .as_ref()
                .and_then(|m| measure::directory_client(m, &user_agent));
            #[cfg(not(debug_assertions))]
            let local_client: Option<ondar_stations::client::Client> = None;
            let stations = match app.path().app_data_dir() {
                Ok(data_dir) => {
                    if let Err(e) = std::fs::create_dir_all(&data_dir) {
                        log::warn!("cannot create {}: {e}", data_dir.display());
                    }
                    let db = data_dir.join("ondar.sqlite");
                    match local_client {
                        Some(client) => StationsService::start_with_client(
                            &db,
                            directory_dir.as_deref(),
                            std::sync::Arc::new(client),
                            sink,
                            clicks_suppressed(),
                        ),
                        None => StationsService::start(
                            &db,
                            directory_dir.as_deref(),
                            &user_agent,
                            sink,
                            clicks_suppressed(),
                        ),
                    }
                }
                Err(e) => {
                    log::error!("no application data directory: {e}");
                    StationsHandle::unavailable(format!("no application data directory: {e}"))
                }
            };
            let stations_for_events = stations.clone();
            #[cfg(debug_assertions)]
            if let Some(m) = directory_measure {
                measure::directory_setup(&m, stations.clone());
            }
            app.manage(AppState {
                engine,
                stations,
                now_playing: now_playing::NowPlaying::default(),
            });

            map::setup(app);
            panel::setup(app)?;
            tray::setup(app)?;
            #[cfg(debug_assertions)]
            measure::setup(app.handle());
            updater::setup(app.handle());
            // Media keys (M5e1): `setup` runs on the main thread (measured, Step 0 C). Nothing
            // is published until the first play (A1).
            match objc2::MainThreadMarker::new() {
                Some(mtm) => media::register(mtm, app.handle()),
                None => log::warn!("media keys not registered: setup ran off the main thread"),
            }

            let handle = app.handle().clone();
            // The OS refused a thread: the app cannot run (.claude/rules/rust.md, the exemption).
            #[allow(
                clippy::expect_used,
                reason = "thread spawn at startup; the app cannot run without it"
            )]
            let _events = thread::Builder::new()
                .name("ondar-events".into())
                .spawn(move || {
                    // The glyph currently shown; `tray::setup` starts on idle. State events are
                    // emitted on every change, and most changes (Connecting → Buffering, each
                    // Reconnecting attempt) are not an idle/playing flip, so only a flip swaps.
                    let mut tray_playing = false;
                    for ev in engine_events {
                        // Now Playing (M5e1): a state or a title changes what it shows, once a
                        // play has named a station (A1); one owned hop to the main thread.
                        if let Some(info) = handle.state::<AppState>().now_playing.on_event(&ev) {
                            media::publish(&handle, info);
                        }
                        let result = match ev {
                            EngineEvent::State(s) => {
                                let playing = matches!(s, PlaybackState::Playing);
                                if playing != tray_playing && tray::set_playing(&handle, playing) {
                                    tray_playing = playing;
                                }
                                handle.emit(events::STATE, s)
                            }
                            // The session's first `Playing`: the recent and the click, in the
                            // stations service, off this thread (M3b commit 5). Not an event
                            // to the page.
                            EngineEvent::Started { station_id } => {
                                stations_for_events.started(station_id);
                                Ok(())
                            }
                            EngineEvent::StreamInfo(i) => handle.emit(events::STREAM_INFO, i),
                            EngineEvent::Metadata(m) => handle.emit(events::METADATA, m),
                            EngineEvent::Reconnect(r) => handle.emit(events::RECONNECT, r),
                        };
                        if let Err(e) = result {
                            log::warn!("failed to emit engine event: {e}");
                        }
                    }
                })
                .expect("spawn event forwarder");
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::audio::play,
            commands::audio::pause,
            commands::audio::resume,
            commands::audio::stop,
            commands::audio::set_volume,
            commands::audio::set_eq_gain,
            commands::audio::get_eq,
            commands::audio::get_playback_state,
            commands::audio::get_station,
            commands::panel::panel_escape,
            commands::panel::get_panel_layout,
            commands::panel::panel_set_expanded,
            commands::panel::panel_layout_committed,
            commands::panel::panel_view_back,
            commands::map::map_select,
            commands::map::map_pull,
            commands::map::map_hit,
            commands::stations::list_countries,
            commands::stations::list_stations,
            commands::stations::search,
            commands::stations::directory_ensure,
            commands::stations::directory_state,
            commands::stations::list_favourites,
            commands::stations::add_favourite,
            commands::stations::remove_favourites,
            commands::stations::list_recents,
            commands::updater::update_install,
            commands::page::page_error,
            commands::about::report_problem,
            commands::about::open_licences,
            #[cfg(debug_assertions)]
            measure::measure_report,
        ])
        .build(context)
        .expect("error while building Ondar");

    // `.run(callback)` rather than `.run(context)`: `RunEvent::Reopen` is the only way to see
    // `open Ondar.app` or a Finder double-click against the running app — LaunchServices
    // starts no second process for either, so the single-instance plugin cannot — and
    // `.run(context)` discards it. Delivered on the main thread (measured, Step 0 item 5).
    app.run(|handle, event| {
        if let tauri::RunEvent::Reopen {
            has_visible_windows,
            ..
        } = event
        {
            log::info!("reopen has_visible_windows={has_visible_windows}");
            if let Some(rect) = tray::rect(handle) {
                panel::show_at(handle, rect, panel::ShowReason::Reopen);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{RefreshOutcome, StationsEvent, forwarded};
    use ondar_stations::DirectoryState;
    use serde_json::json;

    /// Every stations event reaches the page under the name and with the payload `api.ts`
    /// listens for; `directory:state` carries the state itself, `gen` by that name. Fails if an
    /// event is dropped, renamed or sent with another's payload.
    #[test]
    fn every_stations_event_is_forwarded_with_its_payload() {
        let ready = DirectoryState::Ready {
            generation: 3,
            age_secs: 60,
            rows: 69_321,
        };
        let failed = DirectoryState::Failed {
            error: "offline".into(),
            has_directory: true,
        };
        for (ev, name, payload) in [
            (
                StationsEvent::StationsUpdated {
                    country_code: "PT".into(),
                    outcome: RefreshOutcome::Landed,
                },
                "stations:updated",
                json!({"country_code": "PT", "outcome": "landed"}),
            ),
            (
                StationsEvent::CountriesUpdated {
                    outcome: RefreshOutcome::Failed,
                },
                "countries:updated",
                json!({"outcome": "failed"}),
            ),
            (
                StationsEvent::RecentsUpdated,
                "recents:updated",
                json!(null),
            ),
            (
                StationsEvent::DirectoryState(ready),
                "directory:state",
                json!({"state": "ready", "gen": 3, "age_secs": 60, "rows": 69_321}),
            ),
            (
                StationsEvent::DirectoryState(failed),
                "directory:state",
                json!({"state": "failed", "error": "offline", "has_directory": true}),
            ),
        ] {
            assert_eq!(forwarded(ev).expect("serialises"), (name, payload));
        }
    }

    /// Pins the updater's configuration (M6-lite commit 4b) by executing the rules it stands for:
    /// the bundler makes the updater artefact (`Ondar.app.tar.gz` + `.sig`), the feed is exactly
    /// one https endpoint on `CrabNebula` Cloud that carries the three variables the plugin
    /// replaces, and the pubkey is a minisign public key (its base64 opens with
    /// `untrusted comment:`, which is `dW50cnVzdGVkIGNvbW1lbnQ6`). Fails on a second or an http
    /// endpoint, a dropped variable, a key pasted in the wrong format, or the artefact flag off.
    #[test]
    fn updater_config_names_one_https_feed_and_a_minisign_key() {
        let conf: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json"))
            .expect("tauri.conf.json parses");
        assert_eq!(
            conf["bundle"]["createUpdaterArtifacts"],
            serde_json::Value::Bool(true),
            "the bundler must produce the updater artefact"
        );
        let updater = &conf["plugins"]["updater"];
        let endpoints = updater["endpoints"]
            .as_array()
            .expect("plugins.updater.endpoints is an array");
        assert_eq!(endpoints.len(), 1, "one feed: {endpoints:?}");
        let url = endpoints[0].as_str().expect("the endpoint is a string");
        assert!(
            url.starts_with("https://cdn.crabnebula.app/update/"),
            "the feed is CrabNebula Cloud over https: {url}"
        );
        for var in ["{{target}}", "{{arch}}", "{{current_version}}"] {
            assert!(url.contains(var), "the endpoint must carry {var}: {url}");
        }
        let pubkey = updater["pubkey"]
            .as_str()
            .expect("plugins.updater.pubkey is a string");
        assert!(
            pubkey.starts_with("dW50cnVzdGVkIGNvbW1lbnQ6") && pubkey.len() > 100,
            "the pubkey is the base64 of a minisign public key file: {pubkey:?}"
        );
    }

    /// `pnpm tauri:dev` merges `tauri.dev.conf.json` over `tauri.conf.json` so the dev instance
    /// gets its own identifier — its own single-instance socket, and from M3 its own data dir —
    /// and can run beside a bundled build (M2c Step 0, case (f): with one identifier the dev
    /// instance handed off and exited). The overlay is a literal, so this executes the rule it
    /// stands for: the dev identifier is the real identifier plus `.dev`, and nothing else is
    /// overlaid. Renaming the real identifier (OPEN.md's row) without the overlay fails here.
    #[test]
    fn dev_identifier_is_the_real_identifier_plus_dev() {
        let real: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json"))
            .expect("tauri.conf.json parses");
        let dev: serde_json::Value = serde_json::from_str(include_str!("../tauri.dev.conf.json"))
            .expect("tauri.dev.conf.json parses");
        let real_id = real["identifier"]
            .as_str()
            .expect("tauri.conf.json has a string identifier");
        let dev_id = dev["identifier"]
            .as_str()
            .expect("tauri.dev.conf.json has a string identifier");
        assert_eq!(
            dev_id,
            format!("{real_id}.dev"),
            "the dev identifier must be the real one plus `.dev`"
        );
        assert_eq!(
            dev.as_object().map(serde_json::Map::len),
            Some(1),
            "the dev overlay carries the identifier and nothing else, so dev cannot silently \
             diverge from the real config"
        );
    }

    /// The three version fields, compared: `None` when they agree, else a message naming each.
    /// `conf` and `package_json` are the files' text; `cargo` is the root package's version.
    fn version_mismatch(conf: &str, package_json: &str, cargo: &str) -> Option<String> {
        let read = |text: &str, file: &str| -> String {
            let v: serde_json::Value =
                serde_json::from_str(text).unwrap_or_else(|e| panic!("{file} parses: {e}"));
            v["version"]
                .as_str()
                .unwrap_or_else(|| panic!("{file} has a string version"))
                .to_string()
        };
        let tauri = read(conf, "tauri.conf.json");
        let npm = read(package_json, "package.json");
        (tauri != cargo || npm != cargo).then(|| {
            format!(
                "versions disagree: tauri.conf.json {tauri}, package.json {npm}, Cargo.toml {cargo}"
            )
        })
    }

    /// 0.1.1 item 2 (the M6-lite review's finding): the version a release ships is written in
    /// three places — `tauri.conf.json` (what the bundle and the updater report), the root
    /// `Cargo.toml` package (`CARGO_PKG_VERSION`, the startup line's) and `package.json` — and a
    /// bump that misses one ships a release that names two versions. **What it pins:** all three
    /// are equal. **Fails if** any one is bumped alone.
    #[test]
    fn the_three_version_fields_agree() {
        assert_eq!(
            version_mismatch(
                include_str!("../tauri.conf.json"),
                include_str!("../../package.json"),
                env!("CARGO_PKG_VERSION"),
            ),
            None
        );
    }

    /// The comparison itself, on a planted mismatch, so the check above cannot pass by comparing
    /// nothing. **Fails if** `version_mismatch` stops looking at any one field.
    #[test]
    fn a_planted_version_mismatch_is_named() {
        let conf = r#"{"version": "0.1.1"}"#;
        let npm = r#"{"version": "0.1.0"}"#;
        assert_eq!(
            version_mismatch(conf, npm, "0.1.1").as_deref(),
            Some("versions disagree: tauri.conf.json 0.1.1, package.json 0.1.0, Cargo.toml 0.1.1")
        );
        assert_eq!(
            version_mismatch(npm, conf, "0.1.1").as_deref(),
            Some("versions disagree: tauri.conf.json 0.1.0, package.json 0.1.1, Cargo.toml 0.1.1")
        );
        assert!(version_mismatch(conf, conf, "0.1.0").is_some());
        assert_eq!(version_mismatch(conf, conf, "0.1.1"), None);
    }
}
