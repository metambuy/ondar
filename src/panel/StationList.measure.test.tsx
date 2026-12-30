// The station list under the measurement harness (`?measure=perf`), vitest under jsdom. `../measure`
// is mocked whole so the harness reads as active with the parameters each test chooses; `../api` is
// mocked as `StationList.test.tsx` mocks it. Its own file: `vi.mock` is file-wide, and the main
// file's tests must keep the real, inert harness (`does not serialise a reply outside the
// measurement harness`).
import { act, cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { ListedStations, Station } from "../api";
import StationList from "./StationList";

type Deferred = { resolve: (l: unknown) => void };

const mock = vi.hoisted(() => {
  const requests: Deferred[] = [];
  const params = new Map<string, string>();
  return {
    requests,
    params,
    listStations: () =>
      new Promise((resolve) => {
        requests.push({ resolve });
      }),
  };
});

vi.mock("../api", () => ({
  stations: { listStations: mock.listStations, listFavourites: () => new Promise(() => {}), listRecents: () => new Promise(() => {}) },
  audio: { play: () => Promise.resolve(), resume: () => Promise.resolve() },
  onStationsUpdated: () => Promise.resolve(() => {}),
  onDirectoryState: () => Promise.resolve(() => {}),
  onRecentsUpdated: () => Promise.resolve(() => {}),
  onState: () => Promise.resolve(() => {}),
}));

vi.mock("../measure", () => ({
  measureMode: () => "perf",
  measureParam: (name: string) => mock.params.get(name) ?? null,
  report: () => {},
  reportBlocks: () => {},
  reportList: () => {},
  reportMount: () => {},
  sampleFrames: () => {},
}));

function station(name: string): Station {
  return {
    uuid: `FR-${name}`,
    name,
    url: `https://example.invalid/${name}`,
    homepage: "",
    favicon: "",
    country_code: "FR",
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

const listed = (names: string[]): ListedStations => ({
  country_code: "FR",
  items: names.map(station),
  fetched_at: 0,
  age_secs: 3600,
  source: { kind: "cached" },
  refreshing: false,
});

const rows = () => screen.queryAllByRole("button").filter((b) => b.getAttribute("aria-label")?.startsWith("Play "));

afterEach(() => {
  cleanup();
  mock.requests.length = 0;
  mock.params.clear();
});

describe("StationList under ?measure=perf", () => {
  // The harness without `n=` renders every row: Step 0's first instrument rendered none
  // (`perfRows` read `Number(null)`, which is 0, as a cap of 0), so every list number taken
  // without `n=` measured an empty list. Fails if a missing `n` reads as 0 rows.
  it("the harness without n renders every row", async () => {
    render(
      <StationList
        source={{ kind: "country", cc: "FR" }}
        showGeneration={0}
        storeGeneration={0}
        playingUuid={null}
        filter={null}
        onClearFilter={() => {}}
        countryName="United States"
        query=""
        across={false}
        hasDirectory={false}
        directoryGen={null}
        onSwitchCountry={() => {}}
        onListFailed={() => {}}
        onFocusCountry={() => {}}
      />,
    );
    await act(async () => mock.requests[0].resolve(listed(["FIP", "Nova", "TSF Jazz"])));
    expect(rows().map((b) => b.getAttribute("aria-label"))).toEqual(["Play FIP", "Play Nova", "Play TSF Jazz"]);
  });

  // `n=2` is a cap on the rows rendered, in list order. Fails if `n` is ignored or cuts elsewhere.
  it("the harness with n renders the first n rows", async () => {
    mock.params.set("n", "2");
    render(
      <StationList
        source={{ kind: "country", cc: "FR" }}
        showGeneration={0}
        storeGeneration={0}
        playingUuid={null}
        filter={null}
        onClearFilter={() => {}}
        countryName="United States"
        query=""
        across={false}
        hasDirectory={false}
        directoryGen={null}
        onSwitchCountry={() => {}}
        onListFailed={() => {}}
        onFocusCountry={() => {}}
      />,
    );
    await act(async () => mock.requests[0].resolve(listed(["FIP", "Nova", "TSF Jazz"])));
    expect(rows().map((b) => b.getAttribute("aria-label"))).toEqual(["Play FIP", "Play Nova"]);
  });
});
