//! M4c § 6 on the shipped resource: the four geo slices gathered and located (S3, per dot), the
//! dots in the frame, a dot hidden under a drawn box, and an inset's dots at 178 and 300.
//!
//! The slices are `ondar-stations`' fixtures, read here as its normaliser reads them: the uuid,
//! `geo_lat` / `geo_long` with (0, 0) as none and the values as given, `state` trimmed.
//! `the_geo_slices_normalise_to_their_row_counts` (ondar-stations) pins that every row of each
//! slice normalises with its `geo` and survives the rank, in this order, so these `Point`s are
//! the ones the shell builds from the cached list.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::items_after_statements,
    clippy::match_wildcard_for_single_variants,
    clippy::match_wild_err_arm,
    clippy::case_sensitive_file_extension_comparisons,
    clippy::format_push_string,
    clippy::manual_let_else,
    clippy::similar_names,
    clippy::unreadable_literal,
    clippy::unnecessary_wraps,
    clippy::format_collect,
    clippy::default_trait_access,
    reason = "a test asserts by panicking"
)]

use ondar_map::format::{Role, Store};
use ondar_map::frame::{Frame, Lookup, View, dot_radius};
use ondar_map::gather::{GATHER_KM, Gathered, GroundDot, OUTSIDE_KM, PartRef, Point, gather};
use ondar_map::laea::{Laea, R_AUTHALIC_KM, haversine_km};
use ondar_map::rules::{FLOOR_KM_PER_PT, Pane};
use std::sync::OnceLock;

fn store() -> &'static Store {
    static S: OnceLock<Store> = OnceLock::new();
    S.get_or_init(|| {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../resources/map/world.ondarmap");
        Store::load(&std::fs::read(p).unwrap()).unwrap()
    })
}

fn c(code: &str) -> usize {
    match store().lookup(code) {
        Lookup::Country(i) => i,
        Lookup::NoMap => panic!("{code}"),
    }
}

fn points(cc: &str) -> Vec<Point> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../ondar-stations/fixtures/stations-{cc}-geo.json"));
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap();
    rows.iter()
        .map(|r| {
            let (lat, lon) = (r["geo_lat"].as_f64(), r["geo_long"].as_f64());
            Point {
                id: r["stationuuid"].as_str().unwrap().to_string(),
                geo: match (lat, lon) {
                    (Some(la), Some(lo)) if !(la == 0.0 && lo == 0.0) => Some((la, lo)),
                    _ => None,
                },
                place: r["state"].as_str().unwrap_or("").trim().to_string(),
            }
        })
        .collect()
}

fn fit_frame(code: &str, h: u32, g: &Gathered) -> Frame {
    let s = store();
    let pane = Pane::band(h);
    s.frame_dots(c(code), &pane, s.fit(c(code), &pane).unwrap(), g)
        .unwrap()
}

fn inset_index(code: &str, label: &str) -> u8 {
    let i = store().countries[c(code)]
        .insets
        .iter()
        .position(|i| i.label == label)
        .unwrap();
    u8::try_from(i).unwrap()
}

/// Pins the slices' dots as Step 0 (g) recorded them on 2026-10-07 (`q4dots`, 10 km), and R6
/// per dot: groups PT 31 / US 48 / BR 124 / RU 10; located dots 28 / 46 / 122 / 10; stations
/// outside 3 / 2 / 2 / 0, each outside group a single station. PT's three are its known
/// outliers, each its own dot: two in Brazil and one at Zürich, each over 25 km from every part
/// of PT. Every slice row has `geo`, so `total` is the row count and located + outside = total.
/// Fails with the merge radius at 9 or 11 km (US 49 groups; PT 30) or with R6 dropped (PT 0
/// outside). It does not see the tie rule, a centroid at the densest member, R6 moved by
/// 0.2 km, R6 per station, or the locate at level 4: the slices' figures are the same under
/// each (the synthetic tests in `gather.rs` pin those; mutations in the commit message).
#[test]
fn the_geo_slices_gather_to_the_recorded_dots() {
    let s = store();
    for (cc, rows, groups, dots, outside) in [
        ("PT", 68, 31, 28, 3),
        ("US", 169, 48, 46, 2),
        ("BR", 220, 124, 122, 2),
        ("RU", 50, 10, 10, 0),
    ] {
        let pts = points(cc);
        let gs = gather(&pts, GATHER_KM);
        let g = s.gather_dots(c(cc), &pts);
        assert_eq!(
            (pts.len(), gs.len(), g.dots.len(), g.outside),
            (rows, groups, dots, outside),
            "{cc}"
        );
        assert_eq!((g.total, g.located + g.outside), (rows, rows), "{cc}");
        let out: Vec<_> = gs
            .iter()
            .filter(|gr| !g.dots.iter().any(|d| d.ids == gr.ids))
            .collect();
        assert_eq!(out.len(), outside, "{cc}: one station per outside group");
        assert!(out.iter().all(|gr| gr.ids.len() == 1), "{cc}");
        let loc = s.locator(c(cc));
        for gr in &out {
            assert!(loc.locate(gr.lat, gr.lon).km > OUTSIDE_KM, "{cc}");
        }
        if cc == "PT" {
            let brazil = out
                .iter()
                .filter(|gr| gr.lat < 0.0 && gr.lon < -30.0)
                .count();
            let zurich = out
                .iter()
                .filter(|gr| haversine_km(gr.lon, gr.lat, 8.54, 47.37) < 20.0)
                .count();
            assert_eq!((brazil, zurich), (2, 1), "PT's outliers");
        }
    }
}

