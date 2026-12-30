// The country control (M3b 1b, decision 1: a native `<select>` — 240 rows, keyboard type-ahead
// and a native height for free; a searchable list is a later commit if this proves poor by
// hand), and after it the ★ toggle that switches the list to the favourites and recents
// (`source.ts`; acceptance item 2, finding C — the stores left the select's menu, where they sat
// out of view). The toggle moved from before the select to after it in 0.1.1, layout only: a
// hypothesis to check with testers (BUILD_PLAN M5a), not a diagnosed fix. Renders what Rust answers and reports a choice; the selection itself lives in
// `Panel.tsx`, since the station list and, at M4, the map share it. The words after
// the control say how old the countries list is (`provenance.ts`; nothing for one fetched just now).
// A failed refresh, and a list that could not be had at all, take a line of their own under the
// row: a sentence beside the select squeezes it. The second has a "Try again" (0.1.8, part A).
//
// Requests: on mount, on every popover show (`showGeneration`; an expired list is refreshed by
// the service only when asked for again — M3a acceptance item 6, carried) and after a refresh
// `landed`; a `failed` refresh clears the flag without asking again (an offline page would
// otherwise loop fetch → fail → event → fetch).
//
// The search (M5a commit 7, Martín 2026-11-27: the mock's option B): a magnifier after the ★
// toggle; open, the row is the field and a close button. The open state and the query are
// `Panel`'s (Esc and a dot hit close it; the list shows its result); this renders them and reports.
// M5a part 2: the search runs across countries, and the toggle `<Country> only` after the field
// limits it to the selected one. With no directory there is only the country to search: the toggle
// is on and disabled, and a line of its own under the row says why (`directory.ts`).
// The options carry the country's name alone: the station count is the list's line, which counts
// the kept rows (radio-browser's `stationcount` counted broken rows too).
//
// Groups (0.1.2, F4): Rust sends the list sorted and grouped (`Country.group`, CLDR names); the
// page renders it in that order and sorts nothing. The main list comes first with no heading,
// then "Small states" and "Territories" as `<optgroup>`s (Martín, 2026-10-30): a heading says
// why Monaco is at the bottom, where a bare line would not.
import { useEffect, useState } from "react";
import type { RefObject } from "react";
import { onCountriesUpdated, stations } from "../api";
import type { Country, CountryGroup, DirectoryState, ListedCountries } from "../api";
import { directoryLine, hasDirectory } from "./directory";
import { flag } from "./flag";
import styles from "./panel.module.css";
import { freshness } from "./provenance";
import Retry from "./Retry";
import { COUNTRIES_FAILED } from "./words";

type Props = {
  /** The selected country: the select's value whether or not ★ is on. */
  country: string;
  /** A country was chosen; `Panel` shows its list (and turns ★ off). */
  onSelect: (cc: string) => void;
  /** Whether the list shows the favourites and recents (★ on). */
  mine: boolean;
  onToggleMine: () => void;
  /** Bumped by `Panel` on every effective show; a change re-requests the list. */
  showGeneration: number;
  /** The list landed: `Panel` takes the names (the map names the country). Stable identity. */
  onCountries: (items: Country[]) => void;
  /** Whether the search is open: the row is the field. `Panel`'s. */
  searchOpen: boolean;
  /** The search field's text. `Panel`'s. */
  query: string;
  /** The search field, which `Panel` focuses for a letter typed elsewhere. */
  searchField: RefObject<HTMLInputElement>;
  /** The country select, which takes the focus when a "Try again" that held it goes away. */
  countrySelect: RefObject<HTMLSelectElement>;
  /** Nothing to search (no list for the country, offline): the field opens disabled. */
  searchDisabled: boolean;
  /** Where the directory stands, or `null` before Rust has said. `Panel`'s. */
  directory: DirectoryState | null;
  /** Whether the search is limited to the selected country. `Panel`'s. */
  countryOnly: boolean;
  onToggleCountryOnly: () => void;
  /** The magnifier was pressed. */
  onOpenSearch: () => void;
  /** A keystroke in the field: its whole text. */
  onQuery: (query: string) => void;
  /** The close button was pressed. */
  onCloseSearch: () => void;
};

/** The headed groups, in the order Rust sorts them; `main` comes before them, unheaded. */
const HEADED: { group: CountryGroup; label: string }[] = [
  { group: "small", label: "Small states" },
  { group: "territory", label: "Territories" },
  // Rust sends it, as the last, only while there is a directory (M5a part 2).
  { group: "no_country", label: "No country" },
];

/** The magnifier: drawn in the button's text colour at the icon size (`tokens.css`). */
function MagnifierIcon() {
  return (
    <svg className={styles.icon} viewBox="0 0 16 16" aria-hidden="true" focusable="false">
      <circle cx="6.5" cy="6.5" r="4.5" />
      <line x1="10" y1="10" x2="14" y2="14" />
    </svg>
  );
}

