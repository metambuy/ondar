// The station list (M3b 1b): the rows Rust serves for the selected source — one country's
// ranked list, one row per station, or with ★ on the favourites then the recents whose station is
// not among them (`source.ts`) — one
// line each (decision
// 2, R1: name, then codec and bitrate; a long name is clamped with an ellipsis), scrolling
// inside the collapsed pane. A click plays the station through the existing `play`. Renders
// what Rust answers and reports clicks; holds no logic beyond which reply to apply:
//
// - **The wrong-source guard** (`/code-review` finding 7, 2026-09-22; BUILD_PLAN M3b): a reply
//   is applied only if it is for the source selected at the moment it lands. A missing country
//   list can wait on the network for up to the client's 200 s budget and land after a fast
//   reply for the next selection; the promise callback captured an older render's `source`, so
//   the guard reads a ref the effect keeps current. `StationList.test.tsx` pins it.
// - **Re-request on show** (M3a acceptance item 6, carried): `showGeneration` changes on every
//   effective show, and the effect re-requests; the service refreshes only an expired list, so
//   a fresh one costs a cache read. `storeGeneration` does the same for a favourite toggled by
//   the transport, and `recents:updated` for a recorded play, each only while ★ is on. The two
//   stores are asked together and land as one reply under one key, so the guard covers them
//   whole: a late half can never mix with a newer list.
// - **After a refresh:** `landed` → ask again; `failed` → Rust says the expired list stays, so
//   clear the flag it set and do not ask again (an offline page would otherwise loop). A country's
//   refresh ends with `stations:updated`; the no-country list's is the directory's, `directory:state`.
// - **An error belongs to its source:** a source change clears it before the new request; a
//   show keeps it, as it keeps a list, until the re-request answers (`/code-review` finding 4).
//
// A click on the row that is already playing does nothing, and on the row that is paused it
// resumes (M3b commit 5, F6 review F2): a `play` call is a vote in radio-browser's click
// counter, sent by Rust on the session's first `Playing`; a replay is stop, then the row. The
// recent is recorded by Rust at the same moment — the page reports nothing.
//
// **The dot filter** (M4c, decision 3): a click on a map dot hands `Panel` the dot's stations
// (`map_hit`, uuids), and the list shows only those rows, in the list's order, under a chip that
// clears it. The filter is `Panel`'s view state, not this component's, and is never touched by a
// reload: a `landed` re-request is filtered again by uuid, and a station gone from the new list
// drops out. Rust ranked the rows; the page only hides the ones not under the dot.
//
// **The search** (M5a part 2): with a query the rows are Rust's answer (`search`), the best
// `SEARCH_ROWS` in rank order with every match counted, shown as they come: the page ranks and
// filters nothing. Across countries when `Panel` says so (`across`: a directory exists and the
// toggle is off), else within the selected country, which Rust answers from the directory or,
// with none, from the country's stored list (`basis`).
// - One search in flight; a reply is applied only if it answers the request wanted now (query and
//   scope), and a stale one sends that request instead: the latest wins, no timer. A blank query
//   asks nothing, and with no directory nothing is asked before the country's list is in.
// - **The result shown is the one held** (0.1.5, review F1/F2, 2026-12-13): while a newer request is
//   out the last result stays, and the lines name that result's query and scope, not the typed one.
// - It is asked again when its data changed: a directory with another `gen` (a 304 keeps it, A3), or,
//   with no directory, the country's list applied again.
// - A failed search says `The search didn't work.`, with no count line, never "No stations match".
// One narrowing at a time: `Panel` never sets the dot filter and the query together.
//
// **The count line** counts the kept rows and names the country: `2 808 stations in France ·
// updated 2 h ago`; `, couldn't refresh` after a failed refresh; searching, `12 matches` (`in
// France` within it), or `200 of 49 827 · type more to narrow`, said again by a last line that is
// not a row. A placeholder-cut station (no dot) is a row like any other and is counted.
//
// **With no rows** (0.1.8, part A2) one sentence stands where they would be (`words.ts`): loading,
// what could not be had, or what is empty. Never an error's own text: that is in Rust's log. "Try
// again", where trying can help, sends the same request once and is inactive until it answers;
// with no directory it asks for the directory (`directory_ensure`, whose waits hold), and the list
// follows when that lands. If the button goes away with the focus, the first row takes it, or with
// no row the country select.
//
// **Scroll** (review F6): back to the top when the rows shown are another result's (query, scope,
// basis, gen) or the dot filter's, so the best match is never above the window.
//
// **The list is virtualised** (M5a commit 3, for the lifted cap: 7 169 US rows mounted in 373 ms
// plain, Step 0). `@tanstack/react-virtual` is headless: it answers which rows are in the window
// (the viewport's rows plus `OVERSCAN` each side) and the markup stays ours. `.list` is the
// scrolling viewport; the `<ul>` is as tall as every row at the pitch and each rendered `<li>` is
// placed at its index times the pitch. The pitch is the token `--list-row-pitch` (`tokens.css`),
// read once from the root; the `<ul>`'s row total and each row's index go to the CSS as custom
// properties set through refs (`--list-total`, `--row-index`), exactly as `Panel` sets
// `--panel-height`: no inline `style` object (`check-tokens.sh`), the CSS does the arithmetic.
// No `measureElement`: the pitch is fixed (measured uniform at every fit run), and a dynamic
// measurement would cost a layout pass per row. VoiceOver is told each row's position and the
// total (`aria-setsize`, `aria-posinset`), since only the window exists. The keyboard reaches
// every row: ArrowUp/ArrowDown move focus to the neighbour, Home/End to the first and last, each
// scrolled into the window first; and a focused row stays mounted when a scroll takes it out of
// the window (`rangeExtractor` adds it), or focus would fall to the body. The focused row is held by
// its station's uuid, not its index (review F5): a list that lands again may have moved it.
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { defaultRangeExtractor, useVirtualizer } from "@tanstack/react-virtual";
import type { Range } from "@tanstack/react-virtual";
import { audio, onDirectoryState, onRecentsUpdated, onState, onStationsUpdated, stations } from "../api";
import type { MapHit, PlaybackState, SearchResult, SearchScope, Station } from "../api";
import {
  measureMode,
  measureParam,
  report,
  reportBlocks,
  reportList,
  keyMark,
  reportMount,
  reportSearch,
  sampleFrames,
} from "../measure";
import type { MountMarks, SearchMarks } from "../measure";
import { dotText } from "./dots";
import { flag } from "./flag";
import styles from "./panel.module.css";
import { freshness } from "./provenance";
import Retry from "./Retry";
import { sourceKey } from "./source";
import { streamsOf } from "./station";
import type { ListSource } from "./source";
import { errorCode, listError, LOADING_STATIONS, NO_FAVOURITES, noStations, SEARCH_FAILED } from "./words";

