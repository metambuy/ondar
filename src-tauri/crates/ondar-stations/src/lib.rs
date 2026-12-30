//! The station directory: radio-browser.info as Ondar sees it.
//!
//! No Tauri dependency, so everything here is unit-testable with `cargo test --workspace`.
//! The shell wires commands and events around [`model`]'s types.
//!
//! What the M3 Step 0 census (2026-09-21, `_handover/m3-step0-report.md`) established and
//! this crate is built on: one API server; `bycountrycodeexact` truncates silently at 1000
//! without an explicit `limit`; `hidebroken=true` *is* the `lastcheckok == 1` filter; a zero
//! bitrate is "unknown", not "broken" (kept, sorted last); no per-country cap since M5a (it was
//! 750 from M3 to 0.1.4).
// Every public item says what it is for (M5a commit 9; the M5 rule, BUILD_PLAN: each crate
// flips when a phase touches it).
#![deny(missing_docs)]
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

pub mod cache;
pub mod client;
pub mod country_table;
pub mod directory;
pub mod directory_file;
pub mod discover;
pub mod filter;
pub mod model;
pub mod normalise;
pub mod placeholder;
pub mod service;
pub mod store;
pub mod streams;
mod sync;
#[cfg(test)]
mod test_log;

pub use client::ClientError;
pub use model::{
    CacheSource, Codec, Country, DirectoryState, ListedCountries, ListedStations, SearchBasis,
    SearchResult, SearchScope, Station,
};
pub use service::{Event, EventSink, ServiceError, StationsHandle, StationsService};
