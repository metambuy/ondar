//! Stations on the ground (M4c): Q4's gathering (`m4-step0/proto/src/q4.rs`) and R6's locate.
//!
//! A country's stations with coordinates are gathered into dots on the ground, 10 km apart at
//! the least, densest first; each dot is then located, once, against its country's land (S3:
//! per dot, not per station). A dot whose centroid is more than 25 km outside every part of its
//! country is not drawn and its stations are counted outside (R6). The frame places the located
//! dots (`Store::frame_dots`). No Tauri and no stations dependency: the shell turns a station
//! list into `Point`s.

use crate::format::{Layer, Role, Store};
use crate::laea::{Laea, R_AUTHALIC_KM, haversine_km};
use crate::rules::{in_ring, ring_edges, seg_dist};
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};

/// Q4's merge radius: a point gathers every remaining point within this distance on the ground.
pub const GATHER_KM: f64 = 10.0;
/// R6: a dot farther than this from every part of its country is outside, not drawn.
pub const OUTSIDE_KM: f64 = 25.0;
/// The level `locate` reads for the country's own units: 6 km/pt, bound 1.5 km, inside R6's
/// 25 km by far. A unit whose top level is finer (PT's is 0) stores no level 2; it reads the
/// highest stored level below it (S3).
pub const LOCATE_LEVEL: u8 = 2;

/// The groups located before the first install (M5a commit 4, `gather_first`): the gather's
/// first 400, larger first. Set on Step 0's 1 880 located US points (2026-12-02, addendum A2.4:
/// 38 ms to the first install against 68 for every dot). Re-read on the pinned list
/// (`ranked-US-2026-12-11.json`, 1 957 points after the placeholder rule, 1 009 groups), with the
/// near-linear gather, in the probe: the first 400 located in 5.1 ms against 10.7 for every dot;
/// in the bundle, the first install ~40 ms from the select, the second ~48. The rule the frame
/// applies (larger first, no overlap) never un-keeps an earlier dot when a later one lands, so the
/// first install's drawn set is a subset of the second's. Kept (Martín, 2026-12-11).
pub const LOCATE_FIRST: usize = 400;

/// One station, as the shell hands it over: its uuid, radio-browser's `geo` (lat, lon) if any,
/// and its `state` (the dot's place).
#[derive(Clone, Debug, PartialEq)]
pub struct Point {
    pub id: String,
    pub geo: Option<(f64, f64)>,
    pub place: String,
}

/// A gathered group, before it is located.
#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub lat: f64,
    pub lon: f64,
    /// The members' ids, in list order.
    pub ids: Vec<String>,
    /// The members' majority non-empty place; ties to the first in list order; empty when every
    /// member's is.
    pub place: String,
}

/// The part of the country a dot is located in, or nearest to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PartRef {
    pub unit: u16,
    /// The part's index in the unit's `parts`.
    pub part: u16,
    pub role: Role,
}

/// A located dot: a group within `OUTSIDE_KM` of its country, and the part that holds it.
#[derive(Clone, Debug, PartialEq)]
pub struct GroundDot {
    pub lat: f64,
    pub lon: f64,
    pub ids: Vec<String>,
    pub place: String,
    pub part: PartRef,
}

/// A country's stations on the ground: the located dots, larger first, and the counts the frame
/// reports (`FrameStats`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Gathered {
    pub dots: Vec<GroundDot>,
    /// Stations in dots more than `OUTSIDE_KM` outside every part (R6).
    pub outside: usize,
    /// Stations in the located dots.
    pub located: usize,
    /// Every station given, with coordinates or not.
    pub total: usize,
}

