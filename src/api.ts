// The only file that talks to Rust. Everything else is rendering.
import { getName, getVersion } from "@tauri-apps/api/app";
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type { EqBand } from "./bindings/EqBand";
import type { IcyMetadata } from "./bindings/IcyMetadata";
import type { PanelHeight } from "./bindings/PanelHeight";
import type { PanelLayout } from "./bindings/PanelLayout";
import type { PanelView } from "./bindings/PanelView";
import type { PlaybackState } from "./bindings/PlaybackState";
import type { StreamInfo } from "./bindings/StreamInfo";
import type { CacheSource } from "./bindings/CacheSource";
import type { Codec } from "./bindings/Codec";
import type { Country } from "./bindings/Country";
import type { CountryGroup } from "./bindings/CountryGroup";
import type { DirectoryState } from "./bindings/DirectoryState";
import type { ListedCountries } from "./bindings/ListedCountries";
import type { ListedStations } from "./bindings/ListedStations";
import type { SearchBasis } from "./bindings/SearchBasis";
import type { SearchHits } from "./bindings/SearchHits";
import type { SearchResult } from "./bindings/SearchResult";
import type { SearchScope } from "./bindings/SearchScope";
import type { Station } from "./bindings/Station";
import type { StationsUpdated } from "./bindings/StationsUpdated";
import type { CountriesUpdated } from "./bindings/CountriesUpdated";
import type { RefreshOutcome } from "./bindings/RefreshOutcome";
import type { Dot } from "./bindings/Dot";
import type { Frame } from "./bindings/Frame";
import type { FrameStats } from "./bindings/FrameStats";
import type { Inset } from "./bindings/Inset";
import type { MapBand } from "./bindings/MapBand";
import type { MapHit } from "./bindings/MapHit";
import type { MapInputs } from "./bindings/MapInputs";
import type { MapReply } from "./bindings/MapReply";
import type { MapStatus } from "./bindings/MapStatus";
import type { Shape } from "./bindings/Shape";
import type { View } from "./bindings/View";
import type { UpdateAvailable } from "./bindings/UpdateAvailable";

export type { EqBand, IcyMetadata, PanelHeight, PanelLayout, PanelView, PlaybackState, StreamInfo };
export type {
  CacheSource,
  Codec,
  Country,
  CountryGroup,
  CountriesUpdated,
  DirectoryState,
  ListedCountries,
  ListedStations,
  RefreshOutcome,
  SearchBasis,
  SearchHits,
  SearchResult,
  SearchScope,
  Station,
  StationsUpdated,
};

export type {
  Dot,
  Frame,
  FrameStats,
  Inset,
  MapBand,
  MapHit,
  MapInputs,
  MapReply,
  MapStatus,
  Shape,
  View,
};

export type { UpdateAvailable };

export type OndarError = { code: string; message: string };

export const audio = {
  // The whole station (M5e1): Rust stores it as the station playing and answers with
  // `playback:station` (`onStation`); the page names that, never what it clicked.
  play: (station: Station) => invoke<void>("play", { station }),
  pause: () => invoke<void>("pause"),
  resume: () => invoke<void>("resume"),
  stop: () => invoke<void>("stop"),
  setVolume: (volume: number) => invoke<void>("set_volume", { volume }),
  setEqGain: (band: number, gainDb: number) => invoke<void>("set_eq_gain", { band, gainDb }),
  getEq: () => invoke<EqBand[]>("get_eq"),
  getPlaybackState: () => invoke<PlaybackState>("get_playback_state"),
  // The station playing, for the mount read: `null` before the process's first play.
  getStation: () => invoke<Station | null>("get_station"),
};

// The popover itself. `escape` reports a key and `setExpanded` a click on the expand control;
// what either means is decided in Rust (a refused expansion changes nothing, and the page learns
// the outcome from `onPanelLayout`, not from the call). `getLayout` is what the popover last laid
// out — pane, height state, size in points, expandable — the value `onPanelLayout` delivers on
// every effective show and resize, for the page to mirror on mount, as `getPlaybackState` is for
// `onState`. The page is told its height; it never computes it.
export const panel = {
  escape: () => invoke<void>("panel_escape"),
  // Back left the About pane: reported, so the next layout event carries the pane on screen.
  viewBack: () => invoke<void>("panel_view_back"),
  setExpanded: (expanded: boolean) => invoke<void>("panel_set_expanded", { expanded }),
  getLayout: () => invoke<PanelLayout>("get_panel_layout"),
  // The page committed the DOM for this layout generation; Rust completes the visible change
  // (orders a pending show in, or resizes) on it, or on its fallback timer if this never arrives.
  layoutCommitted: (generation: number) =>
    invoke<void>("panel_layout_committed", { generation }),
};

// The map (M4b commit 6). Rust owns the view: `select` reports the country the page shows,
// `pull` hands over what the page accumulated since its last pull (wheel and drag deltas in
// points, zoom steps, a `fit` press) and is answered with the frame as JSON — the clamped view,
// every path in pane points, a sequence number the page compares before drawing — or `null` when
// nothing changed. One pull in flight at a time, once per animation frame while anything is
// pending; the page draws exactly the paths it is sent and decides none of the geometry.
// M4c: the country's station dots arrive after the first frame — Rust gathers them off the select
// path and emits `map:changed` (no payload) when they are installed, or when a refresh of the
// selected country's list lands; the page only pulls, and the frame comes at the view it has.
// `hit` tests a click (pane points) against the dots on screen: the dot's stations, or `null`.
export const map = {
  select: (code: string) => invoke<void>("map_select", { code }),
  pull: (inputs: MapInputs) => invoke<MapReply | null>("map_pull", { inputs }),
  hit: (pt: [number, number]) => invoke<MapHit | null>("map_hit", { pt }),
};
export const onMapChanged = (cb: () => void): Promise<UnlistenFn> =>
  listen<null>("map:changed", () => cb());

