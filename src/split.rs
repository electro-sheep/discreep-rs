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
    fn guesses_episode_count() {
        assert_eq!(guess_episodes(170.4 * 60.0, 25.0), 7);
        assert_eq!(guess_episodes(117.0 * 60.0, 58.0), 2);
        assert_eq!(guess_episodes(10.0, 0.0), 1);
    }
}
