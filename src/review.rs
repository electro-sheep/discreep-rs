//! Episode breaks kept for review.
//!
//! Splitting a disc's video into episodes is a guess: black gaps, chapters and the disc's
//! own chain lengths usually agree, but not always. So after splitting, the combined video
//! is kept in staging beside a `SplitPlan` - where the breaks went and what each part was
//! filed as. The review timeline edits the plan and re-cuts the episodes from the kept
//! video (a stream copy, about a minute, no disc needed). Accepting deletes the kept video.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::repeats::{self, Recurring};
use crate::split::Part;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SplitPlan {
    /// The disc label, for logs.
    pub label: String,
    /// The combined (unsplit) video in staging.
    pub source: PathBuf,
    pub library: PathBuf,
    pub show: String,
    pub season: u32,
    pub first_episode: u32,
    /// Seconds.
    pub total: f64,
    pub widescreen: bool,
    pub chapters: Vec<f64>,
    /// Black gaps (start, end) in seconds - where breaks usually belong.
    pub blacks: Vec<(f64, f64)>,
    /// Opening titles and end credits found recurring in each episode.
    #[serde(default)]
    pub recurring: Vec<Recurring>,
    pub parts: Vec<Part>,
    /// The files the last cut wrote, so a re-cut can replace them.
    pub files: Vec<PathBuf>,
}

impl SplitPlan {
    /// `<source>.split.json`
    pub fn file_for(source: &Path) -> PathBuf {
        source.with_extension("split.json")
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::file_for(&self.source);
        std::fs::write(&path, serde_json::to_string_pretty(self)?)
            .with_context(|| format!("cannot write {}", path.display()))
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
        Ok(serde_json::from_str(&text)?)
    }

    /// The breaks between parts, in seconds.
    pub fn cuts(&self) -> Vec<f64> {
        self.parts.iter().skip(1).map(|p| p.start).collect()
    }

    /// The name each part will be filed under, in order.
    pub fn names(&self) -> Vec<String> {
        let (mut ep, mut extra) = (self.first_episode, 1);
        self.parts
            .iter()
            .map(|p| {
                if p.episode {
                    ep += 1;
                    format!("S{:02}E{:02}", self.season, ep - 1)
                } else {
                    extra += 1;
                    format!("extra {}", extra - 1)
                }
            })
            .collect()
    }

    /// Every break sits on recurring credits or titles: nothing to check by eye.
    pub fn confident(&self) -> bool {
        let cuts = self.cuts();
        !cuts.is_empty() && cuts.iter().all(|&c| self.evidence(c).is_some())
    }

    /// What backs a break at `at`, in words, or None if only black gaps and chapters do.
    pub fn evidence(&self, at: f64) -> Option<&'static str> {
        repeats::landmark(at, &self.recurring).map(|k| match k {
            repeats::Kind::Credits => "right after the end credits",
            _ => "just before the opening titles",
        })
    }

    /// Remove the kept video and this plan: the split is accepted as it stands.
    pub fn discard(&self) {
        let _ = std::fs::remove_file(&self.source);
        let _ = std::fs::remove_file(Self::file_for(&self.source));
    }
}

/// Splits waiting for review in `staging`, oldest first. Plans whose video has gone are skipped.
pub fn pending(staging: &Path) -> Vec<SplitPlan> {
    let Ok(dir) = std::fs::read_dir(staging) else { return Vec::new() };
    let mut plans: Vec<(std::time::SystemTime, SplitPlan)> = dir
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".split.json"))
        .filter_map(|e| {
            let modified = e.metadata().and_then(|m| m.modified()).ok()?;
            let plan = SplitPlan::load(&e.path()).ok()?;
            plan.source.is_file().then_some((modified, plan))
        })
        .collect();
    plans.sort_by_key(|(t, _)| *t);
    plans.into_iter().map(|(_, p)| p).collect()
}

/// Shortest part the editor allows, in seconds.
const MIN_PART: f64 = 1.0;

/// Move break `i` (between part `i` and `i + 1`) to `at`, kept inside its neighbours.
pub fn move_cut(parts: &mut [Part], i: usize, at: f64) {
    if i + 1 >= parts.len() {
        return;
    }
    let at = at.clamp(parts[i].start + MIN_PART, parts[i + 1].end - MIN_PART);
    parts[i].end = at;
    parts[i + 1].start = at;
}