export default function CountryControl({
  country,
  onSelect,
  mine,
  onToggleMine,
  showGeneration,
  onCountries,
  searchOpen,
  query,
  searchField,
  countrySelect,
  searchDisabled,
  directory,
  countryOnly,
  onToggleCountryOnly,
  onOpenSearch,
  onQuery,
  onCloseSearch,
}: Props) {
  const [countries, setCountries] = useState<ListedCountries | null>(null);
  const [error, setError] = useState(false);
  const [refreshFailed, setRefreshFailed] = useState(false);
  // "Try again": each press asks once more, and `busy` until that request answers.
  const [attempt, setAttempt] = useState(0);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    let cancelled = false;
    const load = () =>
      stations.listCountries().then(
        (c) => {
          if (cancelled) return;
          setCountries(c);
          setError(false);
          setRefreshFailed(false);
          setBusy(false);
          onCountries(c.items);
        },
        () => {
          if (cancelled) return;
          setError(true);
          setBusy(false);
        },
      );
    load();
    const unlisten = onCountriesUpdated((u) => {
      if (u.outcome === "landed") load();
      else {
        setCountries((c) => (c ? { ...c, refreshing: false } : c));
        setRefreshFailed(true);
      }
    });
    return () => {
      cancelled = true;
      unlisten.then((un) => un());
    };
  }, [showGeneration, attempt, onCountries]);

  // While the countries are loading, or when they could not be had, the select shows the
  // selection alone (its code, no count — `PT (0)` read as an empty country at acceptance
  // item 9's fit run), so it is never empty. Neither control is ever disabled: offline with
  // nothing cached the stores, behind ★, are the one thing that still works (M3b acceptance
  // item 9, finding B; `Panel.test.tsx`).
  const items: Country[] = countries?.items ?? [{ code: country, name: country, group: "main", station_count: 0 }];
  const option = (c: Country) => (
    <option key={c.code} value={c.code}>
      {c.group === "no_country" ? `${flag(c.code)} ${c.name}` : c.name}
    </option>
  );
  const name = items.find((c) => c.code === country)?.name ?? country;
  // A sentence takes a line of its own under the row, so the select keeps its width (on the row,
  // `nowrap`, it pushed the control off the panel — item 9). The row keeps the short words.
  const failed = countries === null && error;
  const stale = countries !== null && refreshFailed && !countries.refreshing;
  const words = countries === null ? "loading…" : freshness(countries, stale);
  if (searchOpen) {
    const across = hasDirectory(directory);
    const line = directoryLine(directory, name);
    const only = `${name} only`;
    return (
      <div className={styles.stack}>
        <div className={styles.row} data-measure="country_row">
          <input
            ref={searchField}
            type="search"
            className={styles.grow}
            data-measure="search_field"
            aria-label={across && !countryOnly ? "Search all countries" : `Search in ${name}`}
            autoFocus
            value={query}
            disabled={searchDisabled}
            placeholder={searchDisabled ? "Nothing to search yet" : undefined}
            onChange={(e) => onQuery(e.target.value)}
          />
          <button
            type="button"
            className={styles.toggle}
            data-measure="country_only"
            aria-pressed={!across || countryOnly}
            disabled={!across}
            title={only}
            // The press would take the focus off the field; the click still comes.
            onMouseDown={(e) => e.preventDefault()}
            onClick={onToggleCountryOnly}
          >
            <span className={styles.nowrapClamp}>{only}</span>
          </button>
          <button type="button" aria-label="Close search" title="Close search" onClick={onCloseSearch}>
            ✕
          </button>
        </div>
        {line !== null && (
          <p className={`${styles.muted} ${styles.nowrapClamp}`} data-measure="directory_line">
            {line}
          </p>
        )}
      </div>
    );
  }
  return (
    <div className={styles.stack}>
      <div className={styles.row} data-measure="country_row">
        <label className={`${styles.field} ${styles.grow}`}>
          Country
          <select
            ref={countrySelect}
            data-measure="country_select"
            value={country}
            onChange={(e) => onSelect(e.target.value)}
          >
            {items.filter((c) => c.group === "main").map(option)}
            {HEADED.map(({ group, label }) => {
              const members = items.filter((c) => c.group === group);
              return members.length > 0 ? (
                <optgroup key={group} label={label}>
                  {members.map(option)}
                </optgroup>
              ) : null;
            })}
          </select>
        </label>
        <button
          type="button"
          aria-pressed={mine}
          aria-label="Favourites and recents"
          title="Favourites and recents"
          onClick={onToggleMine}
        >
          {mine ? "★" : "☆"}
        </button>
        <button type="button" aria-label="Search stations" title="Search stations" onClick={onOpenSearch}>
          <MagnifierIcon />
        </button>
        {!failed && !stale && words !== "" && (
          <span className={`${styles.muted} ${styles.nowrap}`} data-measure="countries_provenance">
            {words}
          </span>
        )}
      </div>
      {stale && (
        <p className={`${styles.muted} ${styles.nowrapClamp}`} data-measure="countries_provenance">
          {words}
        </p>
      )}
      {failed && (
        <div className={styles.row} data-measure="countries_error">
          <p className={`${styles.muted} ${styles.grow}`} role="alert">
            {COUNTRIES_FAILED}
          </p>
          <Retry
            busy={busy}
            onRetry={() => {
              setBusy(true);
              setAttempt((n) => n + 1);
            }}
            onGone={() => countrySelect.current?.focus()}
          />
        </div>
      )}
    </div>
  );
}