/** A list as this component holds it: the rows, where they came from (a country's) or the ★
 * line, whether its last refresh failed, and (★ on) which rows are favourites — marked ★ in the
 * list. `gen` counts the lists applied, so a search knows which one it narrowed. */
type Shown = {
  key: string;
  items: Station[];
  meta: { source: { kind: string }; age_secs: number; refreshing: boolean } | null;
  status: string;
  failed: boolean;
  bytes: number;
  starred: Set<string>;
  gen: number;
};

/** A search as it is asked: the query, where, and which data it would search (`data`: the
 * directory's `gen` or the list applied), so a change of any asks again. */
type Wanted = { query: string; scope: SearchScope; data: string };

/** The search shown: what was asked, and Rust's answer or that it failed. */
type Held = { query: string; scope: SearchScope } & ({ result: SearchResult } | { failed: true });

/** The most rows a search is asked for (Rust's own cap, `MAX_SEARCH_ROWS`). */
const SEARCH_ROWS = 200;

const sameScope = (a: SearchScope, b: SearchScope): boolean =>
  a.kind === "all" ? b.kind === "all" : b.kind === "country" && a.country_code === b.country_code;

/** `7169` → `7 169`, the thousands grouped with a no-break space so a count never wraps. */
export function grouped(n: number): string {
  return String(n).replace(/\B(?=(\d{3})+(?!\d))/g, "\u00a0");
}

