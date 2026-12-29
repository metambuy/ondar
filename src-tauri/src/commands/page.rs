//! What went wrong in the page, for the log (0.1.7; F1's reads needed it). `src/pageErrors.ts`
//! sends each uncaught error and unhandled rejection here; the log file is what a tester sends.
//! The page leaves the text fields' content out before it sends (it alone knows it); this side
//! bounds what a broken page can write.

use std::sync::atomic::{AtomicU32, Ordering};

use tauri::State;

/// Lines per process. A page that fails in a loop says nothing new after the first few.
const MAX_LINES: u32 = 20;
/// Characters per line, the place included.
const MAX_CHARS: usize = 500;
/// Of which the place (`file:line`) takes at most this many.
const MAX_SOURCE_CHARS: usize = 100;

/// How many page errors this process has been told of. Managed state.
#[derive(Default)]
pub struct PageErrors(AtomicU32);

impl PageErrors {
    /// The line to log, or `None` past [`MAX_LINES`]: the place, then the message, on one line.
    fn line(&self, message: &str, source: &str, line: u32) -> Option<String> {
        if self.0.fetch_add(1, Ordering::Relaxed) >= MAX_LINES {
            return None;
        }
        // The file's name: a dev URL carries a query, a bundled one only the scheme and folders.
        let file = source.split(['?', '#']).next().unwrap_or_default();
        let file = file.rsplit('/').next().unwrap_or_default();
        let file: String = file.chars().take(MAX_SOURCE_CHARS).collect();
        let text = format!("{file}:{line}: {message}");
        Some(
            text.chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .take(MAX_CHARS)
                .collect(),
        )
    }
}

/// An uncaught error or unhandled rejection in the page, logged at WARN.
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "a command takes its `State` by value"
)]
pub fn page_error(errors: State<'_, PageErrors>, message: &str, source: &str, line: u32) {
    if let Some(text) = errors.line(message, source, line) {
        log::warn!("page error: {text}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cap. **Fails if** a 21st line is let through, or if fewer than 20 are.
    #[test]
    fn twenty_page_errors_are_logged_and_no_more() {
        let errors = PageErrors::default();
        let logged = (0..50)
            .filter(|_| errors.line("boom", "a.js", 1).is_some())
            .count();
        assert_eq!(logged, 20);
    }

    /// The cut and the shape. **What it pins:** the file's name without its URL's folders and
    /// query, the line, the message; one line whatever the message holds; 500 characters at most,
    /// counted as characters, with the place kept however long the message or the source. **Fails
    /// if** the cut is by bytes (it would panic inside the `é`), if the place comes after the cut
    /// message, or if a newline reaches the log.
    #[test]
    fn a_page_error_is_one_line_of_at_most_500_characters() {
        let errors = PageErrors::default();
        assert_eq!(
            errors.line(
                "TypeError: x\nis undefined",
                "tauri://localhost/assets/panel-1a.js?t=9",
                12
            ),
            Some("panel-1a.js:12: TypeError: x is undefined".into())
        );
        let long = errors.line(&"é".repeat(9_000), "a.js", 3).unwrap();
        assert_eq!(long.chars().count(), 500);
        assert!(long.starts_with("a.js:3: é"), "{long}");
        let source = errors.line("boom", &"s".repeat(9_000), 3).unwrap();
        assert!(source.ends_with(":3: boom"), "{source}");
    }
}
