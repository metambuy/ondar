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
  for `""` included. Now Playing always shows it; rows only in a list that can mix countries (★),
  in the fixed `--flag-slot`; never in a single country's list.
- **The search's display rule** (M5a, review F1, `9e5e84f`): one `search_country` in flight, the
  latest wins; a result narrows the list only when it is for this source and this list
  (`hits.gen === shown.gen`), so a reload shows whole until its own reply lands, and the empty line
  names the shown result's query (`No stations match "${hits.query}"`), never the query being
  typed; the review's `hits.query === q` would flash the whole list between every keystroke and its
  reply. A failed search shows no rows and `Could not search: <error>`. The search and the dot
  filter narrow one at a time, never together (`.claude/rules/ipc.md`).
- `measure.ts` and the `?measure=` drivers are debug-only and must stay inert otherwise; the
  release binary's `strings` carries no `measure[`.
- `vite.config.ts` builds the one entry, `panel.html`; its explicit input map is what ships it.