type Props = {
  source: ListSource;
  /** The selected country's name for the count line (the code until the countries list answers). */
  countryName: string;
  /** `Panel`'s search query; blank (or the search closed) asks nothing. */
  query: string;
  /** Whether the search runs across countries; else within the selected one. */
  across: boolean;
  /** Whether there is a directory to search, and the `gen` of the last one Rust reported. */
  hasDirectory: boolean;
  directoryGen: number | null;
  /** A search's row of another country was played: `Panel` selects that country (M5a part 2). */
  onSwitchCountry: (countryCode: string) => void;
  /** Whether there is no list to search (an error and no rows): `Panel` disables the field. */
  onListFailed: (failed: boolean) => void;
  /** Puts the focus on the country select: a "Try again" that held it is gone, with no row to go to. */
  onFocusCountry: () => void;
  /** Bumped by `Panel` on every effective show; a change re-requests the list. */
  showGeneration: number;
  /** Bumped by `Panel` when it added or removed a favourite; the favourites re-request. */
  storeGeneration: number;
  /** The stream playing, as Rust holds it (`Panel`'s `playing`), so its station's row does not
   *  replay it, whichever of the row's streams it is. A click on another row is a `play`; Rust's `playback:station` names it (M5e1). */
  playingUuid: string | null;
  /** The map dot's stations the list is narrowed to (`Panel`'s, from `map_hit`), or none. */
  filter: MapHit | null;
  /** The chip was pressed: `Panel` clears the filter. */
  onClearFilter: () => void;
  /** The measurement harness's mount repetition (`?measure=perf&m=mount`); `Panel` keys on it. */
  measureRep?: number;
};

/** The reply's size as the harness reports it (`?measure=perf`'s `reply_bytes`): serialised
 * only under that mode — a 750-row list is ~319 KB, and every show re-requests
 * (`/code-review` finding 5, 2026-09-23). */
function replyBytes(...parts: unknown[]): number {
  if (measureMode() !== "perf") return 0;
  return parts.reduce<number>((n, p) => n + JSON.stringify(p).length, 0);
}

/** The harness's row count (`?measure=perf&n=`), or every row when `n` is absent: `Number(null)`
 * is 0, which read as a cap of 0 rows until M5a (Step 0's first instrument measured an empty
 * list). */
function perfRows(): number | null {
  if (measureMode() !== "perf") return null;
  const raw = measureParam("n");
  if (raw === null) return null;
  const n = Number(raw);
  return Number.isFinite(n) && n >= 0 ? n : null;
}

/** The scroll sampler's programmatic step, and its arms (`&m=scroll` | `scroll-hand`). */
const SCROLL_STEP_PX = 4;
const SCROLL_START_MS = 10_000;
const SCROLL_DURATION_MS = 6_000;
const SCROLL_HAND_DURATION_MS = 12_000;

/** Rows rendered beyond the viewport on each side: a scroll of up to 8 rows paints without a
 * render. Plan 2026-11-30; the mutation `10_000` fails `V1`. */
const OVERSCAN = 8;

/** The row pitch, `--list-row-pitch` as the root computes it (`tokens.css`; the test setup sets
 * the same property, since the stylesheet is not loaded under vitest). The token does not change
 * at run time, so it is read once per mount. */
function rowPitch(): number {
  return Number.parseFloat(getComputedStyle(document.documentElement).getPropertyValue("--list-row-pitch"));
}

/** The row the key moves focus to, or `null` for a key that is not ours. */
function keyTarget(key: string, index: number, count: number): number | null {
  switch (key) {
    case "ArrowDown":
      return index + 1 < count ? index + 1 : null;
    case "ArrowUp":
      return index > 0 ? index - 1 : null;
    case "Home":
      return 0;
    case "End":
      return count - 1;
    default:
      return null;
  }
}

function meta(s: Station): string {
  const bitrate = s.bitrate_kbps === null ? "" : ` ${s.bitrate_kbps}k`;
  return `${s.codec}${bitrate}${s.hls ? " hls" : ""}${s.video ? " video" : ""}`;
}

