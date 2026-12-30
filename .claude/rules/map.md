---
paths:
  - "src-tauri/crates/ondar-map/**"
  - "src-tauri/crates/ondar-map-build/**"
  - "src-tauri/src/map.rs"
  - "src-tauri/src/commands/map.rs"
  - "src-tauri/resources/map/**"
  - "src/panel/MapPane.tsx"
  - "scripts/fetch-natural-earth.sh"
---

# Map rules

The decisions and figures: ONDAR.md, "M4: the drawn map", the M4a and M4b sections.

- **Rust owns the map; the webview draws exactly the paths Rust sends.** Projection (spherical LAEA
  on the authalic radius 6 371.0072 km), framing, insets, level choice, clipping, station gathering
  and hit-testing are Rust's. No Leaflet, no tiles.
- **The resource is built at build time** from Natural Earth 10m v5.1.2, inputs pinned by SHA-256
  (a mismatch is refused), shipped as one committed file and rebuilt only for a rule change. It is
  never fetched at runtime; the NE inputs never enter CI. The tool: `cargo run -p ondar-map-build
  --release -- [--tables DIR] [--out FILE] [--report FILE] [--encoding deflate|raw]
  [--simplifier hybrid|vw] [--bench] [--allow-dropped-insets] [--allow-wide-labels]`, ~20 s
  (`--countries FILE` instead writes only the country select's groups and names, from the NE `.dbf`
  files and CLDR 49 pinned in `cldr.tsv`, to `ondar-stations/data/countries.tsv`; 0.1.2); the
  tables are written before the ship gate, so a refused build still leaves them to read; an
  `--allow-*` flag is for those tables only and is refused with `--out`. Its rules:
  parts under 300 km on the ground group; a remote group ≥ 1 000 km² must be a listed inset,
  matched ≤ 100 km from its anchor; an admin-1 edge found once must lie within 375 m of admin 0.
- **Never frame or clamp in lon/lat.** Centres, fits, pan limits and boxes are in projected km
  (antimeridian-aware; Antarctica pole-centred).
- **"No country" has no map** (M5a part 2): `map_select("")` answers `no_country`, with no frame and no
  gather; the page shows `No map for stations with no country` and no `− fit +` row.
- **The crate takes the pane as an argument**; the page is told its size and computes nothing.
- **The ladder and the clamp:** 1.5/3/6/12/24/48 km/pt; a view draws its own land, insets and
  subdivisions at the coarsest level at or below its scale, capped at 24 (`OWN_TOP_LEVEL`), and its
  neighbours one rung coarser (`neighbour_level`, M4c; 48 is the neighbours' alone); zoom is clamped to [1.5 km/pt, fit] and the view stays inside the fit rectangle (D6).
  Coverage and the frame's index both go through `ondar_map::index`, so the frame never asks for a
  blob the tool did not store. Subdivisions show above 8 km/pt, by a per-country flag.
- **Coverage is built for every band** 140..=300 pt at 328 wide. A missing blob is skipped and
  counted in `FrameStats::missing_blobs`; a frame never fails.
- **The drawn bound:** land ≤ 0.25 pt simplified + ≤ 0.035 pt quantised; subdivisions ≤ 0.5 +
  0.035 pt. The simplifier is the per-ring hybrid (RDP if simple and within the bound; else
  RDP at t/2, t/4, t/8, the first simple one within the bound kept if shorter than VW; else VW).
- **No panic from bytes:** the format is v3 (v1 and v2 are refused as `Version(n)`); the loader reads
  through one bounded cursor, and a corrupt resource is an error — the app runs without a map.
  The crate's non-test code has no panic shape, no index and no `.clamp(` (a scan test refuses
  them).
- **Insets:** the bottom-right corner is the `− fit +` row's at every band; each box takes the
  largest scale at which it is inside the pane, apart from the boxes placed and ≥ 12 pt from the
  land, down to 28 × 12 pt of land, else it is dropped at that band. The tool computes the scales
  and stores them; the frame reads them (`Store::inset_boxes`) and never searches. Hawaii alone may
  drop at 178. The tool refuses a label wider than its box at 178 or 300.