/// Q4's rule: among the remaining points with coordinates, the one with the most remaining
/// neighbours within `km` (ties: the lowest id) takes them all as one group, at their
/// unit-vector centroid; repeat until none remains. Members in input (list) order; groups by
/// size, larger first, then by their first member's id. Points without `geo` are skipped.
///
/// Near-linear since M5a (2026-12-11; Q4's form was all pairs and a full scan per round, 195 ms
/// at the US's 6 838 located points): the neighbours come from a grid ([`neighbours`]) and the
/// pick from kept counts (an ordered set, the most neighbours first, ties to the first in id
/// order). The groups are exactly Q4's: the tests keep Q4's code as the reference and compare.
pub fn gather(points: &[Point], km: f64) -> Vec<Group> {
    let pts: Vec<(&Point, f64, f64)> = points
        .iter()
        .filter_map(|p| p.geo.map(|(lat, lon)| (p, lat, lon)))
        .collect();
    let n = pts.len();
    let nb = neighbours(&pts, km);
    // the tie rule: candidates in id order, the first with the most neighbours wins
    let mut by_id: Vec<usize> = (0..n).collect();
    by_id.sort_by(|&a, &b| id_of(&pts, a).cmp(id_of(&pts, b)).then(a.cmp(&b)));
    let mut rank = vec![0usize; n];
    for (k, &i) in by_id.iter().enumerate() {
        if let Some(r) = rank.get_mut(i) {
            *r = k;
        }
    }
    let rank_of = |i: usize| rank.get(i).copied().unwrap_or(usize::MAX);
    let mut count: Vec<usize> = nb.iter().map(Vec::len).collect();
    let count_of = |count: &[usize], i: usize| count.get(i).copied().unwrap_or(0);
    let mut queue: BTreeSet<(Reverse<usize>, usize)> = (0..n)
        .map(|i| (Reverse(count_of(&count, i)), rank_of(i)))
        .collect();
    let mut alive = vec![true; n];
    let is_alive = |alive: &[bool], i: usize| alive.get(i).copied().unwrap_or(false);
    let mut groups = Vec::new();
    while let Some((_, k)) = queue.pop_first() {
        let Some(&i) = by_id.get(k) else { break };
        let mut mem: Vec<usize> = std::iter::once(i)
            .chain(
                nb.get(i)
                    .into_iter()
                    .flatten()
                    .copied()
                    .filter(|&j| is_alive(&alive, j)),
            )
            .collect();
        mem.sort_unstable();
        for &m in &mem {
            if let Some(a) = alive.get_mut(m) {
                *a = false;
            }
            queue.remove(&(Reverse(count_of(&count, m)), rank_of(m)));
        }
        for &m in &mem {
            for &j in nb.get(m).into_iter().flatten() {
                if is_alive(&alive, j) {
                    let c = count_of(&count, j);
                    queue.remove(&(Reverse(c), rank_of(j)));
                    if let Some(cj) = count.get_mut(j) {
                        *cj = c.saturating_sub(1);
                    }
                    queue.insert((Reverse(c.saturating_sub(1)), rank_of(j)));
                }
            }
        }
        let (mut x, mut y, mut z) = (0.0, 0.0, 0.0);
        let mut ids = Vec::with_capacity(mem.len());
        let mut places: Vec<&str> = Vec::with_capacity(mem.len());
        for &m in &mem {
            let Some(&(p, lat, lon)) = pts.get(m) else {
                continue;
            };
            let (la, lo) = (lat.to_radians(), lon.to_radians());
            x += la.cos() * lo.cos();
            y += la.cos() * lo.sin();
            z += la.sin();
            ids.push(p.id.clone());
            places.push(p.place.as_str());
        }
        groups.push(Group {
            lat: z.atan2(x.hypot(y)).to_degrees(),
            lon: y.atan2(x).to_degrees(),
            ids,
            place: majority(&places).to_string(),
        });
    }
    groups.sort_by(|a, b| {
        b.ids
            .len()
            .cmp(&a.ids.len())
            .then_with(|| a.ids.first().cmp(&b.ids.first()))
    });
    groups
}

/// Each point's neighbours within `km` (haversine on the authalic sphere), ascending: the pairs
/// Q4's all-pairs loop finds, found through a grid. The points' unit vectors scaled to the
/// authalic radius are binned in cubes whose side is the chord of `km` plus 1 m; two points
/// within `km` on the ground are within that chord in space, so in the same or an adjacent cube
/// on every axis. Each candidate pair is then tested by the same `haversine_km` call, the lower
/// index first as Q4's loop did. A cube is keyed by its floored coordinates' bits (`+ 0.0` turns
/// a `-0.0` into `0.0`); the floors are small integers, exact in f64.
fn neighbours(pts: &[(&Point, f64, f64)], km: f64) -> Vec<Vec<usize>> {
    let cube = 2.0 * R_AUTHALIC_KM * (km / (2.0 * R_AUTHALIC_KM)).sin() + 0.001;
    let cell = |lat: f64, lon: f64| -> [f64; 3] {
        let (la, lo) = (lat.to_radians(), lon.to_radians());
        let v = [
            R_AUTHALIC_KM * la.cos() * lo.cos(),
            R_AUTHALIC_KM * la.cos() * lo.sin(),
            R_AUTHALIC_KM * la.sin(),
        ];
        v.map(|c| (c / cube).floor() + 0.0)
    };
    let key = |c: [f64; 3]| c.map(f64::to_bits);
    let cells: Vec<[f64; 3]> = pts.iter().map(|&(_, lat, lon)| cell(lat, lon)).collect();
    let mut grid: HashMap<[u64; 3], Vec<usize>> = HashMap::new();
    for (i, &c) in cells.iter().enumerate() {
        grid.entry(key(c)).or_default().push(i);
    }
    let mut nb: Vec<Vec<usize>> = vec![Vec::new(); pts.len()];
    for (i, (&(_, la, lo), &[cx, cy, cz])) in pts.iter().zip(&cells).enumerate() {
        for dx in [-1.0, 0.0, 1.0] {
            for dy in [-1.0, 0.0, 1.0] {
                for dz in [-1.0, 0.0, 1.0] {
                    let Some(near) = grid.get(&key([cx + dx, cy + dy, cz + dz])) else {
                        continue;
                    };
                    for &j in near {
                        if j <= i {
                            continue;
                        }
                        let Some(&(_, lb, lob)) = pts.get(j) else {
                            continue;
                        };
                        if haversine_km(lo, la, lob, lb) <= km {
                            if let Some(v) = nb.get_mut(i) {
                                v.push(j);
                            }
                            if let Some(v) = nb.get_mut(j) {
                                v.push(i);
                            }
                        }
                    }
                }
            }
        }
    }
    for v in &mut nb {
        v.sort_unstable();
    }
    nb
}

