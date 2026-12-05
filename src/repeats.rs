//! Sequences that recur in every episode - the opening titles, the end credits - found by
//! comparing small fingerprints of the video, and the episode breaks they imply.
//!
//! Black gaps say where *a* break could be; recurring sequences say where episodes are.
//! The opening titles of episode 3 look like those of episode 2, so a stretch of video
//! that matches another stretch at least `MIN_APART` away is a landmark. The break before
//! each opening (after the previous episode's credits) is then placed on the black gap
//! between them.
//!
//! Every frame is fingerprinted during the black-gap pass: a 17x16 greyscale thumbnail
//! reduced to a 256-bit difference hash, robust to compression and brightness and cheap
//! to compare. Every frame, not a sample: title sequences move fast (Doctor Who's vortex
//! changes completely from one frame to the next), so only the very same frame matches.
//! Near-uniform frames (black, fades, plain cards) carry no information and never match.
//! Candidates are found through an index on 16-bit slices of the hash, so comparing
//! every frame with every other stays fast.

use std::collections::HashMap;

use crate::media::Black;
use crate::split::Part;

/// Thumbnail size the fingerprints are made from.
pub const THUMB_W: usize = 17;
pub const THUMB_H: usize = 16;

/// Two fingerprints at most this many bits apart (of 256) show the same picture.
const MATCH_BITS: u32 = 32;
/// Thumbnails with less contrast than this (standard deviation of grey levels) are flat.
const FLAT: f64 = 6.0;
/// A recurring sequence is at least this long...
const MIN_RUN: f64 = 8.0;
/// ...and recurs at least this far away (so not the same scene continuing).
const MIN_APART: f64 = 8.0 * 60.0;
/// Seconds of unmatched frames a run survives (a flash, a caption).
const MAX_GAP: f64 = 0.6;
/// Index slices shared by more frames than this are too common to mean anything.
const CROWDED: usize = 3000;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Print {
    bits: [u64; 4],
    flat: bool,
}

/// Fingerprints from raw 8-bit greyscale thumbnails of `THUMB_W` x `THUMB_H`, back to back.
pub fn fingerprints(gray: &[u8]) -> Vec<Print> {
    gray.as_chunks::<{ THUMB_W * THUMB_H }>().0.iter().map(|c| print(c)).collect()
}

/// The fingerprint of one `THUMB_W` x `THUMB_H` greyscale thumbnail.
pub fn print(px: &[u8]) -> Print {
    let mut bits = [0u64; 4];
    let mut n = 0;
    for row in px.as_chunks::<THUMB_W>().0 {
        for x in 0..THUMB_W - 1 {
            if row[x] > row[x + 1] {
                bits[n / 64] |= 1 << (n % 64);
            }
            n += 1;
        }
    }
    let mean = px.iter().map(|&p| p as f64).sum::<f64>() / px.len() as f64;
    let var = px.iter().map(|&p| (p as f64 - mean).powi(2)).sum::<f64>() / px.len() as f64;
    Print { bits, flat: var.sqrt() < FLAT }
}

fn distance(a: &Print, b: &Print) -> u32 {
    a.bits.iter().zip(&b.bits).map(|(x, y)| (x ^ y).count_ones()).sum()
}

fn slice(p: &Print, band: usize) -> u16 {
    (p.bits[band / 4] >> ((band % 4) * 16)) as u16
}

/// Two stretches of video (seconds) showing the same pictures.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Run {
    pub a: (f64, f64),
    pub b: (f64, f64),
}

#[derive(Clone, Copy)]
struct Open {
    start: (usize, usize),
    last: (usize, usize),
    hits: usize,
}

