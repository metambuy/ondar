// The popover as a whole: offline, with and without a map band, and the map following the
// dropdown — vitest under jsdom, `pnpm test`. `../api` is mocked whole: nothing reaches Tauri.
// Each test's comment states what it pins and what it would have to see to fail.
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { DirectoryState, ListedCountries, ListedStations, MapHit, PanelLayout, Station } from "../api";
import Panel from "./Panel";

const orbital: Station = {
  uuid: "9618a87b-0601-11e8-ae97-52543be04c81",
  name: "ORBITAL",
  url: "http://centova.radios.pt:8401/;listen.pls",
  homepage: "",
  favicon: "",
  country_code: "PT",
  codec: "mp3",
  codec_raw: "MP3",
  bitrate_kbps: 192,
  hls: false,
  video: false,
  votes: 1,
  click_count: 0,
  click_trend: 0,
  geo: null,
  state: "",
  last_check_ok: true,
};

// Mutable: the band test sets an expanded layout with a band before rendering.
const layout: PanelLayout = {
  transition: "show",
  generation: 0,
  view: "transport",
  state: "collapsed",
  width: 360,
  height: 420,
  expandable: true,
  band: null,
};
const collapsed = { ...layout };

const offline = { code: "stations_unreachable", message: "radio-browser unreachable after 3 attempt(s) in 3.01s" };

// The dropdown test sets a countries reply; the offline tests leave it `null` (the list fails).
let countriesReply: ListedCountries | null = null;
// Every `map.select` the pane made, in order.
const selects: string[] = [];
// The dot-filter tests: a stations reply per country (`null`: offline), what `map.hit` answers,
// how many times Esc reached Rust, and the page's `panel:layout` listener.
const stationsReplies = new Map<string, ListedStations>();
let hitReply: MapHit | null = null;
let escapes = 0;
let layoutListener: ((l: PanelLayout) => void) | null = null;
// M5e1 commit 4: what `audio.getStation` answers, and the page's `playback:station` and
// `playback:state` listeners (Now Playing and the transport each register one).
let stationReply: Station | null = null;
// The review's e4-1: `get_station` cannot fail in Rust, but the IPC can; true makes it reject.
let stationRejects = false;
let stationListener: ((s: Station) => void) | null = null;
const stateListeners: ((s: unknown) => void)[] = [];
// M5a part 2: the searches asked, what `directory_state` and `directory_ensure` answer, how often
// the latter was asked, and the page's `directory:state` listener.
const searches: string[] = [];
let searchRows: Station[] = [];
// The streams the star took off.
const removed: string[][] = [];
// What a row's click played.
const plays: string[] = [];
let directoryReply: DirectoryState = { state: "none" };
let ensureReply: Promise<DirectoryState> | null = null;
let ensures = 0;
// Both `Panel` and the station list hear it: `directoryListener` tells every one registered.
const directoryListeners: ((s: DirectoryState) => void)[] = [];
let directoryListener: ((s: DirectoryState) => void) | null = null;

