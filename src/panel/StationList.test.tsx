// The station list's reply rules (M3b 1b, extended at commit 4 for the three sources) — vitest
// under jsdom, `pnpm test`. `../api` is mocked whole: nothing reaches Tauri, and every request
// is a deferred promise the test resolves in the order it chooses — which is the point. Each
// test's comment states what it pins and what it would have to see to fail.
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { DirectoryState, ListedStations, MapHit, SearchResult, SearchScope, Station, StationsUpdated } from "../api";
import { NO_COUNTRY_GLYPH } from "./flag";
import StationList from "./StationList";
import type { ListSource } from "./source";

type Deferred = { what: string; resolve: (l: unknown) => void; reject: (e: unknown) => void };

const mock = vi.hoisted(() => {
  const requests: Deferred[] = [];
  const stationsListeners: ((u: unknown) => void)[] = [];
  const recentsListeners: (() => void)[] = [];
  const stateListeners: ((s: unknown) => void)[] = [];
  const directoryListeners: ((s: unknown) => void)[] = [];
  const plays: Station[] = [];
  let resumes = 0;
  const defer = (what: string) =>
    new Promise((resolve, reject) => {
      requests.push({ what, resolve, reject });
    });
  return {
    requests,
    stationsListeners,
    recentsListeners,
    stateListeners,
    directoryListeners,
    plays,
    resumed: () => resumes,
    play: (s: Station) => {
      plays.push(s);
      return Promise.resolve();
    },
    resume: () => {
      resumes += 1;
      return Promise.resolve();
    },
    onState: (cb: (s: unknown) => void) => {
      stateListeners.push(cb);
      return Promise.resolve(() => {});
    },
    onDirectoryState: (cb: (s: unknown) => void) => {
      directoryListeners.push(cb);
      return Promise.resolve(() => {});
    },
    listStations: (countryCode: string) => defer(`cc:${countryCode}`),
    listFavourites: () => defer("favourites"),
    listRecents: () => defer("recents"),
    directoryEnsure: () => defer("ensure"),
    search: (query: string, scope: SearchScope, limit: number) =>
      defer(`search:${scope.kind === "all" ? "all" : `${scope.country_code} only`}:${query}:${limit}`),
    onStationsUpdated: (cb: (u: unknown) => void) => {
      stationsListeners.push(cb);
      return Promise.resolve(() => {});
    },
    onRecentsUpdated: (cb: () => void) => {
      recentsListeners.push(cb);
      return Promise.resolve(() => {});
    },
  };
});

vi.mock("../api", () => ({
  stations: {
    listStations: mock.listStations,
    listFavourites: mock.listFavourites,
    listRecents: mock.listRecents,
    search: mock.search,
    directoryEnsure: mock.directoryEnsure,
  },
  audio: { play: mock.play, resume: mock.resume },
  onStationsUpdated: mock.onStationsUpdated,
  onRecentsUpdated: mock.onRecentsUpdated,
  onState: mock.onState,
  onDirectoryState: mock.onDirectoryState,
}));

function station(name: string, cc: string): Station {
  return {
    uuid: `${cc}-${name}`,
    name,
    url: `https://example.invalid/${name}`,
    homepage: "",
    favicon: "",
    country_code: cc,
    codec: "mp3",
    codec_raw: "MP3",
    bitrate_kbps: 128,
    hls: false,
    video: false,
    votes: 1,
    click_count: 0,
    click_trend: 0,
    geo: null,
    state: "",
    last_check_ok: true,
  };
}

function listed(cc: string, names: string[], refreshing = false): ListedStations {
  return {
    country_code: cc,
    items: names.map((n) => station(n, cc)),
    fetched_at: 0,
    age_secs: 3600,
    source: { kind: "cached" },
    refreshing,
  };
}

const country = (cc: string): ListSource => ({ kind: "country", cc });
const mine: ListSource = { kind: "mine" };
const requests = (): Deferred[] => mock.requests as unknown as Deferred[];
const whats = () => requests().map((r) => r.what);
const resolve = (r: Deferred, l: unknown) => act(async () => r.resolve(l));
const reject = (r: Deferred, e: unknown) => act(async () => r.reject(e));
const offline = { code: "stations_unreachable", message: "radio-browser unreachable after 3 attempt(s) in 3.01s" };
const emit = (u: StationsUpdated) => act(async () => mock.stationsListeners.forEach((cb) => cb(u)));
const emitRecents = () => act(async () => mock.recentsListeners.forEach((cb) => cb()));
const emitDirectory = (s: DirectoryState) => act(async () => mock.directoryListeners.forEach((cb) => cb(s)));
const emitState = (kind: string) => act(async () => mock.stateListeners.forEach((cb) => cb({ kind })));
let cleared = 0;
// The countries the list asked `Panel` to select (the switching click).
const switched: string[] = [];
// What the list last reported about its search field (M5a commit 7: no list to search).
let listFailed: boolean | null = null;
// How often the list sent the focus to the country select.
let toCountry = 0;
const countryNames: Record<string, string> = { PT: "Portugal", FR: "France", US: "United States" };
const list = (
  source: ListSource,
  showGeneration = 0,
  storeGeneration = 0,
  playingUuid: string | null = null,
  filter: MapHit | null = null,
  query = "",
  directory: { gen: number | null; only?: boolean } | null = null,
) => (
  <StationList
    source={source}
    countryName={source.kind === "country" ? (countryNames[source.cc] ?? source.cc) : ""}
    showGeneration={showGeneration}
    storeGeneration={storeGeneration}
    playingUuid={playingUuid}
    filter={filter}
    onClearFilter={() => {
      cleared += 1;
    }}
    query={query}
    across={directory !== null && directory.only !== true}
    hasDirectory={directory !== null}
    directoryGen={directory?.gen ?? null}
    onSwitchCountry={(cc) => switched.push(cc)}
    onListFailed={(f) => {
      listFailed = f;
    }}
    onFocusCountry={() => {
      toCountry += 1;
    }}
  />
);

afterEach(() => {
  cleanup();
  mock.requests.length = 0;
  mock.stationsListeners.length = 0;
  mock.recentsListeners.length = 0;
  mock.stateListeners.length = 0;
  mock.directoryListeners.length = 0;
  mock.plays.length = 0;
  cleared = 0;
  switched.length = 0;
  listFailed = null;
  toCountry = 0;
});

const UNREACHABLE = "Can't reach the station directory. It may be down, or your internet connection may be.";
const notice = () => document.querySelector("[data-measure='list_notice'] p")?.textContent ?? null;
const rowNames = () =>
    screen
      .queryAllByRole("button")
      .filter((b) => b.getAttribute("aria-label")?.startsWith("Play "))
      .map((b) => b.getAttribute("aria-label")!.slice("Play ".length));