/// Every pair of stretches at least `MIN_RUN` long and `MIN_APART` apart that match frame
/// for frame. `rate` is fingerprints per second. A run follows one diagonal (the second
/// stretch a fixed time after the first), allowing a frame of jitter and short gaps, and
/// ends at a flat frame - the black between one sequence and the next.
pub fn find_runs(prints: &[Print], rate: f64) -> Vec<Run> {
    let apart = (MIN_APART * rate) as usize;
    let min_len = (MIN_RUN * rate) as usize;
    let max_gap = ((MAX_GAP * rate) as usize).max(1);
    // Per band, (slice, frame) sorted: frames sharing a slice are candidates.
    let index: Vec<Vec<(u16, u32)>> = (0..16)
        .map(|band| {
            let mut v: Vec<(u16, u32)> =
                prints.iter().enumerate().filter(|(_, p)| !p.flat).map(|(i, p)| (slice(p, band), i as u32)).collect();
            v.sort_unstable();
            v
        })
        .collect();

    let mut open: HashMap<i64, Open> = HashMap::new();
    let mut runs = Vec::new();
    let finish = |o: &Open, runs: &mut Vec<Run>| {
        let len = o.last.0 - o.start.0 + 1;
        if len >= min_len && o.hits * 10 >= len * 6 {
            let s = |i: usize| i as f64 / rate;
            runs.push(Run { a: (s(o.start.0), s(o.last.0 + 1)), b: (s(o.start.1), s(o.last.1 + 1)) });
        }
    };
    let mut candidates: Vec<u32> = Vec::new();
    for i in 0..prints.len() {
        if prints[i].flat {
            for o in open.values() {
                finish(o, &mut runs);
            }
            open.clear();
            continue;
        }
        if i % 64 == 0 {
            let stale: Vec<i64> = open.iter().filter(|(_, o)| o.last.0 + max_gap < i).map(|(d, _)| *d).collect();
            for d in stale {
                if let Some(o) = open.remove(&d) {
                    finish(&o, &mut runs);
                }
            }
        }
        candidates.clear();
        for (band, list) in index.iter().enumerate() {
            let key = slice(&prints[i], band);
            let lo = list.partition_point(|e| e.0 < key);
            let hi = list.partition_point(|e| e.0 <= key);
            if hi - lo > CROWDED {
                continue;
            }
            let from = lo + list[lo..hi].partition_point(|e| (e.1 as usize) < i + apart);
            candidates.extend(list[from..hi].iter().map(|e| e.1));
        }
        candidates.sort_unstable();
        candidates.dedup();
        for &j in &candidates {
            let j = j as usize;
            if distance(&prints[i], &prints[j]) > MATCH_BITS {
                continue;
            }
            let d = j as i64 - i as i64;
            let key = [d, d - 1, d + 1, d - 2, d + 2]
                .into_iter()
                .find(|k| open.get(k).is_some_and(|o| o.last.0 < i && o.last.0 + max_gap >= i));
            match key {
                Some(k) => {
                    let o = open.get_mut(&k).expect("found above");
                    o.last = (i, j);
                    o.hits += 1;
                }
                None => {
                    if let Some(old) = open.insert(d, Open { start: (i, j), last: (i, j), hits: 1 }) {
                        finish(&old, &mut runs);
                    }
                }
            }
        }
    }
    for o in open.values() {
        finish(o, &mut runs);
    }
    runs
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Kind {
    /// Near the start of each episode: the opening titles.
    Opening,
    /// At the end of each episode: the closing credits.
    Credits,
    /// Recurs, but not in a place that marks an episode's start or end (a bumper, a recap).
    Other,
}

/// One appearance of a recurring sequence. Appearances of the same sequence share `group`.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Recurring {
    pub start: f64,
    pub end: f64,
    pub kind: Kind,
    pub group: usize,
}

