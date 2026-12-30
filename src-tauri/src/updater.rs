//! The in-app update (M6-lite commit 4b). One check a few seconds after start and one a day while
//! Ondar runs (0.1.7), in Rust; the page renders one line from the `update:available` event and reports a click with
//! `update_install`, which downloads, verifies and swaps the bundle (`tauri-plugin-updater`
//! 2.13.3) and restarts the app. The page decides nothing: not whether to check, not what
//! version it runs, not whether the install worked (a failure is the command's `Err`; a success
//! never returns). A failed check is a `warn!` and nothing on screen (ONDAR.md, "Updater").
//!
//! Debug builds skip the check unless `ONDAR_UPDATE_CHECK=1`: `pnpm tauri:dev` is not a tester,
//! and the dev loop must not depend on the feed. Both paths are logged.

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_updater::{Update, UpdaterExt};

use crate::error::OndarError;
use crate::events;

/// How long after `setup` the check runs: after the tray, the panel and the first station list,
/// so a slow feed never delays what a launch is for.
pub const CHECK_DELAY: Duration = Duration::from_secs(5);

/// How often a running Ondar asks whether a check is due. Slept on the monotonic clock, which
/// stops with the Mac, so a check that came due during a sleep runs within an awake hour.
const CHECK_TICK: Duration = Duration::from_hours(1);

/// Between two checks, in wall-clock time from the start of the last attempt, so sleep counts.
/// A failed check waits it out too.
const CHECK_EVERY: Duration = Duration::from_hours(24);

/// A check that has not answered by now has failed. The plugin sets no timeout of its own, and one
/// hung request (a network that went away mid-answer) would end the daily checks.
const CHECK_TIMEOUT: Duration = Duration::from_secs(60);

/// Download progress is logged once per this many bytes, not per chunk.
const LOG_EVERY_BYTES: usize = 1 << 20;

/// Payload of `update:available`: the version announced and its notes (empty when the feed
/// carries none). The page renders it as the update button's label (`UpdateLine.tsx`).
#[derive(Clone, serde::Serialize, ts_rs::TS)]
#[ts(export)]
pub struct UpdateAvailable {
    pub version: String,
    pub notes: String,
}

/// The update offered and whether one is being installed. Two facts: nothing is `pending` both
/// during an install and when no check has found anything. Generic because a plugin `Update`
/// cannot be built in a test.
struct Offer<U> {
    pending: Option<U>,
    installing: bool,
}

impl<U> Offer<U> {
    const fn new() -> Self {
        Self {
            pending: None,
            installing: false,
        }
    }

    /// Keeps what a check found. `false` while an install runs (the click came during the check):
    /// the update is dropped and the page must not be told.
    fn found(&mut self, update: U) -> bool {
        if self.installing {
            return false;
        }
        self.pending = Some(update);
        true
    }

    /// The update to install, or `None` with nothing offered.
    fn begin_install(&mut self) -> Option<U> {
        let update = self.pending.take()?;
        self.installing = true;
        Some(update)
    }

    /// The install failed: the update is offered again, for a retry.
    fn install_failed(&mut self, update: U) {
        self.installing = false;
        self.pending = Some(update);
    }
}

/// Managed state for the check and the command.
pub struct UpdateState(Mutex<Offer<Update>>);

impl UpdateState {
    fn offer(&self) -> MutexGuard<'_, Offer<Update>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Whether to check now: never during an install, at once when none has been tried, then
/// [`CHECK_EVERY`] after the last attempt. A clock set back to before it is due as well: waiting
/// for the old time to come round could take for ever, and the attempt sets `last` anew.
fn check_due(now: SystemTime, last: Option<SystemTime>, installing: bool) -> bool {
    !installing
        && last.is_none_or(|last| {
            now.duration_since(last)
                .map_or(true, |since| since >= CHECK_EVERY)
        })
}

/// Whether a release is offered: newer than the running version, and than the one offered already.
fn supersedes<V: Ord>(release: &V, current: &V, offered: Option<&V>) -> bool {
    release > current && offered.is_none_or(|offered| release > offered)
}

/// Whether this launch checks the feed: always in a release build; in a debug build only with
/// `ONDAR_UPDATE_CHECK=1`.
pub fn check_enabled() -> bool {
    if cfg!(debug_assertions) {
        std::env::var("ONDAR_UPDATE_CHECK").is_ok_and(|v| v == "1")
    } else {
        true
    }
}

/// Manages the state and schedules the checks. Called from `setup`, once.
pub fn setup(app: &AppHandle) {
    app.manage(UpdateState(Mutex::new(Offer::new())));
    if !check_enabled() {
        log::info!("update check skipped: debug build without ONDAR_UPDATE_CHECK=1");
        return;
    }
    log::info!(
        "update check scheduled in {} s, then every {} h (version {})",
        CHECK_DELAY.as_secs(),
        CHECK_EVERY.as_secs() / 3600,
        env!("CARGO_PKG_VERSION")
    );
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(CHECK_DELAY).await;
        let mut last = None;
        loop {
            let now = SystemTime::now();
            let installing = app.state::<UpdateState>().offer().installing;
            if check_due(now, last, installing) {
                last = Some(now);
                check(&app).await;
            }
            tokio::time::sleep(CHECK_TICK).await;
        }
    });
}

