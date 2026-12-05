//! Find where one episode ends and the next begins inside a single combined title.
//!
//! TV discs often store several episodes as one title set. The IFO gives chapter marks,
//! and the video gives black gaps; neither alone is reliable:
//! * chapter marks also fall mid-episode, and sometimes on the end credits;
//! * black gaps also occur at scene changes and ad-break bumpers.
//!
//! Rule, derived from real discs (Sherlock, Life on Mars, The Ricky Gervais Show): an
//! episode boundary is a chapter mark that sits in or shortly after a black gap, and is
//! the closest such mark to where the boundary is expected. With no chapters (a raw VOB
//! concatenation) the longest black gap near the expected point is used instead.

use crate::media::Black;

/// How far either side of the expected boundary to look, as a fraction of episode length.
const WINDOW: f64 = 0.25;
/// A black gap "precedes" a chapter if it ends at most this long before it...
const BLACK_LEAD: f64 = 120.0;
/// ...or the chapter falls inside or this close after the gap's start.
const BLACK_OVERLAP: f64 = 2.0;
const MIN_BLACK: f64 = 1.0;

fn black_near_chapter(ch: f64, blacks: &[Black]) -> bool {
    blacks.iter().any(|b| b.end - b.start >= MIN_BLACK && b.end >= ch - BLACK_LEAD && b.start <= ch + BLACK_OVERLAP)
}

/// Cut points (seconds) splitting a title of `total` seconds into `episodes` parts.
pub fn find_boundaries(total: f64, episodes: usize, chapters: &[f64], blacks: &[Black]) -> Vec<f64> {
    let mut cuts = Vec::new();
    let mut previous = 0.0;
    for k in 1..episodes {
        let remaining = episodes - k + 1;
        let length = (total - previous) / remaining as f64;
        let target = previous + length;
        let (lo, hi) = (target - length * WINDOW, target + length * WINDOW);

        let in_window: Vec<f64> = chapters.iter().copied().filter(|&c| c > lo && c < hi && c > previous).collect();
        let nearest = |xs: &[f64]| xs.iter().copied().min_by(|a, b| (a - target).abs().total_cmp(&(b - target).abs()));

        let with_black: Vec<f64> = in_window.iter().copied().filter(|&c| black_near_chapter(c, blacks)).collect();
        let cut = nearest(&with_black)
            .or_else(|| {
                // No chapter backed by a black gap: use the longest gap in the window.
                blacks
                    .iter()
                    .filter(|b| b.start > lo && b.end < hi && b.end - b.start >= MIN_BLACK && b.start > previous)
                    .max_by(|a, b| (a.end - a.start).total_cmp(&(b.end - b.start)))
                    .map(|b| (b.start + b.end) / 2.0)
            })
            .or_else(|| nearest(&in_window))
            .unwrap_or(target);
        cuts.push(cut);
        previous = cut;
    }
    cuts
}

/// A black gap at least this long is a candidate episode break when nobody said how many
/// episodes there are. Real breaks measured: Sherlock 11.5 s, Little Britain 12-13 s,
/// Ricky Gervais 4.2 s, Life on Mars 4 s. Scene changes are typically under 2 s.
const AUTO_MIN_BLACK: f64 = 3.0;
/// No episode is shorter than this; it also keeps cuts away from the title's ends.
const MIN_EPISODE: f64 = 15.0 * 60.0;

/// Episode breaks found from the video alone: the longest black gaps, each at least
/// `MIN_EPISODE` from the start, the end, and every other break. Cuts land where the gap
/// ends, so each episode keeps its own fade-out and the next starts on its first frame.
pub fn detect_breaks(total: f64, blacks: &[Black]) -> Vec<f64> {
    let mut gaps: Vec<&Black> = blacks.iter().filter(|b| b.end - b.start >= AUTO_MIN_BLACK).collect();
    gaps.sort_by(|a, b| (b.end - b.start).total_cmp(&(a.end - a.start)));
    let mut cuts: Vec<f64> = Vec::new();
    for g in gaps {
        let at = g.end;
        if at >= MIN_EPISODE && total - at >= MIN_EPISODE && cuts.iter().all(|c| (c - at).abs() >= MIN_EPISODE) {
            cuts.push(at);
        }
    }
    cuts.sort_by(f64::total_cmp);
    cuts
}