/// Group matching stretches into recurring sequences, each appearance once, and say which
/// are opening titles and which end credits. `total` is the title's length in seconds.
pub fn recurring(runs: &[Run], total: f64) -> Vec<Recurring> {
    // Stretches that overlap are one appearance.
    let mut spans: Vec<(f64, f64)> = runs.iter().flat_map(|r| [r.a, r.b]).collect();
    spans.sort_by(|x, y| x.0.total_cmp(&y.0));
    let mut regions: Vec<(f64, f64)> = Vec::new();
    for (s, e) in spans {
        match regions.last_mut() {
            Some(last) if s < last.1 => last.1 = last.1.max(e),
            _ => regions.push((s, e)),
        }
    }
    let region_of = |t: f64| regions.iter().position(|r| r.0 <= t && t < r.1).unwrap_or(0);

    // Appearances linked by a run are the same sequence.
    let mut parent: Vec<usize> = (0..regions.len()).collect();
    fn root(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }
    for r in runs {
        let (a, b) = (root(&mut parent, region_of(r.a.0)), root(&mut parent, region_of(r.b.0)));
        parent[a] = b;
    }
    let mut groups: HashMap<usize, Vec<(f64, f64)>> = HashMap::new();
    for (i, &r) in regions.iter().enumerate() {
        groups.entry(root(&mut parent, i)).or_default().push(r);
    }
    let mut groups: Vec<Vec<(f64, f64)>> = groups.into_values().filter(|g| g.len() >= 2).collect();
    for g in &mut groups {
        g.sort_by(|x, y| x.0.total_cmp(&y.0));
    }
    groups.sort_by(|x, y| x[0].0.total_cmp(&y[0].0));

    // The spacing between appearances is about an episode's length. The first episode
    // starts the title, so a sequence that first appears early in it is the opening.
    let spacing = |g: &[(f64, f64)]| {
        let mut d: Vec<f64> = g.windows(2).map(|w| w[1].0 - w[0].0).collect();
        d.sort_by(f64::total_cmp);
        d[d.len() / 2]
    };
    // Titles and credits appear in every episode; a clip shown once more in an extra
    // appears twice. With three or more episodes, two appearances aren't enough.
    let most = groups.iter().map(Vec::len).max().unwrap_or(0);
    let every_episode = |g: &[(f64, f64)]| g.len() >= 3 || most == 2;
    let mut kinds: Vec<Kind> = groups
        .iter()
        .map(|g| if every_episode(g) && g[0].0 < 0.3 * spacing(g) { Kind::Opening } else { Kind::Other })
        .collect();
    // Credits come shortly before each opening after the first, or end the title.
    let openings: Vec<f64> = groups
        .iter()
        .zip(&kinds)
        .filter(|(_, k)| **k == Kind::Opening)
        .flat_map(|(g, _)| g.iter().skip(1).map(|r| r.0))
        .collect();
    for (g, kind) in groups.iter().zip(kinds.iter_mut()) {
        if *kind != Kind::Other || !every_episode(g) {
            continue;
        }
        let gap = 0.3 * spacing(g);
        let before_opening = |r: &(f64, f64)| openings.iter().any(|&o| o >= r.1 - 5.0 && o - r.1 <= gap);
        let ends_title = |r: &(f64, f64)| total - r.1 <= gap.min(120.0);
        let credits = g.iter().filter(|r| before_opening(r) || ends_title(r)).count();
        if credits * 2 > g.len() {
            *kind = Kind::Credits;
        }
    }
    groups
        .iter()
        .zip(kinds)
        .enumerate()
        .flat_map(|(n, (g, kind))| g.iter().map(move |&(start, end)| Recurring { start, end, kind, group: n }))
        .collect()
}

/// An episode break and what placed it.
#[derive(Debug, Clone, PartialEq)]
pub struct Break {
    pub at: f64,
    pub why: &'static str,
}

/// The longest black gap ending in `[lo, hi]`; the cut goes where it ends.
fn black_in(blacks: &[Black], lo: f64, hi: f64) -> Option<f64> {
    blacks
        .iter()
        .filter(|b| b.end >= lo && b.end <= hi && b.end - b.start >= 0.4)
        .max_by(|a, b| (a.end - a.start).total_cmp(&(b.end - b.start)))
        .map(|b| b.end)
}

