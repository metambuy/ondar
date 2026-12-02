// The station list (M3b 1b): the rows Rust serves for the selected source — one country's
// ranked list, or with ★ on the favourites then the recents not among them (`source.ts`) — one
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
//   clear the flag it set and do not ask again (an offline page would otherwise loop).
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
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { audio, onRecentsUpdated, onState, onStationsUpdated, stations } from "../api";
import type { MapHit, PlaybackState, Station } from "../api";
import {
  measureMode,
  measureParam,
  report,
  reportBlocks,
  reportList,
  reportMount,
  sampleFrames,
} from "../measure";
import type { MountMarks } from "../measure";
import { dotText } from "./dots";
import styles from "./panel.module.css";
import { describeError, provenance } from "./provenance";
import { sourceKey } from "./source";
import type { ListSource } from "./source";

/** A list as this component holds it: the rows, their provenance line, and (★ on) which
 * rows are favourites — marked ★ in the list. */
type Shown = { key: string; items: Station[]; status: string; bytes: number; starred: Set<string> };

type Props = {
  source: ListSource;
  /** Bumped by `Panel` on every effective show; a change re-requests the list. */
  showGeneration: number;
  /** Bumped by `Panel` when it added or removed a favourite; the favourites re-request. */
  storeGeneration: number;
  /** The station playing, as Rust holds it (`Panel`'s `playing`), so its row does not replay
   *  it. A click on another row is a `play`; Rust's `playback:station` names it (M5e1). */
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

function meta(s: Station): string {
  const bitrate = s.bitrate_kbps === null ? "" : ` ${s.bitrate_kbps}k`;
  return `${s.codec}${bitrate}${s.hls ? " hls" : ""}${s.video ? " video" : ""}`;
}

function StationList({
  source,
  showGeneration,
  storeGeneration,
  playingUuid,
  filter,
  onClearFilter,
  measureRep = 0,
}: Props) {
  const [list, setList] = useState<Shown | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [playback, setPlayback] = useState<PlaybackState["kind"]>("idle");
  const key = sourceKey(source);
  const sourceRef = useRef(source);
  const listRef = useRef<HTMLUListElement>(null);
  const autoPlayed = useRef(false);
  // The harness's mount marks (`?measure=perf&m=mount`): request → reply → commit → paint.
  const marks = useRef<Partial<MountMarks>>({});

  // One request for the source; the reply is applied only if that source is still selected.
  const load = (s: ListSource) => {
    const k = sourceKey(s);
    if (measureMode() === "perf") marks.current = { t_request: performance.now() };
    const request: Promise<Shown> =
      s.kind === "country"
        ? stations.listStations(s.cc).then((l) => ({
            key: sourceKey({ kind: "country", cc: l.country_code }),
            items: l.items,
            status: `${l.items.length} stations · ${provenance(l)}`,
            bytes: replyBytes(l),
            starred: new Set<string>(),
          }))
        : Promise.all([stations.listFavourites(), stations.listRecents()]).then(([favourites, recents]) => {
            const starred = new Set(favourites.map((f) => f.uuid));
            return {
              key: k,
              items: [...favourites, ...recents.filter((r) => !starred.has(r.uuid))],
              status: `${favourites.length} favourites · ${recents.length} recents`,
              bytes: replyBytes(favourites, recents),
              starred,
            };
          });
    return request.then(
      (shown) => {
        if (shown.key !== sourceKey(sourceRef.current)) return;
        if (measureMode() === "perf") {
          marks.current.t_reply = performance.now();
          marks.current.reply_bytes = shown.bytes;
        }
        setList(shown);
        setError(null);
      },
      (e) => {
        if (k === sourceKey(sourceRef.current)) setError(describeError(e));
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
    const un1 = onStationsUpdated((u) => {
      const current = sourceRef.current;
      if (current.kind !== "country" || u.country_code !== current.cc) return;
      if (u.outcome === "landed") load(current);
      else
        setList((l) =>
          l && l.key === sourceKey(current) && l.status.endsWith(" · refreshing…")
            ? { ...l, status: l.status.slice(0, -" · refreshing…".length) }
            : l,
        );
    });
    const un2 = onRecentsUpdated(() => {
      if (sourceRef.current.kind === "mine") load(sourceRef.current);
    });
    return () => {
      un1.then((un) => un());
      un2.then((un) => un());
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
  const rows = perfRows();
  const filterSet = useMemo(() => (filter === null ? null : new Set(filter.uuids)), [filter]);
  const all = shown === null ? [] : rows === null ? shown.items : shown.items.slice(0, rows);
  const items = filterSet === null ? all : all.filter((s) => filterSet.has(s.uuid));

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

  // The measurement harness (debug builds under `?measure=…&play=first` only): play the first
  // row once the list is in, so Now Playing is measured with a real title and stream info.
  // Straight to `play`, not the row's click: no recents entry from a measurement.
  useEffect(() => {
    const first = shown?.items[0];
    if (measureParam("play") !== "first" || autoPlayed.current || first === undefined) return;
    autoPlayed.current = true;
    void audio.play(first);
  }, [shown]);

  const status = shown ? shown.status : (error ?? "loading…");
  const cue =
    measureMode() === "perf" && measureParam("m") === "scroll-hand" ? " · SCROLL BY HAND from +10 s to +22 s" : "";

  return (
    <section className={styles.fill} aria-label="Stations">
      <p className={`${styles.muted} ${styles.clamp}`} data-measure="stations_provenance">
        {status}
        {cue}
      </p>
      {/* The filter's chip: its only clear control besides Esc, so a button (keyboard-reachable,
          labelled). The count is the dot's, as the hover label reads. */}
      {filter !== null && (
        <div className={styles.row}>
          <button type="button" className={styles.chip} aria-label="Show all stations" onClick={onClearFilter}>
            {`✕ ${dotText(filter.n, filter.place)}`}
          </button>
        </div>
      )}
      <ul ref={listRef} className={styles.list} data-measure="list_viewport">
        {shown && (shown.items.length === 0 || (filterSet !== null && items.length === 0)) && (
          <li className={styles.muted}>
            {source.kind === "country"
              ? `No stations for ${source.cc} after filtering.`
              : "No favourites or recents yet — ☆ on the transport adds the playing station."}
          </li>
        )}
        {items.map((s) => (
          <li key={s.uuid}>
            <button
              type="button"
              className={styles.station}
              aria-label={`Play ${s.name}`}
              onClick={() => {
                const audible = playback !== "idle" && playback !== "error";
                if (s.uuid === playingUuid && audible) {
                  if (playback === "paused") void audio.resume();
                  return;
                }
                void audio.play(s);
              }}
            >
              <span className={styles.stationName}>
                {shown?.starred.has(s.uuid) ? `★ ${s.name}` : s.name}
              </span>
              <span className={`${styles.muted} ${styles.nowrap}`}>{meta(s)}</span>
            </button>
          </li>
        ))}
      </ul>
    </section>
  );
}

// Not memoised, by measurement (M3b commit 2, m2: 20 shows each with 750 rows plain, 750 rows
// behind `React.memo`, and an empty list — medians 8, 7 and 5 ms; the rows' re-render on a
// show is not the cost, so the wrapper was deleted rather than shipped beside this).
export default StationList;
