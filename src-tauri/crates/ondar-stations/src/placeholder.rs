//! Placeholder points (M5a, Martín 2026-12-11): a point shared by several broadcasters is not a
//! position, and its stations get no dot.
//!
//! radio-browser's 2026-12-01 import put its rows on country, state and city centres: DE 966
//! stations on one point, the US 420 on New York's. A real pile is one broadcaster's channels at
//! its own place (`radionetz.de` 158, `SomaFM` 97, Deutschlandfunk 22, VRT 18). Size cannot tell them
//! apart (real 8 to 158, the import's 2 to 966); one broadcaster per point does
//! (`_handover/last-report-2026-12-11.md` §3, every country's list of 2026-12-11).
//!
//! **The rule:** a point (an identical `geo`, f64 for f64) holding [`PILE_MIN`] or more stations
//! is a placeholder when its largest broadcaster holds fewer than 9 in 10 of them. Two stations
//! are one broadcaster when their homepages' registrable domains match (the stream url's standing
//! in for an empty or unparseable homepage), or when their stream urls' registrable domains match,
//! transitively over the point. The registrable domain is the Public Suffix List's eTLD+1 (`psl`,
//! the list compiled in, ICANN and private sections); an IP address is its own broadcaster.
//!
//! Measured over Step 0's 20 countries (old = a uuid in the 2026-11-30 lists): 1.46 % of the old
//! located stations lose their dot (72 of 4 930: the city-centre piles of several broadcasters,
//! New Orleans 8, Honolulu 5, Leipzig/Halle 5, Amsterdam 4 …, and old rows on the import's own
//! points), 0.41 % of the new stations on piles keep one (31 of 7 470).
//!
//! The rule is the map's alone: the stored list, the station list and the search keep every
//! station with its `geo`; the shell's `map::points_of` reads [`map_geo`] instead of `geo`.

use crate::model::Station;
use reqwest::Url;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;

/// A pile starts at this many stations on one point; two are kept whatever their domains.
pub const PILE_MIN: usize = 3;
/// A pile is kept when its largest broadcaster holds at least `SHARE_NUM / SHARE_DEN` of it.
const SHARE_NUM: usize = 9;
const SHARE_DEN: usize = 10;

/// Each station's coordinates as the map takes them, in list order: its `geo`, or `None` when it
/// sits on a placeholder point (the module doc's rule). One entry per station.
pub fn map_geo(list: &[Station]) -> Vec<Option<(f64, f64)>> {
    let key = |s: &Station| s.geo.map(|(lat, lon)| (lat.to_bits(), lon.to_bits()));
    let mut points: HashMap<(u64, u64), Vec<&Station>> = HashMap::new();
    for s in list {
        if let Some(k) = key(s) {
            points.entry(k).or_default().push(s);
        }
    }
    let cut: HashSet<(u64, u64)> = points
        .into_iter()
        .filter(|(_, pile)| {
            pile.len() >= PILE_MIN && largest_broadcaster(pile) * SHARE_DEN < SHARE_NUM * pile.len()
        })
        .map(|(k, _)| k)
        .collect();
    list.iter()
        .map(|s| match key(s) {
            Some(k) if cut.contains(&k) => None,
            _ => s.geo,
        })
        .collect()
}

/// The size of the pile's largest broadcaster: stations joined when their homepage keys or their
/// stream keys match (union-find over the pile).
fn largest_broadcaster(pile: &[&Station]) -> usize {
    let mut parent: Vec<usize> = (0..pile.len()).collect();
    let mut first: HashMap<(bool, String), usize> = HashMap::new();
    for (i, s) in pile.iter().enumerate() {
        let stream = domain_of(&s.url);
        let home = domain_of(&s.homepage).or_else(|| stream.clone());
        for key in [home.map(|d| (true, d)), stream.map(|d| (false, d))]
            .into_iter()
            .flatten()
        {
            match first.entry(key) {
                Entry::Occupied(e) => {
                    let (a, b) = (root(&parent, i), root(&parent, *e.get()));
                    if let Some(slot) = parent.get_mut(a) {
                        *slot = b;
                    }
                }
                Entry::Vacant(e) => {
                    e.insert(i);
                }
            }
        }
    }
    let mut sizes: HashMap<usize, usize> = HashMap::new();
    for i in 0..pile.len() {
        *sizes.entry(root(&parent, i)).or_default() += 1;
    }
    sizes.into_values().max().unwrap_or(0)
}