/// The breaks the recurring sequences imply: one before every opening but the first, and
/// one after every credits that isn't followed by an opening (the last episode, before
/// extras). Each lands at the end of the longest black gap between the credits and the
/// opening, or failing that on the credits' end.
pub fn breaks(total: f64, seqs: &[Recurring], blacks: &[Black]) -> Vec<Break> {
    let of = |k: Kind| -> Vec<&Recurring> { seqs.iter().filter(|r| r.kind == k).collect() };
    let (openings, credits) = (of(Kind::Opening), of(Kind::Credits));
    let firsts: Vec<f64> = {
        let mut by_group: HashMap<usize, f64> = HashMap::new();
        for o in &openings {
            let e = by_group.entry(o.group).or_insert(o.start);
            *e = e.min(o.start);
        }
        by_group.into_values().collect()
    };
    // How far before its titles an episode can start: the first episode's cold open, plus
    // slack for a longer one later.
    let lead = firsts.iter().copied().fold(0.0, f64::max) + 180.0;
    // Credits belong to the next opening if they end within this of it: generous, as the
    // credits then bound the search, and an episode's cold open can run several minutes.
    let reach = {
        let mut starts: Vec<f64> = openings.iter().map(|o| o.start).collect();
        starts.sort_by(f64::total_cmp);
        let mut d: Vec<f64> = starts.windows(2).map(|w| w[1] - w[0]).filter(|&x| x >= MIN_APART).collect();
        d.sort_by(f64::total_cmp);
        d.get(d.len() / 2).map_or(lead, |s| (0.3 * s).max(lead))
    };

    let mut out: Vec<Break> = Vec::new();
    for o in &openings {
        if firsts.contains(&o.start) {
            continue;
        }
        let credit = credits
            .iter()
            .filter(|c| c.end <= o.start + 5.0 && o.start - c.end <= reach)
            .max_by(|a, b| a.end.total_cmp(&b.end));
        let (lo, hi) = match credit {
            Some(c) => (c.end - 5.0, o.start + 1.0),
            None => ((o.start - lead).max(0.0), o.start + 1.0),
        };
        let (at, why) = match (black_in(blacks, lo, hi), credit) {
            (Some(b), Some(_)) => (b, "between the credits and the next opening titles"),
            (Some(b), None) => (b, "before the opening titles"),
            (None, Some(c)) => (c.end, "after the end credits"),
            (None, None) => continue,
        };
        out.push(Break { at, why });
    }
    for c in &credits {
        if total - c.end < 120.0 || out.iter().any(|b| b.at >= c.end - 5.0 && b.at - c.end <= reach) {
            continue;
        }
        let at = black_in(blacks, c.end - 5.0, c.end + 30.0).unwrap_or(c.end);
        out.push(Break { at, why: "after the end credits" });
    }
    out.sort_by(|a, b| a.at.total_cmp(&b.at));
    out.dedup_by(|b, a| (b.at - a.at).abs() < 60.0);
    out
}

/// Once recurring titles or credits have been found, a part with neither isn't an
/// episode: it's an extra (Peep Show series 3 runs 20 minutes of clips on after its six
/// episodes). Neighbouring extras are joined.
pub fn mark_extras(parts: Vec<Part>, seqs: &[Recurring]) -> Vec<Part> {
    let marked = |p: &Part| {
        seqs.iter().any(|r| match r.kind {
            Kind::Opening => r.start >= p.start - 5.0 && r.start < p.end,
            Kind::Credits => r.end > p.start && r.end <= p.end + 5.0,
            Kind::Other => false,
        })
    };
    if parts.iter().filter(|p| marked(p)).count() < 2 {
        return parts;
    }
    let mut out: Vec<Part> = Vec::new();
    for mut p in parts {
        p.episode &= marked(&p);
        match out.last_mut() {
            Some(last) if !p.episode && !last.episode => last.end = p.end,
            _ => out.push(p),
        }
    }
    out
}

