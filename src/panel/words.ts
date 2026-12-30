// The sentences the page shows when something is missing or wrong (0.1.8, part A). One file, so
// they can be read together. Rust sends a stable `code` and a technical `message`; the page shows
// the sentence the code maps to and never the code, the message, a count of attempts or a file
// name: those are in Rust's log. The one exception is a playback error with the code `device`,
// whose message Rust writes for the user (it names the output).
import type { PlaybackState } from "../api";

/** The code of a rejected command (`{ code, message }`), or `""` for anything else. */
export function errorCode(e: unknown): string {
  return typeof e === "object" && e !== null && "code" in e ? String(e.code) : "";
}

export type PlaybackError = Extract<PlaybackState, { kind: "error" }>;

/** Now Playing's line for a playback error. A code added in Rust fails the type check here. */
export function playbackError(e: PlaybackError): string {
  switch (e.code) {
    case "network":
      return "This station isn't answering. It may be off air, or your connection may be down.";
    case "http":
      return "This station isn't available right now.";
    case "decode":
      return "This station's stream is broken right now.";
    case "unsupported_format":
      return "Ondar can't play this station's audio format.";
    case "invalid_url":
      return "This station's address is wrong in the directory.";
    case "device":
      return e.message;
  }
}

/** Whether playing the station again could end differently: the transport's "Try again". */
export function worthRetrying(e: PlaybackError): boolean {
  return e.code !== "unsupported_format" && e.code !== "invalid_url";
}

export type Notice = { text: string; retry: boolean };

/** What the list says in place of rows when it could not be had. */
export function listError(code: string): Notice {
  switch (code) {
    case "stations_unreachable":
      return { text: "Can't reach the station directory. It may be down, or your internet connection may be.", retry: true };
    case "stations_data":
      return { text: "Ondar can't open its station data. Quit Ondar and open it again.", retry: false };
    case "no_directory":
      return {
        text: "These stations arrive with the full station directory, which isn't downloaded yet.",
        retry: true,
      };
    default:
      return { text: "The station directory isn't working properly right now.", retry: true };
  }
}

export const LOADING_STATIONS = "Loading stations…";
export const NO_FAVOURITES = "Nothing here yet. ☆ beside a playing station adds it to your favourites.";
export const SEARCH_FAILED = "The search didn't work.";
export const COUNTRIES_FAILED = "Couldn't load the country list.";
export const PLAY_FAILED = "Couldn't play this station.";
export const VOLUME_FAILED = "Couldn't change the volume.";
export const UPDATE_FAILED = "Update failed";
export const TRY_AGAIN = "Try again";

export const noStations = (country: string): string => `No stations listed for ${country}.`;