/// The union-find's root of `i` (no path compression: a pile is at most a few thousand).
fn root(parent: &[usize], mut i: usize) -> usize {
    while let Some(&p) = parent.get(i) {
        if p == i {
            break;
        }
        i = p;
    }
    i
}

/// A url's broadcaster key: its host's registrable domain (eTLD+1), lower-cased; an IP address or
/// a host that is itself a public suffix (or a single label) stands for itself; `None` when the
/// string is no absolute url with a host (an empty homepage, `www.example.com` without a scheme).
pub(crate) fn domain_of(url: &str) -> Option<String> {
    let u = Url::parse(url.trim()).ok()?;
    let host = u.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    if host.starts_with('[') || host.parse::<Ipv4Addr>().is_ok() {
        return Some(host);
    }
    Some(psl::domain_str(&host).map_or_else(|| host.clone(), str::to_string))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Codec;

    fn st(uuid: &str, geo: (f64, f64), homepage: &str, url: &str) -> Station {
        Station {
            uuid: uuid.into(),
            name: format!("Station {uuid}"),
            url: url.into(),
            homepage: homepage.into(),
            favicon: String::new(),
            country_code: "US".into(),
            codec: Codec::Mp3,
            codec_raw: "MP3".into(),
            bitrate_kbps: Some(128),
            hls: false,
            video: false,
            votes: 0,
            click_count: 0,
            click_trend: 0,
            geo: Some(geo),
            state: String::new(),
            streams: Vec::new(),
            last_check_ok: true,
        }
    }

    const P: (f64, f64) = (38.9072, -77.0369);
    const Q: (f64, f64) = (40.7128, -74.006);

    fn kept(list: &[Station]) -> Vec<bool> {
        map_geo(list).iter().map(Option::is_some).collect()
    }

    /// `SomaFM`'s shape: 100 stations on one point, no homepage, streams on six subdomains of one
    /// registrable domain: one broadcaster, kept. Fails if every pile of `PILE_MIN` is cut
    /// regardless of its broadcasters, or if hosts are compared instead of registrable domains
    /// (six hosts, the largest 17 of 100).
    #[test]
    fn a_one_broadcaster_pile_of_100_is_kept() {
        let list: Vec<Station> = (0..100)
            .map(|i| {
                let url = format!("https://ice{}.somafm.com/ch{i}", i % 6);
                st(&format!("s{i}"), P, "", &url)
            })
            .collect();
        assert_eq!(map_geo(&list), vec![Some(P); 100]);
    }

    /// Three broadcasters on one point lose their geo for the map; a station alone elsewhere
    /// keeps its own. Fails with the rule absent (every geo kept) or its share test inverted.
    #[test]
    fn three_broadcasters_on_one_point_are_cut() {
        let list = [
            st(
                "a",
                P,
                "https://a-radio.com",
                "https://stream.a-radio.com/live",
            ),
            st("b", P, "https://b.org", "http://icecast.b.org:8000/b"),
            st("c", P, "", "https://c.net/c.mp3"),
            st(
                "d",
                Q,
                "https://a-radio.com",
                "https://stream.a-radio.com/2",
            ),
        ];
        assert_eq!(map_geo(&list), vec![None, None, None, Some(Q)]);
    }

    /// Two stations on one point are kept whatever their domains: a pile starts at three.
    /// Fails with `PILE_MIN` at 2.
    #[test]
    fn a_pile_of_two_is_kept_whatever_its_domains() {
        let list = [
            st("a", P, "https://a.com", "https://a.com/s"),
            st("b", P, "https://b.com", "https://b.com/s"),
        ];
        assert_eq!(PILE_MIN, 3);
        assert_eq!(kept(&list), [true, true]);
    }

    /// Key (iii), either domain joins. Deutschlandfunk's shape: ten stations whose homepages are
    /// three domains (`deutschlandfunk.de`, `-kultur.de`, `-nova.de`) and whose streams share
    /// `dlf.de`: one broadcaster, kept. VRT's converse: ten homepages on `stubru.be`, the streams
    /// on ten unrelated hosts: one broadcaster, kept. Fails if only the homepage is compared (the
    /// first point's largest is 4 of 10, cut) or only the stream (the second's is 1 of 10).
    #[test]
    fn homepages_differ_but_stream_domains_match_is_one_broadcaster() {
        let homes = [
            "https://www.deutschlandfunk.de",
            "https://www.deutschlandfunkkultur.de",
            "https://www.deutschlandfunknova.de",
        ];
        let mut list: Vec<Station> = (0..10)
            .map(|i| {
                let url = format!("https://st0{}.sslstream.dlf.de/dlf/{i}", i % 3 + 1);
                st(&format!("d{i}"), P, homes[i % 3], &url)
            })
            .collect();
        list.extend((0..10).map(|i| {
            let url = format!("https://cdn{i}.host{i}.example/stubru");
            st(&format!("v{i}"), Q, "https://stubru.be/", &url)
        }));
        assert_eq!(kept(&list), vec![true; 20]);
    }

    /// The share's edge: a pile of 10 whose largest broadcaster holds 9 is kept (9 in 10 is not
    /// fewer than 9 in 10); one whose largest holds 8 is cut. Fails with `<=` for `<`, or a share
    /// of 8 in 10.
    #[test]
    fn nine_in_ten_is_kept_and_eight_in_ten_is_cut() {
        let pile = |at: (f64, f64), tag: &str, one: usize| -> Vec<Station> {
            (0..10)
                .map(|i| {
                    let url = if i < one {
                        format!("https://s{i}.big.example/{tag}")
                    } else {
                        format!("https://other{i}-{tag}.example/s")
                    };
                    st(&format!("{tag}{i}"), at, "", &url)
                })
                .collect()
        };
        let mut list = pile(P, "nine", 9);
        list.extend(pile(Q, "eight", 8));
        let k = kept(&list);
        assert_eq!(&k[..10], &[true; 10], "9 of 10 kept");
        assert_eq!(&k[10..], &[false; 10], "8 of 10 cut");
    }

    /// A point is the identical coordinate: three broadcasters, two on `P` and one on `P` with its
    /// longitude's last decimal changed, are two points, neither a pile, all kept. Fails if
    /// coordinates are bucketed (rounded to 3 or 4 decimals they would be one pile of 3, cut).
    #[test]
    fn a_coordinate_differing_in_the_last_decimal_is_not_the_same_point() {
        let near = (P.0, -77.0368);
        let list = [
            st("a", P, "https://a.com", "https://a.com/s"),
            st("b", P, "https://b.com", "https://b.com/s"),
            st("c", near, "https://c.com", "https://c.com/s"),
        ];
        assert_eq!(kept(&list), [true, true, true]);
    }

    /// An IP address is its own broadcaster: three streams on 192.0.2.1, 10.0.2.1 and
    /// 172.16.2.1 with no homepage are three broadcasters, cut. Fails if an IP goes through the
    /// suffix list (each reads as the "domain" `2.1`: one broadcaster, kept).
    #[test]
    fn ip_stream_hosts_are_each_their_own_broadcaster() {
        let list = [
            st("a", P, "", "http://192.0.2.1:8000/live"),
            st("b", P, "", "http://10.0.2.1/live"),
            st("c", P, "", "http://172.16.2.1:8080/"),
        ];
        assert_eq!(kept(&list), [false, false, false]);
    }

    /// A station without `geo` stays without, and `map_geo` answers one entry per station in
    /// list order. Fails if stations without `geo` are skipped (the lengths differ).
    #[test]
    fn map_geo_answers_every_station_in_order() {
        let mut none = st("n", P, "", "https://n.com/");
        none.geo = None;
        let list = [none, st("a", Q, "", "https://a.com/")];
        assert_eq!(map_geo(&list), vec![None, Some(Q)]);
    }
}