/// Breaks from the disc's own per-episode program chains (`lengths`, in order), each snapped
/// to the end of a black gap within 20 s if there is one.
pub fn breaks_from_lengths(lengths: &[f64], blacks: &[Black]) -> Vec<f64> {
    let mut at = 0.0;
    let mut cuts = Vec::new();
    for len in &lengths[..lengths.len().saturating_sub(1)] {
        at += len;
        let snapped = blacks
            .iter()
            .filter(|b| (b.end - at).abs() <= 20.0 || (b.start <= at && at <= b.end))
            .min_by(|a, b| (a.end - at).abs().total_cmp(&(b.end - at).abs()))
            .map_or(at, |b| b.end);
        cuts.push(snapped);
    }
    cuts
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Part {
    pub start: f64,
    pub end: f64,
    /// False for a stretch that doesn't look like an episode - an extra run on after them.
    pub episode: bool,
}

/// Split `[0, total)` at `cuts`. Parts within 20% of the median length are episodes;
/// neighbouring parts that aren't are merged into one extra (Little Britain S1 disc 1 ran
/// 74 min of extra sketches on after its 4 episodes, with a long black gap mid-way).
pub fn classify(total: f64, cuts: &[f64]) -> Vec<Part> {
    let mut bounds = vec![0.0];
    bounds.extend(cuts);
    bounds.push(total);
    let parts: Vec<(f64, f64)> = bounds.windows(2).map(|w| (w[0], w[1])).collect();
    let mut lens: Vec<f64> = parts.iter().map(|(a, b)| b - a).collect();
    lens.sort_by(f64::total_cmp);
    let median = lens[(lens.len() - 1) / 2];
    let several = parts.len() > 1;
    // Among several parts an episode is at least 10 minutes and has another part of its
    // length beside it. Little Britain S2 disc 2 is all extras: 100 min of features
    // and a 2.8 min clip, neither of them an episode.
    let partnered = |len: f64| lens.iter().filter(|&&l| parts_len_ok(l, len)).count() >= 2;
    let mut out: Vec<Part> = Vec::new();
    for (start, end) in parts {
        let len = end - start;
        let episode = parts_len_ok(len, median) && (!several || (len >= 600.0 && partnered(len)));
        match out.last_mut() {
            Some(last) if !episode && !last.episode => last.end = end,
            _ => out.push(Part { start, end, episode }),
        }
    }
    out
}

fn parts_len_ok(len: f64, median: f64) -> bool {
    len <= median * 1.2 && len >= median / 1.2
}

#[cfg(test)]
mod extras_tests {
    use super::*;

    #[test]
    fn a_disc_of_extras_has_no_episodes() {
        let parts = classify(102.8 * 60.0, &[100.0 * 60.0]);
        assert!(parts.iter().all(|p| !p.episode), "{parts:?}");
        // A lone title is still one episode, and real episodes still are.
        assert!(classify(28.0 * 60.0, &[])[0].episode);
        let eps = classify(4.0 * 28.0 * 60.0, &[1680.0, 3360.0, 5040.0]);
        assert_eq!(eps.iter().filter(|p| p.episode).count(), 4);
    }
}

/// Guess how many episodes a title holds from its length and a typical episode length.
pub fn guess_episodes(total: f64, typical_minutes: f64) -> usize {
    if typical_minutes <= 0.0 {
        return 1;
    }
    ((total / 60.0 / typical_minutes).round() as usize).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(start: f64, end: f64) -> Black {
        Black { start, end }
    }
    fn mins(m: &[f64]) -> Vec<f64> {
        m.iter().map(|x| x * 60.0).collect()
    }

    #[test]
    fn sherlock_two_episodes_split_at_chapter_after_long_black() {
        let chapters = mins(&[
            0.0, 9.3, 21.3, 32.5, 45.3, 55.7, 63.1, 72.5, 89.6, 104.0, 111.7, 122.0, 134.1, 147.2, 156.5, 166.6,
        ]);
        let blacks = vec![b(5355.6, 5367.08), b(5374.5, 5375.5)];
        let cuts = find_boundaries(177.9 * 60.0, 2, &chapters, &blacks);
        assert!((cuts[0] - 5376.0).abs() < 2.0, "{cuts:?}");
    }

    #[test]
    fn life_on_mars_s2_credits_chapter_is_not_the_boundary() {
        // ch08 (57.79) is episode 1's credits; ch09 (59.03) starts episode 2.
        let chapters = mins(&[
            0.0, 2.24, 7.78, 18.14, 28.18, 38.32, 53.59, 57.79, 59.03, 62.71, 74.47, 83.2, 90.22, 98.02, 104.97, 115.63,
        ]);
        let blacks = vec![b(3431.6, 3435.56), b(3613.2, 3613.95)];
        let cuts = find_boundaries(117.1 * 60.0, 2, &chapters, &blacks);
        assert!((cuts[0] - 59.03 * 60.0).abs() < 1.0, "{cuts:?}");
    }

    #[test]
    fn ricky_gervais_seven_episodes_from_chapters_inside_blacks() {
        let chapters = mins(&[
            0.0, 8.87, 17.13, 23.22, 34.55, 39.33, 47.11, 54.34, 62.98, 73.73, 82.27, 87.65, 94.51, 101.25, 108.47,
            118.86, 125.56, 135.71, 145.63, 154.37, 161.42,
        ]);
        let starts = [23.22, 47.11, 73.73, 94.51, 118.86, 145.63];
        let blacks: Vec<Black> = starts.iter().map(|m| b(m * 60.0 - 2.4, m * 60.0 + 1.8)).collect();
        let cuts = find_boundaries(170.4 * 60.0, 7, &chapters, &blacks);
        for (cut, want) in cuts.iter().zip(starts) {
            assert!((cut - want * 60.0).abs() < 1.0, "{cuts:?}");
        }
    }

    #[test]
    fn no_chapters_falls_back_to_longest_black() {
        // Ricky Gervais disc 2 via a raw VOB concat: no chapter marks at all.
        let blacks = vec![b(7.1, 13.7), b(1546.9, 1551.07), b(1556.0, 1562.7), b(3009.6, 3013.8), b(3018.5, 3024.8)];
        let cuts = find_boundaries(4500.0, 3, &[], &blacks);
        assert!((cuts[0] - 1559.35).abs() < 1.0, "{cuts:?}");
        assert!((cuts[1] - 3021.65).abs() < 1.0, "{cuts:?}");
    }

    #[test]
    fn nothing_to_go_on_splits_evenly() {
        assert_eq!(find_boundaries(300.0, 3, &[], &[]), vec![100.0, 200.0]);
    }

    #[test]
    fn detects_little_britain_breaks_without_being_told_the_count() {
        // Disc 1 of series 1 as one title: 12-13 s gaps after each episode's credits,
        // short scene-change gaps elsewhere.
        let blacks = vec![
            b(1697.27, 1710.58),
            b(3408.30, 3420.50),
            b(5110.26, 5126.61),
            b(6821.3, 6833.7),
            b(8483.1, 8484.9),
            b(8726.9, 8728.3),
            b(8794.6, 8796.0),
        ];
        let cuts = detect_breaks(6837.0, &blacks);
        assert_eq!(cuts.len(), 3, "{cuts:?}");
        assert!((cuts[0] - 1710.58).abs() < 0.1 && (cuts[2] - 5126.61).abs() < 0.1);
        assert!(classify(6837.0, &cuts).iter().all(|p| p.episode));
    }

    #[test]
    fn a_film_has_no_breaks() {
        // Scene-change blacks only, and a long fade a few minutes before the end.
        let blacks = vec![b(1200.0, 1201.5), b(3000.0, 3002.0), b(6900.0, 6912.0)];
        assert!(detect_breaks(7100.0, &blacks).is_empty());
    }

    #[test]
    fn an_extra_after_the_episodes_is_kept_apart_and_whole() {
        // Little Britain as ripped: 4 x 28.5 min, then 36 + 38 min of extras.
        let cuts = [1710.6, 3420.5, 5126.6, 6833.7, 9019.0];
        let parts = classify(11282.0, &cuts);
        assert_eq!(parts.iter().filter(|p| p.episode).count(), 4);
        assert_eq!(parts.last().unwrap(), &Part { start: 6833.7, end: 11282.0, episode: false });
        assert!(classify(6000.0, &[]).iter().all(|p| p.episode));
    }

    #[test]
    fn program_chains_give_breaks_snapped_to_black() {
        let blacks = vec![b(1697.0, 1710.5), b(3409.0, 3420.0)];
        let cuts = breaks_from_lengths(&[1705.0, 1712.0, 1700.0], &blacks);
        assert_eq!(cuts, vec![1710.5, 3420.0]);
    }

    #[test]
    fn guesses_episode_count() {
        assert_eq!(guess_episodes(170.4 * 60.0, 25.0), 7);
        assert_eq!(guess_episodes(117.0 * 60.0, 58.0), 2);
        assert_eq!(guess_episodes(10.0, 0.0), 1);
    }
}