fn id_of<'a>(pts: &[(&'a Point, f64, f64)], i: usize) -> &'a str {
    pts.get(i).map_or("", |&(p, _, _)| p.id.as_str())
}

/// The most frequent non-empty place; ties to the one met first; "" when none is non-empty.
fn majority<'a>(places: &[&'a str]) -> &'a str {
    let mut best = ("", 0usize);
    for (i, &p) in places.iter().enumerate() {
        if p.is_empty() || places.iter().take(i).any(|&q| q == p) {
            continue;
        }
        let c = places.iter().filter(|&&q| q == p).count();
        if c > best.1 {
            best = (p, c);
        }
    }
    best.0
}

/// Where a point lies against its country: the part holding it (`km` 0) or the nearest part and
/// its distance, km on the ground in that part's unit LAEA. `part` is `None` only for a country
/// with no own land at the locate level.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Located {
    pub part: Option<PartRef>,
    pub km: f64,
}

/// A country's own land at the locate level, decoded once (S3), for any number of `locate`s.
pub struct Locator {
    units: Vec<LocUnit>,
}

struct LocUnit {
    laea: Laea,
    parts: Vec<LocPart>,
}

struct LocPart {
    part: PartRef,
    /// The exterior first, then the holes, in the unit's LAEA, km.
    rings: Vec<Vec<[f64; 2]>>,
    /// The rings' bounding box `[x0, y0, x1, y1]`, km (empty: `[∞, ∞, −∞, −∞]`).
    bbox: [f64; 4],
}

impl LocPart {
    fn new(part: PartRef, rings: Vec<Vec<[f64; 2]>>) -> Self {
        LocPart {
            part,
            bbox: bbox_of(&rings),
            rings,
        }
    }
}

/// The bounding box of the rings' vertices.
fn bbox_of(rings: &[Vec<[f64; 2]>]) -> [f64; 4] {
    rings.iter().flatten().fold(
        [
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ],
        |[x0, y0, x1, y1], &[x, y]| [x0.min(x), y0.min(y), x1.max(x), y1.max(y)],
    )
}

/// The bounding-box skip's slack, km (1 mm): a part is skipped only when its box is farther than
/// the best distance so far by more than this, far above `seg_dist`'s rounding (~1e-11 km at
/// 10⁴ km).
const BBOX_SLACK_KM: f64 = 1e-6;

impl Locator {
    /// The point's part, or the nearest part and its distance (`f64::INFINITY` with no land).
    /// Inside a part is the even-odd rule over all its rings, so a point in a hole is outside it
    /// and its distance is the hole's edge. The first part (units, then parts, in order) holding
    /// the point wins, else the first at the least distance.
    ///
    /// Three exact shortcuts since M5a (2026-12-11; S3's form measured every edge of every part,
    /// 53 ms for the US's groups): (1) a part whose bounding box lies farther than the best so far
    /// (by more than `BBOX_SLACK_KM`) can neither hold the point nor be nearer: skipped; (2) inside
    /// a part the distance is never read, so it is not computed; (3) once a part holds the point
    /// (0 km), no later part can replace it (the replacement is strict): the answer is returned.
    /// The tests keep S3's code as the reference and compare.
    pub fn locate(&self, lat: f64, lon: f64) -> Located {
        let mut best = Located {
            part: None,
            km: f64::INFINITY,
        };
        for u in &self.units {
            let Some(p) = u.laea.fwd(lon, lat) else {
                continue;
            };
            let [px, py] = p;
            for lp in &u.parts {
                let [x0, y0, x1, y1] = lp.bbox;
                let dx = (x0 - px).max(0.0).max(px - x1);
                let dy = (y0 - py).max(0.0).max(py - y1);
                if dx.hypot(dy) - BBOX_SLACK_KM >= best.km {
                    continue;
                }
                if lp
                    .rings
                    .iter()
                    .fold(false, |inside, r| inside ^ in_ring(p, r))
                {
                    if 0.0 < best.km {
                        best = Located {
                            part: Some(lp.part),
                            km: 0.0,
                        };
                    }
                    return best;
                }
                let mut d = f64::INFINITY;
                for r in &lp.rings {
                    for (a, b) in ring_edges(r) {
                        d = d.min(seg_dist(p, a, b));
                    }
                }
                if d < best.km {
                    best = Located {
                        part: Some(lp.part),
                        km: d,
                    };
                }
            }
        }
        best
    }
}