/// Pins decision 4 for an inset's dots: US at the fit at 178, where Hawaii's box is not drawn
/// (its stored scale is 0 there), hides Honolulu's dot — the only US dot in Hawaii's part —
/// and counts it: `dots_hidden` 1, its uuids not on the pane. At 300 the box is drawn and the
/// dot is drawn inside it, `dots_hidden` 0. Fails with the inset's dots projected with the view
/// at the fit (drawn off the pane or dropped uncounted: hidden 0), with the hidden count
/// dropped, or with the box's projection replaced by the main one (the dot outside the box).
#[test]
fn an_inset_s_dots_follow_its_box_honolulu() {
    let pts = points("US");
    let g = store().gather_dots(c("US"), &pts);
    let hawaii = inset_index("US", "Hawaii");
    let hi: Vec<&GroundDot> = g
        .dots
        .iter()
        .filter(|d| d.part.role == Role::Inset(hawaii))
        .collect();
    assert_eq!(hi.len(), 1, "one dot in Hawaii");
    assert!(
        haversine_km(hi[0].lon, hi[0].lat, -157.86, 21.31) < 20.0,
        "Honolulu"
    );
    let drawn = |f: &Frame| f.dots.iter().find(|d| d.uuids == hi[0].ids).cloned();
    let f = fit_frame("US", 178, &g);
    assert!(f.insets.iter().all(|i| i.label != "Hawaii"));
    assert_eq!(f.stats.dots_hidden, 1);
    assert_eq!(drawn(&f), None);
    assert_eq!(f.dots.len() + f.stats.dots_capped, g.dots.len() - 1);
    let f = fit_frame("US", 300, &g);
    assert_eq!(f.stats.dots_hidden, 0);
    let [x, y, w, h] = f.insets.iter().find(|i| i.label == "Hawaii").unwrap().rect;
    let d = drawn(&f).expect("Honolulu drawn at 300");
    assert!(
        d.x >= x && d.x <= x + w && d.y >= y && d.y <= y + h,
        "{d:?} in {x} {y} {w} {h}"
    );
}

