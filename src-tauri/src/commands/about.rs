//! The About pane's two buttons (0.1.8, part B). Each opens one fixed thing outside the app, named
//! here: neither command takes an argument, so the page can never choose what is opened.

use objc2_app_kit::NSWorkspace;
use objc2_foundation::{NSString, NSURL};
use tauri::path::BaseDirectory;
use tauri::{AppHandle, Manager};

/// Where a problem is reported: the repository's issues, public.
const REPORT_URL: &str = "https://github.com/metambuy/ondar/issues";

/// The licences of everything the app includes, in the bundle's resources
/// (`scripts/licences.py` writes it, `tauri.conf.json` ships it under this name).
const LICENCES: &str = "licences.txt";

/// "Report a problem": the issues page, in the user's browser.
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "tauri::command takes AppHandle by value"
)]
pub fn report_problem(app: AppHandle) {
    open(&app, REPORT_URL.to_string(), || {
        NSURL::URLWithString(&NSString::from_str(REPORT_URL))
    });
}

/// "Licences": the bundled text, in the user's text editor.
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "tauri::command takes AppHandle by value"
)]
pub fn open_licences(app: AppHandle) {
    match app.path().resolve(LICENCES, BaseDirectory::Resource) {
        Ok(path) if path.is_file() => {
            let path = path.to_string_lossy().into_owned();
            open(&app, path.clone(), move || {
                Some(NSURL::fileURLWithPath(&NSString::from_str(&path)))
            });
        }
        Ok(path) => log::warn!("licences not opened: no file at {}", path.display()),
        Err(e) => log::warn!("licences not opened: {e}"),
    }
}

/// Opens `url` with the app macOS chose for it, on the main thread; a refusal is one WARN.
fn open(
    app: &AppHandle,
    what: String,
    url: impl FnOnce() -> Option<objc2::rc::Retained<NSURL>> + Send + 'static,
) {
    let hop = app.run_on_main_thread(move || {
        let opened = url().is_some_and(|url| NSWorkspace::sharedWorkspace().openURL(&url));
        if opened {
            log::info!("opened {what}");
        } else {
            log::warn!("not opened: {what}");
        }
    });
    if let Err(e) = hop {
        log::warn!("not opened: main-thread hop failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The button opens this repository's issues over https and nothing else. Fails if the address
    /// is edited to another scheme, host or repository.
    #[test]
    fn a_problem_is_reported_on_our_own_issues_page() {
        assert_eq!(REPORT_URL, concat!(env!("CARGO_PKG_REPOSITORY"), "/issues"));
        assert!(REPORT_URL.starts_with("https://github.com/"));
    }

    /// The file the button opens is the one the bundle ships. Fails if `tauri.conf.json` stops
    /// shipping it or ships it under another name, when the button would do nothing in the app.
    #[test]
    fn the_licences_are_bundled_under_the_name_the_button_opens() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../../tauri.conf.json")).unwrap();
        assert_eq!(
            conf["bundle"]["resources"]["resources/licences.txt"],
            LICENCES
        );
    }
}