impl Store {
    /// The locator for country `c`: every part of its own units but a neighbour-only one, at
    /// `LOCATE_LEVEL` or the highest stored level below it, decoded once. An unknown country,
    /// a unit with no land blob at those levels, or a ring that does not decode adds nothing.
    pub fn locator(&self, c: usize) -> Locator {
        let mut units = Vec::new();
        let Some(ct) = self.countries.get(c) else {
            return Locator { units };
        };
        let mut buf = Vec::new();
        for &u in &ct.units {
            let Some(unit) = self.units.get(usize::from(u)) else {
                continue;
            };
            let Some(b) = (0..=LOCATE_LEVEL)
                .rev()
                .find_map(|k| self.blob(u, k, Layer::Land))
            else {
                continue;
            };
            let mut parts = Vec::new();
            let mut ri = 0usize;
            for (pi, part) in unit.parts.iter().enumerate() {
                let first = ri;
                ri += part.rings.len();
                let Ok(pi) = u16::try_from(pi) else { break };
                if part.role == Role::NeighbourOnly {
                    continue;
                }
                let mut rings = Vec::with_capacity(part.rings.len());
                for j in first..ri {
                    if self.decode(b, j, &mut buf).is_some() && !buf.is_empty() {
                        rings.push(buf.clone());
                    }
                }
                parts.push(LocPart::new(
                    PartRef {
                        unit: u,
                        part: pi,
                        role: part.role,
                    },
                    rings,
                ));
            }
            units.push(LocUnit {
                laea: Laea::new(unit.lat0, unit.lon0),
                parts,
            });
        }
        Locator { units }
    }

    /// Country `c`'s stations on the ground: `Locator::gather` on its locator.
    pub fn gather_dots(&self, c: usize, points: &[Point]) -> Gathered {
        self.locator(c).gather(points)
    }
}

impl Locator {
    /// The stations on the ground: `gather` at `GATHER_KM`, then each group located once at its
    /// centroid (S3, per dot); a group more than `OUTSIDE_KM` from every part is outside (R6),
    /// its stations counted, never drawn. `gather_first` with every group located.
    pub fn gather(&self, points: &[Point]) -> Gathered {
        let (mut out, rest) = self.gather_first(points, usize::MAX);
        self.locate_more(&mut out, rest);
        out
    }

    /// The two-pass locate (M5a commit 4): `gather` at `GATHER_KM`, then only the first `n`
    /// groups of the gather's order located; the rest are returned unlocated, in that order,
    /// for `locate_more`. The shell installs the first pass (`LOCATE_FIRST` groups) and emits,
    /// then, when groups remain, locates the rest on the same thread and installs again: one
    /// install, or two when the gather yields more than `n` groups.
    pub fn gather_first(&self, points: &[Point], n: usize) -> (Gathered, Vec<Group>) {
        let mut out = Gathered {
            total: points.len(),
            ..Gathered::default()
        };
        let mut groups = gather(points, GATHER_KM);
        let rest = if groups.len() > n {
            groups.split_off(n)
        } else {
            Vec::new()
        };
        self.locate_more(&mut out, groups);
        (out, rest)
    }

