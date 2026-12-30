//! The crate's one test logger: a process has one, and two tests read what was logged.

use std::sync::{Mutex, Once};

use crate::sync::lock;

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

/// From here on every WARN of this process is kept.
pub(crate) fn capture() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        log::set_logger(&WARNINGS).expect("the crate's only test logger");
        log::set_max_level(log::LevelFilter::Warn);
    });
}

/// The WARN lines that hold `text`; other tests log at the same time, so it must be this test's own.
pub(crate) fn warnings_with(text: &str) -> Vec<String> {
    lock(&WARNINGS.0)
        .iter()
        .filter(|l| l.contains(text))
        .cloned()
        .collect()
}
