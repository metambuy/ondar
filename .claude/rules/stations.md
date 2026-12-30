---
paths:
  - "src-tauri/crates/ondar-stations/**"
  - "src-tauri/src/commands/stations.rs"
---

# Station directory rules

- **API etiquette (non-negotiable):** a `User-Agent` of `Ondar/<version>` on every request; servers
  from `all.api.radio-browser.info`'s addresses, each reverse-looked-up, through the system resolver
  (`discover.rs`, 0.1.2), with the measured fallbacks; the click endpoint
  once per play, **never retried** (a retry could be a second vote); cache countries 7 days and
  station lists 24 h, and serve the cache offline; the whole directory only when the search is opened
  or the popover shown with it open,
  at most once a week (`TTL_DIRECTORY`), with `If-None-Match` when an ETag is stored; after a failure the
  next one waits by what this one cost (`Received`, F4): nothing received (offline), no wait; cut,
  10 minutes; arrived and not usable, 24 hours; in memory. The page's row does nothing on the station
  already playing and resumes a paused one, so a double click is not two votes.
- **The DB thread never awaits the network.** Fetches run on the service's own 2-worker runtime,
  coalesced per country; stale-while-revalidate. Every fetch ends with exactly one event, and
  `landed` means the cache write succeeded, not only the fetch. `cached_stations(cc)` (the map's
  read, M4c) answers the stored list, expired or not, or `None`, and never starts a fetch.
- **The client:** no connection kept between requests (`pool_max_idle_per_host(0)`: a forgotten one
  takes a request and never answers; suspected in B6's 15 s of 2026-12-16, not shown); same-host
  retries under a 200 s budget, each attempt waiting 3 s, 8 s, then 15 s for its first byte
  (`FIRST_BYTE`: a new connection sometimes gets none, measured; the click has no such limit); an
  explicit `limit=` on every list; the truncation guard; an empty countries answer is an error. The station lists (a
  country's, the directory) are parsed as they arrive (`read_rows`, B8, 2026-12-15): never collect
  the body first. A body that breaks off is a failed attempt, retried, its rows dropped; one that
  arrives whole and is wrong is not retried.
- **The cache** (rusqlite, bundled): `user_version` migrations, idempotent; expired lists are kept
  with their age; a corrupt database is moved aside and recreated, and the app launches regardless.
- **The directory is its own file** (M5a part 2, P5 (c)): `directory.sqlite` in `app_cache_dir()`, out of
  Time Machine, attached read-only. Built fresh as `directory-next.sqlite` off the DB thread, then
  swapped in **one** DB-thread message: flush the statement cache, `DETACH`, rename, `ATTACH`, install
  the new folded index. Never written in place (freed pages would stay in the file). A staging file
  left by a quit is deleted at the next open; the folder is made again at each build; a new directory with fewer than
  35 000 **kept** rows (`MIN_DIRECTORY_ROWS`, F5) is refused before the swap; a missing or corrupt directory reads as none.
- **The no-country code is `""`** (P1), set at the landing. `country_arg` is the one validator: exactly
  `""`, or two letters once trimmed and upper-cased; anything else is `InvalidCountry`.
- **`station_by_uuid`** (what a play records and clicks) reads the country lists, the directory, the
  favourites, then the recents.
- **Ranking is Rust's:** drop broken and empty-url rows, dedupe on the folded name + url (the one
  fold, `filter::fold`: trimmed, lower-cased, NFD with the marks dropped, `’` and NBSP folded),
  sort votes → known bitrate first → clicktrend; **no cap** (M5a, 2026-12-02: the list is stored
  and listed whole; it was 750 from M3 to 0.1.4). The page never fetches, ranks, or filters by a rule of its own: its one narrowing (a dot's uuids)
  is a set Rust computed, and a search's rows are Rust's.
- **One row per station** (0.1.8, `streams.rs`): streams of one country with the same name (letters and
  digits only), the same homepage registrable domain, that domain used by at most 100 names there, and
  no two different states. The row is the best stream (known bitrate, then AAC, MP3, the rest; video
  last) in the place of the best-ranked one, with the others' uuids in `streams`. **Computed where a list
  is answered, never stored**: the lists and the directory file keep every stream, so no migration and
  no new download. The list, the search and the map's points group the same stored list by this one
  function, so their counts agree. A new reader of a stored list decides which it wants: rows (what the
  user sees) or streams (`cached_stations`, `station_by_uuid`, the placeholder rule).
- **Favourites and recents keep the stream they stored** and play it; `streams` is filled in when they
  are read, and stripped when a favourite is written.
- **The search is Rust's, and there is one** (M5a part 2, P2): `search(query, scope, limit)` answers
  the best `limit` rows (1 to 200, `MAX_SEARCH_ROWS`) whole, in their places' order, with every match
  counted (stations): those with a stream whose folded name holds the folded query (`filter::fold`, the one fold). The scope (all, a
  country, `""` for no country) narrows **before** the cut. Its `basis` is the directory, or, while
  there is none, the country's stored list, whose folded names and rows the service keeps per country (read
  from the cache only for one not yet listed). A search before the directory's index is in **waits for
  it**: the index is always built off the DB thread (it reads every stored stream). `gen` says which data was searched: the directory's
  own, or the country's landings in this process. Never a fetch: radio-browser's own search is not
  used.
- **The placeholder rule is the map's alone** (M5a, `placeholder::map_geo`): the stored list,
  `list_stations` and `search` keep every station with its `geo`; only the map's points
  drop a placeholder point's. It counts streams, so it runs before they are joined into rows. `psl` is pinned exact; a list refresh is a version bump, its own
  commit.
- With the measurement harness active the click is suppressed and the recent still recorded.