    /// Locate `groups` (the rest of a `gather_first`) and append them to `g`, in their order:
    /// `g.dots` stays in the gather's order, and the counts follow.
    pub fn locate_more(&self, g: &mut Gathered, groups: Vec<Group>) {
        for gr in groups {
            let at = self.locate(gr.lat, gr.lon);
            match at.part {
                Some(part) if at.km <= OUTSIDE_KM => {
                    g.located += gr.ids.len();
                    g.dots.push(GroundDot {
                        lat: gr.lat,
                        lon: gr.lon,
                        ids: gr.ids,
                        place: gr.place,
                        part,
                    });
                }
                _ => g.outside += gr.ids.len(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pt(id: &str, lat: f64, lon: f64, place: &str) -> Point {
        Point {
            id: id.into(),
            geo: Some((lat, lon)),
            place: place.into(),
        }
    }

    /// Degrees of latitude for `km` on the ground (the authalic sphere's meridian).
    fn dlat(km: f64) -> f64 {
        (km / crate::laea::R_AUTHALIC_KM).to_degrees()
    }

    /// The canonical form of a gathering: each group's ids sorted, the groups sorted, and the
    /// centroids to 1e-9°; equal for two inputs iff they gather into the same dots.
    fn canon(gs: &[Group]) -> Vec<(Vec<String>, i64, i64, String)> {
        let mut v: Vec<_> = gs
            .iter()
            .map(|g| {
                let mut ids = g.ids.clone();
                ids.sort();
                (
                    ids,
                    (g.lat * 1e9).round() as i64,
                    (g.lon * 1e9).round() as i64,
                    g.place.clone(),
                )
            })
            .collect();
        v.sort();
        v
    }

    /// Pins the tie rule (Q4: ties to the lowest id): a chain a–b–c–d, 8 km apart on a meridian
    /// (a–c 16 km), where b and c each have two neighbours. b, the lower id, takes a and c; d is
    /// alone. Three input orders gather into those same two dots; the members come in list
    /// order. Fails with ties broken by list position (the reversed input gathers {b, c, d} and
    /// {a}), or by the highest id.
    #[test]
    fn gather_is_deterministic_under_shuffles() {
        let chain: Vec<Point> = ["a", "b", "c", "d"]
            .iter()
            .enumerate()
            .map(|(i, id)| pt(id, 40.0 + dlat(8.0 * i as f64), -8.0, ""))
            .collect();
        let orders: [[usize; 4]; 3] = [[0, 1, 2, 3], [3, 2, 1, 0], [2, 0, 3, 1]];
        let want = {
            let g = gather(&chain, GATHER_KM);
            assert_eq!(g.len(), 2);
            assert_eq!(g[0].ids, ["a", "b", "c"]);
            assert_eq!(g[1].ids, ["d"]);
            canon(&g)
        };
        for o in orders {
            let input: Vec<Point> = o.iter().map(|&i| chain[i].clone()).collect();
            let g = gather(&input, GATHER_KM);
            assert_eq!(canon(&g), want, "order {o:?}");
            // members in the input's order
            let pos = |id: &str| input.iter().position(|p| p.id == id).unwrap();
            for grp in &g {
                assert!(grp.ids.windows(2).all(|w| pos(&w[0]) < pos(&w[1])), "{o:?}");
            }
        }
    }

    /// `gather_first` locates the first `n` groups of the gather's order and returns the rest,
    /// unlocated, in that same order; `locate_more` then locates them in place, so first + rest
    /// is `gather` (the dots in the gather's order, the counts equal). Pinned on three dots
    /// 50 km apart in PT (one group each, sizes 3, 2, 1) with n = 1 and n = 5 (every group
    /// located, nothing returned). Fails if the split loses or reorders a group, if the rest is
    /// not in the gather's order, or if `locate_more` appends out of order.
    #[test]
    fn gather_first_locates_the_first_n_and_the_rest_follows_in_order() {
        let near = |id: &str, lat: f64, lon: f64| pt(id, lat, lon, "");
        let points = vec![
            near("c", 40.0, -8.0),
            near("a1", 39.0, -8.0),
            near("a2", 39.0 + dlat(1.0), -8.0),
            near("a3", 39.0 + dlat(2.0), -8.0),
            near("b1", 41.0, -8.0),
            near("b2", 41.0 + dlat(1.0), -8.0),
        ];
        // a locator with no land: every group is "outside" (km infinite), but the split's
        // order and counts are what is pinned; `OUTSIDE_KM` is not
        let loc = Locator { units: Vec::new() };
        let whole = loc.gather(&points);
        let (first, rest) = loc.gather_first(&points, 1);
        assert_eq!((first.total, rest.len()), (6, 2));
        assert_eq!(
            rest.iter().map(|g| g.ids.clone()).collect::<Vec<_>>(),
            [vec!["b1".to_string(), "b2".into()], vec!["c".into()]]
        );
        let mut full = first.clone();
        loc.locate_more(&mut full, rest);
        assert_eq!(full, whole);
        let (all, none) = loc.gather_first(&points, 5);
        assert_eq!((all, none.is_empty()), (whole, true));
    }

    /// Pins the place rule: the members' majority non-empty place, ties to the first in list
    /// order, empty only when every member's is. Five stations within 3 km: places "", "Porto",
    /// "Braga", "Braga", "" → "Braga" (fails if the first member's place is taken: ""); a 1–1
    /// tie "Porto", "Braga" → "Porto" (fails with ties to the
    /// last); all empty → "". Stations without `geo` are not gathered.
    #[test]
    fn a_dot_s_place_is_its_members_majority() {
        let near = |id: &str, k: f64, place: &str| pt(id, 41.0 + dlat(k), -8.5, place);
        let g = gather(
            &[
                near("1", 0.0, ""),
                near("2", 0.5, "Porto"),
                near("3", 1.0, "Braga"),
                near("4", 1.5, "Braga"),
                near("5", 2.0, ""),
            ],
            GATHER_KM,
        );
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].place, "Braga");
        let g = gather(
            &[near("1", 0.0, "Porto"), near("2", 1.0, "Braga")],
            GATHER_KM,
        );
        assert_eq!(g[0].place, "Porto");
        let g = gather(&[near("1", 0.0, ""), near("2", 1.0, "")], GATHER_KM);
        assert_eq!(g[0].place, "");
        let none = Point {
            id: "0".into(),
            geo: None,
            place: "Lisboa".into(),
        };
        let g = gather(&[none, near("1", 0.0, "")], GATHER_KM);
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].ids, ["1"]);
        assert_eq!(g[0].place, "");
    }

    /// Pins the unit-vector centroid: five stations 0.5 km apart on a meridian gather into one
    /// dot at the middle one's latitude (to 1e-9°), not at the densest-by-id member's (the
    /// first, at 0 km: all five have four neighbours). Fails with the dot placed at its densest
    /// member, or with a centroid weighted towards either end.
    #[test]
    fn a_dot_is_at_its_members_centroid() {
        let pts: Vec<Point> = (0..5)
            .map(|i| pt(&i.to_string(), 41.0 + dlat(0.5 * f64::from(i)), -8.5, ""))
            .collect();
        let g = gather(&pts, GATHER_KM);
        assert_eq!(g.len(), 1);
        assert!((g[0].lat - (41.0 + dlat(1.0))).abs() < 1e-9, "{}", g[0].lat);
        assert!((g[0].lon + 8.5).abs() < 1e-9, "{}", g[0].lon);
    }