vi.mock("../api", () => {
  const listener = () => Promise.resolve(() => {});
  return {
    audio: {
      play: (s: Station) => {
        plays.push(s.name);
        return Promise.resolve();
      },
      pause: () => Promise.resolve(),
      resume: () => Promise.resolve(),
      stop: () => Promise.resolve(),
      setVolume: () => Promise.resolve(),
      getPlaybackState: () => Promise.resolve({ kind: "idle" }),
      getStation: () => (stationRejects ? Promise.reject(new Error("ipc")) : Promise.resolve(stationReply)),
    },
    onStation: (cb: (s: Station) => void) => {
      stationListener = cb;
      return Promise.resolve(() => {});
    },
    panel: {
      escape: () => {
        escapes += 1;
        return Promise.resolve();
      },
      viewBack: () => Promise.resolve(),
      setExpanded: () => Promise.resolve(),
      getLayout: () => Promise.resolve(layout),
      layoutCommitted: () => Promise.resolve(),
    },
    app: { info: () => Promise.resolve({ name: "Ondar", version: "0" }) },
    measure: { report: () => Promise.resolve() },
    map: {
      select: (code: string) => {
        selects.push(code);
        return Promise.resolve();
      },
      pull: () => Promise.resolve(null),
      hit: () => Promise.resolve(hitReply),
    },
    onMapChanged: listener,
    onPanelLayout: (cb: (l: PanelLayout) => void) => {
      layoutListener = cb;
      return Promise.resolve(() => {});
    },
    stations: {
      listCountries: () => (countriesReply ? Promise.resolve(countriesReply) : Promise.reject(offline)),
      listStations: (cc: string) => {
        const l = stationsReplies.get(cc);
        return l ? Promise.resolve(l) : Promise.reject(offline);
      },
      listFavourites: () => Promise.resolve([orbital]),
      listRecents: () => Promise.resolve([]),
      addFavourite: () => Promise.resolve(),
      removeFavourites: (uuids: string[]) => {
        removed.push(uuids);
        return Promise.resolve(true);
      },
      search: (query: string, scope: { kind: string; country_code?: string }) => {
        searches.push(`${scope.kind === "all" ? "all" : scope.country_code}:${query}`);
        return Promise.resolve({ gen: 1, basis: "directory", total: searchRows.length, rows: searchRows });
      },
      directoryState: () => Promise.resolve(directoryReply),
      directoryEnsure: () => {
        ensures += 1;
        return ensureReply ?? Promise.resolve(directoryReply);
      },
    },
    onState: (cb: (s: unknown) => void) => {
      stateListeners.push(cb);
      return Promise.resolve(() => {});
    },
    onDirectoryState: (cb: (s: DirectoryState) => void) => {
      directoryListeners.push(cb);
      directoryListener = (s) => directoryListeners.forEach((l) => l(s));
      return Promise.resolve(() => {});
    },
    onStreamInfo: listener,
    onMetadata: listener,
    onStationsUpdated: listener,
    onCountriesUpdated: listener,
    onRecentsUpdated: listener,
    onUpdateAvailable: listener,
    updater: { install: () => Promise.resolve() },
  };
});

beforeEach(() => {
  countriesReply = null;
  selects.length = 0;
  stationsReplies.clear();
  hitReply = null;
  escapes = 0;
  layoutListener = null;
  stationReply = null;
  stationRejects = false;
  stationListener = null;
  stateListeners.length = 0;
  searches.length = 0;
  searchRows = [];
  plays.length = 0;
  directoryReply = { state: "none" };
  ensureReply = null;
  ensures = 0;
  directoryListener = null;
  directoryListeners.length = 0;
});
afterEach(() => {
  cleanup();
  Object.assign(layout, collapsed);
});

// Every mocked promise settles on a microtask; one flush lets the effects' replies land.
const settle = () => act(async () => {});