/// Pins decision 4 for a dot in the main projection: a synthetic one-station dot on PT's
/// mainland part, placed at the Azores box's centre at the fit (300), is under the drawn box:
/// not drawn, `dots_hidden` 1. Zoomed one step (half the fit's scale) onto it, no box is drawn
/// (D7) and the dot is, at the pane's centre ± the clamp, `dots_hidden` 0. Fails with the box
/// test dropped (the dot drawn over the box at the fit) or with the hidden count not made.
#[test]
fn a_dot_under_a_drawn_box_at_the_fit_is_hidden_and_counted() {
    let s = store();
    let pt = c("PT");
    let pane = Pane::GOLDEN;
    let fit = s.fit(pt, &pane).unwrap();
    let f0 = s.frame(pt, &pane, fit).unwrap();
    let [x, y, w, h] = f0.insets.iter().find(|i| i.label == "Azores").unwrap().rect;
    let (bx, by) = (f64::from(x + w / 2.0), f64::from(y + h / 2.0));
    let (lon, lat) = s.unproject(pt, &pane, &fit, bx, by).unwrap();
    let main = s.countries[pt].units[0];
    let g = Gathered {
        dots: vec![GroundDot {
            lat,
            lon,
            ids: vec!["synthetic".into()],
            place: String::new(),
            part: PartRef {
                unit: main,
                part: 0,
                role: Role::Frame,
            },
        }],
        outside: 0,
        located: 1,
        total: 1,
    };
    let f = s.frame_dots(pt, &pane, fit, &g).unwrap();
    assert_eq!((f.dots.len(), f.stats.dots_hidden), (0, 1));
    let ct = &s.countries[pt];
    let centre = Laea::new(ct.lat0, ct.lon0).fwd(lon, lat).unwrap();
    let zoomed = View {
        centre,
        scale: fit.scale / 2.0,
    };
    let f = s.frame_dots(pt, &pane, zoomed, &g).unwrap();
    assert_eq!(f.insets, [] as [ondar_map::frame::Inset; 0]);
    assert_eq!((f.dots.len(), f.stats.dots_hidden), (1, 0));
    let d = &f.dots[0];
    assert!(
        d.x >= 0.0 && d.x <= 328.0 && d.y >= 0.0 && d.y <= 300.0,
        "{d:?}"
    );
}

/// PT at the fit (300): of its 28 located dots 25 are drawn, none hidden and 3 cut by the
/// thinning (M5a commit 4, re-pinned 2026-12-02: a one-station dot under Lisbon's 28, one under
/// Porto's 6, one under Madeira's 2 in its box; 28 drawn before the rule), the Azores' and
/// Madeira's inside their boxes, the frame's stats carry the gathering's counts, and the drawn
/// dots keep the gathering's order (larger first). Fails if an inset's dot is projected with
/// the view, if the counts are not carried, if the frame reorders the dots, or if the thinning
/// cuts a different number.
#[test]
fn pt_s_dots_at_the_fit() {
    let pts = points("PT");
    let g = store().gather_dots(c("PT"), &pts);
    let f = fit_frame("PT", 300, &g);
    assert_eq!(
        (f.dots.len(), f.stats.dots_hidden, f.stats.dots_capped),
        (25, 0, 3)
    );
    assert_eq!(
        (
            f.stats.dots_outside,
            f.stats.stations_located,
            f.stats.stations_total
        ),
        (3, 65, 68)
    );
    let drawn: Vec<&Vec<String>> = f.dots.iter().map(|d| &d.uuids).collect();
    let order: Vec<&Vec<String>> = g
        .dots
        .iter()
        .map(|d| &d.ids)
        .filter(|ids| drawn.contains(ids))
        .collect();
    assert_eq!(drawn, order);
    assert!(f.dots.windows(2).all(|w| w[0].n >= w[1].n));
    for label in ["Azores", "Madeira"] {
        let i = inset_index("PT", label);
        let [x, y, w, h] = f.insets.iter().find(|b| b.label == label).unwrap().rect;
        let mine: Vec<_> = g
            .dots
            .iter()
            .filter(|d| d.part.role == Role::Inset(i))
            .collect();
        assert!(!mine.is_empty(), "{label} has dots");
        // the cut one (Madeira's one-station dot) is not drawn; every drawn one is in its box
        let drawn_in_box = mine
            .iter()
            .filter_map(|gd| f.dots.iter().find(|d| d.uuids == gd.ids))
            .inspect(|d| {
                assert!(
                    d.x >= x && d.x <= x + w && d.y >= y && d.y <= y + h,
                    "{label} {d:?}"
                );
            })
            .count();
        assert!(drawn_in_box >= 1, "{label} draws a dot");
    }
}

/// Pins the radius: `min(6, 2.5 + 0.6 ln n)` — n = 1 → 2.5, 64 → 5.0 (to 0.01), 1 000 → 6.0
/// (capped); a frame's `r` is the formula's, rounded to 0.01 pt. Fails with the slope at 0.5 or
/// the cap at 7.
#[test]
fn radius_formula() {
    assert_eq!(dot_radius(1), 2.5);
    assert!((dot_radius(64) - 5.0).abs() < 0.005, "{}", dot_radius(64));
    assert_eq!(dot_radius(1000), 6.0);
    // the cap binds from e^(35/6) ≈ 341.6
    assert!(dot_radius(341) < 6.0 && dot_radius(342) == 6.0);
    let g = store().gather_dots(c("BR"), &points("BR"));
    let f = fit_frame("BR", 300, &g);
    for d in &f.dots {
        let want = (dot_radius(d.uuids.len()) * 100.0).round() / 100.0;
        assert_eq!(f64::from(d.r), f64::from(want as f32));
        assert_eq!(d.n as usize, d.uuids.len());
    }
}

