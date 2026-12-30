// The popover's root view. Mirrors Rust's `panel:layout` — which pane is showing, which height
// state the popover is in, how tall it is in points, and whether it may expand — hosts the expand
// control and the placeholder for the expanded pane, and reports Escape to Rust. It decides none
// of it: the height comes from Rust (decision D1 — "expanded" is a function of the display), and
// a click on the control is a report, answered by the next `panel:layout`.
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { audio, onDirectoryState, onPanelLayout, onStation, panel, stations } from "../api";
import type { Country, DirectoryState, MapHit, PanelLayout, PanelView, Station } from "../api";
import { markKey, measureMode, measureParam, report, reportBlocks, rowToClick } from "../measure";
import About from "./About";
import CountryControl from "./CountryControl";
import { hasDirectory } from "./directory";
import MapPane from "./MapPane";
import NowPlaying from "./NowPlaying";
import styles from "./panel.module.css";
import type { ListSource } from "./source";
import { streamsOf } from "./station";
import StationList from "./StationList";
import Transport from "./Transport";
import UpdateLine from "./UpdateLine";

// The measurement harness's mount cycle (`?measure=perf&m=mount`): the list mounted fresh
// every 3 s from +10 s, five times, so `StationList` reports its four marks per mount.
// B3's cycle (`?measure=perf&m=search&q=r`, M5a commit 7): the search opened with the query every
// 3 s from +10 s, five times, and closed after 2 s, so `StationList` reports each search's marks.
// M5a part 2 (B7): `reps=`, `period=` and `up=` (ms) override the cycle, so samples can be dense
// across a directory refresh; `scope=country` limits the search to the country (the toggle on).
function cycle(): { reps: number; firstMs: number; periodMs: number; upMs: number } {
  const num = (k: string, d: number) => {
    const v = Number(measureParam(k));
    return measureParam(k) !== null && Number.isFinite(v) && v > 0 ? v : d;
  };
  return { reps: num("reps", 5), firstMs: 10_000, periodMs: num("period", 3_000), upMs: num("up", 2_000) };
}

/** A key that types into the search when pressed outside a field (M5a commit 7; F2): it opens the
 * search, or goes to the field of an open one. One printable character, not Space (a row's activation), with no modifier but Shift. */
function typesIntoSearch(e: KeyboardEvent): boolean {
  if (e.key.length !== 1 || e.key === " " || e.metaKey || e.ctrlKey || e.altKey) return false;
  const t = e.target;
  return !(t instanceof HTMLInputElement || t instanceof HTMLSelectElement || t instanceof HTMLTextAreaElement);
}