- **The base map is three layers and nothing else:** neighbours; the land, one flat tone per theme
  with its hairline on the same path; subdivisions above; then the insets with whole labels. The dots, the playing ring, the hover
  plate and the filter chip are drawn above it (below). No
  filter, no opacity, no `<use>` (WebKit styles a `<use>` clone as the original). Every colour and
  width is a token. One `map_pull` in flight, once per animation frame while input is pending; a
  reply is drawn only if its `seq` is newer than the frame on screen.
- **The bar:** a country change from idle to the painted frame ≤ 100 ms p90 at 178 and 300 (RU, US,
  PT, AQ). RU at 300 reads 80 / 81 ms md / p90 on 60 runs since M4c's rebuild (83 / 96 on the
  M4b file, the same session, 2026-10-08); at M5a commit 4 (2026-12-02) US at 300 read 33/45 and
  RU 50/64. Measure it after any change to the frame, the payload or the page. The frame comes
  first and never waits for the dots; **the dots have their own bar, B4** (Martín, 2026-12-11): a
  select to the first dots painted ≤ 100 ms p90 at the US on the pinned list
  (`ranked-US-2026-12-11.json`, 12 204 stations), every dot recorded. It read 278/286 before the
  placeholder rule and the near-linear gather (the quadratic gather at 6 838 located points),
  112/112 with the rule alone, **78/83 with both** (every dot 94/95; 2026-12-11).
- **Station coordinates are radio-browser's `geo` only, and a placeholder point is none** (M5a,
  2026-12-11, `ondar_stations::placeholder::map_geo`, read by the shell's `points_of`): a point
  (an identical `geo`) holding 3 or more stations whose largest broadcaster holds fewer than 9 in
  10 gives its stations no dot; two stations are one broadcaster when their homepages' or their
  stream urls' registrable domains (`psl`) match. Then `points_of` makes **one point per station**
  (0.1.8), under its list row's uuid, where the first of its streams with a position is. They count in `stations_total` only, never in
  `stations_located` or `dots_outside`, and stay in the list and the search.
- **Stations on the map (M4c, `ondar_map::gather`):** Q4's gathering at 10 km (densest first,
  ties to the lowest uuid, the dot at the members' unit-vector centroid, `place` their majority
  non-empty `state`); each dot, not each station, is located once against its country's own parts
  at level 2 or the highest stored below it (`Store::locator`, decoded once per call); a dot more
  than 25 km outside every part is not drawn and its stations count in `dots_outside` (R6).
  `Store::frame_dots` places the dots: an inset's in its box at the fit, hidden and counted
  (`dots_hidden`) when the box is not drawn or a main-projection dot falls under a drawn box;
  `r = min(6, 2.5 + 0.6 ln n)`. **The dots are thinned per view** (M5a, rule 2, Martín
  2026-12-02): in the gather's order a dot is kept unless its centre, where it is drawn (the box's
  projection for an inset's dot at the fit), lies closer than `r1 + r2` to a dot kept before it,
  judged over every dot of the country at the view's scale before the pane test, so a pan never
  changes the set and a zoom step in brings more; the cut are counted in `dots_capped`, never
  shown; a kept dot's count, radius, plate and click filter are its own; no dot is cut where the
  fit has no zoom range. Elsewhere, dots whose centres lie closer than `r1 + r2` at the 1.5 km/pt
  floor stay hidden at every zoom; their stations are in the list (review F3, 2026-12-13; decided
  in M5c, whose finer levels move the floor). **The locate runs in two passes** (`Locator::gather_first` at
  `LOCATE_FIRST` 400 groups, then `locate_more`): the shell installs and emits `map:changed`
  once, or twice when the gather yields more than `LOCATE_FIRST` groups; the first pass's drawn
  set is a subset of the second's. The gather and the locate are near-linear since 2026-12-11
  (`90ea5b8`: a grid for the 10 km neighbours, kept counts for the pick, three exact shortcuts in
  the locate) and answer Q4's and S3's results bit for bit (the tests keep the old code as the
  reference). The slices' counts are pinned in
  `tests/dots.rs`; timing: `cargo run -p ondar-map --example dots_bench --release`.