// ---- M5a commit 4: the dots thinned per view, larger first, no overlap (rule 2, Sum) ----

/// Degrees of latitude for `km` on the ground (the authalic sphere's meridian).
fn dlat(km: f64) -> f64 {
    (km / R_AUTHALIC_KM).to_degrees()
}

/// A synthetic located dot of `n` stations on country `code`'s first part (role `Frame`), at
/// (lat, lon); its ids `<tag>-0..n`.
fn dot(code: &str, tag: &str, n: usize, lat: f64, lon: f64) -> GroundDot {
    let unit = store().countries[c(code)].units[0];
    GroundDot {
        lat,
        lon,
        ids: (0..n).map(|i| format!("{tag}-{i}")).collect(),
        place: String::new(),
        part: PartRef {
            unit,
            part: 0,
            role: Role::Frame,
        },
    }
}

fn gathered(dots: Vec<GroundDot>) -> Gathered {
    let located = dots.iter().map(|d| d.ids.len()).sum();
    Gathered {
        dots,
        outside: 0,
        located,
        total: located,
    }
}

fn frame_at(code: &str, h: u32, view: View, g: &Gathered) -> Frame {
    store()
        .frame_dots(c(code), &Pane::band(h), view, g)
        .unwrap()
}

fn fit(code: &str, h: u32) -> View {
    store().fit(c(code), &Pane::band(h)).unwrap()
}

/// Drawn uuids' first members, in the frame's order.
fn firsts(f: &Frame) -> Vec<String> {
    f.dots.iter().map(|d| d.uuids[0].clone()).collect()
}

/// Two dots on PT's mainland whose discs would overlap at the fit (1 km apart, 0.2 pt at PT's
/// 300 fit) keep the larger (5 stations) and cut the one (1 station), counted in `dots_capped`;
/// the cut dot's stations stay in `stations_located`. Fails on the unthinned frame (2 drawn,
/// `dots_capped` 0), if the smaller is kept instead, or if the cut is not counted.
#[test]
fn two_overlapping_dots_keep_the_larger_and_count_the_cut() {
    let g = gathered(vec![
        dot("PT", "big", 5, 39.5, -8.0),
        dot("PT", "small", 1, 39.5 + dlat(1.0), -8.0),
    ]);
    let f = frame_at("PT", 300, fit("PT", 300), &g);
    assert_eq!(firsts(&f), ["big-0"]);
    assert_eq!(f.stats.dots_capped, 1);
    assert_eq!(f.stats.stations_located, 6);
}

/// A tie (two one-station dots 1 km apart) keeps the gather's first, whichever way round the
/// `Gathered` holds them. Fails if the second is kept or both are.
#[test]
fn a_tie_keeps_the_gathers_first() {
    let a = dot("PT", "a", 1, 39.5, -8.0);
    let b = dot("PT", "b", 1, 39.5 + dlat(1.0), -8.0);
    let f = frame_at(
        "PT",
        300,
        fit("PT", 300),
        &gathered(vec![a.clone(), b.clone()]),
    );
    assert_eq!(firsts(&f), ["a-0"]);
    let f = frame_at("PT", 300, fit("PT", 300), &gathered(vec![b, a]));
    assert_eq!(firsts(&f), ["b-0"]);
}

