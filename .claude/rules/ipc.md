---
paths:
  - "src-tauri/src/commands/**"
  - "src-tauri/src/lib.rs"
  - "src/api.ts"
  - "src/bindings/**"
  - "src-tauri/crates/ondar-audio/src/types.rs"
  - "src-tauri/crates/ondar-stations/src/model.rs"
---

# The IPC contract

`src/api.ts` wraps every command and event; nothing else imports `@tauri-apps/api` (ESLint's
`no-restricted-imports` refuses it elsewhere, `eslint.config.js`). Event names are
defined once, in `lib.rs::events`, and the shell's forwarder emits them (and hands a `Started`
station id to the stations service). No boundary type is typed by hand in TS: ts-rs generates them.

**Audio** (`commands/audio.rs`): three groups, and the group decides what a return value means.

| Group | Commands | Return |
|---|---|---|
| Channel message | `play(station)`, `set_volume` | `Result` = argument validation only, never a playback outcome (that is an event) |
| Channel message | `pause`, `resume`, `stop` | `()` |
| Direct engine access | `set_eq_gain`, `get_eq`, `get_playback_state`, `get_station` | `set_eq_gain` validates; the getters return data |

**The station playing is Rust's** (M5e1): `play(station)` goes through `now_playing::play`, which
stores the `Station` and sends its `Play` under one lock, then emits `playback:station`; a media
key takes the same path. The page mirrors `playback:station` and `get_station` (on mount, `null`
before the first play) and never names the row it clicked.

**A media key or a headset's button** (`now_playing::on_remote`, merge B): the shell decides only
whether a Toggle or a Play with nothing under way (`Idle`, `Error`) replays the station playing;
every other press goes to the engine as `Pause`, `Resume` or `TogglePlayPause`, and the engine
resolves it on its own thread. A Pause counts in every state with a session, from every source; the
transport's Pause is enabled in all of them.

EQ changes are **not** ordered against `play`/`stop`: gains live on the engine handle and outlive
any session.

**Panel** (`commands/panel.rs`), never touching the engine: `panel_escape`, `panel_set_expanded`
(Rust lays out, applies or refuses), `panel_layout_committed(generation)` (the D3 round trip: Rust
completes a show or resize only when the page reports the generation; a 250 ms fallback, and
`trigger=fallback` on a healthy page is a defect), `panel_view_back`, `get_panel_layout`.

**Page errors** (`commands/page.rs`, `src/pageErrors.ts`): `page_error(message, source, line)` logs an
uncaught error or unhandled rejection at WARN, one line cut to 500 characters, 20 per process. The
page takes the text fields' content out first and sends a command's rejection by its code alone.

**Stations** (`commands/stations.rs`), all `async` messages to the service's DB thread:
`list_countries`, `list_stations`, `search(query, scope, limit)` (M5a part 2: the best rows
whole, at most 200, every match counted, with their `basis` and `gen`; never a fetch),
`directory_ensure` (the search field opened: fetch the directory if it is missing or a week old;
answers the state at once), `directory_state` (the mount read), `list_favourites`,
`add_favourite`, `remove_favourites(uuids)` (one station's streams), `list_recents`. A `Station` is the
stream a row shows and plays; `streams` names its station's others (absent when none), so the page knows
the station whichever of them plays (`panel/station.ts`). Lists carry provenance (`source`, `fetched_at`, `age_secs`,
`refreshing`); an expired list is served at once while Rust refreshes it, and only a missing one
waits, bounded by the client's 200 s budget. Errors are `{ code, message }`, and the code alone
picks the page's sentence (`words.ts`): `stations_unreachable` (nothing cached and no server answered),
`stations` (it answered, but not with a usable list), `stations_data` (our cache or service failed),
`no_directory` (the no-country list with no directory), or `invalid_argument`. Rust
records a play itself; the page never fetches or ranks, and filters only by a uuid set Rust answered
(the dot filter, below).

**Map** (`commands/map.rs`): `map_select(code)`, `map_pull(inputs)` and `map_hit(pt)`. Replies, not
events; every reply carries `seq`, and the page draws one only if it is newer than the frame on
screen. `no_map`, `no_country` (`map_select("")`: no gather), `unavailable`, `no_band` are replies,
not errors; `map_pull` is always `Ok`. The band is the one Rust laid out, never the page's. `map_select` frames at once with no dots; the
stored list (`cached_stations`, never a fetch) is gathered in a spawned task that re-checks the
selection under the session lock, installs the dots and emits `map:changed` (no payload; the page
pulls, the view is kept); a `stations:updated` `landed` for the selected country does the same.
`map_hit(pt)` answers the newest frame's nearest dot within `r + 2` pt (`MapHit`) or `null`; a click
never plays. The page narrows the list to the hit's uuids (`Panel`'s `dotFilter`, view state), to rows Rust
ranked; a search shows its own rows (`search`) in the list's place, and the two are never on
together: opening the search clears the dot filter, a dot click
closes the search. **Esc** closes the search if it is open, otherwise clears the dot filter if one
is set (transport pane), otherwise calls `panel_escape`; `panel_escape` itself is unchanged.

**Updater** (`commands/updater.rs`): `update_install`, `async`, no arguments. Rust holds the update
its launch check found; a success never answers (the app restarts), a failure is
`{ code: "updater", message }` (no update pending, or the plugin's download, signature or install
error, logged at ERROR). The page never checks the feed, compares versions or restarts.

**Events:** `playback:state`, `playback:stream_info`, `playback:metadata`, `playback:reconnect`,
`playback:station` (a `Station`, on every play; never cleared),
`stations:updated` and `countries:updated` (`outcome` `landed` → re-request; `failed` → keep the
list, clear `refreshing`, do **not** re-request), `directory:state` (a `DirectoryState`, once per directory
fetch, at its end; it is also the no-country list's `ready` → re-request, `failed` → clear), `recents:updated`, `panel:layout` (a
`PanelLayout`; the page mirrors it and computes none of it), `map:changed` (no payload: pull),
`update:available` (an `UpdateAvailable { version, notes }`, only when the launch check found a
newer version; the page shows the line and reports the click).