function StationList({
  source,
  countryName,
  query,
  across,
  hasDirectory,
  directoryGen,
  onSwitchCountry,
  onListFailed,
  onFocusCountry,
  showGeneration,
  storeGeneration,
  playingUuid,
  filter,
  onClearFilter,
  measureRep = 0,
}: Props) {
  const [list, setList] = useState<Shown | null>(null);
  // The code of the last failure (`words.ts` has its sentence), and the source whose "Try again" is
  // waiting for its answer; the search's own.
  const [error, setError] = useState<string | null>(null);
  const [retrying, setRetrying] = useState<string | null>(null);
  const [searchRetrying, setSearchRetrying] = useState(false);
  const refocus = useRef(false);
  const [playback, setPlayback] = useState<PlaybackState["kind"]>("idle");
  const key = sourceKey(source);
  const sourceRef = useRef(source);
  const listRef = useRef<HTMLDivElement>(null);
  const autoPlayed = useRef(false);
  // The station whose row holds focus, kept in the rendered range whatever the scroll; and the one
  // a key asked focus to move to, focused once its render is committed.
  const [focused, setFocused] = useState<string | null>(null);
  const pendingFocus = useRef<string | null>(null);
  const [pitch] = useState(rowPitch);
  // The harness's mount marks (`?measure=perf&m=mount`): request → reply → commit → paint.
  const marks = useRef<Partial<MountMarks>>({});
  // The lists applied so far (`Shown.gen`), the search's answer, the search wanted now and
  // whether one is in flight; and the harness's search marks (`?measure=perf&m=search`).
  const listGen = useRef(0);
  const [hits, setHits] = useState<Held | null>(null);
  const wanted = useRef<Wanted | null>(null);
  const inFlight = useRef(false);
  const searchMarks = useRef<Partial<SearchMarks>>({});

  // One request for the source; the reply is applied only if that source is still selected.
  const load = (s: ListSource) => {
    const k = sourceKey(s);
    if (measureMode() === "perf") marks.current = { t_request: performance.now() };
    const request: Promise<Shown> =
      s.kind === "country"
        ? stations.listStations(s.cc).then((l) => ({
            key: sourceKey({ kind: "country", cc: l.country_code }),
            items: l.items,
            meta: { source: l.source, age_secs: l.age_secs, refreshing: l.refreshing },
            status: "",
            failed: false,
            bytes: replyBytes(l),
            starred: new Set<string>(),
            gen: 0,
          }))
        : Promise.all([stations.listFavourites(), stations.listRecents()]).then(([favourites, recents]) => {
            const starred = new Set(favourites.map((f) => f.uuid));
            return {
              key: k,
              items: [...favourites, ...recents.filter((r) => !streamsOf(r).some((uuid) => starred.has(uuid)))],
              meta: null,
              status: `${favourites.length} favourites · ${recents.length} recents`,
              failed: false,
              bytes: replyBytes(favourites, recents),
              starred,
              gen: 0,
            };
          });
    return request.then(
      (shown) => {
        if (shown.key !== sourceKey(sourceRef.current)) return;
        if (measureMode() === "perf") {
          marks.current.t_reply = performance.now();
          marks.current.reply_bytes = shown.bytes;
        }
        listGen.current += 1;
        setList({ ...shown, gen: listGen.current });
        setError(null);
        setRetrying(null);
      },
      (e) => {
        if (k !== sourceKey(sourceRef.current)) return;
        setError(errorCode(e));
        setRetrying(null);
      },
    );
  };

  useEffect(() => {
    // A new source starts clean: the previous one's error is not its status (`/code-review`
    // finding 4, 2026-09-23). A show re-requests the same source, and there the last answer —
    // error or list — stays until the new one lands, as an expired list does.
    if (sourceKey(sourceRef.current) !== key) setError(null);
    sourceRef.current = source;
    load(source);
    // `key` stands for `source` (same list, same key), so a re-render with an equal source
    // does not re-request; `load` reads only refs and the module-level API. `source` is a new
    // object every render, so listing it would re-request on every render: the rule is
    // disabled for this line only, for that reason.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [key, showGeneration]);

  // A favourite was toggled: only the ★ list changes.
  useEffect(() => {
    if (storeGeneration > 0 && sourceRef.current.kind === "mine") load(sourceRef.current);
  }, [storeGeneration]);

  useEffect(() => {
    const unlisten = onState((s) => setPlayback(s.kind));
    return () => {
      unlisten.then((un) => un());
    };
  }, []);

  useEffect(() => {
    // The refresh of `cc`'s list ended.
    const refreshed = (cc: string, landed: boolean) => {
      const current = sourceRef.current;
      if (current.kind !== "country" || cc !== current.cc) return;
      if (landed) load(current);
      else {
        // With no list there is no request out for "No country", only the directory's.
        if (cc === "") setRetrying(null);
        setList((l) =>
          l && l.key === sourceKey(current) && l.meta !== null
            ? { ...l, meta: { ...l.meta, refreshing: false }, failed: true }
            : l,
        );
      }
    };
    const un1 = onStationsUpdated((u) => refreshed(u.country_code, u.outcome === "landed"));
    // "No country" is served from the directory: its refresh is the directory's (F1), and
    // `stations:updated` never names it.
    const un3 = onDirectoryState((s) => {
      if (s.state === "ready" || s.state === "failed") refreshed("", s.state === "ready");
    });
    const un2 = onRecentsUpdated(() => {
      if (sourceRef.current.kind === "mine") load(sourceRef.current);
    });
    return () => {
      un1.then((un) => un());
      un2.then((un) => un());
      un3.then((un) => un());
    };
  }, []);

  // The measurement harness (debug builds under `?measure=fit` only): after the list landed and
  // after every show, every block's box and the rows that fit — `src/measure.ts`.
  useEffect(() => {
    if (measureMode() !== "fit" || listRef.current === null) return;
    const cc = list?.key ?? "none";
    reportBlocks(document, { trigger: "list", cc });
    reportList(listRef.current, "li", `.${styles.stationName}`, { cc, show_generation: showGeneration });
  }, [list, showGeneration]);

  const shown = list !== null && list.key === key ? list : null;

  // There is nothing to search when the country's list failed and none is shown.
  const nothingToSearch = shown === null && error !== null;
  useEffect(() => {
    onListFailed(nothingToSearch);
  }, [nothingToSearch, onListFailed]);

  // The search: ask for the one wanted now, unless one is in flight; on a reply, apply it if it
  // answers the one wanted by then, else ask for that (the latest wins).
  const sendSearch = () => {
    const w = wanted.current;
    if (w === null || inFlight.current) return;
    inFlight.current = true;
    if (measureMode() === "perf") searchMarks.current = { t_key: keyMark(), t_request: performance.now() };
    const landed = (held: Held) => {
      inFlight.current = false;
      setSearchRetrying(false);
      const now = wanted.current;
      if (now === null || now.query !== w.query || !sameScope(now.scope, w.scope)) return sendSearch();
      if (measureMode() === "perf") searchMarks.current.t_reply = performance.now();
      setHits(held);
      // The data changed while this was out: shown, and asked again.
      if (now.data !== w.data) sendSearch();
    };
    stations.search(w.query, w.scope, SEARCH_ROWS).then(
      (result) => landed({ query: w.query, scope: w.scope, result }),
      () => landed({ query: w.query, scope: w.scope, failed: true }),
    );
  };
  const q = source.kind === "country" ? query.trim() : "";
  const cc = source.kind === "country" ? source.cc : "";
  // Which data a search would read: the directory by its `gen`, or the list applied last; `null`
  // while there is neither.
  const data = hasDirectory ? `directory:${directoryGen ?? ""}` : shown === null ? null : `list:${shown.gen}`;
  // The country a search is limited to; across countries a switch of the selection asks nothing.
  const scopeCc = across ? null : cc;
  useEffect(() => {
    if (q === "" || data === null) {
      wanted.current = null;
      setHits(null);
      return;
    }
    const scope: SearchScope = scopeCc === null ? { kind: "all" } : { kind: "country", country_code: scopeCc };
    wanted.current = { query: q, scope, data };
    // `gen` learnt after the answer (the page mounted during a refresh, then a 304): the result
    // held is already that directory's.
    const answered =
      hits !== null &&
      "result" in hits &&
      hits.query === q &&
      sameScope(hits.scope, scope) &&
      hits.result.basis === "directory" &&
      hits.result.gen === directoryGen;
    if (!answered) sendSearch();
    // `sendSearch` reads refs only; `hits` is read for the one case above and must not re-ask.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [q, across, scopeCc, data]);
  // The result shown: the last one, under its own query and scope, until a newer lands; never
  // another country's.
  const held =
    q !== "" && hits !== null && (hits.scope.kind === "all" || hits.scope.country_code === cc) ? hits : null;
  const result = held !== null && "result" in held ? held.result : null;

  const rows = perfRows();
  const filterSet = useMemo(() => (filter === null ? null : new Set(filter.uuids)), [filter]);
  const all = shown === null ? [] : rows === null ? shown.items : shown.items.slice(0, rows);
  const items =
    filterSet !== null ? all.filter((s) => filterSet.has(s.uuid)) : held !== null ? (result?.rows ?? []) : all;
  // Rows say their country only where they can be of several (M5a part 2, Martín's answer 2): ★'s,
  // and a search's across countries.
  const mixed = source.kind === "mine" || (held !== null && held.scope.kind === "all");
  const focusedIndex = focused === null ? -1 : items.findIndex((s) => s.uuid === focused);

  // The window plus the focused row (brief 2026-12-02, amendment a): a row that holds focus and
  // scrolls out of the window is not removed, or focus would fall to the body.
  const rangeExtractor = useCallback(
    (range: Range) => {
      const indexes = defaultRangeExtractor(range);
      if (focusedIndex >= 0 && focusedIndex < range.count && !indexes.includes(focusedIndex)) {
        indexes.push(focusedIndex);
        indexes.sort((a, b) => a - b);
      }
      return indexes;
    },
    [focusedIndex],
  );
  // The React Compiler's lint warns that this hook's functions cannot be auto-memoised; this
  // project does not run the compiler, and nothing memoises on them (the rows render plain, by
  // measurement: the `React.memo` note at the foot of this file).
  // eslint-disable-next-line react-hooks/incompatible-library
  const virtualizer = useVirtualizer({
    count: items.length,
    getScrollElement: () => listRef.current,
    estimateSize: () => pitch,
    overscan: OVERSCAN,
    rangeExtractor,
  });

  // Another result, or a dot's rows: from the top (review F6). Not a reload of the same rows.
  const resultId =
    held === null ? null : JSON.stringify([held.query, held.scope, result?.basis ?? null, result?.gen ?? null]);
  useLayoutEffect(() => {
    virtualizer.scrollToOffset(0);
    // The virtualiser is one object for the component's life.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [resultId, filter]);

  // A key moved focus: the target is in the range (`focusedIndex`) and scrolled into the window;
  // once this render is committed, its button takes focus. The row that has focus already (Home on
  // the first, End on the last) is only scrolled to: nothing would render, and a target left
  // pending would take focus back from the next click (review F4).
  const moveFocus = (index: number) => {
    if (index !== focusedIndex) {
      setFocused(items[index].uuid);
      pendingFocus.current = items[index].uuid;
    }
    virtualizer.scrollToIndex(index, { align: "auto" });
  };
  useEffect(() => {
    if (pendingFocus.current === null) return;
    const index = items.findIndex((s) => s.uuid === pendingFocus.current);
    pendingFocus.current = null;
    listRef.current?.querySelector<HTMLButtonElement>(`li[data-index="${index}"] button`)?.focus();
  });

  // The harness's mount marks: the commit that rendered the rows (layout done, not painted)
  // and the first frame after it — a hidden webview runs no rAF, so this needs the panel shown.
  useLayoutEffect(() => {
    if (measureMode() !== "perf" || measureParam("m") !== "mount" || shown === null) return;
    const m = marks.current;
    if (m.t_request === undefined || m.t_reply === undefined) return;
    m.t_commit = performance.now();
    requestAnimationFrame(() => {
      reportMount({
        n: items.length,
        rep: measureRep,
        reply_bytes: m.reply_bytes ?? 0,
        t_request: m.t_request ?? 0,
        t_reply: m.t_reply ?? 0,
        t_commit: m.t_commit ?? 0,
        t_paint: performance.now(),
      });
    });
  }, [shown, items.length, measureRep]);

  // The harness's scroll sampler (`&m=scroll`: the list scrolled 4 px per frame for 6 s;
  // `&m=scroll-hand`: nothing moved by the page, the intervals sampled while a hand scrolls).
  useEffect(() => {
    const arm = measureMode() === "perf" ? measureParam("m") : null;
    if ((arm !== "scroll" && arm !== "scroll-hand") || shown === null) return;
    const el = listRef.current;
    if (el === null) return;
    const timer = setTimeout(
      () => {
        report("scroll_start", { arm, rows: items.length, scroll_height: el.scrollHeight });
        if (arm === "scroll") {
          sampleFrames("scroll", SCROLL_DURATION_MS, () => (el.scrollTop += SCROLL_STEP_PX), {
            arm,
            rows: items.length,
          });
        } else {
          sampleFrames("scroll", SCROLL_HAND_DURATION_MS, () => {}, { arm, rows: items.length });
        }
      },
      Math.max(0, SCROLL_START_MS - performance.now()),
    );
    return () => clearTimeout(timer);
  }, [shown, items.length]);

  // The harness's search marks (`?measure=perf&m=search`, B3): the commit that rendered a
  // search's rows (B1's, for a result) and the first frame after it.
  useLayoutEffect(() => {
    if (measureMode() !== "perf" || measureParam("m") !== "search" || hits === null) return;
    const m = searchMarks.current;
    if (m.t_request === undefined || m.t_reply === undefined) return;
    m.t_commit = performance.now();
    const matches = "result" in hits ? hits.result.total : -1;
    requestAnimationFrame(() => {
      reportSearch({
        query: hits.query,
        matches,
        t_key: m.t_key ?? m.t_request ?? 0,
        t_request: m.t_request ?? 0,
        t_reply: m.t_reply ?? 0,
        t_commit: m.t_commit ?? 0,
        t_paint: performance.now(),
      });
    });
    searchMarks.current = {};
  }, [hits]);

  // The measurement harness (debug builds under `?measure=…&play=first` only): play the first
  // row once the list is in, so Now Playing is measured with a real title and stream info.
  // Straight to `play`, not the row's click: no recents entry from a measurement.
  useEffect(() => {
    const first = shown?.items[0];
    if (measureParam("play") !== "first" || autoPlayed.current || first === undefined) return;
    autoPlayed.current = true;
    void audio.play(first);
  }, [shown]);

  const total = shown?.items.length ?? 0;
  // A search's lines name the result held: its scope, not the toggle's newest position.
  const inCountry = cc === "" ? "with no country" : `in ${countryName}`;
  const where = held !== null && held.scope.kind === "country" ? ` ${inCountry}` : "";
  const more =
    result !== null && result.total > result.rows.length
      ? `${grouped(result.rows.length)} of ${grouped(result.total)} · type more to narrow`
      : null;
  const status =
    held !== null
      ? result === null
        ? null
        : (more ?? `${grouped(result.total)} ${result.total === 1 ? "match" : "matches"}${where}`)
      : shown === null
        ? null
        : shown.meta === null
          ? shown.status
          : [`${grouped(total)} stations ${inCountry}`, freshness(shown.meta, shown.failed)]
              .filter((part) => part !== "")
              .join(" · ");
  // "Try again" for the list: the same request, once.
  const retryList = () => {
    setRetrying(key);
    if (error !== "no_directory") {
      load(source);
      return;
    }
    const idle = () => setRetrying((k) => (k === key ? null : k));
    stations.directoryEnsure().then((s) => {
      // A fetch that is running ends with `directory:state`, which asks for the list.
      if (s.state === "ready" && sourceKey(sourceRef.current) === key) load(source);
      else if (s.state !== "fetching") idle();
    }, idle);
  };
  const retrySearch = () => {
    setSearchRetrying(true);
    sendSearch();
  };
  // What stands where the rows would be, when there are none.
  let notice: { text: string; alert: boolean; retry?: () => void; busy?: boolean } | null = null;
  if (items.length > 0) notice = null;
  else if (held !== null) {
    notice =
      result === null
        ? { text: SEARCH_FAILED, alert: true, retry: retrySearch, busy: searchRetrying }
        : { text: `No stations match "${held.query}"${where}`, alert: false };
  } else if (shown === null) {
    if (error === null) notice = { text: LOADING_STATIONS, alert: false };
    else {
      const { text, retry } = listError(error);
      notice = { text, alert: true, retry: retry ? retryList : undefined, busy: retrying === key };
    }
  } else if (filterSet !== null) notice = { text: "These stations are no longer listed.", alert: false };
  else notice = { text: source.kind === "mine" ? NO_FAVOURITES : noStations(countryName), alert: false };
  useEffect(() => {
    if (!refocus.current) return;
    refocus.current = false;
    const first = listRef.current?.querySelector<HTMLButtonElement>("li button");
    if (first) first.focus();
    else onFocusCountry();
  });
  const cue =
    measureMode() === "perf" && measureParam("m") === "scroll-hand" ? " · SCROLL BY HAND from +10 s to +22 s" : "";

  return (
    <section className={styles.fill} aria-label="Stations">
      {status !== null && (
        <p className={`${styles.muted} ${styles.clamp}`} data-measure="stations_provenance">
          {status}
          {cue}
        </p>
      )}
      {/* The filter's chip: its only clear control besides Esc, so a button (keyboard-reachable,
          labelled). The count is the dot's, as the hover label reads. */}
      {filter !== null && (
        <div className={styles.row}>
          <button type="button" className={styles.chip} aria-label="Show all stations" onClick={onClearFilter}>
            {`✕ ${dotText(filter.n, filter.place)}`}
          </button>
        </div>
      )}
      <div ref={listRef} className={styles.list} data-measure="list_viewport">
        {notice !== null && (
          <div className={styles.notice} data-measure="list_notice">
            <p className={styles.muted} role={notice.alert ? "alert" : undefined}>
              {notice.text}
            </p>
            {notice.retry && (
              <Retry
                busy={notice.busy ?? false}
                onRetry={notice.retry}
                onGone={() => {
                  refocus.current = true;
                }}
              />
            )}
          </div>
        )}
        <ul
          className={styles.listRows}
          ref={(el) => el?.style.setProperty("--list-total", String(items.length + (more === null ? 0 : 1)))}
        >
          {virtualizer.getVirtualItems().map((row) => {
            const s = items[row.index];
            return (
              <li
                key={s.uuid}
                className={styles.listRow}
                data-index={row.index}
                data-uuid={s.uuid}
                aria-setsize={items.length}
                aria-posinset={row.index + 1}
                ref={(el) => el?.style.setProperty("--row-index", String(row.index))}
              >
                <button
                  type="button"
                  className={styles.station}
                  aria-label={`Play ${s.name}`}
                  onFocus={() => setFocused(s.uuid)}
                  onBlur={() => setFocused((f) => (f === s.uuid ? null : f))}
                  onKeyDown={(e) => {
                    const target = keyTarget(e.key, row.index, items.length);
                    if (target === null) return;
                    e.preventDefault();
                    moveFocus(target);
                  }}
                  onClick={() => {
                    const audible = playback !== "idle" && playback !== "error";
                    if (playingUuid !== null && streamsOf(s).includes(playingUuid) && audible) {
                      if (playback === "paused") void audio.resume();
                      return;
                    }
                    void audio.play(s);
                    // The switching click: a result of another country selects it. One of no
                    // country keeps the selection; ★'s rows never switch.
                    if (held !== null && s.country_code !== "" && s.country_code !== cc) {
                      onSwitchCountry(s.country_code);
                    }
                  }}
                >
                  {mixed && (
                    <span className={styles.flag} data-measure="row_flag">
                      {flag(s.country_code)}
                    </span>
                  )}
                  <span className={styles.stationName}>
                    {shown?.starred.has(s.uuid) ? `★ ${s.name}` : s.name}
                  </span>
                  <span className={`${styles.muted} ${styles.nowrap}`}>{meta(s)}</span>
                </button>
              </li>
            );
          })}
          {/* The end of a cut result: not a row (no station, no focus), one pitch below the last. */}
          {more !== null && (
            <li
              className={`${styles.listRow} ${styles.muted}`}
              data-measure="more_matches"
              ref={(el) => el?.style.setProperty("--row-index", String(items.length))}
            >
              {more}
            </li>
          )}
        </ul>
      </div>
    </section>
  );
}

// Not memoised, by measurement (M3b commit 2, m2: 20 shows each with 750 rows plain, 750 rows
// behind `React.memo`, and an empty list — medians 8, 7 and 5 ms; the rows' re-render on a
// show is not the cost, so the wrapper was deleted rather than shipped beside this).
export default StationList;