/// The rule runs over every dot of the country, never only those on the pane, so a pan at one
/// scale changes nothing: at one zoom step in from PT's fit, a 5-station dot A 4.5 pt off the
/// pane's left edge (beyond its radius: not drawn) and a 1-station dot B 4 pt east of it, 0.5 pt
/// inside (their discs would overlap: r 3.47 + 2.5). B is cut (`dots_capped` 1, nothing drawn):
/// A holds its place from off the pane. Panned 10 pt left, both are on the pane: A drawn, B
/// still cut. Fails with the rule applied to the dots on the pane only (B drawn in the first
/// view), the property the N rule lacked (addendum A2.1).
#[test]
fn the_kept_set_is_the_same_before_and_after_a_pan() {
    let pane = Pane::band(300);
    let f0 = fit("PT", 300);
    let scale = (f0.scale / 2.0).max(FLOOR_KM_PER_PT);
    let view = store()
        .clamp_view(
            c("PT"),
            &pane,
            View {
                centre: f0.centre,
                scale,
            },
        )
        .unwrap();
    assert_eq!(view.scale, scale, "the zoomed scale survives the clamp");
    let at = |x: f64| {
        store()
            .unproject(c("PT"), &pane, &view, x, pane.height / 2.0)
            .unwrap()
    };
    let (alon, alat) = at(-4.5);
    let (blon, blat) = at(-0.5);
    let g = gathered(vec![
        dot("PT", "a", 5, alat, alon),
        dot("PT", "b", 1, blat, blon),
    ]);
    let f = frame_at("PT", 300, view, &g);
    assert_eq!((f.dots.len(), f.stats.dots_capped), (0, 1));
    let panned = store()
        .clamp_view(
            c("PT"),
            &pane,
            View {
                centre: [view.centre[0] - 10.0 * scale, view.centre[1]],
                scale,
            },
        )
        .unwrap();
    assert_eq!(panned.scale, scale);
    assert!(
        panned.centre[0] < view.centre[0],
        "the pan was not clamped away"
    );
    let f = frame_at("PT", 300, panned, &g);
    assert_eq!(
        (firsts(&f), f.stats.dots_capped),
        (vec!["a-0".to_string()], 1)
    );
}

/// A zoom step in keeps a dot the fit cut: two dots 0.8 × (r1 + r2) pt apart at PT's fit scale
/// overlap there (one cut) and, one step in (half the scale, 1.6 × the threshold apart), do not
/// (both drawn, `dots_capped` 0). Fails if the threshold is not in the view's points.
#[test]
fn a_zoom_step_in_keeps_a_dot_the_fit_cut() {
    let f0 = fit("PT", 300);
    let threshold_km = (dot_radius(5) + dot_radius(1)) * f0.scale;
    let g = gathered(vec![
        dot("PT", "a", 5, 39.5, -8.0),
        dot("PT", "b", 1, 39.5 + dlat(0.8 * threshold_km), -8.0),
    ]);
    let f = frame_at("PT", 300, f0, &g);
    assert_eq!((f.dots.len(), f.stats.dots_capped), (1, 1));
    let zoomed = store()
        .clamp_view(
            c("PT"),
            &Pane::band(300),
            View {
                centre: f0.centre,
                scale: f0.scale / 2.0,
            },
        )
        .unwrap();
    let f = frame_at("PT", 300, zoomed, &g);
    assert_eq!((f.dots.len(), f.stats.dots_capped), (2, 0));
}

/// Where the fit has no zoom range (NL at 300: the fit's scale is the 1.5 km/pt floor) no dot is
/// cut, since a cut dot could never appear: two dots 1 km apart are both drawn. Fails without
/// the clause.
#[test]
fn no_dot_is_cut_where_the_fit_has_no_zoom_range() {
    let f0 = fit("NL", 300);
    assert!(
        f0.scale <= FLOOR_KM_PER_PT,
        "NL has no zoom range at 300: {}",
        f0.scale
    );
    let g = gathered(vec![
        dot("NL", "a", 5, 52.1, 5.1),
        dot("NL", "b", 1, 52.1 + dlat(1.0), 5.1),
    ]);
    let f = frame_at("NL", 300, f0, &g);
    assert_eq!((f.dots.len(), f.stats.dots_capped), (2, 0));
}