/// Split the part containing `at` in two; both halves keep its kind. Returns the new
/// break's index, or None if `at` is too close to an existing break or the ends.
pub fn add_cut(parts: &mut Vec<Part>, at: f64) -> Option<usize> {
    let i = parts.iter().position(|p| at > p.start + MIN_PART && at < p.end - MIN_PART)?;
    let mut right = parts[i].clone();
    right.start = at;
    parts[i].end = at;
    parts.insert(i + 1, right);
    Some(i)
}

/// Remove break `i`, joining the parts either side; the joined part keeps the left's kind.
pub fn remove_cut(parts: &mut Vec<Part>, i: usize) {
    if i + 1 < parts.len() {
        parts[i].end = parts[i + 1].end;
        parts.remove(i + 1);
    }
}

/// The nearest place within `window` seconds of `at` where a break naturally falls: the
/// end of a black gap (as the automatic split uses), or a chapter start.
pub fn snap(at: f64, blacks: &[(f64, f64)], chapters: &[f64], window: f64) -> Option<f64> {
    blacks
        .iter()
        .map(|b| b.1)
        .chain(chapters.iter().copied())
        .filter(|t| (t - at).abs() <= window)
        .min_by(|a, b| (a - at).abs().total_cmp(&(b - at).abs()))
}

/// `1:23:45.6`
pub fn timestamp(seconds: f64) -> String {
    let tenths = (seconds.max(0.0) * 10.0).round() as u64;
    let (h, m, s, t) = (tenths / 36_000, tenths / 600 % 60, tenths / 10 % 60, tenths % 10);
    if h > 0 { format!("{h}:{m:02}:{s:02}.{t}") } else { format!("{m}:{s:02}.{t}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(bounds: &[f64]) -> Vec<Part> {
        bounds.windows(2).map(|w| Part { start: w[0], end: w[1], episode: true }).collect()
    }

    #[test]
    fn breaks_move_add_and_remove_without_leaving_gaps() {
        let mut p = parts(&[0.0, 100.0, 200.0, 300.0]);
        move_cut(&mut p, 0, 120.0);
        assert_eq!((p[0].end, p[1].start), (120.0, 120.0));
        move_cut(&mut p, 0, 500.0); // can't pass the next break
        assert_eq!(p[1].start, 199.0);
        assert_eq!(add_cut(&mut p, 250.0), Some(2));
        assert_eq!(p.len(), 4);
        assert_eq!(add_cut(&mut p, 250.5), None); // too close to the new break
        remove_cut(&mut p, 0);
        assert_eq!(p.len(), 3);
        assert_eq!((p[0].start, p[0].end), (0.0, 200.0));
        for w in p.windows(2) {
            assert_eq!(w[0].end, w[1].start);
        }
    }

    #[test]
    fn names_number_episodes_and_extras_separately() {
        let mut plan = SplitPlan {
            label: String::new(),
            source: PathBuf::new(),
            library: PathBuf::new(),
            show: "Show".into(),
            season: 2,
            first_episode: 7,
            total: 300.0,
            widescreen: true,
            chapters: vec![],
            blacks: vec![],
            recurring: vec![],
            parts: parts(&[0.0, 100.0, 200.0, 300.0]),
            files: vec![],
        };
        plan.parts[1].episode = false;
        assert_eq!(plan.names(), vec!["S02E07", "extra 1", "S02E08"]);
        assert_eq!(plan.cuts(), vec![100.0, 200.0]);
    }

    #[test]
    fn snaps_to_the_nearest_black_gap_or_chapter() {
        let blacks = [(95.0, 98.5), (300.0, 301.0)];
        assert_eq!(snap(100.0, &blacks, &[103.0], 10.0), Some(98.5));
        assert_eq!(snap(102.0, &blacks, &[103.0], 10.0), Some(103.0));
        assert_eq!(snap(200.0, &blacks, &[103.0], 10.0), None);
    }

    #[test]
    fn timestamps_read_naturally() {
        assert_eq!(timestamp(83.25), "1:23.3");
        assert_eq!(timestamp(3725.0), "1:02:05.0");
    }
}
