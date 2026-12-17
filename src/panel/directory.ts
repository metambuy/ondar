// Where the whole directory stands (M5a part 2), as the page reads it: whether a search can run
// across countries, and the line that says why when it cannot. Rust owns the state
// (`directory:state`); the toggle and the line follow `has_directory`, never `ready` (A4): a
// refresh, or one that failed, keeps the older directory searched.
import type { DirectoryState } from "../api";

export function hasDirectory(s: DirectoryState | null): boolean {
  switch (s?.state) {
    case "ready":
      return true;
    case "fetching":
    case "failed":
      return s.has_directory;
    default:
      return false;
  }
}

/** The line under the search field while there is no directory, or `null` with one (or before Rust
 * has said). */
export function directoryLine(s: DirectoryState | null, countryName: string): string | null {
  if (s === null || hasDirectory(s)) return null;
  return s.state === "failed"
    ? `All countries need one download · ${countryName} only for now`
    : `Searching ${countryName} only · all countries in a moment`;
}