    /// A locator over one unit at (0°, 0°): a 100 km square around the origin with a 20 km
    /// square hole at its centre, as `Store::locator` builds it.
    fn square_locator() -> Locator {
        let sq = |h: f64| vec![[-h, -h], [h, -h], [h, h], [-h, h]];
        let part = PartRef {
            unit: 0,
            part: 0,
            role: Role::Frame,
        };
        Locator {
            units: vec![LocUnit {
                laea: Laea::new(0.0, 0.0),
                parts: vec![LocPart::new(part, vec![sq(50.0), sq(10.0)])],
            }],
        }
    }

    /// (lat, lon) of the unit LAEA's point (x, 0), km.
    fn at_x(x: f64) -> (f64, f64) {
        let (lon, lat) = Laea::new(0.0, 0.0).inv(x, 0.0).unwrap();
        (lat, lon)
    }

    /// Pins R6's threshold and the locate's geometry. A point 24.9 km east of the square is
    /// located (km 24.9), at 25.1 km it is outside (fails with `OUTSIDE_KM` at 24.8 or 25.2); a
    /// point in the hole is outside the part at the
    /// hole's edge, 5 km (fails with the holes ignored: km 0), and a point in the land is 0.
    #[test]
    fn a_point_25_km_outside_every_part_is_outside() {
        let loc = square_locator();
        let km = |x: f64| {
            let (lat, lon) = at_x(x);
            loc.locate(lat, lon).km
        };
        assert!((km(74.9) - 24.9).abs() < 1e-6, "{}", km(74.9));
        assert!((km(75.1) - 25.1).abs() < 1e-6, "{}", km(75.1));
        assert!(km(74.9) <= OUTSIDE_KM && km(75.1) > OUTSIDE_KM);
        assert!((km(5.0) - 5.0).abs() < 1e-6, "in the hole: {}", km(5.0));
        assert_eq!(km(30.0), 0.0);
        assert_eq!(loc.locate(at_x(30.0).0, at_x(30.0).1).part.unwrap().part, 0);
        let empty = Locator { units: Vec::new() };
        assert_eq!(empty.locate(0.0, 0.0).part, None);
        assert_eq!(empty.locate(0.0, 0.0).km, f64::INFINITY);
    }

    /// Pins S3's per-dot R6: a dot is judged at its centroid and its stations go with it. Two
    /// stations 9 km apart east of the square, at 70 and 79 km from its centre (20 and 29 km
    /// out), gather into one dot at ~24.5 km: located, both stations counted located, none
    /// outside. At 71 and 80 (centroid ~25.5 km) both are outside, though the first alone is
    /// 21 km out. Fails with R6 judged per station (1 outside in each case), or with a dot's
    /// count taken as 1 station. A station without `geo` counts in `total` only.
    #[test]
    fn r6_is_judged_per_dot() {
        let loc = square_locator();
        let east = |id: &str, x: f64| {
            let (lat, lon) = at_x(x);
            pt(id, lat, lon, "")
        };
        let none = Point {
            id: "n".into(),
            geo: None,
            place: String::new(),
        };
        let g = loc.gather(&[east("a", 70.0), east("b", 79.0), none.clone()]);
        assert_eq!((g.dots.len(), g.located, g.outside, g.total), (1, 2, 0, 3));
        assert_eq!(g.dots[0].ids, ["a", "b"]);
        let g = loc.gather(&[east("a", 71.0), east("b", 80.0), none]);
        assert_eq!((g.dots.len(), g.located, g.outside, g.total), (0, 0, 2, 3));
    }

    /// `rules::seg_dist`, which `locate` reads per edge: a degenerate segment (a ring's repeated
    /// vertex) is its point, a point beside the segment its perpendicular distance, a point past
    /// an end the distance to that end. Fails with the projection not held to the segment (the
    /// third case reads 0). A zero-length segment without the guard still reads 5 (`f64::max`
    /// drops the NaN), so the guard is not what this pins.
    #[test]
    fn the_distance_to_a_degenerate_segment_is_to_its_point() {
        assert_eq!(seg_dist([3.0, 4.0], [0.0, 0.0], [0.0, 0.0]), 5.0);
        assert_eq!(seg_dist([0.0, 2.0], [-1.0, 0.0], [1.0, 0.0]), 2.0);
        assert_eq!(seg_dist([5.0, 0.0], [-1.0, 0.0], [1.0, 0.0]), 4.0);
    }

    // ---- M5a (2026-12-11): the reference. Q4's gather and S3's locate exactly as they were
    // before the grid, the kept counts and the locate's shortcuts (`git show de0fead:
    // src-tauri/crates/ondar-map/src/gather.rs`); the shipped code must answer what they answer,
    // bit for bit. ----

