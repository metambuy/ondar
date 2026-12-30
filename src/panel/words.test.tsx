// The one rule of 0.1.8's part A: the page never shows a code, a Rust error string, an attempt count
// or a file name. Every surface that can fail is rendered with every failure, each carrying SENTINEL
// where Rust puts its technical text. `../api` is mocked whole.
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { PlaybackState, Station } from "../api";
import Panel from "./Panel";

const TEXT = "SENTINEL [x] attempt 3 of ondar.sqlite";
const mock = vi.hoisted(() => ({
  code: "",
  state: [] as ((s: unknown) => void)[],
  update: [] as ((u: unknown) => void)[],
}));

vi.mock("../api", () => {
  const fail = () => Promise.reject({ code: mock.code, message: TEXT });
  const never = () => Promise.resolve(() => {});
  const layout = {
    generation: 0,
    state: "collapsed",
    view: "transport",
    height: 600,
    width: 360,
    expandable: true,
    transition: "show",
    band: null,
  };
  const fip = { uuid: "FR-FIP", name: "FIP", url: "u", country_code: "FR", codec: "mp3", bitrate_kbps: 128 };
  return {
    audio: {
      play: fail,
      pause: fail,
      resume: fail,
      stop: fail,
      setVolume: fail,
      getPlaybackState: () => Promise.resolve({ kind: "idle" }),
      getStation: () => Promise.resolve(fip as Station),
    },
    panel: { getLayout: () => Promise.resolve(layout), layoutCommitted: fail, escape: fail, setExpanded: fail, viewBack: fail },
    stations: {
      listCountries: fail,
      listStations: fail,
      listFavourites: fail,
      listRecents: fail,
      search: fail,
      directoryState: () => Promise.resolve({ state: "ready", gen: 1, age_secs: 0, rows: 1 }),
      directoryEnsure: () => Promise.resolve({ state: "failed", error: TEXT, has_directory: true }),
      addFavourite: fail,
      removeFavourites: fail,
    },
    updater: { install: fail },
    app: { info: () => Promise.resolve({ name: "Ondar", version: "0" }) },
    map: { select: fail, pull: fail, hit: fail },
    onState: (cb: (s: unknown) => void) => {
      mock.state.push(cb);
      return Promise.resolve(() => {});
    },
    onUpdateAvailable: (cb: (u: unknown) => void) => {
      mock.update.push(cb);
      return Promise.resolve(() => {});
    },
    onStation: never,
    onStreamInfo: never,
    onMetadata: never,
    onPanelLayout: never,
    onDirectoryState: never,
    onStationsUpdated: never,
    onCountriesUpdated: never,
    onRecentsUpdated: never,
    onMapChanged: never,
  };
});

afterEach(() => {
  cleanup();
  mock.state.length = 0;
  mock.update.length = 0;
});

const settle = () => act(async () => {});
const clean = (what: string) => {
  const text = document.body.textContent ?? "";
  expect(text, what).not.toMatch(/SENTINEL|\[|attempt|sqlite/);
  if (mock.code !== "") expect(text, what).not.toContain(mock.code);
};

describe("no failure shows its technical text", () => {
  // Every playback error but `device`, whose message Rust writes for the user. Fails if `message` is
  // passed through for a code (the mutation: `http`), or if the attempt count comes back.
  it.each<PlaybackState>([
    { kind: "error", code: "network", message: TEXT },
    { kind: "error", code: "http", message: TEXT },
    { kind: "error", code: "decode", message: TEXT },
    { kind: "error", code: "unsupported_format", message: TEXT },
    { kind: "error", code: "invalid_url", message: TEXT },
    { kind: "reconnecting", attempt: 3 },
  ])("playback: $kind $code", async (state) => {
    mock.code = "stations";
    render(<Panel />);
    await settle();
    await act(async () => mock.state.forEach((cb) => cb(state)));
    clean(JSON.stringify(state));
    expect(document.body.textContent).not.toContain("unsupported_format");
    expect(document.body.textContent).not.toContain("invalid_url");
  });

  // Every rejected command, on every surface that shows one: the countries, the list, a search, a
  // play, the volume, the update. Fails if any of them renders the rejection.
  it.each(["stations_unreachable", "stations_data", "no_directory", "invalid_argument", "updater", "unheard_of"])(
    "commands: %s",
    async (code) => {
      mock.code = code;
      render(<Panel />);
      await settle();
      clean("the countries and the list");
      await act(async () => mock.update.forEach((cb) => cb({ version: "9.9.9", notes: "" })));
      fireEvent.click(screen.getByRole("button", { name: "Update to 9.9.9" }));
      fireEvent.click(screen.getByRole("button", { name: "Play" }));
      await settle();
      expect(screen.getByText("Couldn't play this station.")).toBeTruthy();
      expect(screen.getByText("Update failed")).toBeTruthy();
      fireEvent.change(screen.getByRole("slider"), { target: { value: "0.5" } });
      await settle();
      expect(screen.getByText("Couldn't change the volume.")).toBeTruthy();
      fireEvent.click(screen.getByRole("button", { name: "Search stations" }));
      fireEvent.change(screen.getByRole("searchbox"), { target: { value: "jazz" } });
      await settle();
      expect(screen.getByText("The search didn't work.")).toBeTruthy();
      clean("a search, a play, the volume and the update");
    },
  );
});