const focusedName = () => document.activeElement?.getAttribute("aria-label");
const again = () => screen.queryByRole("button", { name: "Try again" });

describe("StationList", () => {
  // 1. The wrong-source guard: a slow reply for the previous country landing after the fast one
  //    for the current selection is dropped. Fails if the late reply replaces the list.
  it("drops a reply for a country that is no longer selected", async () => {
    const view = render(list(country("PT")));
    expect(whats()).toEqual(["cc:PT"]);
    view.rerender(list(country("FR")));
    expect(whats()).toEqual(["cc:PT", "cc:FR"]);
    await resolve(requests()[1], listed("FR", ["FIP"]));
    expect(screen.getByText("FIP")).toBeTruthy();
    await resolve(requests()[0], listed("PT", ["Antena 1"]));
    expect(screen.getByText("FIP")).toBeTruthy();
    expect(screen.queryByText("Antena 1")).toBeNull();
    expect(screen.getByText(/1 stations/)).toBeTruthy();
  });

  // 2. `stations:updated` landed → the list is requested again; another country's event is not
  //    ours. Fails if no third request, or if PT's event triggers one.
  it("re-requests the selected country when its refresh landed, and ignores another's", async () => {
    render(list(country("FR")));
    await resolve(requests()[0], listed("FR", ["FIP"], true));
    expect(screen.getByText(/updating…/)).toBeTruthy();
    await emit({ country_code: "PT", outcome: "landed" });
    expect(requests()).toHaveLength(1);
    await emit({ country_code: "FR", outcome: "landed" });
    expect(whats()).toEqual(["cc:FR", "cc:FR"]);
    await resolve(requests()[1], listed("FR", ["FIP", "France Inter"]));
    expect(screen.getByText("France Inter")).toBeTruthy();
    expect(screen.queryByText(/updating…/)).toBeNull();
  });

  // 3. `stations:updated` failed → `updating…` clears, the line says the refresh failed
  //    (`, couldn't refresh`), and nothing is requested. Fails if the flag stays, if
  //    the failure is not said, or if a request follows.
  it("clears the refreshing flag on a failed refresh without asking again", async () => {
    render(list(country("FR")));
    await resolve(requests()[0], listed("FR", ["FIP"], true));
    expect(screen.getByText(/^1 stations in France · updating…$/)).toBeTruthy();
    await emit({ country_code: "FR", outcome: "failed" });
    expect(screen.getByText(/ · updated 60 min ago, couldn't refresh$/)).toBeTruthy();
    expect(screen.queryByText(/updating…/)).toBeNull();
    expect(requests()).toHaveLength(1);
  });

  // 4. A show re-requests the selected source. Fails if `showGeneration` changes nothing.
  it("re-requests the selected source on every show", async () => {
    const view = render(list(country("FR")));
    await resolve(requests()[0], listed("FR", ["FIP"]));
    view.rerender(list(country("FR"), 1));
    expect(whats()).toEqual(["cc:FR", "cc:FR"]);
    view.rerender(list(country("FR"), 1));
    expect(requests()).toHaveLength(2);
  });

  // 5. ★ on lists the favourites, then the recents not among them, marked and counted, and a
  //    late reply for the country left behind is dropped. Fails if the country's rows show over
  //    the ★ list, if a favourite shows twice, or if the order is not favourites first.
  it("lists the favourites then the recents with ★ on, and drops the country reply left behind", async () => {
    const view = render(list(country("PT")));
    view.rerender(list(mine));
    expect(whats()).toEqual(["cc:PT", "favourites", "recents"]);
    await resolve(requests()[1], [station("Jazz FM", "GB")]);
    expect(screen.queryByText(/Jazz FM/)).toBeNull();
    await resolve(requests()[2], [station("FIP", "FR"), station("Jazz FM", "GB")]);
    expect(screen.getAllByRole("button").map((b) => b.textContent)).toEqual([
      expect.stringMatching(/^🇬🇧★ Jazz FM/),
      expect.stringMatching(/^🇫🇷FIP/),
    ]);
    expect(screen.getByText("1 favourites · 2 recents")).toBeTruthy();
    await resolve(requests()[0], listed("PT", ["Antena 1"]));
    expect(screen.queryByText("Antena 1")).toBeNull();
    expect(screen.getByText("★ Jazz FM")).toBeTruthy();
  });

  // 5b. 0.1.8, one row per station: a recent that is another stream of a favourite's station is
  //     that favourite, not a second row. Fails if ★ compares only the streams stored.
  it("hides a recent whose station is a favourite through another stream", async () => {
    render(list(mine));
    const old = station("FIP", "FR");
    await resolve(requests()[0], [old]);
    await resolve(requests()[1], [
      { ...station("FIP HD", "FR"), streams: [old.uuid] },
      { ...station("TSF", "PT"), streams: ["another"] },
    ]);
    expect(screen.getByText("★ FIP")).toBeTruthy();
    expect(screen.queryByText("FIP HD")).toBeNull();
    expect(screen.getByText("TSF")).toBeTruthy();
  });

  // F1. Rows carry their flag only in a list that can mix countries (Martín's answer 2): ★'s do,
  //     the placeholder for a station with no country; a single country's, the no-country list's
  //     included, do not. Fails if every list's rows are flagged (the named mutation), or none.
  it("F1. ★'s rows carry flags, a country's and the no-country list's do not", async () => {
    const flags = () => Array.from(document.querySelectorAll("[data-measure='row_flag']")).map((e) => e.textContent);
    const view = render(list(mine));
    await resolve(requests()[0], [station("Jazz FM", "GB")]);
    await resolve(requests()[1], [station("Nowhere", "")]);
    expect(flags()).toEqual(["🇬🇧", NO_COUNTRY_GLYPH]);
    for (const [cc, name] of [["FR", "FIP"], ["", "Nowhere"]]) {
      view.rerender(list(country(cc)));
      await resolve(requests()[requests().length - 1], listed(cc, [name]));
      expect(screen.getByText(name)).toBeTruthy();
      expect(flags(), cc).toEqual([]);
    }
  });

  // 6. The guard the other way: a ★ reply landing after ★ was turned off is dropped. Fails if
  //    the stores' rows replace the country's — finding C: the guard covers whichever list shows.
  it("drops a ★ reply that lands after ★ was turned off", async () => {
    const view = render(list(mine));
    expect(whats()).toEqual(["favourites", "recents"]);
    view.rerender(list(country("FR")));
    expect(whats()).toEqual(["favourites", "recents", "cc:FR"]);
    await resolve(requests()[2], listed("FR", ["France Inter"]));
    await resolve(requests()[0], [station("Jazz FM", "GB")]);
    await resolve(requests()[1], [station("FIP", "FR")]);
    expect(screen.getByText("France Inter")).toBeTruthy();
    expect(screen.queryByText(/Jazz FM/)).toBeNull();
    expect(screen.queryByText("FIP")).toBeNull();
    expect(screen.getByText(/1 stations/)).toBeTruthy();
  });

  // 7. `recents:updated` re-requests the ★ list only while it is shown. Fails if a country list
  //    is re-requested on it, or if the ★ list is not.
  it("re-requests the ★ list on recents:updated, and only while it shows", async () => {
    const view = render(list(country("FR")));
    await resolve(requests()[0], listed("FR", ["FIP"]));
    await emitRecents();
    expect(requests()).toHaveLength(1);
    view.rerender(list(mine));
    expect(whats()).toEqual(["cc:FR", "favourites", "recents"]);
    await resolve(requests()[1], []);
    await resolve(requests()[2], [station("FIP", "FR")]);
    await emitRecents();
    expect(whats()).toEqual(["cc:FR", "favourites", "recents", "favourites", "recents"]);
  });

  // 8. A favourite toggle (`storeGeneration`) re-requests the ★ list only. Fails if it
  //    re-requests a country list.
  it("re-requests the ★ list on a favourite toggle, and only the ★ list", async () => {
    const view = render(list(country("FR")));
    await resolve(requests()[0], listed("FR", ["FIP"]));
    view.rerender(list(country("FR"), 0, 1));
    expect(requests()).toHaveLength(1);
    view.rerender(list(mine, 0, 1));
    expect(whats()).toEqual(["cc:FR", "favourites", "recents"]);
    view.rerender(list(mine, 0, 2));
    expect(whats()).toEqual(["cc:FR", "favourites", "recents", "favourites", "recents"]);
  });

  // 9. A click on the playing row does nothing, on the paused row resumes, on another row plays
  //    (M3b 5, F2). Fails if the row always plays.
  it("does nothing on the playing row, resumes the paused one, plays another", async () => {
    const view = render(list(country("FR"), 0, 0, "FR-FIP"));
    await resolve(requests()[0], listed("FR", ["FIP", "France Inter"]));
    await emitState("playing");
    fireEvent.click(screen.getByRole("button", { name: "Play FIP" }));
    expect(mock.plays).toEqual([]);
    expect(mock.resumed()).toBe(0);
    await emitState("paused");
    fireEvent.click(screen.getByRole("button", { name: "Play FIP" }));
    expect(mock.plays).toEqual([]);
    expect(mock.resumed()).toBe(1);
    fireEvent.click(screen.getByRole("button", { name: "Play France Inter" }));
    expect(mock.plays).toEqual([station("France Inter", "FR")]);
    view.unmount();
  });

  // 10. A click on the playing row while `reconnecting` does nothing: the row reads it as
  //    audible, the reading the transport is pinned to in Transport.test.tsx (`/code-review`
  //    finding 3). Fails if `audible` stops counting `reconnecting` — a `play` there is a second
  //    vote and a reset backoff.
  it("does nothing on the playing row while reconnecting — the row reads it as audible", async () => {
    render(list(country("FR"), 0, 0, "FR-FIP"));
    await resolve(requests()[0], listed("FR", ["FIP"]));
    await emitState("reconnecting");
    const resumed = mock.resumed();
    fireEvent.click(screen.getByRole("button", { name: "Play FIP" }));
    expect(mock.plays).toEqual([]);
    expect(mock.resumed()).toBe(resumed);
  });

  // 10b. 0.1.8: another stream of the row's station plays (a favourite's), so its click replays
  //      nothing; one of another station does. Fails if the row compares only the stream it shows.
  it("does not replay a station playing through another of its streams", async () => {
    render(list(country("FR"), 0, 0, "old"));
    const fip = { ...station("FIP", "FR"), streams: ["older", "old"] };
    await resolve(requests()[0], { ...listed("FR", []), items: [fip, station("TSF", "FR")] });
    await emitState("playing");
    fireEvent.click(screen.getByRole("button", { name: "Play FIP" }));
    expect(mock.plays).toEqual([]);
    fireEvent.click(screen.getByRole("button", { name: "Play TSF" }));
    expect(mock.plays).toHaveLength(1);
  });

  // 11. The previous source's error does not outlive a source change: PT's failure is not shown
  //    as FR's status while FR's reply is on its way (`/code-review` finding 4). On a show with
  //    the same source the last answer stays until the new one lands — that is a re-request,
  //    not a change. Fails on the code before it, where `error` was cleared only by a reply.
  it("clears the previous source's error when the source changes, and keeps it across a show", async () => {
    const view = render(list(country("PT")));
    await reject(requests()[0], offline);
    expect(screen.getByText(UNREACHABLE)).toBeTruthy();
    view.rerender(list(country("PT"), 1));
    expect(whats()).toEqual(["cc:PT", "cc:PT"]);
    expect(screen.getByText(UNREACHABLE)).toBeTruthy();
    view.rerender(list(country("FR"), 1));
    expect(whats()).toEqual(["cc:PT", "cc:PT", "cc:FR"]);
    expect(screen.queryByText(UNREACHABLE)).toBeNull();
    expect(notice()).toBe("Loading stations…");
    await resolve(requests()[2], listed("FR", ["FIP"]));
    expect(screen.getByText("FIP")).toBeTruthy();
    await reject(requests()[1], offline);
    expect(screen.queryByText(UNREACHABLE)).toBeNull();
  });

  // 12. A reply is not serialised outside the measurement harness: `JSON.stringify` of a 750-row
  //    list (~319 KB) fed only `?measure=perf`'s `reply_bytes` (`/code-review` finding 5; a
  //    `JSON.stringify` spy). Fails on the code before it, where every reply paid it.
  it("does not serialise a reply outside the measurement harness", async () => {
    render(list(country("FR")));
    const stringify = vi.spyOn(JSON, "stringify");
    try {
      await resolve(requests()[0], listed("FR", ["FIP"]));
      expect(screen.getByText("FIP")).toBeTruthy();
      expect(stringify).not.toHaveBeenCalled();
    } finally {
      stringify.mockRestore();
    }
  });
  // ---- M4c k+4: the dot filter (decision 3) ----

  const chip = () => screen.queryByRole("button", { name: "Show all stations" });

  // ---- M5a commit 3: the list is virtualised ----

  const rendered = () => Array.from(document.querySelectorAll<HTMLElement>("li[data-index]"));
  const key = (k: string) => {
    const el = document.activeElement;
    if (el !== null) fireEvent.keyDown(el, { key: k });
  };

  // V1. Only the rows in the viewport plus the overscan exist: the setup file gives the list's
  //     viewport 196 px and the pitch 24, so the window is 9 rows and the overscan 8 each side.
  //     Fails on the plain list (7 169 `li`), on a virtualiser without a window (`overscan`
  //     wide open), and if the window is empty (the lower bound: a 0-size viewport renders none).
  it("V1. 7 169 rows render at most the window plus overscan", async () => {
    render(list(country("US")));
    const names = Array.from({ length: 7169 }, (_, i) => `S${i}`);
    await resolve(requests()[0], listed("US", names));
    expect(rowNames().length).toBeGreaterThanOrEqual(9);
    expect(rowNames().length).toBeLessThanOrEqual(9 + 16);
    expect(rowNames()[0]).toBe("S0");
    expect(rendered()[0].getAttribute("aria-setsize")).toBe("7169");
  });

  // V2. VoiceOver is told the position and the total of every rendered row (`aria-setsize`,
  //     `aria-posinset` on the `listitem`), so a row reads "12 of 7 169" though only the window
  //     exists. Fails if either attribute is missing or off by one.
  it("V2. rows carry aria-setsize and aria-posinset", async () => {
    render(list(country("PT")));
    await resolve(requests()[0], listed("PT", ["A", "B", "C"]));
    expect(rendered().map((li) => [li.getAttribute("aria-posinset"), li.getAttribute("aria-setsize")])).toEqual([
      ["1", "3"],
      ["2", "3"],
      ["3", "3"],
    ]);
  });

  // V6. Every rendered row names its station (`data-uuid` on the `listitem`), which is what the
  //     measurement harness's switching click checks before it clicks (`rowToClick`). Fails if the
  //     attribute is missing or names another row's station.
  it("V6. rows carry their station's uuid", async () => {
    render(list(country("PT")));
    await resolve(requests()[0], listed("PT", ["A", "B", "C"]));
    expect(rendered().map((li) => li.getAttribute("data-uuid"))).toEqual(["PT-A", "PT-B", "PT-C"]);
  });

  // V3. The keyboard reaches every row: ArrowDown moves focus to the next row, which exists
  //     though it is far outside the window; Home and End to the first and last; ArrowUp back.
  //     Fails if the arrows do nothing (Tab reaches only the rendered rows), or if the target row
  //     is not in the DOM when focus is moved to it.
  it("V3. ArrowDown moves focus to the next row and brings an off-window row into the DOM", async () => {
    render(list(country("US")));
    const names = Array.from({ length: 100 }, (_, i) => `S${i}`);
    await resolve(requests()[0], listed("US", names));
    act(() => screen.getByRole("button", { name: "Play S0" }).focus());
    for (let i = 0; i < 40; i++) act(() => key("ArrowDown"));
    expect(focusedName()).toBe("Play S40");
    expect(document.querySelector('li[data-index="40"]')).not.toBeNull();
    act(() => key("End"));
    expect(focusedName()).toBe("Play S99");
    act(() => key("ArrowUp"));
    expect(focusedName()).toBe("Play S98");
    act(() => key("Home"));
    expect(focusedName()).toBe("Play S0");
    act(() => key("ArrowUp"));
    expect(focusedName()).toBe("Play S0");
  });

  // V3b. A key that moves focus nowhere leaves nothing behind (review F4): Home on row 0 and End on
  //      the last row, then a click on row 5 and Space, which plays row 5. Fails if the key's
  //      target stays pending: the click's render then hands focus back to it, and Space plays it.
  it.each([
    ["Home", "S0"],
    ["End", "S7"],
  ])("V3b. %s on the row it leads to does not take focus back from a later click", async (k, from) => {
    render(list(country("US")));
    await resolve(requests()[0], listed("US", Array.from({ length: 8 }, (_, i) => `S${i}`)));
    act(() => screen.getByRole("button", { name: `Play ${from}` }).focus());
    act(() => key(k));
    expect(focusedName()).toBe(`Play ${from}`);
    act(() => screen.getByRole("button", { name: "Play S5" }).focus());
    expect(focusedName()).toBe("Play S5");
    act(() => (document.activeElement as HTMLElement).click());
    expect(mock.plays.map((s) => s.name)).toEqual(["S5"]);
  });

  // V4. A focused row stays mounted when the list scrolls it out of the window (brief 2026-12-02,
  //     amendment a): removed, it would drop focus to the body. The viewport is scrolled 500 rows
  //     down (jsdom keeps the `scrollTop` it is given; the virtualiser reads it on `scroll`).
  //     Fails if the range is the window alone: row 3 unmounts and `activeElement` is the body.
  it("V4. a focused row stays mounted when scrolled out of the window", async () => {
    render(list(country("US")));
    const names = Array.from({ length: 7169 }, (_, i) => `S${i}`);
    await resolve(requests()[0], listed("US", names));
    act(() => screen.getByRole("button", { name: "Play S3" }).focus());
    const viewport = document.querySelector<HTMLElement>('[data-measure="list_viewport"]')!;
    viewport.scrollTop = 500 * 24;
    act(() => {
      fireEvent.scroll(viewport);
    });
    expect(rowNames()).toContain("S500");
    expect(focusedName()).toBe("Play S3");
    expect(rendered().filter((li) => li.getAttribute("data-index") === "3")).toHaveLength(1);
  });

  // 13. A filter shows its stations only, in the list's order — not the hit's: `map_hit` answers
  //     list order, but the page must not depend on it. Fails if the filter is ignored, or if the
  //     rows follow the filter's order.
  it("13. the filtered list shows the filter's rows in list order", async () => {
    const filter: MapHit = { uuids: ["PT-D", "PT-B"], n: 2, place: "" };
    render(list(country("PT"), 0, 0, null, filter));
    await resolve(requests()[0], listed("PT", ["A", "B", "C", "D"]));
    expect(rowNames()).toEqual(["B", "D"]);
  });

  // 14. The chip's text: "✕ {n} station(s)", "· {place}" appended when the place is non-empty;
  //     n is the dot's count. No chip without a filter. Fails on the plural for one, a dangling
  //     "·" with no place, or a chip with no filter.
  it("14. the chip's text for n = 1 and 3, with and without a place; none without a filter", async () => {
    const cases: [MapHit, string][] = [
      [{ uuids: ["PT-A"], n: 1, place: "" }, "✕ 1 station"],
      [{ uuids: ["PT-A"], n: 1, place: "Lisboa" }, "✕ Lisboa · 1 station"],
      [{ uuids: ["PT-A", "PT-B", "PT-C"], n: 3, place: "" }, "✕ 3 stations"],
      [{ uuids: ["PT-A", "PT-B", "PT-C"], n: 3, place: "Porto" }, "✕ Porto · 3 stations"],
    ];
    const view = render(list(country("PT")));
    await resolve(requests()[0], listed("PT", ["A", "B", "C"]));
    expect(chip()).toBeNull();
    for (const [filter, text] of cases) {
      view.rerender(list(country("PT"), 0, 0, null, filter));
      expect(chip()!.textContent).toBe(text);
    }
  });

  // 15. The chip is a button (keyboard-reachable, labelled) that asks `Panel` to clear the
  //     filter; with the filter gone every row is back. Fails if the chip is not a button or
  //     reports nothing.
  it("15. the chip clears the filter", async () => {
    const filter: MapHit = { uuids: ["PT-B"], n: 1, place: "" };
    const view = render(list(country("PT"), 0, 0, null, filter));
    await resolve(requests()[0], listed("PT", ["A", "B", "C"]));
    expect(chip()!.tagName).toBe("BUTTON");
    fireEvent.click(chip()!);
    expect(cleared).toBe(1);
    view.rerender(list(country("PT")));
    expect(rowNames()).toEqual(["A", "B", "C"]);
  });

  // 16. A `landed` reload keeps the filter by uuid: the reloaded list is filtered again, a uuid
  //     gone from it drops out, and when none is left the list's empty text shows under the
  //     chip. Fails if the filtered rows are kept from the first list (a stale row survives the
  //     reload), or if the empty text needs the whole list empty.
  it("16. a landed reload keeps the filter and drops a vanished uuid", async () => {
    const filter: MapHit = { uuids: ["PT-B", "PT-C"], n: 2, place: "" };
    render(list(country("PT"), 0, 0, null, filter));
    await resolve(requests()[0], listed("PT", ["A", "B", "C"]));
    expect(rowNames()).toEqual(["B", "C"]);
    await emit({ country_code: "PT", outcome: "landed" });
    await resolve(requests()[1], listed("PT", ["A", "C", "E"]));
    expect(rowNames()).toEqual(["C"]);
    expect(chip()!.textContent).toBe("✕ 2 stations");
    await emit({ country_code: "PT", outcome: "landed" });
    await resolve(requests()[2], listed("PT", ["A", "E"]));
    expect(rowNames()).toEqual([]);
    expect(chip()).not.toBeNull();
    expect(screen.getByText("These stations are no longer listed.")).toBeTruthy();
  });

  // V5. The focused row is its station's, not its place's (review F5): a list that lands again with
  //     forty rows more above it moves the station out of the window, and its row stays mounted
  //     with the focus. Fails if the focus is held by index: row 3 is kept, which is now another
  //     station, and S3's row goes with the focus.
  it("V5. a focused row keeps focus when a reload moves it out of the window", async () => {
    render(list(country("US")));
    const names = Array.from({ length: 10 }, (_, i) => `S${i}`);
    await resolve(requests()[0], listed("US", names));
    act(() => screen.getByRole("button", { name: "Play S3" }).focus());
    await emit({ country_code: "US", outcome: "landed" });
    const above = Array.from({ length: 40 }, (_, i) => `N${i}`);
    await resolve(requests()[1], listed("US", [...above, ...names]));
    expect(focusedName()).toBe("Play S3");
    expect(document.activeElement!.closest("li")!.getAttribute("data-index")).toBe("43");
    act(() => key("ArrowDown"));
    expect(focusedName()).toBe("Play S4");
  });

  // ---- the search (M5a part 2) ----

  const line = () => document.querySelector("[data-measure='stations_provenance']")?.textContent ?? null;
  const flags = () => Array.from(document.querySelectorAll("[data-measure='row_flag']")).map((e) => e.textContent);
  const more = () => document.querySelector("[data-measure='more_matches']");
  const found = (rows: Station[], over: Partial<SearchResult> = {}): SearchResult => ({
    gen: 1,
    basis: "directory",
    total: rows.length,
    rows,
    ...over,
  });
  const jazz = [station("Jazz FM", "GB"), station("FIP Jazz", "FR"), station("Nowhere Jazz", "")];
  // The list with a search: across countries over directory `gen`, unless told otherwise.
  const searching = (
    query: string,
    directory: { gen: number | null; only?: boolean } | null = { gen: 1 },
    cc = "PT",
    show = 0,
  ) => list(country(cc), show, 0, null, null, query, directory);

  // S1. The rows are the result's, in its order, whatever the country's list holds, asked for with
  //     the cap of 200; a blank query asks nothing. Their flags say the country, as they can be of
  //     several. Fails if the page narrows its own list to the result (no row of it is in PT's), or
  //     re-orders it.
  it("S1. the rows are the search's own, in its order, with their flags", async () => {
    const view = render(searching("   "));
    await resolve(requests()[0], listed("PT", ["A", "B"]));
    expect(whats()).toEqual(["cc:PT"]);
    expect(rowNames()).toEqual(["A", "B"]);
    view.rerender(searching("jazz"));
    expect(whats()).toEqual(["cc:PT", "search:all:jazz:200"]);
    await resolve(requests()[1], found(jazz));
    expect(rowNames()).toEqual(["Jazz FM", "FIP Jazz", "Nowhere Jazz"]);
    expect(flags()).toEqual(["🇬🇧", "🇫🇷", NO_COUNTRY_GLYPH]);
    expect(line()).toBe("3 matches");
    view.rerender(searching(""));
    expect(rowNames()).toEqual(["A", "B"]);
    expect(flags()).toEqual([]);
  });

  // S2. Within the country (the toggle on): asked with its code, the lines say where, and the rows
  //     carry no flag, as they are all of one country. Fails if the scope is not sent, or the line
  //     reads as if every country had been searched.
  it("S2. within the country: its scope, its name in the lines, no flags", async () => {
    const view = render(searching("fi", { gen: 1, only: true }, "FR"));
    await resolve(requests()[0], listed("FR", ["FIP"]));
    expect(whats()).toContain("search:FR only:fi:200");
    await resolve(requests()[1], found([station("FIP", "FR")]));
    expect(line()).toBe("1 match in France");
    expect(flags()).toEqual([]);
    view.rerender(searching("xyz", { gen: 1, only: true }, "FR"));
    await resolve(requests()[2], found([]));
    expect(line()).toBe("0 matches in France");
    expect(screen.getByText('No stations match "xyz" in France')).toBeTruthy();
  });

  // S3. A cut result says so twice, in the count line and in a last line that is no row: no button,
  //     no index, one pitch past the last row. One that is whole says neither. Fails if the total is
  //     the rows' count, or if the last line can be focused or played.
  it("S3. a cut result: the count line and the last line say so", async () => {
    const view = render(searching("radio"));
    const rows = Array.from({ length: 200 }, (_, i) => station(`R${i}`, "PT"));
    await resolve(requests()[1], found(rows, { total: 49827 }));
    const text = "200 of 49 827 · type more to narrow";
    expect(line()).toBe(text);
    expect(more()!.textContent).toBe(text);
    expect(more()!.querySelector("button")).toBeNull();
    expect((more() as HTMLElement).style.getPropertyValue("--row-index")).toBe("200");
    expect(more()!.parentElement!.style.getPropertyValue("--list-total")).toBe("201");
    view.rerender(searching("jazz"));
    await resolve(requests()[2], found(jazz));
    expect(more()).toBeNull();
  });

  // S4. One search in flight, the latest wins: while "r" is out, "ra" and "rad" ask nothing; its
  //     reply is dropped, and "rad" is asked then and shown. A reply for the other scope is dropped
  //     the same way. Fails if each keystroke sends, or if a late reply shows.
  it("S4. a late reply for an older query or scope is dropped; the latest is asked once it lands", async () => {
    const view = render(searching("r"));
    await resolve(requests()[0], listed("PT", ["Radar"]));
    view.rerender(searching("ra"));
    view.rerender(searching("rad"));
    expect(whats()).toEqual(["cc:PT", "search:all:r:200"]);
    await resolve(requests()[1], found(jazz));
    expect(rowNames()).toEqual(["Radar"]);
    expect(whats().slice(2)).toEqual(["search:all:rad:200"]);
    view.rerender(searching("rad", { gen: 1, only: true }));
    await resolve(requests()[2], found(jazz));
    expect(rowNames()).toEqual(["Radar"]);
    expect(whats().slice(3)).toEqual(["search:PT only:rad:200"]);
    await resolve(requests()[3], found([station("Radar", "PT")]));
    expect(line()).toBe("1 match in Portugal");
  });

  // S5. Offline with nothing cached the list says so where the rows would be, and the list reports that the country has
  //     no list (`Panel` disables the field when there is no directory either); a list landing
  //     reports it. With a directory the search runs all the same. Fails if the field is never told,
  //     or if the search waits for the country's list.
  it("S5. no list for the country is reported, and does not stop a search of the directory", async () => {
    const view = render(list(country("FR")));
    expect(listFailed).not.toBe(true);
    await reject(requests()[0], offline);
    expect(notice()).toBe(UNREACHABLE);
    expect(line()).toBeNull();
    expect(listFailed).toBe(true);
    view.rerender(searching("jazz", { gen: 1 }, "FR"));
    await resolve(requests()[1], found(jazz));
    expect(line()).toBe("3 matches");
    view.rerender(list(country("FR")));
    await emit({ country_code: "FR", outcome: "landed" });
    await resolve(requests()[2], listed("FR", ["FIP"]));
    expect(listFailed).toBe(false);
  });

  // S6. The result held stays shown while the next is out, under its own query and scope: "zz"
  //     matched nothing, "z" is typed and out, then the toggle pressed, and the line still says "zz",
  //     everywhere. Fails if it names the typed query or the new scope, neither of which was answered.
  it("S6. a held reply: the empty line names the query and scope whose result is shown", async () => {
    const view = render(searching("zz"));
    await resolve(requests()[1], found([]));
    expect(screen.getByText('No stations match "zz"')).toBeTruthy();
    view.rerender(searching("z"));
    view.rerender(searching("z", { gen: 1, only: true }));
    expect(screen.getByText('No stations match "zz"')).toBeTruthy();
    expect(line()).toBe("0 matches");
  });

  // S7. A3: the search is asked again when the directory is another one (`gen`), and not after a
  //     304, which keeps it; nor when the page learns the `gen` it already searched (mounted during a
  //     refresh that ended in a 304). The old result stays until the new one lands. Fails if a 304
  //     re-asks, or if a new directory does not.
  it("S7. a new directory asks again, a 304 does not", async () => {
    const view = render(searching("jazz", { gen: null }));
    await resolve(requests()[1], found(jazz, { gen: 3 }));
    const asked = () => whats().filter((w) => w.startsWith("search:")).length;
    view.rerender(searching("jazz", { gen: 3 }));
    view.rerender(searching("jazz", { gen: 3 }));
    expect(asked()).toBe(1);
    view.rerender(searching("jazz", { gen: 4 }));
    expect(asked()).toBe(2);
    expect(rowNames()).toEqual(["Jazz FM", "FIP Jazz", "Nowhere Jazz"]);
    await resolve(requests()[2], found([jazz[1]], { gen: 4 }));
    expect(rowNames()).toEqual(["FIP Jazz"]);
  });

  // S8. With no directory the country's list is searched: not before it is in, and again when it
  //     lands again; another country's landing asks nothing. The first directory then searches all
  //     countries. Fails if a landed list leaves the old rows, or if the search is asked of a country
  //     with nothing stored yet ("No stations match" while it loads).
  it("S8. with no directory: the country's list, and again when it lands", async () => {
    const view = render(searching("a", null));
    expect(whats()).toEqual(["cc:PT"]);
    await resolve(requests()[0], listed("PT", ["A", "B"]));
    expect(whats().slice(1)).toEqual(["search:PT only:a:200"]);
    await resolve(requests()[1], found([station("A", "PT")], { basis: "country" }));
    expect(line()).toBe("1 match in Portugal");
    await emit({ country_code: "FR", outcome: "landed" });
    expect(whats()).toHaveLength(2);
    await emit({ country_code: "PT", outcome: "landed" });
    await resolve(requests()[2], listed("PT", ["A", "Antena"]));
    expect(whats().slice(3)).toEqual(["search:PT only:a:200"]);
    await resolve(requests()[3], found([station("A", "PT"), station("Antena", "PT")], { basis: "country", gen: 2 }));
    expect(rowNames()).toEqual(["A", "Antena"]);
    view.rerender(searching("a", { gen: 1 }));
    expect(whats().slice(4)).toEqual(["search:all:a:200"]);
  });

  // S9. A failed search is said, not shown as no match: no rows, no count line, and in the list
  //     `The search didn't work.`. Fails if the rejection is rendered as an empty result
  //     ("No stations match …"), if a count line stays ("0 matches"), or if the error's
  //     own text is shown.
  it("S9. a failed search says so, with no count line", async () => {
    render(searching("fi"));
    await resolve(requests()[0], listed("PT", ["A"]));
    await reject(requests()[1], { code: "cache", message: "database is locked" });
    expect(rowNames()).toEqual([]);
    expect(screen.getByText("The search didn't work.")).toBeTruthy();
    expect(screen.queryByText(/No stations match/)).toBeNull();
    expect(line()).toBeNull();
  });

  // S10. Review F6: the list goes back to its top when the rows are another result's (a new query,
  //      scope or directory) or a dot's, and stays where it is when the same result is asked again
  //      (a show). jsdom scrolls nothing, so the viewport's `scrollTo` is recorded. Fails if a
  //      narrower result opens scrolled past its best match, or if a show throws the place away.
  it("S10. another result or a dot's rows start at the top; the same result keeps its place", async () => {
    const view = render(searching("radio"));
    const tops: number[] = [];
    const viewport = document.querySelector<HTMLElement>('[data-measure="list_viewport"]')!;
    viewport.scrollTo = ((o: ScrollToOptions) => tops.push(o.top!)) as typeof viewport.scrollTo;
    await resolve(requests()[0], listed("PT", ["A", "B"]));
    await resolve(requests()[1], found(jazz));
    expect(tops).toEqual([0]);
    view.rerender(searching("radio", { gen: 1 }, "PT", 1));
    await resolve(requests()[2], listed("PT", ["A", "B"]));
    expect(tops).toEqual([0]);
    view.rerender(searching("radi", { gen: 1 }, "PT", 1));
    await resolve(requests()[3], found(jazz));
    expect(tops).toEqual([0, 0]);
    view.rerender(searching("radi", { gen: 2 }, "PT", 1));
    await resolve(requests()[4], found(jazz, { gen: 2 }));
    expect(tops).toEqual([0, 0, 0]);
    view.rerender(list(country("PT"), 1));
    expect(tops).toHaveLength(4);
    view.rerender(list(country("PT"), 1, 0, null, { uuids: ["PT-B"], n: 1, place: "" }));
    expect(tops).toHaveLength(5);
  });

  // S12. The switching click: a result of another country plays and asks for that country; one of
  //      the selected country, and one of no country, only play; a ★ row of another country only
  //      plays. Then the selection changes under the search: nothing is asked again and the rows stay,
  //      here with the directory's `gen` not yet known (the page opened during a refresh), where no
  //      answer already held can stop a second request. Fails if the click does not switch, if `""`
  //      is selected, if ★ switches, or if the switch re-runs the search.
  it("S12. a result of another country plays and switches; none else does", async () => {
    const view = render(searching("jazz", { gen: null }, "FR"));
    await resolve(requests()[1], found(jazz));
    const click = (name: string) => act(() => fireEvent.click(screen.getByRole("button", { name: `Play ${name}` })));
    click("FIP Jazz");
    click("Nowhere Jazz");
    expect(switched).toEqual([]);
    click("Jazz FM");
    expect(switched).toEqual(["GB"]);
    expect(mock.plays.map((s) => s.name)).toEqual(["FIP Jazz", "Nowhere Jazz", "Jazz FM"]);
    const before = whats().filter((w) => w.startsWith("search:")).length;
    view.rerender(searching("jazz", { gen: null }, "GB"));
    expect(rowNames()).toEqual(["Jazz FM", "FIP Jazz", "Nowhere Jazz"]);
    expect(whats().filter((w) => w.startsWith("search:"))).toHaveLength(before);
    view.rerender(list(mine));
    const last = requests().slice(-2);
    await resolve(last[0], [station("Starred", "FR")]);
    await resolve(last[1], []);
    click("Starred");
    expect(switched).toEqual(["GB"]);
  });

  // S13. "No country" as the list: its lines say "with no country", and its rows carry no flag
  //      (every one would be the glyph). Fails if a line reads "in No country" or "in ".
  it("S13. the no-country list says so in its lines", async () => {
    const view = render(list(country("")));
    await resolve(requests()[0], listed("", ["Nowhere"]));
    expect(whats()).toEqual(["cc:"]);
    expect(line()).toBe("1 stations with no country · updated 60 min ago");
    expect(flags()).toEqual([]);
    view.rerender(searching("now", { gen: 1, only: true }, ""));
    expect(whats()[1]).toBe("search: only:now:200");
    await resolve(requests()[1], found([station("Nowhere", "")]));
    expect(line()).toBe("1 match with no country");
  });

  // S14. "No country" is served from the directory, so it follows `directory:state` and not
  //      `stations:updated`, never sent for `""` (the review's F1, 2026-12-28): a refresh that ended
  //      ready → asked again, the new rows and no `updating…`; one that failed → the flag cleared,
  //      `couldn't refresh`, and nothing asked. A country's list and ★ ignore both. Fails if the
  //      list stays on `updating…` with the old rows until the next show, if a failure asks
  //      again, or if every list re-asks on a directory event.
  it("S14. the no-country list follows the directory's refresh", async () => {
    const ready: DirectoryState = { state: "ready", gen: 2, age_secs: 0, rows: 2 };
    const failed: DirectoryState = { state: "failed", error: "offline", has_directory: true };
    const view = render(list(country("")));
    await resolve(requests()[0], listed("", ["Nowhere"], true));
    expect(line()).toBe("1 stations with no country · updating…");
    await emitDirectory(failed);
    expect(line()).toBe("1 stations with no country · updated 60 min ago, couldn't refresh");
    expect(whats()).toEqual(["cc:"]);
    await emitDirectory(ready);
    expect(whats()).toEqual(["cc:", "cc:"]);
    await resolve(requests()[1], listed("", ["Nowhere", "Elsewhere"]));
    expect(line()).toBe("2 stations with no country · updated 60 min ago");
    expect(screen.getByText("Elsewhere")).toBeTruthy();
    view.rerender(list(country("FR")));
    await resolve(requests()[2], listed("FR", ["FIP"], true));
    await emitDirectory(ready);
    await emitDirectory(failed);
    expect(line()).toBe("1 stations in France · updating…");
    view.rerender(list(mine));
    const asked = whats().length;
    await emitDirectory(ready);
    expect(whats()).toHaveLength(asked);
  });

  // S11. The count line without a search: the country's kept rows, thousands grouped with a
  //      no-break space ("1 234", never broken between its digits), and a failed refresh. Fails on
  //      a bare `1234` or a breaking space, or if the failure is not said.
  it("S11. the list's own count line", async () => {
    render(list(country("US")));
    expect(line()).toBeNull();
    await resolve(requests()[0], listed("US", Array.from({ length: 1234 }, (_, i) => `S${i}`)));
    expect(line()).toBe("1 234 stations in United States · updated 60 min ago");
    await emit({ country_code: "US", outcome: "failed" });
    expect(line()).toBe("1 234 stations in United States · updated 60 min ago, couldn't refresh");
  });

  // S15. A list fetched just now says nothing about its age (0.1.8, A3). Fails if `fresh`, or an
  //      `updated 0 s ago`, comes after the count.
  it("S15. a list fetched just now shows the count alone", async () => {
    render(list(country("FR")));
    await resolve(requests()[0], { ...listed("FR", ["FIP"]), source: { kind: "fresh" }, age_secs: 0 });
    expect(line()).toBe("1 stations in France");
  });
});

// 0.1.8, part A2: what stands where the rows would be. One test per row of the brief's table.
describe("StationList with no rows", () => {
  const cannotOpen = "Ondar can't open its station data. Quit Ondar and open it again.";
  const broken = "The station directory isn't working properly right now.";
  const noDirectory = "These stations arrive with the full station directory, which isn't downloaded yet.";

  // N1. Loading, with nothing stored: the sentence, no button, no line above it. Fails if the list
  //     is blank while it waits, or offers a retry of a request that is out.
  it("N1. loading", () => {
    render(list(country("FR")));
    expect(notice()).toBe("Loading stations…");
    expect(again()).toBeNull();
    expect(document.querySelector("[data-measure='stations_provenance']")).toBeNull();
  });

  // N2. Each failure's code has its sentence, and "Try again" only where asking again can help.
  //     Fails if two codes share a sentence they should not, if the message or the code is shown, or
  //     if a list that cannot be read offers a retry.
  it.each([
    ["stations_unreachable", "FR", UNREACHABLE, true],
    ["stations", "FR", broken, true],
    ["stations_data", "FR", cannotOpen, false],
    ["no_directory", "", noDirectory, true],
    ["a code added later", "FR", broken, true],
  ])("N2. nothing stored: %s", async (code, cc, text, retry) => {
    render(list(country(cc)));
    await reject(requests()[0], { code, message: "SENTINEL" });
    expect(notice()).toBe(text);
    expect(again() !== null).toBe(retry);
    expect(screen.getByRole("alert").textContent).toBe(text);
  });

  // N3. A country with no rows, and no favourites or recents: said, with no button and not as an
  //     error. Fails if the code stands for the country's name, or if either reads as a failure.
  it("N3. empty lists", async () => {
    const view = render(list(country("FR")));
    await resolve(requests()[0], listed("FR", []));
    expect(notice()).toBe("No stations listed for France.");
    view.rerender(list(mine));
    await resolve(requests()[1], []);
    await resolve(requests()[2], []);
    expect(notice()).toBe("Nothing here yet. ☆ beside a playing station adds it to your favourites.");
    expect(again()).toBeNull();
    expect(screen.queryByRole("alert")).toBeNull();
  });

  // N4. "Try again" sends the same request once and is inactive until it answers: the sentence
  //     stays, a second press sends nothing; a second failure makes it active again. Fails if a
  //     press sends two requests, or if the button never comes back.
  it("N4. Try again asks once until it is answered", async () => {
    render(list(country("FR")));
    await reject(requests()[0], offline);
    fireEvent.click(again()!);
    fireEvent.click(again()!);
    expect(whats()).toEqual(["cc:FR", "cc:FR"]);
    expect(notice()).toBe(UNREACHABLE);
    expect(again()!.getAttribute("aria-disabled")).toBe("true");
    await reject(requests()[1], offline);
    expect(again()!.getAttribute("aria-disabled")).toBe("false");
    fireEvent.click(again()!);
    await resolve(requests()[2], listed("FR", ["FIP"]));
    expect(notice()).toBeNull();
    expect(rowNames()).toEqual(["FIP"]);
  });

  // N5. The button goes away with the focus on it: the first row takes the focus; with no row, the
  //     country select. Without the focus on it nothing moves. Fails if the focus falls to the body,
  //     or if an answer takes it from where the user has put it since.
  it("N5. the focus goes to the first row, or to the country", async () => {
    const view = render(list(country("FR")));
    await reject(requests()[0], offline);
    act(() => again()!.focus());
    fireEvent.click(again()!);
    expect(document.activeElement).toBe(again());
    await resolve(requests()[1], listed("FR", ["FIP", "Nova"]));
    expect(focusedName()).toBe("Play FIP");
    expect(toCountry).toBe(0);
    view.rerender(list(country("PT")));
    await reject(requests()[2], offline);
    act(() => again()!.focus());
    fireEvent.click(again()!);
    await resolve(requests()[3], listed("PT", []));
    expect(toCountry).toBe(1);
    view.rerender(list(country("US")));
    await reject(requests()[4], offline);
    fireEvent.click(again()!);
    await resolve(requests()[5], listed("US", ["KEXP"]));
    expect(document.activeElement).toBe(document.body);
    expect(toCountry).toBe(1);
  });

  // N6. "No country" with no directory: a press asks for the directory (Rust decides whether that
  //     fetches), and the list is asked again when it lands, not before; a fetch that failed, or one
  //     Rust is holding back, makes the button active again. Fails if the press only asks for the
  //     list, if the button stays inactive after a failure, or if the list never comes.
  it("N6. no directory: asks for it, then for the list", async () => {
    const noDir = { code: "no_directory", message: "no station directory yet" };
    render(list(country("")));
    await reject(requests()[0], noDir);
    fireEvent.click(again()!);
    expect(whats()).toEqual(["cc:", "ensure"]);
    await resolve(requests()[1], { state: "failed", error: "offline", has_directory: false });
    expect(again()!.getAttribute("aria-disabled")).toBe("false");
    fireEvent.click(again()!);
    await resolve(requests()[2], { state: "fetching", has_directory: false });
    expect(again()!.getAttribute("aria-disabled")).toBe("true");
    await emitDirectory({ state: "failed", error: "offline", has_directory: false });
    expect(again()!.getAttribute("aria-disabled")).toBe("false");
    fireEvent.click(again()!);
    await resolve(requests()[3], { state: "fetching", has_directory: false });
    expect(whats()).toEqual(["cc:", "ensure", "ensure", "ensure"]);
    await emitDirectory({ state: "ready", gen: 1, age_secs: 0, rows: 1 });
    expect(whats().slice(4)).toEqual(["cc:"]);
    await resolve(requests()[4], listed("", ["Nowhere"]));
    expect(rowNames()).toEqual(["Nowhere"]);
  });

  // N7. A failed search asks the same query again, once per press. Fails if the press sends another
  //     query, two requests, or none, or if the button looks active while it waits.
  it("N7. a failed search can be tried again", async () => {
    render(list(country("PT"), 0, 0, null, null, "fi", { gen: 1 }));
    await resolve(requests()[0], listed("PT", ["A"]));
    await reject(requests()[1], { code: "stations_data", message: "SENTINEL" });
    expect(notice()).toBe("The search didn't work.");
    fireEvent.click(again()!);
    fireEvent.click(again()!);
    expect(whats().slice(1)).toEqual(["search:all:fi:200", "search:all:fi:200"]);
    expect(again()!.getAttribute("aria-disabled")).toBe("true");
    await resolve(requests()[2], { gen: 1, basis: "directory", total: 1, rows: [station("FIP", "FR")] });
    expect(rowNames()).toEqual(["FIP"]);
    expect(notice()).toBeNull();
  });
});