export const onPanelLayout = (cb: (l: PanelLayout) => void): Promise<UnlistenFn> =>
  listen<PanelLayout>("panel:layout", (e) => cb(e.payload));

// Name and version from the bundle (`core:app:default` grants both).
export const app = {
  info: async (): Promise<{ name: string; version: string }> => {
    const [name, version] = await Promise.all([getName(), getVersion()]);
    return { name, version };
  },
};

export const onState = (cb: (s: PlaybackState) => void): Promise<UnlistenFn> =>
  listen<PlaybackState>("playback:state", (e) => cb(e.payload));
export const onStreamInfo = (cb: (i: StreamInfo) => void): Promise<UnlistenFn> =>
  listen<StreamInfo>("playback:stream_info", (e) => cb(e.payload));
export const onMetadata = (cb: (m: IcyMetadata) => void): Promise<UnlistenFn> =>
  listen<IcyMetadata>("playback:metadata", (e) => cb(e.payload));
// Every play, the page's or a media key's (M5e1): the station Rust now holds as playing.
export const onStation = (cb: (s: Station) => void): Promise<UnlistenFn> =>
  listen<Station>("playback:station", (e) => cb(e.payload));

// The station directory (M3a). Every call is answered by Rust's stations service from its
// SQLite cache; a list carries its provenance (`source`, `age_secs`, `refreshing`), and an
// expired list is served at once while Rust refreshes it — `onStationsUpdated` says how that
// refresh ended: `landed` (ask again) or `failed` (the expired list stays; stop showing
// "refreshing"). The page never fetches or ranks anything itself, and filters only by a map dot's
// uuids (`map.hit`'s answer, M4c) — never by a rule of its own.
export const stations = {
  listCountries: () => invoke<ListedCountries>("list_countries"),
  listStations: (countryCode: string) => invoke<ListedStations>("list_stations", { countryCode }),
  searchStations: (query: string) => invoke<Station[]>("search_stations", { query }),
  // The search within the selected country (M5a): the uuids of the stored list's matches, in
  // rank order, every match, with the total; the page narrows its list to them, as the map
  // dot's filter does. Rust folds the query and the names; the page sends it as typed.
  searchCountry: (countryCode: string, query: string) =>
    invoke<SearchHits>("search_country", { countryCode, query }),
  // The search (M5a part 2): the best `limit` rows (at most 200) whole, in rank order, with every
  // match counted, across countries or within one. `basis` says what was searched (the directory,
  // or the country's stored list while there is none) and `gen` which data: a new one, ask again.
  search: (query: string, scope: SearchScope, limit: number) =>
    invoke<SearchResult>("search", { query, scope, limit }),
  // The search field opened: Rust decides whether the directory needs fetching and answers where
  // it stands now; the fetch's end is `onDirectoryState`.
  directoryEnsure: () => invoke<DirectoryState>("directory_ensure"),
  directoryState: () => invoke<DirectoryState>("directory_state"),
  listFavourites: () => invoke<Station[]>("list_favourites"),
  addFavourite: (station: Station) => invoke<void>("add_favourite", { station }),
  removeFavourite: (uuid: string) => invoke<boolean>("remove_favourite", { uuid }),
  listRecents: () => invoke<Station[]>("list_recents"),
};

// The dev-only measurement harness's one command (M3b 1a; `src/measure.ts`). The command is
// compiled into debug builds only, and the page calls it only when loaded with `?measure=…`,
// which a release build never is.
export const measure = {
  report: (kind: string, fields: string, tPage: number) =>
    invoke<void>("measure_report", { kind, fields, tPage }),
};

// The in-app update (M6-lite commit 4b). Rust checks the feed once, a few seconds after launch,
// and emits `update:available` only when it found a newer version; the page renders one line
// from the payload and reports a click with `install`. `install` never resolves on success (the
// app restarts) and rejects `{ code: "updater", message }` on failure; the page shows "Update
// failed, see log" and keeps the button. The page never checks, compares versions or restarts.
export const updater = {
  install: () => invoke<void>("update_install"),
};
export const onUpdateAvailable = (cb: (u: UpdateAvailable) => void): Promise<UnlistenFn> =>
  listen<UpdateAvailable>("update:available", (e) => cb(e.payload));

export const onStationsUpdated = (cb: (u: StationsUpdated) => void): Promise<UnlistenFn> =>
  listen<StationsUpdated>("stations:updated", (e) => cb(e.payload));
export const onCountriesUpdated = (cb: (u: CountriesUpdated) => void): Promise<UnlistenFn> =>
  listen<CountriesUpdated>("countries:updated", (e) => cb(e.payload));
// A fetch of the whole directory ended (M5a part 2): the state after it, once per fetch.
export const onDirectoryState = (cb: (s: DirectoryState) => void): Promise<UnlistenFn> =>
  listen<DirectoryState>("directory:state", (e) => cb(e.payload));
// A play was recorded (M3b commit 4): the recents changed; no payload.
export const onRecentsUpdated = (cb: () => void): Promise<UnlistenFn> =>
  listen<null>("recents:updated", () => cb());