    /// Q4's gather before M5a: every pair, then a full scan of the live points per round.
    fn gather_q4(points: &[Point], km: f64) -> Vec<Group> {
        let pts: Vec<(&Point, f64, f64)> = points
            .iter()
            .filter_map(|p| p.geo.map(|(lat, lon)| (p, lat, lon)))
            .collect();
        let n = pts.len();
        let mut nb: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (i, &(_, la, lo)) in pts.iter().enumerate() {
            for (j, &(_, lb, lob)) in pts.iter().enumerate().skip(i + 1) {
                if haversine_km(lo, la, lob, lb) <= km {
                    if let Some(v) = nb.get_mut(i) {
                        v.push(j);
                    }
                    if let Some(v) = nb.get_mut(j) {
                        v.push(i);
                    }
                }
            }
        }
        // the tie rule: candidates in id order, the first with the most neighbours wins
        let mut by_id: Vec<usize> = (0..n).collect();
        by_id.sort_by(|&a, &b| id_of(&pts, a).cmp(id_of(&pts, b)).then(a.cmp(&b)));
        let mut alive = vec![true; n];
        let is_alive = |alive: &[bool], i: usize| alive.get(i).copied().unwrap_or(false);
        let mut groups = Vec::new();
        loop {
            let mut best: Option<(usize, usize)> = None;
            for &i in &by_id {
                if !is_alive(&alive, i) {
                    continue;
                }
                let c = nb
                    .get(i)
                    .map_or(0, |v| v.iter().filter(|&&j| is_alive(&alive, j)).count());
                if best.is_none_or(|(bc, _)| c > bc) {
                    best = Some((c, i));
                }
            }
            let Some((_, i)) = best else { break };
            let mut mem: Vec<usize> = std::iter::once(i)
                .chain(
                    nb.get(i)
                        .into_iter()
                        .flatten()
                        .copied()
                        .filter(|&j| is_alive(&alive, j)),
                )
                .collect();
            mem.sort_unstable();
            let (mut x, mut y, mut z) = (0.0, 0.0, 0.0);
            let mut ids = Vec::with_capacity(mem.len());
            let mut places: Vec<&str> = Vec::with_capacity(mem.len());
            for &m in &mem {
                if let Some(a) = alive.get_mut(m) {
                    *a = false;
                }
                let Some(&(p, lat, lon)) = pts.get(m) else {
                    continue;
                };
                let (la, lo) = (lat.to_radians(), lon.to_radians());
                x += la.cos() * lo.cos();
                y += la.cos() * lo.sin();
                z += la.sin();
                ids.push(p.id.clone());
                places.push(p.place.as_str());
            }
            groups.push(Group {
                lat: z.atan2(x.hypot(y)).to_degrees(),
                lon: y.atan2(x).to_degrees(),
                ids,
                place: majority(&places).to_string(),
            });
        }
        groups.sort_by(|a, b| {
            b.ids
                .len()
                .cmp(&a.ids.len())
                .then_with(|| a.ids.first().cmp(&b.ids.first()))
        });
        groups
    }

    /// S3's locate before M5a: every part, every edge, the distance even inside.
    fn locate_s3(l: &Locator, lat: f64, lon: f64) -> Located {
        let mut best = Located {
            part: None,
            km: f64::INFINITY,
        };
        for u in &l.units {
            let Some(p) = u.laea.fwd(lon, lat) else {
                continue;
            };
            for lp in &u.parts {
                let mut inside = false;
                let mut d = f64::INFINITY;
                for r in &lp.rings {
                    inside ^= in_ring(p, r);
                    for (a, b) in ring_edges(r) {
                        d = d.min(seg_dist(p, a, b));
                    }
                }
                let km = if inside { 0.0 } else { d };
                if km < best.km {
                    best = Located {
                        part: Some(lp.part),
                        km,
                    };
                }
            }
        }
        best
    }