export default function Panel() {
  // What Rust last laid out. `null` until the getter answers; the control is disabled meanwhile.
  const [layout, setLayout] = useState<PanelLayout | null>(null);
  // Rust asserts the view on every show (About for the tray menu's About item, the transport
  // for everything else), so About never outlives a hide. Back is the one local transition: a
  // choice made inside an already-shown popover, re-asserted by Rust on the next show anyway —
  // and reported to Rust, because every later layout event carries the pane too
  // (`/code-review` C1, 2026-09-18: without the report, Expand after Back re-asserted About).
  const [view, setView] = useState<PanelView>("transport");
  // The pane on screen, for the Esc listener (registered once): in About, Esc hides (D8).
  const viewRef = useRef<PanelView>("transport");
  useLayoutEffect(() => {
    viewRef.current = view;
  }, [view]);
  // The window's own height, as the webview sees it — view state, read on `resize`.
  const [windowHeight, setWindowHeight] = useState(window.innerHeight);
  // The newest generation applied, so an older layout arriving late is ignored (below).
  const newestGeneration = useRef(-1);
  // What the list shows — the selected country, or with ★ on the favourites and recents
  // (`source.ts`): shared by the country control, the station list and (M4) the map, so it
  // lives here, not in either. The country is kept while ★ is on, so ★ off returns to it.
  // Not persisted yet — a launch starts on PT (the dev list's default, kept until Rust
  // remembers the choice). The measurement harness may name a country.
  const [country, setCountry] = useState(measureParam("cc") ?? "PT");
  const [mine, setMine] = useState(false);
  // The countries' names, from the control's list (MT's line and the map's label name the
  // country); empty until the list answers, and then the code stands in.
  const [names, setNames] = useState<Map<string, string>>(new Map());
  const onCountries = useCallback((items: Country[]) => setNames(new Map(items.map((c) => [c.code, c.name]))), []);
  // The map dot whose stations the list is narrowed to (M4c, decision 3): view state from
  // `map_hit`'s answer. Cleared by the chip, Esc, a country change and ★ on. Mirrored in a ref
  // for the Esc listener, which is registered once and would otherwise read the mount's `null`.
  const [dotFilter, setDotFilterState] = useState<MapHit | null>(null);
  const dotFilterRef = useRef<MapHit | null>(null);
  const setDotFilter = useCallback((f: MapHit | null) => {
    dotFilterRef.current = f;
    setDotFilterState(f);
  }, []);
  // The search (M5a commit 7): open, and its query; mirrored in a ref for the key listener. One
  // narrowing at a time, both ways: opening it clears the dot filter, a dot hit closes it. Opening
  // it turns ★ off. `listFailed`: the country has no list (offline, nothing cached); with no
  // directory either there is nothing to search, and the field opens disabled.
  const [searchOpen, setSearchOpenState] = useState(false);
  const searchOpenRef = useRef(false);
  const [query, setQuery] = useState("");
  const searchField = useRef<HTMLInputElement>(null);
  const countrySelect = useRef<HTMLSelectElement>(null);
  // Where the focus goes when it has nowhere left in the list: the select, or the search field
  // that stands in its place.
  const focusCountry = useCallback(() => (searchField.current ?? countrySelect.current)?.focus(), []);
  const [listFailed, setListFailed] = useState(false);
  // M5a part 2: the directory as Rust last reported it, the `gen` of the last one ready (a fetch
  // running or failed names none), and whether the search is limited to the selected country. The
  // state comes by an event and by two calls (the mount read, and `directoryEnsure` when the field
  // opens and on a show with it open), with no order between the channels: a call's answer is taken only if no event came
  // since it was made, as an event is the end of a fetch and the answer may be from before it.
  const [directory, setDirectory] = useState<DirectoryState | null>(null);
  const [directoryGen, setDirectoryGen] = useState<number | null>(null);
  const [countryOnly, setCountryOnly] = useState(measureParam("scope") === "country");
  const directoryEvents = useRef(0);
  const takeDirectory = useCallback((s: DirectoryState) => {
    setDirectory(s);
    if (s.state === "ready") setDirectoryGen(s.gen);
  }, []);
  const askDirectory = useCallback(
    (ask: () => Promise<DirectoryState>) => {
      const at = directoryEvents.current;
      ask().then(
        (s) => {
          if (directoryEvents.current === at) takeDirectory(s);
        },
        () => {},
      );
    },
    [takeDirectory],
  );
  useEffect(() => {
    const unlisten = onDirectoryState((s) => {
      directoryEvents.current += 1;
      takeDirectory(s);
    });
    askDirectory(stations.directoryState);
    return () => {
      unlisten.then((un) => un());
    };
  }, [askDirectory, takeDirectory]);
  const openSearch = useCallback(
    (seed: string) => {
      searchOpenRef.current = true;
      setSearchOpenState(true);
      setQuery(seed);
      setDotFilter(null);
      setMine(false);
      // Rust decides whether this fetches: only with no directory, or one a week old.
      askDirectory(stations.directoryEnsure);
    },
    [setDotFilter, askDirectory],
  );
  const closeSearch = useCallback(() => {
    searchOpenRef.current = false;
    setSearchOpenState(false);
    setQuery("");
  }, []);
  // A country chosen, in the select or by the switching click (M5a part 2): ★ goes off and a dot
  // filter clears; an open search stays as it is.
  const selectCountry = useCallback(
    (cc: string) => {
      setCountry(cc);
      setMine(false);
      setDotFilter(null);
    },
    [setDotFilter],
  );
  const source = useMemo<ListSource>(
    () => (mine ? { kind: "mine" } : { kind: "country", cc: country }),
    [mine, country],
  );
  // Counts effective shows. The lists re-request on every show (an expired list is refreshed
  // by the service only when asked for again — M3a acceptance item 6, carried to M3b). The
  // getter's answer on mount is generation 0 and is not a show, so the mount request is the
  // effects' own first run, not a bump.
  const [showGeneration, setShowGeneration] = useState(0);
  // A show with the search still open asks for the directory again, as opening it does: opened
  // offline, it starts the download once reconnected (the review's F6). Rust decides whether it
  // fetches.
  useEffect(() => {
    if (showGeneration > 0 && searchOpenRef.current) askDirectory(stations.directoryEnsure);
  }, [showGeneration, askDirectory]);
  // The station playing, as Rust holds it (M5e1, decision 5): mirrored from `playback:station`
  // and the `get_station` mount read, never set by a click — a media key can play a station with
  // the popover closed. Whether anything is audible is Rust's too (`playback:state`).
  const [playing, setPlaying] = useState<Station | null>(null);
  // The favourites' uuids, from Rust, so Now Playing's ★ shows the playing station's state;
  // re-read on every show and after every toggle. `storeGeneration` tells the list.
  const [favourites, setFavourites] = useState<Set<string>>(new Set());
  const [storeGeneration, setStoreGeneration] = useState(0);
  // The harness (perf mode): which mount repetition is up (0 = the list is mounted normally;
  // in `m=mount` it starts unmounted and cycles), and when the last layout event arrived.
  const [mountRep, setMountRep] = useState(0);
  const [listMounted, setListMounted] = useState(!(measureMode() === "perf" && measureParam("m") === "mount"));
  const layoutAt = useRef<{ generation: number; at: number } | null>(null);

  useEffect(() => {
    // One entry point for both channels. The getter's answer and the event are separate IPC
    // channels with no ordering between them, so a getter answered before a request but delivered
    // after that request's event would roll the page back to the older layout, and its commit
    // report would be a no-op while the newer generation waited for the fallback
    // (`/code-review` C4). Generations only grow, so a layout older than the one held is ignored.
    const apply = (l: PanelLayout) => {
      if (l.generation < newestGeneration.current) return;
      newestGeneration.current = l.generation;
      layoutAt.current = { generation: l.generation, at: performance.now() };
      setLayout(l);
      setView(l.view);
      // On a show the hidden panel's frame is already at `l.height`, and a hidden WKWebView fires
      // no `resize`, so the last reading is whatever the window was when it was last visible —
      // taller, after a show on a shorter display or after a cancelled collapse. Take Rust's word
      // for it (`/code-review` C2). On a resize the window has not changed yet; leave it.
      if (l.transition === "show") {
        setWindowHeight(l.height);
        if (l.generation > 0) setShowGeneration((g) => g + 1);
      }
    };
    const unlisten = onPanelLayout(apply);
    // An emit before this listener existed was dropped by Tauri, so ask for the current layout.
    panel.getLayout().then(apply);
    return () => {
      unlisten.then((un) => un());
    };
  }, []);

  useEffect(() => {
    // The getter can answer after an event it predates; an event is always the newer, so the
    // getter's answer is taken only while no event has arrived. `get_station` cannot fail in
    // Rust, only the IPC can; then Now Playing waits for the next `playback:station`.
    let cancelled = false;
    let evented = false;
    const unlisten = onStation((s) => {
      evented = true;
      setPlaying(s);
    });
    audio.getStation().then(
      (s) => {
        if (!cancelled && !evented && s !== null) setPlaying(s);
      },
      () => {},
    );
    return () => {
      cancelled = true;
      unlisten.then((un) => un());
    };
  }, []);

  useEffect(() => {
    let cancelled = false;
    stations.listFavourites().then(
      (f) => {
        if (!cancelled) setFavourites(new Set(f.map((s) => s.uuid)));
      },
      () => {},
    );
    return () => {
      cancelled = true;
    };
  }, [showGeneration, storeGeneration]);

  // The station playing is a favourite if any of its streams is (0.1.8); the star takes those off.
  const playingStreams = useMemo(() => (playing === null ? [] : streamsOf(playing)), [playing]);
  const starred = playingStreams.filter((uuid) => favourites.has(uuid));
  const toggleFavourite = () => {
    if (playing === null) return;
    const done = () => setStoreGeneration((g) => g + 1);
    if (starred.length > 0) void stations.removeFavourites(starred).then(done, done);
    else void stations.addFavourite(playing).then(done, done);
  };

  useEffect(() => {
    const onResize = () => setWindowHeight(window.innerHeight);
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  }, []);

  // The root's height is the larger of the height Rust laid out and the window's own — not
  // `100%`, and not the event alone. On an expand the root grows to the target before the window
  // does, so the expanded pane is laid out when the new band appears; on a collapse it stays at
  // the window's height until the window has shrunk, so no band of bare material opens inside a
  // still-tall window. The value is Rust's, so it is not a style literal (`check-tokens.sh`).
  const rootHeight = Math.max(layout?.height ?? 0, windowHeight);
  // A layout effect, so the variable is in place before anything can paint this render.
  useLayoutEffect(() => {
    document.documentElement.style.setProperty("--panel-height", `${rootHeight}px`);
  }, [rootHeight]);

  // The round trip's report (decision D3): once the render that used this layout is committed,
  // tell Rust, which orders a pending show in or changes the frame then. An effect keyed on the
  // generation, not `requestAnimationFrame`: a hidden WKWebView runs no rendering updates, so an
  // rAF report would never arrive for a show. Rust ignores a generation that is no longer pending.
  // Generation 0 is the getter's answer before any show — never pending, so not reported
  // (`/code-review` C7: it logged an `effective=false` line at every mount).
  const generation = layout?.generation;
  useEffect(() => {
    if (generation !== undefined && generation > 0) void panel.layoutCommitted(generation);
    // The measurement harness (debug builds under `?measure=…` only), `src/measure.ts`: under
    // `fit`, every block's box at this commit; under `perf`, how long this commit took from the
    // layout event's arrival — the page's share of the show's `after_ms`.
    if (measureMode() === "fit") reportBlocks(document, { trigger: "layout", generation });
    if (measureMode() === "perf" && generation !== undefined && generation > 0) {
      const at = layoutAt.current;
      report("layout_commit", {
        generation,
        commit_ms: at !== null && at.generation === generation ? performance.now() - at.at : -1,
      });
    }
  }, [generation]);

  // The harness's mount cycle: five fresh mounts, two seconds up and one down each.
  useEffect(() => {
    if (measureMode() !== "perf" || measureParam("m") !== "mount") return;
    const c = cycle();
    const timers: ReturnType<typeof setTimeout>[] = [];
    for (let rep = 1; rep <= c.reps; rep++) {
      const up = c.firstMs + (rep - 1) * c.periodMs - performance.now();
      timers.push(
        setTimeout(() => {
          setMountRep(rep);
          setListMounted(true);
        }, up),
        setTimeout(() => setListMounted(false), up + c.upMs),
      );
    }
    return () => timers.forEach(clearTimeout);
  }, []);

  // B3's cycle: the search opened with the query (the harness's keystroke), then closed.
  useEffect(() => {
    if (measureMode() !== "perf" || measureParam("m") !== "search") return;
    const q = measureParam("q") ?? "r";
    const c = cycle();
    const timers: ReturnType<typeof setTimeout>[] = [];
    for (let rep = 1; rep <= c.reps; rep++) {
      const up = c.firstMs + (rep - 1) * c.periodMs - performance.now();
      timers.push(
        setTimeout(() => {
          markKey();
          openSearch(q);
        }, up),
        setTimeout(closeSearch, up + c.upMs),
      );
    }
    return () => timers.forEach(clearTimeout);
  }, [openSearch, closeSearch]);

  // B5's result arm (`?measure=perf&m=scroll&q=r`): the search open before the scroll starts.
  useEffect(() => {
    const q = measureParam("q");
    if (measureMode() !== "perf" || measureParam("m") !== "scroll" || q === null) return;
    const timer = setTimeout(() => openSearch(q), 5_000);
    return () => clearTimeout(timer);
  }, [openSearch]);

  // B4's cycle on the switching click (`?measure=map&m=switch&q=…&row=<index>&uuid=<station>&back=<cc>&n=20`):
  // the search opened with `q`, muted, then every 3 s the station stopped and `back` selected, and
  // 1.5 s later the result's row clicked, which plays it and switches the country. The row is
  // clicked only if it holds `uuid` (`rowToClick`); otherwise `switch_row_refused` and no play.
  useEffect(() => {
    const q = measureParam("q");
    if (measureMode() !== "map" || measureParam("m") !== "switch" || q === null) return;
    const back = measureParam("back") ?? "PT";
    const n = Number(measureParam("n") ?? "20");
    const row = measureParam("row") ?? "0";
    const uuid = measureParam("uuid");
    const timers = [
      setTimeout(() => {
        void audio.setVolume(0);
        openSearch(q);
      }, 5_000),
    ];
    for (let k = 0; k < n; k++) {
      const at = 7_000 + k * 3_000;
      timers.push(
        setTimeout(() => {
          void audio.stop();
          report("paint_select", { k, code: back });
          selectCountry(back);
        }, at),
        setTimeout(() => {
          const button = rowToClick(document, row, uuid);
          if (button === null) {
            report("switch_row_refused", { k, row, uuid });
            return;
          }
          report("paint_select", { k, code: "row" });
          button.click();
        }, at + 1_500),
      );
    }
    return () => timers.forEach(clearTimeout);
  }, [openSearch, selectCountry]);

  useEffect(() => {
    // Escape → Rust, which hides the popover (`reason=esc`). `preventDefault()` because the key
    // is handled: left to its default it continues as `cancelOperation:` up the responder
    // chain, which is what beeps (M2c Step 0, item 1: the beep was audible, and louder after an
    // in-panel click). Whether this silences it is checked by ear at acceptance, both phases.
    // M4c: with a dot filter set on the transport pane, Esc clears it instead and Rust is not
    // told; the next Esc hides. M5a commit 7, the order on the transport pane: (1) the search
    // open → close it; (2) else a dot filter → clear it; (3) else Rust hides. In About it always
    // hides (D8). And typing opens: a printable key outside a field opens the search seeded
    // with it (the select keeps its type-ahead); with the search open and the focus elsewhere (a
    // click on a button leaves it on the page in WebKit) it focuses the field and is appended to
    // the query, unless the field is disabled (F2). All read through refs: this listener is
    // registered once, and its closure holds the mount's values.
    const onKeyDown = (e: KeyboardEvent) => {
      const transport = viewRef.current !== "about";
      if (e.key === "Escape") {
        e.preventDefault();
        if (transport && searchOpenRef.current) closeSearch();
        else if (transport && dotFilterRef.current !== null) setDotFilter(null);
        else void panel.escape();
      } else if (transport && typesIntoSearch(e)) {
        if (!searchOpenRef.current) {
          e.preventDefault();
          openSearch(e.key);
        } else if (searchField.current !== null && !searchField.current.disabled) {
          e.preventDefault();
          searchField.current.focus();
          setQuery((q) => q + e.key);
        }
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [setDotFilter, openSearch, closeSearch]);

  const expanded = layout?.state === "expanded";
  // The expanded pane is shown while there is room for it: Rust says expanded, or the window is
  // still taller than the collapsed target (mid-collapse, before the frame has shrunk).
  const showExpandedPane = layout !== null && (expanded || windowHeight > layout.height);

  // The transport stays mounted while About is up (`hidden`, not unmounted): its stream info,
  // title, volume and selected preset are event-driven or local state with no Rust getter, and
  // unmounting it reset them on every return (`/code-review` finding 1, 2026-09-17). The lists
  // stay mounted for the same reason.
  return (
    <main className={styles.panel} data-measure="panel">
      <div className={styles.body} hidden={view === "about"}>
        <NowPlaying
          station={playing}
          isFavourite={starred.length > 0}
          onToggleFavourite={toggleFavourite}
        />
        <Transport station={playing} />
        <CountryControl
          country={country}
          onSelect={selectCountry}
          mine={mine}
          onToggleMine={() => {
            if (!mine) setDotFilter(null);
            setMine(!mine);
          }}
          showGeneration={showGeneration}
          onCountries={onCountries}
          searchOpen={searchOpen}
          query={query}
          searchField={searchField}
          countrySelect={countrySelect}
          searchDisabled={listFailed && !hasDirectory(directory)}
          directory={directory}
          countryOnly={countryOnly}
          onToggleCountryOnly={() => setCountryOnly(!countryOnly)}
          onOpenSearch={() => openSearch("")}
          onQuery={setQuery}
          onCloseSearch={closeSearch}
        />
        {listMounted && (
          <StationList
            key={mountRep}
            source={source}
            countryName={names.get(country) ?? country}
            query={searchOpen ? query : ""}
            across={hasDirectory(directory) && !countryOnly}
            hasDirectory={hasDirectory(directory)}
            directoryGen={directoryGen}
            onSwitchCountry={selectCountry}
            onListFailed={setListFailed}
            onFocusCountry={focusCountry}
            showGeneration={showGeneration}
            storeGeneration={storeGeneration}
            playingUuid={playing?.uuid ?? null}
            filter={dotFilter}
            onClearFilter={() => setDotFilter(null)}
            measureRep={mountRep}
          />
        )}
        {/* The update line (M6-lite commit 4b): the last block of the transport body, above the
            expand row; it renders nothing until Rust's launch check says a newer version exists. */}
        <UpdateLine />
      </div>
      {view === "about" && (
        <About
          onBack={() => {
            setView("transport");
            void panel.viewBack();
          }}
        />
      )}

      {/* The control belongs to the transport, not to About (decided 2026-09-21; Rust refuses a
          resize from About regardless, `reason=view`). Decision D4: when expansion is refused
          (D1's floor) it stays, disabled, so the chrome is the same on every display. */}
      {view === "transport" && (
        <div className={styles.row} data-measure="expand_row">
          <button
            type="button"
            aria-expanded={expanded}
            disabled={layout === null || !layout.expandable}
            onClick={() => void panel.setExpanded(!expanded)}
          >
            {expanded ? "Collapse" : "Expand"}
          </button>
        </div>
      )}

      {/* The map band (M4b): mounted only while the layout has a band and the transport pane is
          up, at the rect Rust laid out; it shows the selected country (★ keeps the last one).
          Mounting is what returns it to the fit after a collapse (Rust's `map_select`). A dot
          click narrows the list to the dot's stations; with ★ on it returns the list to the
          country the map shows, which is where the dot's stations are. */}
      {showExpandedPane && view === "transport" && layout?.band != null && (
        <MapPane
          band={layout.band}
          country={country}
          countryName={names.get(country) ?? country}
          playing={playingStreams}
          onHit={(hit) => {
            setMine(false);
            closeSearch();
            setDotFilter(hit);
          }}
        />
      )}
    </main>
  );
}