/// Which recurring sequence marks a break at `at`, if any: credits ending just before it
/// or opening titles starting soon after.
pub fn landmark(at: f64, seqs: &[Recurring]) -> Option<Kind> {
    seqs.iter()
        .filter(|r| match r.kind {
            Kind::Credits => r.end <= at + 5.0 && at - r.end <= 90.0,
            Kind::Opening => r.start >= at - 5.0 && r.start - at <= 6.0 * 60.0,
            Kind::Other => false,
        })
        .map(|r| r.kind)
        .next()
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f64 = 2.0;

    /// A thumbnail whose picture is decided by `seed`: different seeds look different.
    fn frame(seed: u64) -> Vec<u8> {
        let mut x = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (0..THUMB_W * THUMB_H)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x % 200) as u8 + 20
            })
            .collect()
    }

    /// A title of `episodes` x `len` seconds; each episode has a `lead`-second cold open,
    /// 30 s of the same opening titles, unique programme, then 40 s of the same credits
    /// and 5 s of black.
    fn title(episodes: usize, len: f64, lead: f64) -> (Vec<u8>, Vec<Black>, Vec<f64>) {
        let per = (len * RATE) as usize;
        let mut gray = Vec::new();
        let mut blacks = Vec::new();
        let mut starts = Vec::new();
        for e in 0..episodes {
            starts.push(e as f64 * len);
            for k in 0..per {
                let t = k as f64 / RATE;
                let seed = if t >= lead && t < lead + 30.0 {
                    1_000 + k as u64 // opening titles: the same in every episode
                } else if t >= len - 45.0 && t < len - 5.0 {
                    2_000 + k as u64 // credits
                } else if t >= len - 5.0 {
                    u64::MAX // black
                } else {
                    (e as u64 + 1) * 1_000_000 + k as u64
                };
                if seed == u64::MAX {
                    gray.extend(std::iter::repeat_n(16, THUMB_W * THUMB_H));
                } else {
                    gray.extend(frame(seed));
                }
            }
            blacks.push(Black { start: e as f64 * len + len - 5.0, end: (e + 1) as f64 * len });
        }
        (gray, blacks, starts)
    }

    #[test]
    fn similar_pictures_match_and_flat_ones_never_do() {
        let a = print(&frame(7));
        let mut noisy = frame(7);
        for p in noisy.iter_mut().step_by(9) {
            *p = p.saturating_add(3);
        }
        assert!(distance(&a, &print(&noisy)) <= MATCH_BITS);
        assert!(distance(&a, &print(&frame(8))) > MATCH_BITS);
        assert!(print(&[16; THUMB_W * THUMB_H]).flat);
    }

    #[test]
    fn finds_opening_titles_and_credits_and_breaks_between_them() {
        let (gray, blacks, starts) = title(4, 15.0 * 60.0, 60.0);
        let total = 4.0 * 15.0 * 60.0;
        let seqs = recurring(&find_runs(&fingerprints(&gray), RATE), total);
        let count = |k: Kind| seqs.iter().filter(|r| r.kind == k).count();
        assert_eq!((count(Kind::Opening), count(Kind::Credits)), (4, 4), "{seqs:?}");
        let opening = seqs.iter().find(|r| r.kind == Kind::Opening).unwrap();
        assert!((opening.start - 60.0).abs() <= 1.0 && (opening.end - 90.0).abs() <= 1.0, "{opening:?}");

        let found = breaks(total, &seqs, &blacks);
        assert_eq!(found.len(), 3, "{found:?}");
        for (b, want) in found.iter().zip(&starts[1..]) {
            assert!((b.at - want).abs() < 0.01, "{found:?}");
            assert_eq!(b.why, "between the credits and the next opening titles");
            assert!(landmark(b.at, &seqs).is_some());
        }
    }

    #[test]
    fn credits_before_extras_still_end_the_last_episode() {
        // Three episodes, then 15 minutes of something else.
        let (mut gray, mut blacks, _) = title(3, 15.0 * 60.0, 0.0);
        for k in 0..(15 * 60 * 2) {
            gray.extend(frame(9_000_000 + k));
        }
        blacks.pop(); // the last episode's black gap is where the extra starts
        let total = 4.0 * 15.0 * 60.0;
        let seqs = recurring(&find_runs(&fingerprints(&gray), RATE), total);
        let found = breaks(total, &seqs, &blacks);
        let at: Vec<f64> = found.iter().map(|b| (b.at / 60.0).round()).collect();
        assert_eq!(at, vec![15.0, 30.0, 45.0], "{found:?}");
    }

    #[test]
    fn parts_without_titles_or_credits_are_extras() {
        let seq = |start: f64, kind| Recurring { start, end: start + 30.0, kind, group: 0 };
        let seqs = [seq(10.0, Kind::Opening), seq(1500.0, Kind::Opening), seq(2900.0, Kind::Credits)];
        let part = |start, end| Part { start, end, episode: true };
        let parts = mark_extras(
            vec![part(0.0, 1490.0), part(1490.0, 2935.0), part(2935.0, 3500.0), part(3500.0, 4000.0)],
            &seqs,
        );
        assert_eq!(parts.iter().map(|p| p.episode).collect::<Vec<_>>(), vec![true, true, false]);
        assert_eq!(parts[2].end, 4000.0);
    }

    #[test]
    fn a_film_has_no_recurring_sequences() {
        let gray: Vec<u8> = (0..3000).flat_map(frame).collect();
        assert!(find_runs(&fingerprints(&gray), RATE).is_empty());
    }
}