/// The check. The builder is pre-filled from `tauri.conf.json` (`plugins.updater`: the endpoint
/// with `{{target}}`, `{{arch}}` and `{{current_version}}` replaced by the plugin, and the
/// pubkey). `Ok(Some)` stores the update and tells the page; `Ok(None)` (204, or nothing newer
/// than the running version and the one offered already) and `Err` are log lines only.
async fn check(app: &AppHandle) {
    let state = app.state::<UpdateState>();
    let offered = state.offer().pending.as_ref().map(|u| u.version.clone());
    let known = offered.clone();
    let updater = match app
        .updater_builder()
        .version_comparator(move |current, release| {
            let offered = offered.as_deref().and_then(|v| v.parse().ok());
            supersedes(&release.version, &current, offered.as_ref())
        })
        .build()
    {
        Ok(u) => u,
        Err(e) => {
            log::warn!("update check not run: {e}");
            return;
        }
    };
    let Ok(answer) = tokio::time::timeout(CHECK_TIMEOUT, updater.check()).await else {
        log::warn!(
            "update check failed: no answer in {} s",
            CHECK_TIMEOUT.as_secs()
        );
        return;
    };
    match answer {
        Ok(Some(update)) => {
            log::info!(
                "update available: {} (running {})",
                update.version,
                update.current_version
            );
            let payload = UpdateAvailable {
                version: update.version.clone(),
                notes: update.body.clone().unwrap_or_default(),
            };
            if !state.offer().found(update) {
                log::info!(
                    "an update is being installed; the one just found waits for the restart"
                );
                return;
            }
            if let Err(e) = app.emit(events::UPDATE_AVAILABLE, payload) {
                log::warn!("failed to emit {}: {e}", events::UPDATE_AVAILABLE);
            }
        }
        Ok(None) => match known {
            Some(v) => log::info!("no update newer than {v}, already offered"),
            None => log::info!("no update: {} is current", env!("CARGO_PKG_VERSION")),
        },
        Err(e) => log::warn!("update check failed: {e}"),
    }
}

/// The install, for the `update_install` command: download (progress logged per MiB), verify
/// the signature, swap the bundle in place, restart. Returns only on failure: no pending update
/// (`code: "updater"`), or the plugin's error, logged at ERROR with the update kept for a retry.
/// `AppHandle::restart` from this task (the async runtime, not the main thread) requests an
/// exit with `RESTART_EXIT_CODE`; the run loop exits, relaunches the bundle and ends the
/// process (tauri 2.12.3 `app.rs:606-629`, measured with `ONDAR_MEASURE_RESTART`).
pub async fn install(app: &AppHandle) -> Result<(), OndarError> {
    let state = app.state::<UpdateState>();
    let Some(update) = state.offer().begin_install() else {
        return Err(OndarError::Updater("no update pending".into()));
    };
    log::info!(
        "update install: {} from {}",
        update.version,
        update.download_url
    );
    let mut received = 0usize;
    let mut logged = 0usize;
    let result = update
        .download_and_install(
            |chunk, total| {
                received += chunk;
                if received - logged >= LOG_EVERY_BYTES {
                    logged = received;
                    log::debug!("update download {received} of {total:?} bytes");
                }
            },
            || log::info!("update downloaded; installing"),
        )
        .await;
    match result {
        Ok(()) => {
            log::info!("update installed; restarting");
            app.restart()
        }
        Err(e) => {
            log::error!("update install failed: {e}");
            state.offer().install_failed(update);
            Err(OndarError::Updater(e.to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_hours(1);

    /// When a check is due, on an injected clock. **What it pins:** the first at once; the next not
    /// before 24 h from the last attempt and at 24 h; hours asleep count, the gap being wall-clock
    /// time; none during an install, however long since the last; a clock set back does not
    /// silence the checks. **Fails if** the limit moves by a second either way, if `installing` is
    /// not asked, or if a `last` in the future waits.
    #[test]
    fn a_check_is_due_a_day_after_the_last_attempt_and_never_during_an_install() {
        let t = SystemTime::UNIX_EPOCH + Duration::from_hours(500_000);
        let second = Duration::from_secs(1);
        assert!(check_due(t, None, false));
        assert!(!check_due(t + HOUR, Some(t), false));
        assert!(!check_due(t + 24 * HOUR - second, Some(t), false));
        assert!(check_due(t + 24 * HOUR, Some(t), false));
        assert!(check_due(t + 72 * HOUR, Some(t), false));
        assert!(!check_due(t + 72 * HOUR, Some(t), true));
        assert!(!check_due(t, None, true));
        assert!(check_due(t - HOUR, Some(t), false));
    }

    /// An update on offer is replaced only by a newer one. **Fails if** the same version is
    /// announced again (it would reset the page's "Update failed" line every day), if an older
    /// one replaces it, or if the running version is offered with nothing on offer.
    #[test]
    fn only_a_newer_release_replaces_the_one_offered() {
        assert!(supersedes(&8, &7, None));
        assert!(!supersedes(&7, &7, None));
        assert!(!supersedes(&8, &7, Some(&8)));
        assert!(!supersedes(&8, &7, Some(&9)));
        assert!(supersedes(&9, &7, Some(&8)));
    }

    /// The install's flag. **What it pins:** a click with nothing offered starts no install; during
    /// one a found update is refused, so the page keeps saying "Updating…"; a failure offers the
    /// same update again and lets checks run. **Fails if** `installing` is read off `pending`
    /// (the first line would block every check), or not lowered on the failure.
    #[test]
    fn an_install_refuses_what_a_check_finds_until_it_fails() {
        let mut offer = Offer::new();
        assert_eq!(offer.begin_install(), None);
        assert!(!offer.installing);
        assert!(offer.found("0.1.8"));
        assert_eq!(offer.begin_install(), Some("0.1.8"));
        assert!(offer.installing);
        assert!(!offer.found("0.1.9"));
        assert_eq!(offer.pending, None);
        offer.install_failed("0.1.8");
        assert!(!offer.installing);
        assert_eq!(offer.pending, Some("0.1.8"));
    }
}
