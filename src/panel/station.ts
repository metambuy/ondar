// One row per station (0.1.8): a `Station` from Rust is the stream a row shows and plays, naming the
// station's others. Which streams are one station is Rust's rule (`streams.rs`); this only reads it.
import type { Station } from "../api";

/** The uuids of every stream of the station, the one shown first. */
export const streamsOf = (s: Station): string[] => [s.uuid, ...(s.streams ?? [])];
