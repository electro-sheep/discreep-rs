//! Jellyfin-shaped paths, safe Windows names, and the running-time check.

use std::path::{Path, PathBuf};

const ILLEGAL: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];
const RESERVED: &[&str] = &["CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "LPT1", "LPT2", "LPT3"];
const NOISE: &[&str] = &[
    "16X9", "4X3", "WS", "FS", "PAL", "NTSC", "D1", "D2", "D3", "D4", "DVD", "DVD5", "DVD9", "R1", "R2", "R4", "AC3",
    "DTS", "UK", "SCN", "N", "AMERICA", "16X9LB",
];

/// Make a string safe as one Windows path component. Never empty.
pub fn sanitise(name: &str) -> String {
    let mut s: String = name.chars().filter(|c| !ILLEGAL.contains(c) && !c.is_control()).collect();
    s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut s = s.trim_end_matches(['.', ' ']).to_string();
    if RESERVED.contains(&s.to_uppercase().as_str()) {
        s.push_str(" (disc)");
    }
    if s.chars().count() > 120 {
        s = s.chars().take(120).collect::<String>().trim_end_matches(['.', ' ']).to_string();
    }
    if s.is_empty() { "Untitled Disc".into() } else { s }
}

/// `THE_MATRIX_16X9LB_N_AMERICA` -> `The Matrix`. Conservative: only obvious noise goes.
pub fn clean_label(label: &str) -> String {
    let tokens: Vec<&str> = label.split(['_', '.', ' ']).filter(|t| !t.is_empty()).collect();
    let kept: Vec<&str> = tokens.iter().copied().filter(|t| !NOISE.contains(&t.to_uppercase().as_str())).collect();
    let kept = if kept.is_empty() { tokens } else { kept };
    kept.iter()
        .map(|t| {
            if t.chars().all(|c| !c.is_lowercase()) {
                let mut c = t.chars();
                c.next().map_or(String::new(), |f| f.to_uppercase().collect::<String>() + &c.as_str().to_lowercase())
            } else {
                (*t).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn has_year(title: &str) -> bool {
    regex::Regex::new(r"\((19|20)\d{2}\)").unwrap().is_match(title)
}

/// `Movies/Name (Year)/Name (Year).mkv`
pub fn movie_path(root: &Path, title: &str) -> PathBuf {
    let safe = sanitise(title);
    root.join("Movies").join(&safe).join(format!("{safe}.mkv"))
}

/// `Shows/Show/Season 01/Show S01E03.mkv`
pub fn episode_path(root: &Path, show: &str, season: u32, episode: u32) -> PathBuf {
    let safe = sanitise(show);
    root.join("Shows")
        .join(&safe)
        .join(format!("Season {season:02}"))
        .join(format!("{safe} S{season:02}E{episode:02}.mkv"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Integrity {
    Complete,
    Truncated,
    Overlong,
    Unknown,
}

/// Compare the disc's stated running time with the file's. 1% tolerance.
///
/// "Overlong" is common and usually harmless on DVDs: the IFO often omits end credits,
/// and some streams carry timestamp gaps that inflate the container's duration. It is
/// reported, not treated as failure. "Truncated" means content is missing.
pub fn verify(expected: f64, actual: Option<f64>) -> (Integrity, String) {
    let Some(actual) = actual.filter(|_| expected > 0.0) else {
        return (Integrity::Unknown, "could not verify: no expected running time".into());
    };
    let diff = actual - expected;
    let m = |s: f64| format!("{:.1} min", s / 60.0);
    if diff.abs() <= expected * 0.01 {
        (Integrity::Complete, format!("complete: {} matches the {} the disc reports", m(actual), m(expected)))
    } else if diff < 0.0 {
        (
            Integrity::Truncated,
            format!("INCOMPLETE: {} against the disc's {} - {} missing", m(actual), m(expected), m(-diff)),
        )
    } else {
        (
            Integrity::Overlong,
            format!(
                "longer than stated: {} against the disc's {} (credits or timestamp gaps; usually fine)",
                m(actual),
                m(expected)
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitises_colons_and_reserved_names() {
        assert_eq!(sanitise("Kill Bill: Vol. 1 (2003)"), "Kill Bill Vol. 1 (2003)");
        assert_eq!(sanitise("con"), "con (disc)");
        assert_eq!(sanitise("..."), "Untitled Disc");
        assert_eq!(sanitise("Naked Gun 33⅓"), "Naked Gun 33⅓");
    }

    #[test]
    fn cleans_labels() {
        assert_eq!(clean_label("THE_MATRIX_16X9LB_N_AMERICA"), "The Matrix");
        assert_eq!(clean_label("THE_MUMMY_RETURNS_UK"), "The Mummy Returns");
        assert_eq!(clean_label("KILL_BILL_VOL1"), "Kill Bill Vol1");
    }

    #[test]
    fn builds_jellyfin_paths() {
        let root = Path::new("D:/Media");
        assert_eq!(
            movie_path(root, "Stardust (2007)"),
            Path::new("D:/Media/Movies/Stardust (2007)/Stardust (2007).mkv")
        );
        assert_eq!(
            episode_path(root, "Life on Mars", 2, 7),
            Path::new("D:/Media/Shows/Life on Mars/Season 02/Life on Mars S02E07.mkv")
        );
    }

    #[test]
    fn verify_verdicts() {
        assert_eq!(verify(6000.0, Some(6030.0)).0, Integrity::Complete);
        assert_eq!(verify(6000.0, Some(5000.0)).0, Integrity::Truncated);
        assert_eq!(verify(6000.0, Some(6600.0)).0, Integrity::Overlong);
        assert_eq!(verify(0.0, Some(10.0)).0, Integrity::Unknown);
        assert!(has_year("Prometheus (2012)") && !has_year("Prometheus"));
    }
}