describe("Panel offline", () => {
  // Offline (M3b acceptance item 9, finding B). With `list_countries` failing and a favourite in
  // the store, the country control stays enabled and the favourites are one choice away: the
  // stores need no network, so the one thing a person can still use offline must not sit behind
  // the countries list. Fails if the select is disabled while the countries are missing (the
  // code before this test), if the ★ toggle is (finding C moved the stores behind it), or if
  // the favourite never reaches the list.
  it("keeps the country control enabled and the favourites reachable with no countries list", async () => {
    render(<Panel />);
    await settle();
    const select = screen.getByRole("combobox") as HTMLSelectElement;
    const star = screen.getByRole("button", { name: "Favourites and recents" }) as HTMLButtonElement;
    expect(select.disabled).toBe(false);
    expect(star.disabled).toBe(false);
    expect(star.getAttribute("aria-pressed")).toBe("false");
    expect(screen.getByText("Couldn't load the country list.")).toBeTruthy();
    expect(screen.getByText(/^Can't reach the station directory/)).toBeTruthy();
    fireEvent.click(star);
    await settle();
    expect(star.getAttribute("aria-pressed")).toBe("true");
    expect(screen.getByText("★ ORBITAL")).toBeTruthy();
    expect(screen.getByText("1 favourites · 0 recents")).toBeTruthy();
  });

  // 0.1.1 item 4: the ★ toggle sits to the right of the country dropdown, in the same row, right
  // after it — layout only, a hypothesis to check with testers (BUILD_PLAN M5a), not a diagnosed
  // fix. Fails if the toggle goes back before the select, or leaves the row.
  it("puts the favourites toggle right after the country dropdown, in its row", async () => {
    render(<Panel />);
    await settle();
    const select = screen.getByRole("combobox");
    const star = screen.getByRole("button", { name: "Favourites and recents" });
    expect(select.compareDocumentPosition(star) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    const row = document.querySelector("[data-measure='country_row']");
    expect(star.parentElement).toBe(row);
    expect(star.previousElementSibling?.contains(select)).toBe(true);
    // M5a commit 7: the magnifier follows the toggle.
    expect(star.nextElementSibling).toBe(screen.getByRole("button", { name: "Search stations" }));
  });

  // M4b commit 7: with no band in the layout no map pane is mounted, and with a band the platter
  // is mounted at the band's size with the `− fit +` row at the rect Rust gave. Fails if the
  // pane mounts on a collapsed layout, or if the page sizes the platter itself.
  it("mounts no map pane without a band, and the platter with the controls at the band's rect with one", async () => {
    render(<Panel />);
    await settle();
    expect(document.querySelector("[data-measure='map_band']")).toBeNull();
    cleanup();
    Object.assign(layout, {
      state: "expanded",
      height: 598,
      band: { x: 16, y: 404, width: 328, height: 178, controls: [246, 146, 74, 24] },
    });
    render(<Panel />);
    await settle();
    const platter = document.querySelector("[data-measure='map_band']");
    expect(platter).not.toBeNull();
    expect(screen.getByRole("group", { name: "Zoom" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "Zoom in" })).toBeTruthy();
    const root = document.documentElement.style;
    const px = (v: number) => `${v}px`;
    expect(root.getPropertyValue("--map-band-height")).toBe(px(178));
    expect(root.getPropertyValue("--map-controls-x")).toBe(px(246));
  });

  // The acceptance review's A2: the map follows the dropdown — a change of the country select
  // reaches `map_select` with the new code, and back. The acceptance photo of US drawn under a
  // PT dropdown was the `m=paint` driver, which selects RU, US, PT, AQ through `map.select`
  // directly. Fails if the pane's country is not the control's, or if a change does not
  // re-select (killed with the pane's select effect ignoring the prop).
  it("the map follows the dropdown: a country change re-selects, and back (A2)", async () => {
    countriesReply = {
      items: [
        { code: "PT", name: "Portugal", group: "main", station_count: 300 },
        { code: "US", name: "United States", group: "main", station_count: 5000 },
      ],
      fetched_at: 0,
      age_secs: 0,
      source: { kind: "fresh" },
      refreshing: false,
    };
    Object.assign(layout, {
      state: "expanded",
      height: 598,
      band: { x: 16, y: 404, width: 328, height: 178, controls: [246, 146, 74, 24] },
    });
    render(<Panel />);
    await settle();
    expect(selects).toEqual(["PT"]);
    const select = screen.getByRole("combobox") as HTMLSelectElement;
    fireEvent.change(select, { target: { value: "US" } });
    await settle();
    expect(selects).toEqual(["PT", "US"]);
    fireEvent.change(select, { target: { value: "PT" } });
    await settle();
    expect(selects).toEqual(["PT", "US", "PT"]);
  });
});

// The dot filter (M4c k+4, decision 3 and the Esc rule): `Panel` holds it, `MapPane`'s click sets
// it from `map.hit`'s reply, `StationList` shows it with the chip.
describe("Panel's dot filter", () => {
  const band = { x: 16, y: 404, width: 328, height: 178, controls: [246, 146, 74, 24] as [number, number, number, number] };
  const row = (cc: string, name: string): Station => ({ ...orbital, uuid: `${cc}-${name}`, name, country_code: cc });
  const listed = (cc: string, names: string[]): ListedStations => ({
    country_code: cc,
    items: names.map((n) => row(cc, n)),
    fetched_at: 0,
    age_secs: 0,
    source: { kind: "fresh" },
    refreshing: false,
  });
  const chip = () => screen.queryByRole("button", { name: "Show all stations" });
  const rows = () =>
    screen
      .queryAllByRole("button")
      .filter((b) => b.getAttribute("aria-label")?.startsWith("Play "))
      .map((b) => b.getAttribute("aria-label")!.slice("Play ".length));
  const esc = () => fireEvent.keyDown(window, { key: "Escape" });

  async function expandedWithPT() {
    countriesReply = {
      items: [
        { code: "PT", name: "Portugal", group: "main", station_count: 3 },
        { code: "US", name: "United States", group: "main", station_count: 1 },
      ],
      fetched_at: 0,
      age_secs: 0,
      source: { kind: "fresh" },
      refreshing: false,
    };
    stationsReplies.set("PT", listed("PT", ["A", "B", "C"]));
    stationsReplies.set("US", listed("US", ["K"]));
    Object.assign(layout, { state: "expanded", height: 598, band });
    const r = render(<Panel />);
    await settle();
    expect(rows()).toEqual(["A", "B", "C"]);
    return r;
  }
  // a click on the map: press and release in place, answered by `hitReply`. The map's own `svg`
  // (`role="img"`), not the first in the page: since M5a commit 7 the magnifier's icon comes first.
  async function clickMap(hit: MapHit) {
    hitReply = hit;
    const svg = screen.getByRole("img", { name: /^Map of / }) as unknown as SVGSVGElement;
    svg.setPointerCapture = () => {};
    fireEvent.pointerDown(svg, { button: 0, buttons: 1, clientX: 50, clientY: 50, pointerId: 1 });
    fireEvent.pointerUp(svg, { clientX: 50, clientY: 50, pointerId: 1 });
    await settle();
  }
  const hitB: MapHit = { uuids: ["PT-B"], n: 1, place: "Lisboa" };

  // 4. A click on a dot filters the list and shows the chip; Esc with a filter clears it and
  //    does not reach Rust; Esc again (no filter) does. The listener is registered once, at
  //    mount, when the filter was null: it must read the filter through a ref. Fails with the
  //    stale closure (the first Esc hides the panel with the filter still set), or if Esc
  //    clears and hides at once.
  it("4. Esc clears a filter without hiding; Esc with none hides", async () => {
    await expandedWithPT();
    await clickMap(hitB);
    expect(rows()).toEqual(["B"]);
    expect(chip()!.textContent).toBe("✕ Lisboa · 1 station");
    esc();
    await settle();
    expect(escapes).toBe(0);
    expect(chip()).toBeNull();
    expect(rows()).toEqual(["A", "B", "C"]);
    esc();
    await settle();
    expect(escapes).toBe(1);
  });

  // 5. Esc with no filter ever set hides at once (the M2c behaviour, unchanged). Fails if Esc is
  //    swallowed when there is nothing to clear.
  it("5. Esc without a filter reaches Rust", async () => {
    await expandedWithPT();
    esc();
    await settle();
    expect(escapes).toBe(1);
  });

  // 6. D8: in the About pane Esc keeps hiding the panel, filter or not — the filter is the
  //    transport pane's, out of sight there. Fails if Esc in About clears an unseen filter
  //    instead of hiding.
  it("6. Esc in the About pane hides even with a filter set", async () => {
    await expandedWithPT();
    await clickMap(hitB);
    expect(chip()).not.toBeNull();
    act(() => layoutListener!({ ...layout, generation: 1, transition: "show", view: "about" }));
    await settle();
    esc();
    await settle();
    expect(escapes).toBe(1);
  });

  // 7. A country change clears the filter (the new country's list shows whole); so does ★
  //    toggled on; and a dot clicked while ★ is on turns ★ off, so the filter applies to the
  //    country the map shows. Fails if a filter outlives a country change or ★, or if a hit
  //    under ★ filters the favourites (an empty list under a chip).
  it("7. a country change clears the filter; ★ on clears it; a hit under ★ returns to the country", async () => {
    await expandedWithPT();
    await clickMap(hitB);
    expect(chip()).not.toBeNull();
    fireEvent.change(screen.getByRole("combobox"), { target: { value: "US" } });
    await settle();
    expect(chip()).toBeNull();
    expect(rows()).toEqual(["K"]);
    fireEvent.change(screen.getByRole("combobox"), { target: { value: "PT" } });
    await settle();
    await clickMap(hitB);
    expect(chip()).not.toBeNull();
    const star = screen.getByRole("button", { name: "Favourites and recents" });
    fireEvent.click(star);
    await settle();
    expect(star.getAttribute("aria-pressed")).toBe("true");
    expect(chip()).toBeNull();
    await clickMap(hitB);
    expect(star.getAttribute("aria-pressed")).toBe("false");
    expect(rows()).toEqual(["B"]);
  });

  // ---- M5a commit 7: the search, one narrowing at a time, the Esc order, typing opens ----

  const magnifier = () => screen.getByRole("button", { name: "Search stations" });
  const field = () => screen.queryByRole("searchbox") as HTMLInputElement | null;

  // S1. Esc with the search open closes it and reaches neither a filter nor Rust: the next Esc
  //     hides. Fails if Esc hides the panel with the search open, or if it needs two presses.
  it("S1. Esc closes an open search first, then hides", async () => {
    await expandedWithPT();
    act(() => fireEvent.click(magnifier()));
    fireEvent.change(field()!, { target: { value: "a" } });
    await settle();
    esc();
    await settle();
    expect(field()).toBeNull();
    expect(escapes).toBe(0);
    expect(rows()).toEqual(["A", "B", "C"]);
    esc();
    await settle();
    expect(escapes).toBe(1);
  });

  // S2. Typing opens: a printable key with a row focused opens the field seeded with it, focused.
  //     Fails if a keystroke outside a field does nothing, or if the key is lost.
  it("S2. typing j with a row focused opens the field with j", async () => {
    await expandedWithPT();
    const rowButton = screen.getByRole("button", { name: "Play A" });
    act(() => rowButton.focus());
    fireEvent.keyDown(rowButton, { key: "j" });
    await settle();
    expect(field()!.value).toBe("j");
    expect(document.activeElement).toBe(field());
  });

  // S3. Typing with the country select focused is the select's (its type-ahead), and Space or a
  //     modified key never opens the field. Fails if the select loses its type-ahead, if Space
  //     (a row's activation) opens the search, or if ⌘K does.
  it("S3. typing with the select focused, Space or a modifier does not open the field", async () => {
    await expandedWithPT();
    const select = screen.getByRole("combobox");
    act(() => select.focus());
    fireEvent.keyDown(select, { key: "j" });
    const rowButton = screen.getByRole("button", { name: "Play A" });
    act(() => rowButton.focus());
    fireEvent.keyDown(rowButton, { key: " " });
    fireEvent.keyDown(rowButton, { key: "k", metaKey: true });
    await settle();
    expect(field()).toBeNull();
  });

  // S4. One narrowing at a time, both ways: opening the search clears a dot filter; a dot hit
  //     with the search open closes it and filters. Fails if the chip outlives the opened
  //     search, or if the hit leaves the field open over the chip.
  it("S4. opening the search clears a dot filter; a hit closes the search", async () => {
    await expandedWithPT();
    await clickMap(hitB);
    expect(chip()).not.toBeNull();
    act(() => fireEvent.click(magnifier()));
    await settle();
    expect(chip()).toBeNull();
    expect(field()).not.toBeNull();
    await clickMap(hitB);
    expect(field()).toBeNull();
    expect(chip()).not.toBeNull();
    expect(rows()).toEqual(["B"]);
  });

  // S5. The search open and the focus outside the field: a letter goes to the field, focused and
  //     appended to the query, wherever the focus was lost to: the page (where WebKit leaves it
  //     after a click on a button), a result row, the toggle (the review's F2, 2026-12-28). Fails
  //     if the listener ignores letters while the search is open, or replaces the query.
  it("S5. with the search open, a letter typed outside the field is appended to it", async () => {
    directoryReply = { state: "ready", gen: 1, age_secs: 0, rows: 3 };
    searchRows = [row("PT", "A")];
    await expandedWithPT();
    act(() => fireEvent.click(magnifier()));
    fireEvent.change(field()!, { target: { value: "a" } });
    await settle();
    const lostTo: [string, () => HTMLElement][] = [
      ["b", () => document.body],
      ["c", () => screen.getByRole("button", { name: "Play A" })],
      ["d", () => screen.getByRole("button", { name: "Portugal only" })],
    ];
    let typed = "a";
    for (const [key, to] of lostTo) {
      act(() => {
        field()!.blur();
        to().focus();
      });
      expect(document.activeElement).not.toBe(field());
      expect(fireEvent.keyDown(to(), { key })).toBe(false);
      await settle();
      typed += key;
      expect(field()!.value).toBe(typed);
      expect(document.activeElement).toBe(field());
    }
    expect(searches[searches.length - 1]).toBe("all:abcd");
  });

  // S6. What S5 must leave alone. A letter typed in the field is the field's: the listener neither
  //     adds it (it would land twice) nor stops it. Space and Enter on a focused row are the row's,
  //     and ⌘-letters are not typing. A field with nothing to search takes nothing. Esc from
  //     outside the field still closes the search first. Fails if any of them reaches the query.
  it("S6. a letter in the field lands once; Space, Enter, shortcuts and Esc are not typing", async () => {
    searchRows = [row("PT", "A")];
    await expandedWithPT();
    act(() => fireEvent.click(magnifier()));
    fireEvent.change(field()!, { target: { value: "a" } });
    await settle();
    expect(fireEvent.keyDown(field()!, { key: "b" })).toBe(true);
    await settle();
    expect(field()!.value).toBe("a");
    const rowButton = screen.getByRole("button", { name: /^Play / });
    act(() => rowButton.focus());
    for (const key of [{ key: " " }, { key: "Enter" }, { key: "k", metaKey: true }]) {
      expect(fireEvent.keyDown(rowButton, key)).toBe(true);
    }
    await settle();
    expect(field()!.value).toBe("a");
    expect(document.activeElement).toBe(rowButton);
    esc();
    await settle();
    expect(field()).toBeNull();
    expect(escapes).toBe(0);
  });

  // S7. The toggle keeps the focus in the field: its mouse press is prevented, which is what would
  //     move the focus (WebKit's, to the page), and its click still limits the search. Fails if the
  //     press goes through.
  it("S7. a click on the toggle leaves the field focused", async () => {
    directoryReply = { state: "ready", gen: 1, age_secs: 0, rows: 3 };
    await expandedWithPT();
    act(() => fireEvent.click(magnifier()));
    fireEvent.change(field()!, { target: { value: "a" } });
    await settle();
    const toggle = screen.getByRole("button", { name: "Portugal only" });
    expect(fireEvent.mouseDown(toggle)).toBe(false);
    fireEvent.click(toggle);
    await settle();
    expect(toggle.getAttribute("aria-pressed")).toBe("true");
    expect(document.activeElement).toBe(field());
  });

  // S8. Offline with nothing to search the field is disabled, and takes no letter from outside
  //     either. Fails if the listener writes into a disabled field.
  it("S8. a disabled field takes no letters", async () => {
    render(<Panel />);
    await settle();
    act(() => fireEvent.click(magnifier()));
    await settle();
    expect(field()!.disabled).toBe(true);
    fireEvent.keyDown(document.body, { key: "b" });
    await settle();
    expect(field()!.value).toBe("");
  });

  // D1. Opening the search asks Rust for the directory, once each time it opens; the search is the
  //     country's while there is none, goes across countries as soon as the first one lands, and
  //     stays across during a refresh and after one that failed (A4); the toggle limits it to the
  //     country. Fails if the page never asks, or if the search waits for `ready`.
  it("D1. the search follows the directory: the country, then all, through a refresh", async () => {
    await expandedWithPT();
    expect(ensures).toBe(0);
    directoryReply = { state: "fetching", has_directory: false };
    act(() => fireEvent.click(magnifier()));
    await settle();
    expect(ensures).toBe(1);
    const ask = async (q: string) => {
      fireEvent.change(field()!, { target: { value: q } });
      await settle();
      return searches[searches.length - 1];
    };
    expect(await ask("a")).toBe("PT:a");
    const say = (s: DirectoryState) => act(async () => directoryListener!(s));
    await say({ state: "ready", gen: 1, age_secs: 0, rows: 3 });
    expect(searches[searches.length - 1]).toBe("all:a");
    await say({ state: "fetching", has_directory: true });
    expect(await ask("ab")).toBe("all:ab");
    await say({ state: "failed", error: "offline", has_directory: true });
    expect(await ask("abc")).toBe("all:abc");
    act(() => fireEvent.click(screen.getByRole("button", { name: "Portugal only" })));
    await settle();
    expect(searches[searches.length - 1]).toBe("PT:abc");
  });

  // D1b. A show with the search still open asks for the directory again: opened offline, the
  //      popover hidden, the network back, the next show starts the download with no reopening
  //      (the review's F6, 2026-12-28). A show with the search closed asks nothing, nor does a
  //      resize. Fails if only opening the search asks, or if every show does.
  it("D1b. a show with the search open asks for the directory, and with it closed does not", async () => {
    await expandedWithPT();
    const event = (generation: number, transition: "show" | "resize") =>
      act(async () => layoutListener!({ ...layout, generation, transition }));
    await event(1, "show");
    expect(ensures).toBe(0);
    directoryReply = { state: "failed", error: "offline", has_directory: false };
    act(() => fireEvent.click(magnifier()));
    await settle();
    expect(ensures).toBe(1);
    expect(screen.getByText("All countries need one download · Portugal only for now")).toBeTruthy();
    await event(2, "resize");
    expect(ensures).toBe(1);
    directoryReply = { state: "fetching", has_directory: false };
    await event(3, "show");
    expect(ensures).toBe(2);
    await settle();
    expect(screen.getByText("Searching Portugal only · all countries in a moment")).toBeTruthy();
  });

  // D2. The event and the calls' answers are separate channels: a fetch that ends at once can report
  //     `ready` before `directory_ensure`'s older "fetching" is delivered. The later delivery is
  //     dropped. Fails if it wins: the page would say "in a moment" with the directory there.
  it("D2. an answer overtaken by the event does not roll the directory back", async () => {
    await expandedWithPT();
    let answer: (s: DirectoryState) => void = () => {};
    ensureReply = new Promise((r) => (answer = r));
    act(() => fireEvent.click(magnifier()));
    await act(async () => directoryListener!({ state: "ready", gen: 1, age_secs: 0, rows: 3 }));
    await act(async () => answer({ state: "fetching", has_directory: false }));
    expect((screen.getByRole("button", { name: "Portugal only" }) as HTMLButtonElement).disabled).toBe(false);
  });

  // D3. The switching click: with Portugal selected and the search open across countries, a result
  //     of the United States plays, and the country, so the map and the toggle, becomes the United
  //     States; the search stays open with its query and rows, asked once. A result of no country
  //     then plays and keeps it. Closing the search shows the new country's list. Fails if the
  //     click does not select (the named mutation), or if selecting closes or re-asks the search.
  it("D3. a result of another country plays and selects it; the search stays", async () => {
    directoryReply = { state: "ready", gen: 1, age_secs: 0, rows: 3 };
    searchRows = [row("US", "K"), row("PT", "A"), row("", "Nowhere")];
    await expandedWithPT();
    act(() => fireEvent.click(magnifier()));
    fireEvent.change(field()!, { target: { value: "k" } });
    await settle();
    expect(rows()).toEqual(["K", "A", "Nowhere"]);
    fireEvent.click(screen.getByRole("button", { name: "Play K" }));
    await settle();
    expect(plays).toEqual(["K"]);
    expect(selects).toEqual(["PT", "US"]);
    expect(screen.getByRole("button", { name: "United States only" })).toBeTruthy();
    expect(field()!.value).toBe("k");
    expect(rows()).toEqual(["K", "A", "Nowhere"]);
    expect(searches).toEqual(["all:k"]);
    fireEvent.click(screen.getByRole("button", { name: "Play Nowhere" }));
    await settle();
    expect(plays).toEqual(["K", "Nowhere"]);
    expect(selects).toEqual(["PT", "US"]);
    esc();
    await settle();
    expect((screen.getByRole("combobox") as HTMLSelectElement).value).toBe("US");
    expect(rows()).toEqual(["K"]);
  });

  // D4. "No country" chosen in the select reaches the list and the map as the empty code. Fails if
  //     the page treats `""` as no choice.
  it("D4. No country is a choice like another: its list, and the map told", async () => {
    stationsReplies.set("", listed("", ["Nowhere"]));
    await expandedWithPT();
    countriesReply!.items.push({ code: "", name: "No country", group: "no_country", station_count: 1 });
    act(() => layoutListener!({ ...layout, generation: 1, transition: "show" }));
    await settle();
    fireEvent.change(screen.getByRole("combobox"), { target: { value: "" } });
    await settle();
    expect(selects).toEqual(["PT", ""]);
    expect(rows()).toEqual(["Nowhere"]);
    expect((screen.getByRole("combobox") as HTMLSelectElement).value).toBe("");
  });

  // 8. MT's line names the country, not its code: `Panel` passes the countries list's name.
  //    Fails if the pane shows the code.
  it("8. the map pane is given the country's name", async () => {
    await expandedWithPT();
    expect(screen.getByRole("img").getAttribute("aria-label")).toBe("Map of Portugal");
  });
});

// M5e1 commit 4 (decision 5): Rust owns the station playing. The page names what
// `playback:station` (or `get_station` on mount) says, never what it clicked: a media key can
// play a station with the popover closed, and the popover must then name that one.
describe("Panel mirrors Rust's station", () => {
  const nowPlayingName = () => document.querySelector("[data-measure='now_playing_name']")!.textContent;
  const favourite = () => screen.getByRole("button", { name: /favourites$/ }) as HTMLButtonElement;
  const playing = () => act(async () => stateListeners.forEach((cb) => cb({ kind: "playing" })));
  async function withPT() {
    stationsReplies.set("PT", {
      country_code: "PT",
      items: [orbital],
      fetched_at: 0,
      age_secs: 0,
      source: { kind: "fresh" },
      refreshing: false,
    });
    render(<Panel />);
    await settle();
    await playing();
  }

  // (i) A row click alone names nothing: the click is a command, the station arrives as an
  //     event. Fails on `e2c1813`, where the click set `playing` (`onPlay={setPlaying}`); the
  //     mutation that puts that back fails it.
  it("(i) a row click with no playback:station event leaves Now Playing as it was", async () => {
    await withPT();
    fireEvent.click(screen.getByRole("button", { name: "Play ORBITAL" }));
    await settle();
    expect(nowPlayingName()).toBe("—");
    expect(favourite().disabled).toBe(true);
  });

  // (ii) A `playback:station` event with no click (a media key's play) names the station in
  //     Now Playing and in its ★ (ORBITAL is a favourite). Fails with no listener
  //     (`e2c1813`).
  it("(ii) a playback:station event alone names the station", async () => {
    await withPT();
    await act(async () => stationListener?.(orbital));
    expect(nowPlayingName()).toBe("ORBITAL");
    expect(favourite().disabled).toBe(false);
    expect(favourite().getAttribute("aria-pressed")).toBe("true");
  });

  // (v) M5a commit 8: the star is Now Playing's, not the transport's: one favourite toggle on the
  //     page, inside the Now Playing section. Fails before the commit (the star in Transport).
  it("(v) the favourite star is in Now Playing, and only there", async () => {
    stationReply = orbital;
    await withPT();
    const stars = screen.getAllByRole("button", { name: /favourites$/ });
    expect(stars).toHaveLength(1);
    expect(screen.getByRole("region", { name: "Now Playing" }).contains(stars[0])).toBe(true);
    expect(screen.getByRole("region", { name: "Transport" }).contains(stars[0])).toBe(false);
  });

  // 0.1.8, one row per station: another stream of a favourite plays, and the star is lit; pressing it
  // removes the stream that is stored, not the one playing. Fails if the star asks only for the
  // stream playing (dark: Martín's old favourites would look lost), or removes that one (nothing).
  it("(vi) the star is the station's, whichever of its streams plays", async () => {
    stationReply = { ...orbital, uuid: "better", streams: ["other", orbital.uuid] };
    await withPT();
    expect(favourite().getAttribute("aria-pressed")).toBe("true");
    removed.length = 0;
    fireEvent.click(favourite());
    await settle();
    expect(removed).toEqual([[orbital.uuid]]);
  });

  // (iii) The getter on mount names it: an event emitted before the listener existed is lost,
  //     so the page asks, as it asks `get_playback_state`. Fails with no getter call (`e2c1813`).
  it("(iii) get_station on mount names the station", async () => {
    stationReply = orbital;
    await withPT();
    expect(nowPlayingName()).toBe("ORBITAL");
    expect(favourite().getAttribute("aria-pressed")).toBe("true");
  });

  // (iv) The review's e4-1: a getter that rejects (only the IPC can) leaves Now Playing as it
  //     was and leaves no rejection unhandled, which the beta's page-error forwarding would
  //     report. Node's `unhandledRejection` is the witness; jsdom fires no
  //     `unhandledrejection` event. Fails on `261cb6a`, where the getter had no rejection
  //     handler; the mutation that drops the `() => {}` fails it.
  it("(iv) a get_station that rejects leaves Now Playing as it was, with no unhandled rejection", async () => {
    type Proc = {
      on(e: "unhandledRejection", f: (r: unknown) => void): void;
      off(e: "unhandledRejection", f: (r: unknown) => void): void;
    };
    const proc = (globalThis as unknown as { process: Proc }).process;
    const unhandled: unknown[] = [];
    const record = (r: unknown) => unhandled.push(r);
    proc.on("unhandledRejection", record);
    try {
      stationRejects = true;
      await withPT();
      await act(() => new Promise((r) => setTimeout(r, 0)));
      expect(nowPlayingName()).toBe("—");
      expect(unhandled).toEqual([]);
    } finally {
      proc.off("unhandledRejection", record);
    }
  });
});