    fn store() -> &'static Store {
        static S: std::sync::OnceLock<Store> = std::sync::OnceLock::new();
        S.get_or_init(|| {
            let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../resources/map/world.ondarmap");
            Store::load(&std::fs::read(p).unwrap()).unwrap()
        })
    }

    fn country(code: &str) -> usize {
        match store().lookup(code) {
            crate::frame::Lookup::Country(i) => i,
            crate::frame::Lookup::NoMap => panic!("{code}"),
        }
    }

    /// A committed geo slice as the shell builds its points (`tests/dots.rs`'s reading).
    fn slice(cc: &str) -> Vec<Point> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../ondar-stations/fixtures/stations-{cc}-geo.json"));
        let rows: Vec<serde_json::Value> =
            serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap();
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

    /// A seeded generator (xorshift64*), so the synthetic sets are the same on every run.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        /// Uniform in [a, b).
        fn f(&mut self, a: f64, b: f64) -> f64 {
            a + (b - a) * ((self.next() >> 11) as f64 / (1u64 << 53) as f64)
        }
        fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
            xs[(self.next() % xs.len() as u64) as usize]
        }
    }

    /// The synthetic sets the slices do not reach: dense piles (identical coordinates, a third
    /// of the points on 30 spots), the antimeridian, both poles (the grid's z axis), chains
    /// spaced exactly 10 km and a hair over (the radius's edge), and duplicate ids (the tie
    /// rule's second key).
    fn synthetic() -> Vec<(&'static str, Vec<Point>)> {
        let mut r = Rng(0x0dd0_2026_1211_0001);
        let places = ["", "", "Ohio", "Texas", "Bayern", "Lisboa"];
        let id = |r: &mut Rng| format!("{:016x}", r.next());
        let mut piles = Vec::new();
        let spots: Vec<(f64, f64)> = (0..30)
            .map(|_| (r.f(37.0, 41.0), r.f(-100.0, -96.0)))
            .collect();
        for _ in 0..4000 {
            let (lat, lon) = if r.next().is_multiple_of(3) {
                spots[(r.next() % 30) as usize]
            } else {
                (r.f(37.0, 41.0), r.f(-100.0, -96.0))
            };
            let p = r.pick(&places);
            piles.push(pt(&id(&mut r), lat, lon, p));
        }
        let mut anti = Vec::new();
        for _ in 0..1500 {
            let lon = if r.next().is_multiple_of(2) {
                r.f(179.7, 180.0)
            } else {
                r.f(-180.0, -179.7)
            };
            let p = r.pick(&places);
            anti.push(pt(&id(&mut r), r.f(64.0, 66.0), lon, p));
        }
        anti.push(pt("anti-180", 65.0, 180.0, ""));
        anti.push(pt("anti-m180", 65.0, -180.0, ""));
        let mut poles = Vec::new();
        for _ in 0..1500 {
            let lat = if r.next().is_multiple_of(2) {
                r.f(89.5, 90.0)
            } else {
                r.f(-90.0, -89.5)
            };
            let p = r.pick(&places);
            poles.push(pt(&id(&mut r), lat, r.f(-180.0, 180.0), p));
        }
        poles.push(pt("north", 90.0, 0.0, ""));
        poles.push(pt("south", -90.0, 45.0, ""));
        let mut edges = Vec::new();
        for (k, step) in [
            dlat(10.0),
            dlat(10.0) * (1.0 + 1e-12),
            dlat(9.999),
            dlat(10.001),
        ]
        .into_iter()
        .enumerate()
        {
            for i in 0..40 {
                let lat = 10.0 + f64::from(i) * step;
                edges.push(pt(&format!("e{k}-{i:02}"), lat, 20.0 + k as f64, ""));
            }
        }
        let mut dup = Vec::new();
        for i in 0..300 {
            let p = r.pick(&places);
            dup.push(pt(
                &format!("dup{}", i % 7),
                r.f(50.0, 50.3),
                r.f(8.0, 8.4),
                p,
            ));
        }
        vec![
            ("piles", piles),
            ("antimeridian", anti),
            ("poles", poles),
            ("edges", edges),
            ("duplicate ids", dup),
        ]
    }

    /// The gather equals Q4's, bit for bit (members, order, centroids, places), on the four
    /// committed slices and on the synthetic sets. Fails if the grid misses a pair (a cube
    /// smaller than the chord of 10 km, or one axis searched only in its own cell), if the kept
    /// counts break ties to the highest id or are not decremented when a neighbour joins a group.
    #[test]
    fn the_gather_equals_q4s() {
        let mut sets: Vec<(&str, Vec<Point>)> = ["PT", "US", "BR", "RU"]
            .into_iter()
            .map(|cc| (cc, slice(cc)))
            .collect();
        sets.extend(synthetic());
        for (name, pts) in &sets {
            let q4 = gather_q4(pts, GATHER_KM);
            assert!(q4.len() > 1, "{name}: a set that gathers");
            assert_eq!(gather(pts, GATHER_KM), q4, "{name}");
        }
    }

    /// The locate equals S3's (the part and the km, bit for bit) for eight countries (insets,
    /// islands, the antimeridian, holes) at: a 7.5° lattice over the globe, every point of the
    /// four slices and each nudged 0.3° four ways, and every 25th vertex of every part's rings
    /// (on the edge: `in_ring`'s boundary and a distance of 0). Fails if the bounding-box skip
    /// drops its distance test (an outside point's nearest part is skipped), or if a part is
    /// taken as holding the point on its box alone.
    #[test]
    fn the_locate_equals_s3s() {
        let mut probes: Vec<(f64, f64)> = Vec::new();
        for i in 0..24 {
            for j in 0..48 {
                probes.push((-86.25 + 7.5 * f64::from(i), -180.0 + 7.5 * f64::from(j)));
            }
        }
        for cc in ["PT", "US", "BR", "RU"] {
            for p in slice(cc) {
                if let Some((lat, lon)) = p.geo {
                    probes.push((lat, lon));
                    for (a, b) in [(0.3, 0.0), (-0.3, 0.0), (0.0, 0.3), (0.0, -0.3)] {
                        probes.push((lat + a, lon + b));
                    }
                }
            }
        }
        let mut checked = 0usize;
        for cc in ["US", "PT", "RU", "ID", "FJ", "NO", "CA", "FR"] {
            let l = store().locator(country(cc));
            let mut mine = probes.clone();
            for u in &l.units {
                for lp in &u.parts {
                    for r in &lp.rings {
                        for v in r.iter().step_by(25) {
                            if let Some((lon, lat)) = u.laea.inv(v[0], v[1]) {
                                mine.push((lat, lon));
                            }
                        }
                    }
                }
            }
            for &(lat, lon) in &mine {
                assert_eq!(
                    l.locate(lat, lon),
                    locate_s3(&l, lat, lon),
                    "{cc} at {lat}, {lon}"
                );
                checked += 1;
            }
        }
        assert!(checked > 20_000, "{checked}");
    }
}