/// An inset's dots are judged where they are drawn, in the box's projection at the fit (Martín,
/// 2026-12-02, decision 2). Hawaii's box at the US's 300 fit is coarser than the main map (32.6
/// km/pt against 15.95): two synthetic Hawaii dots (5 and 1 stations), Honolulu and a point east
/// of it at 0.8 × (r1 + r2) × the box's scale, overlap in the box (one drawn, `dots_capped` 1)
/// while in the main projection they would be apart, which the test checks from the projections
/// themselves. Fails with the overlap judged in the main projection for inset dots (both drawn).
#[test]
fn inset_dots_are_judged_in_the_box_at_the_fit() {
    let hawaii = inset_index("US", "Hawaii");
    let unit = store().countries[c("US")].units[0];
    let hi = |tag: &str, n: usize, lat: f64, lon: f64| GroundDot {
        lat,
        lon,
        ids: (0..n).map(|i| format!("{tag}-{i}")).collect(),
        place: String::new(),
        part: PartRef {
            unit,
            part: 0,
            role: Role::Inset(hawaii),
        },
    };
    let pane = Pane::band(300);
    let f0 = fit("US", 300);
    let rect =
        store().inset_boxes(c("US"), &pane)[usize::from(hawaii)].expect("Hawaii's box at 300");
    let ins = &store().countries[c("US")].insets[usize::from(hawaii)];
    let box_scale = ondar_map::frame::inset_projection(ins, rect).unwrap().scale;
    assert!(
        box_scale > f0.scale / 0.8,
        "the box is coarser than the main map: {box_scale} vs {}",
        f0.scale
    );
    let apart_km = 0.8 * (dot_radius(5) + dot_radius(1)) * box_scale;
    let (lat, lon) = (21.31, -157.86);
    let l = Laea::new(
        store().countries[c("US")].lat0,
        store().countries[c("US")].lon0,
    );
    let [hx, hy] = l.fwd(lon, lat).unwrap();
    let (lon2, lat2) = l.inv(hx + apart_km, hy).unwrap();
    let g = gathered(vec![hi("hon", 5, lat, lon), hi("east", 1, lat2, lon2)]);
    let main = |la: f64, lo: f64| store().project(c("US"), &pane, &f0, lo, la).unwrap();
    let [x1, y1] = main(lat, lon);
    let [x2, y2] = main(lat2, lon2);
    let d_main = ((x1 - x2).powi(2) + (y1 - y2).powi(2)).sqrt();
    assert!(
        d_main >= dot_radius(5) + dot_radius(1),
        "apart in the main projection: {d_main}"
    );
    let f = frame_at("US", 300, f0, &g);
    assert!(
        f.insets.iter().any(|i| i.label == "Hawaii"),
        "the box is drawn at 300"
    );
    assert_eq!(
        (firsts(&f), f.stats.dots_capped, f.stats.dots_hidden),
        (vec!["hon-0".to_string()], 1, 0)
    );
}

/// The two-pass locate: the first pass's decisions stand. The US slice gathered with the first
/// 10 groups located (`gather_first`), framed at the fit; then the rest located
/// (`locate_more`) and framed again: every first-pass dot drawn before is drawn after, and no
/// first-pass dot cut before is drawn after (a later, smaller dot never un-keeps an earlier
/// one). The full pass equals `gather_dots`. Fails if the second pass re-sorts the dots or the
/// rule reads anything but the order.
#[test]
fn the_first_pass_s_decisions_stand_in_the_second() {
    let pts = points("US");
    let loc = store().locator(c("US"));
    let (first, rest) = loc.gather_first(&pts, 10);
    assert_eq!((first.dots.len() <= 10, rest.is_empty()), (true, false));
    let f1 = frame_at("US", 300, fit("US", 300), &first);
    let drawn1: Vec<String> = firsts(&f1);
    let mut full = first.clone();
    loc.locate_more(&mut full, rest);
    assert_eq!(full, store().gather_dots(c("US"), &pts));
    let f2 = frame_at("US", 300, fit("US", 300), &full);
    let drawn2: Vec<String> = firsts(&f2);
    let first_ids: Vec<String> = first.dots.iter().map(|d| d.ids[0].clone()).collect();
    let of_first: Vec<String> = drawn2
        .iter()
        .filter(|u| first_ids.contains(u))
        .cloned()
        .collect();
    assert_eq!(of_first, drawn1);
}

/// Every located dot is drawn, cut or hidden at the fit: the three counts add up to the dots,
/// at 300 and 178, for the four slices. Fails if a cut dot is also counted hidden, or dropped
/// uncounted.
#[test]
fn the_fit_accounts_for_every_dot() {
    for cc in ["PT", "US", "BR", "RU"] {
        let g = store().gather_dots(c(cc), &points(cc));
        for h in [300, 178] {
            let f = fit_frame(cc, h, &g);
            assert_eq!(
                f.dots.len() + f.stats.dots_capped + f.stats.dots_hidden,
                g.dots.len(),
                "{cc} at {h}: {:?}",
                f.stats
            );
        }
    }
}
