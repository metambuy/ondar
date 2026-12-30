// The country select's groups (0.1.2, F4) — vitest under jsdom, `pnpm test`. `../api` is mocked:
// the list is what Rust would send, already sorted and grouped; the page must keep that order,
// put the main list first with no heading, and head the other two groups.
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { useRef, useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { Country, DirectoryState, ListedCountries } from "../api";
import CountryControl from "./CountryControl";
import { NO_COUNTRY_GLYPH } from "./flag";

const sent: Country[] = [
  { code: "AF", name: "Afghanistan", group: "main", station_count: 2 },
  { code: "PT", name: "Portugal", group: "main", station_count: 371 },
  { code: "RE", name: "Réunion", group: "main", station_count: 47 },
  { code: "RO", name: "Romania", group: "main", station_count: 120 },
  { code: "AD", name: "Andorra", group: "small", station_count: 9 },
  { code: "MC", name: "Monaco", group: "small", station_count: 11 },
  { code: "AX", name: "Åland Islands", group: "territory", station_count: 3 },
  { code: "GP", name: "Guadeloupe", group: "territory", station_count: 17 },
];

const reply: ListedCountries = {
  items: sent,
  fetched_at: 0,
  age_secs: 0,
  source: { kind: "fresh" },
  refreshing: false,
};

// What the next requests answer: `reply`, or a rejection; and what a refresh's end says.
const failure = { code: "stations_unreachable", message: "SENTINEL" };
let failing = false;
let asked = 0;
const updatedListeners: ((u: { outcome: string }) => void)[] = [];
vi.mock("../api", () => ({
  stations: {
    listCountries: () => {
      asked += 1;
      return failing ? Promise.reject(failure) : Promise.resolve({ ...reply });
    },
  },
  onCountriesUpdated: (cb: (u: { outcome: string }) => void) => {
    updatedListeners.push(cb);
    return Promise.resolve(() => {});
  },
}));

afterEach(() => {
  cleanup();
  failing = false;
  asked = 0;
  updatedListeners.length = 0;
});

// The control with the search's state held as `Panel` holds it (M5a commit 7): open, the query,
// and whether there is a list to search. `queries` records every `onQuery`.
const queries: string[] = [];
const ready: DirectoryState = { state: "ready", gen: 1, age_secs: 0, rows: 69321 };
type HarnessProps = { onSelect: (cc: string) => void; searchDisabled?: boolean; directory?: DirectoryState | null };
function Harness({ onSelect, searchDisabled = false, directory = ready }: HarnessProps) {
  const [only, setOnly] = useState(false);
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const select = useRef<HTMLSelectElement>(null);
  return (
    <CountryControl
      country="PT"
      onSelect={onSelect}
      mine={false}
      onToggleMine={() => {}}
      showGeneration={0}
      onCountries={() => {}}
      searchOpen={open}
      query={query}
      searchField={{ current: null }}
      countrySelect={select}
      searchDisabled={searchDisabled}
      directory={directory}
      countryOnly={only}
      onToggleCountryOnly={() => setOnly(!only)}
      onOpenSearch={() => setOpen(true)}
      onQuery={(q) => {
        queries.push(q);
        setQuery(q);
      }}
      onCloseSearch={() => {
        setOpen(false);
        setQuery("");
      }}
    />
  );
}

async function renderControl(onSelect = vi.fn(), searchDisabled = false, directory: DirectoryState | null = ready) {
  queries.length = 0;
  render(<Harness onSelect={onSelect} searchDisabled={searchDisabled} directory={directory} />);
  await screen.findByRole("option", { name: "Portugal" });
  return onSelect;
}

describe("the country select's groups", () => {
  // M5a commit 7 (Martín, 2026-11-27): the options carry the name alone, no count; the station
  // count is the list's line, which counts the kept rows. Fails on `Portugal (371)`.
  // Fails if the page sorts on its own (a byte-wise sort puts "Romania" before "Réunion", which
  // Rust's accent-folded order does not: the plant `_handover/v012/plants/f4-page-sorts.patch`),
  // drops a group, or shows a heading over the main list.
  it("renders the groups Rust sent, in its order, the main list unheaded", async () => {
    await renderControl();
    const select = screen.getByRole("combobox");
    const children = Array.from(select.children).map((el) =>
      el.tagName === "OPTGROUP"
        ? `[${el.getAttribute("label")}] ${Array.from(el.children).map((o) => o.textContent).join(", ")}`
        : (el.textContent ?? ""),
    );
    expect(children).toEqual([
      "Afghanistan",
      "Portugal",
      "Réunion",
      "Romania",
      "[Small states] Andorra, Monaco",
      "[Territories] Åland Islands, Guadeloupe",
    ]);
  });

  // Fails if a grouped option stops reporting its code (the `map_select` path in `Panel`).
  it("a choice inside a group reports its code", async () => {
    const onSelect = await renderControl();
    fireEvent.change(screen.getByRole("combobox"), { target: { value: "MC" } });
    expect(onSelect).toHaveBeenCalledWith("MC");
  });

  // M5a part 2: "No country" is the last group, one option behind the glyph, reporting the empty
  // code; and only when Rust sent it (there is a directory). Fails if the page adds it on its own,
  // puts it elsewhere, or drops the empty code.
  it("No country is the last group, only when Rust sends it", async () => {
    await renderControl();
    expect(screen.queryByRole("group", { name: "No country" })).toBeNull();
    cleanup();
    reply.items = [...sent, { code: "", name: "No country", group: "no_country", station_count: 1135 }];
    const onSelect = await renderControl();
    const select = screen.getByRole("combobox");
    const last = select.lastElementChild!;
    expect([last.tagName, last.getAttribute("label"), last.textContent]).toEqual([
      "OPTGROUP",
      "No country",
      `${NO_COUNTRY_GLYPH} No country`,
    ]);
    fireEvent.change(select, { target: { value: "" } });
    expect(onSelect).toHaveBeenCalledWith("");
    reply.items = sent;
  });

  // Fails if an empty group still renders its heading.
  it("a group with no member renders no heading", async () => {
    reply.items = sent.filter((c) => c.group !== "territory");
    await renderControl();
    expect(screen.queryByRole("group", { name: "Territories" })).toBeNull();
    expect(screen.getByRole("group", { name: "Small states" })).toBeTruthy();
    reply.items = sent;
  });
});

// M5a commit 7: the search behind the magnifier. The open state and the query are `Panel`'s; the
// control renders them and reports.
describe("the search behind the magnifier", () => {
  const magnifier = () => screen.getByRole("button", { name: "Search stations" });

  // The magnifier follows the ★ toggle in the country row. Fails with no magnifier, or one
  // before the toggle or outside the row.
  it("puts the magnifier after the favourites toggle, in the row", async () => {
    await renderControl();
    const star = screen.getByRole("button", { name: "Favourites and recents" });
    expect(star.nextElementSibling).toBe(magnifier());
    expect(magnifier().parentElement).toBe(document.querySelector("[data-measure='country_row']"));
  });

  // Open: the row is the field, focused, labelled with what it searches; each keystroke reports the
  // query; the close button restores the row with the select. Fails if the field is not focused,
  // if a keystroke reports nothing, or if close leaves the field.
  it("opens to a focused field that reports each keystroke, and closes back to the row", async () => {
    await renderControl();
    act(() => fireEvent.click(magnifier()));
    const field = screen.getByRole("searchbox", { name: "Search all countries" }) as HTMLInputElement;
    expect(document.activeElement).toBe(field);
    expect(screen.queryByRole("combobox")).toBeNull();
    fireEvent.change(field, { target: { value: "r" } });
    fireEvent.change(field, { target: { value: "ra" } });
    expect(queries).toEqual(["r", "ra"]);
    expect(field.value).toBe("ra");
    act(() => fireEvent.click(screen.getByRole("button", { name: "Close search" })));
    expect(screen.queryByRole("searchbox")).toBeNull();
    expect(screen.getByRole("combobox")).toBeTruthy();
  });

  // With no list to search (offline, nothing cached) the field opens disabled and says so.
  // Fails if it can be typed into, or gives no reason.
  it("opens disabled, saying why, when there is nothing to search", async () => {
    await renderControl(vi.fn(), true);
    act(() => fireEvent.click(magnifier()));
    const field = screen.getByRole("searchbox") as HTMLInputElement;
    expect(field.disabled).toBe(true);
    expect(field.placeholder).toBe("Nothing to search yet");
  });

  // A4: the toggle and the line follow whether there is a directory, never whether it is fresh. With
  // one, the toggle is off and can be pressed and there is no line; with none, it is on, disabled,
  // and the line of its own under the row says why. Fails if a refresh, or one that failed, takes the
  // search across countries away (the named mutation: the toggle enabled on `ready` alone), or if a
  // line's words change.
  const moment = "Searching Portugal only · all countries in a moment";
  const oneDownload = "All countries need one download · Portugal only for now";
  it.each<[string, DirectoryState | null, boolean, string | null]>([
    ["ready", ready, true, null],
    ["a refresh", { state: "fetching", has_directory: true }, true, null],
    ["a failed refresh", { state: "failed", error: "offline", has_directory: true }, true, null],
    ["none", { state: "none" }, false, moment],
    ["the first fetch", { state: "fetching", has_directory: false }, false, moment],
    ["a failed first fetch", { state: "failed", error: "offline", has_directory: false }, false, oneDownload],
    ["not said yet", null, false, null],
  ])("the toggle and the line, %s", async (_, directory, across, line) => {
    await renderControl(vi.fn(), false, directory);
    act(() => fireEvent.click(magnifier()));
    const toggle = screen.getByRole("button", { name: "Portugal only" }) as HTMLButtonElement;
    expect(toggle.disabled).toBe(!across);
    expect(toggle.getAttribute("aria-pressed")).toBe(String(!across));
    const text = document.querySelector("[data-measure='directory_line']");
    expect(text?.textContent ?? null).toBe(line);
    expect(document.querySelector("[data-measure='country_row']")!.contains(text)).toBe(false);
  });

  // The toggle reports its press, and the field's label follows. Fails if it is not wired.
  it("the toggle limits the search to the country, and back", async () => {
    await renderControl();
    act(() => fireEvent.click(magnifier()));
    const toggle = screen.getByRole("button", { name: "Portugal only" });
    act(() => fireEvent.click(toggle));
    expect(toggle.getAttribute("aria-pressed")).toBe("true");
    expect(screen.getByRole("searchbox", { name: "Search in Portugal" })).toBeTruthy();
    act(() => fireEvent.click(toggle));
    expect(toggle.getAttribute("aria-pressed")).toBe("false");
  });
});

// 0.1.8, part A3: how old the countries list is, and that it could not be had.
describe("the words of the country row", () => {
  const words = () => document.querySelector("[data-measure='countries_provenance']")?.textContent ?? null;
  const row = () => document.querySelector("[data-measure='country_row']")!;

  // Nothing for a list fetched just now; its age for a stored one; `updating…` alone while it
  // refreshes; and a failed refresh said on a line of its own, since beside the select it would
  // squeeze it. Fails on our own vocabulary (`fresh`, `cached`), or if the long line is in the row.
  it("says how old the list is", async () => {
    await renderControl();
    expect(words()).toBeNull();
    cleanup();
    Object.assign(reply, { source: { kind: "cached" }, age_secs: 10_800 });
    await renderControl();
    expect(words()).toBe("updated 3 h ago");
    cleanup();
    updatedListeners.length = 0;
    reply.refreshing = true;
    await renderControl();
    expect(words()).toBe("updating…");
    await act(async () => updatedListeners.forEach((cb) => cb({ outcome: "failed" })));
    expect(words()).toBe("updated 3 h ago, couldn't refresh");
    expect(row().querySelector("[data-measure='countries_provenance']")).toBeNull();
    Object.assign(reply, { source: { kind: "fresh" }, age_secs: 0, refreshing: false });
  });

  // No list at all: the sentence and "Try again", which asks once per press; when the list comes the
  // focus goes from the button to the select. Fails if the code or the message is shown, if a press
  // asks for nothing or twice, or if the focus falls to the body.
  it("a list that could not be had can be tried again", async () => {
    failing = true;
    render(<Harness onSelect={() => {}} />);
    await act(async () => {});
    expect(screen.getByRole("alert").textContent).toBe("Couldn't load the country list.");
    const again = screen.getByRole("button", { name: "Try again" });
    act(() => again.focus());
    failing = false;
    fireEvent.click(again);
    fireEvent.click(again);
    await act(async () => {});
    expect(asked).toBe(2);
    expect(screen.queryByRole("alert")).toBeNull();
    expect(document.activeElement).toBe(screen.getByRole("combobox"));
  });
});
