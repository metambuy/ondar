---
paths:
  - "src/**/*.{ts,tsx,css}"
  - "panel.html"
  - "vite.config.ts"
---

# TypeScript and the page

- **The one rule holds here first** (CLAUDE.md): render, animate, handle input, hold ephemeral view
  state; nothing else. Rust is the source of truth; the page mirrors events and keeps no optimistic
  parallel model.
- Strict mode, no `any`. IPC types come from `src/bindings/` (generated), calls from `src/api.ts`.
- Function components and hooks; local state by default.
- CSS modules, no framework. **Every colour and size literal lives in `src/styles/tokens.css`**, light
  and dark together; `pnpm lint` fails on one elsewhere and on an inline `style={{`
  (`scripts/check-tokens.sh`, over `src/**/*.{css,ts,tsx}` and `panel.html`).
- Every interactive element is keyboard-reachable and labelled. **One exception (decision 6, M4c):**
  the map's station dots carry no `tabIndex` and their layer is `aria-hidden`; the list reaches
  every station, and the dot filter's chip and Esc clear what a dot click set (ONDAR.md, "Decision
  6's exception").
- The panel's height, the map band's rect and the controls' rect come from Rust's `PanelLayout`;
  the page never measures or computes them.
- **The station list is virtualised** (M5a, `@tanstack/react-virtual` 3.14.31, headless): only the
  rows in the viewport plus an overscan exist; the markup, the `[data-measure]` hooks and the
  keyboard reach stay ours (ArrowUp/Down, Home/End move focus; a focused row stays mounted). The
  row pitch is the token `--list-row-pitch`; the `<ul>`'s row total and each row's index reach the
  CSS as custom properties set through refs (`--list-total`, `--row-index`), the one way a
  Rust- or data-given size enters a style (as `--panel-height` does): never an inline `style`.
  No `measureElement`: the pitch is fixed. Under vitest, jsdom lays nothing out, so
  `src/test-setup.ts` gives the list's viewport its measured size and sets the pitch on the root,
  scoped to `[data-measure="list_viewport"]`: a stub that changes what another test measures is
  an instrument fault.
- **Flags** (M5a part 2): `flag.ts` is the only place a code becomes a glyph, `NO_COUNTRY_GLYPH`
  for `""` included. Now Playing always shows it; rows only in a list that can mix countries (★,
  a search across countries), in the fixed `--flag-slot`; never in a single country's list.
- **The search's display rule** (M5a part 2): with a query the rows are `search`'s, as they come.
  One in flight, the latest wins; a reply is applied only if it answers the query and scope wanted
  now. The result held stays until a newer lands, and every line names **its** query and scope,
  never the typed ones. Asked again when its data changed (another directory `gen`, never a 304; with
  no directory, the country's list applied again). A failed search shows `The search didn't work.`,
  no rows and no count line. The list returns to its top when the result's identity (query, scope,
  basis, gen) or the dot filter changes (F6); the focused row is held by uuid (F5).
- **No failure shows its technical text** (0.1.8): never a code, a Rust error string, an attempt count or
  a file name on the page. Every such sentence is in `src/panel/words.ts`, keyed by the code Rust sends;
  the one message shown as it comes is a playback error's with the code `device`, which Rust writes for
  the user. `words.test.tsx` renders every failure with a sentinel in its message. "Try again"
  (`Retry.tsx`) sends one request per press and is `aria-disabled`, not `disabled`, while it is out
  (WebKit takes the focus from a disabled button); if it goes away with the focus, the owner moves it.
- **The switching click** (M5a part 2): a search's row of another country plays and then selects that
  country (`Panel`'s `selectCountry`, the select's own path); the search stays open and is not asked
  again. A row of no country only plays, and ★'s rows never switch. "No country" (`""`) is a choice
  like another: the select's last group, only when Rust sends it; its map has no `− fit +` row.
- **Whether the search can cross countries follows `has_directory`, never `ready`** (A4,
  `directory.ts`): a refresh, or a failed one, keeps it. With no directory the `<Country> only`
  toggle is on and disabled, and the line under the field says why. `Panel` takes a call's
  `DirectoryState` only if no `directory:state` came since it asked.
- `measure.ts` and the `?measure=` drivers are debug-only and must stay inert otherwise; the
  release binary's `strings` carries no `measure[`.
- `vite.config.ts` builds the one entry, `panel.html`; its explicit input map is what ships it.
