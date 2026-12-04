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

/// What a disc label says once the noise is gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelInfo {
    pub name: String,
    pub season: Option<u32>,
    pub disc: Option<u32>,
}

/// `LITTLE_BRITAIN_SERIES_1_DISC_2` -> name "Little Britain", season 1, disc 2.
pub fn parse_label(label: &str) -> LabelInfo {
    let tokens: Vec<&str> = label.split(['_', '.', ' ', '-']).filter(|t| !t.is_empty()).collect();
    let numbered = regex::Regex::new(r"^(?i)(SERIES|SEASON|SER|S|DISC|DISK|DVD|D)(\d{1,2})$").unwrap();
    let number = |t: Option<&&str>| t.and_then(|t| t.parse::<u32>().ok());
    let (mut season, mut disc) = (None, None);
    let mut kept = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let t = tokens[i];
        let upper = t.to_uppercase();
        let (word, n, used) = if let Some(c) = numbered.captures(t) {
            (c[1].to_uppercase(), c[2].parse().ok(), 1)
        } else if matches!(upper.as_str(), "SERIES" | "SEASON" | "DISC" | "DISK") && number(tokens.get(i + 1)).is_some()
        {
            (upper.clone(), number(tokens.get(i + 1)), 2)
        } else {
            (String::new(), None, 0)
        };
        match word.as_str() {
            "SERIES" | "SEASON" | "SER" | "S" => season = n,
            "DISC" | "DISK" | "DVD" | "D" => disc = n,
            _ => {
                if !NOISE.contains(&upper.as_str()) {
                    kept.push(t);
                }
                i += 1;
                continue;
            }
        }
        i += used;
    }
    if kept.is_empty() {
        kept = tokens;
    }
    let name = kept
        .iter()
        .map(|t| {
            if t.chars().all(|c| !c.is_lowercase()) {
                let mut c = t.chars();
                c.next().map_or(String::new(), |f| f.to_uppercase().collect::<String>() + &c.as_str().to_lowercase())
            } else {
                (*t).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    LabelInfo { name, season, disc }
}

/// `THE_MATRIX_16X9LB_N_AMERICA` -> `The Matrix`. Conservative: only obvious noise goes.
pub fn clean_label(label: &str) -> String {
    parse_label(label).name
}

/// A show already in the library whose name is `name` give or take a typo - disc labels are
/// typed by hand at the factory (`LITTLE_BRITIAN_DISC_2`). Exact matches ignore case; a
/// near miss is accepted within one edit per six letters.
pub fn match_show(root: &Path, name: &str) -> Option<String> {
    let want = name.trim().to_lowercase();
    if want.chars().count() < 4 {
        return None;
    }
    let shows: Vec<String> = std::fs::read_dir(root.join("Shows"))
        .ok()?
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    let limit = want.chars().count() / 6;
    shows
        .into_iter()
        .map(|s| (edit_distance(&want, &s.to_lowercase()), s))
        .filter(|(d, _)| *d <= limit)
        .min_by_key(|(d, _)| *d)
        .map(|(_, s)| s)
}

fn edit_distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            cur.push((prev[j] + usize::from(ca != cb)).min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Placeholder names that studios and authoring tools leave on discs. Never a title.
pub fn is_generic_name(name: &str) -> bool {
    const GENERIC: &[&str] = &[
        "",
        "video",
        "dvd video",
        "dvdvideo",
        "dvd",
        "dvd volume",
        "dvdvolume",
        "volume",
        "new volume",
        "disc",
        "disk",
        "untitled",
        "untitled disc",
        "movie",
        "film",
        "feature",
        "main",
        "title",
        "cdrom",
        "cd rom",
        "dvd rom",
        "dvdrom",
        "audio cd",
        "video ts",
        "vts",
        "no name",
        "noname",
        "label",
        "volume label",
    ];
    let n = name.trim().to_lowercase();
    GENERIC.contains(&n.as_str()) || n.chars().filter(|c| c.is_alphabetic()).count() < 2
}

/// Discs already named, by fingerprint: `<library>/.discreep-discs.json`.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct KnownDisc {
    /// "movie" or "show".
    pub kind: String,
    pub name: String,
    #[serde(default)]
    pub season: Option<u32>,
}

fn known_discs_file(root: &Path) -> PathBuf {
    root.join(".discreep-discs.json")
}

pub fn recall_disc(root: &Path, fingerprint: &str) -> Option<KnownDisc> {
    let text = std::fs::read_to_string(known_discs_file(root)).ok()?;
    let map: std::collections::BTreeMap<String, KnownDisc> = serde_json::from_str(&text).ok()?;
    map.get(fingerprint).cloned()
}

pub fn remember_disc(root: &Path, fingerprint: &str, disc: KnownDisc) {
    if fingerprint.is_empty() {
        return;
    }
    let path = known_discs_file(root);
    let mut map: std::collections::BTreeMap<String, KnownDisc> =
        std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    map.insert(fingerprint.to_string(), disc);
    if let Ok(text) = serde_json::to_string_pretty(&map) {
        let _ = std::fs::write(path, text);
    }
}

/// The highest season already filed for this show, if any.
pub fn latest_season(root: &Path, show: &str) -> Option<u32> {
    let pattern = regex::Regex::new(r"(?i)^Season (\d+)$").unwrap();
    std::fs::read_dir(root.join("Shows").join(sanitise(show)))
        .ok()?
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| pattern.captures(&e.file_name().to_string_lossy())?[1].parse().ok())
        .max()
}

/// The season a disc belongs to when its label numbers the disc but not the season
/// (`LITTLE_BRITAIN_DISC1`): disc 1 of a show already in the library starts the next
/// season; a later disc continues the latest one.
pub fn infer_season(root: &Path, show: &str, disc: Option<u32>) -> u32 {
    match (latest_season(root, show), disc) {
        (Some(s), Some(1)) => s + 1,
        (Some(s), _) => s,
        (None, _) => 1,
    }
}

/// The episode number after the highest one already filed for this show and season, so
/// disc 2 of a season carries on where disc 1 stopped without anyone typing it.
pub fn next_episode(root: &Path, show: &str, season: u32) -> u32 {
    let dir = episode_path(root, show, season, 1).parent().map(Path::to_path_buf).unwrap_or_default();
    let pattern = regex::Regex::new(&format!(r"(?i)S{season:02}E(\d+)")).unwrap();
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| pattern.captures(&e.file_name().to_string_lossy()).and_then(|c| c[1].parse::<u32>().ok()))
        .max()
        .map_or(1, |n| n + 1)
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

/// `Shows/Show/extras/Show S01 extra 2.mkv` - Jellyfin lists these apart from episodes.
pub fn extra_path(root: &Path, show: &str, season: u32, n: u32) -> PathBuf {
    let safe = sanitise(show);
    let mut stem = format!("{safe} S{season:02} extra {n}");
    let mut k = n;
    // Never overwrite an extra from an earlier disc of the same season.
    while root.join("Shows").join(&safe).join("extras").join(format!("{stem}.mkv")).exists() {
        k += 1;
        stem = format!("{safe} S{season:02} extra {k}");
    }
    root.join("Shows").join(&safe).join("extras").join(format!("{stem}.mkv"))
}

/// `Music/Artist/Album` - the layout Jellyfin expects for music.
pub fn album_dir(root: &Path, artist: &str, album: &str) -> PathBuf {
    root.join("Music").join(sanitise(artist)).join(sanitise(album))
}

/// `01 - Title.flac`, or `2-01 - Title.flac` on disc 2 of a set.
pub fn track_path(root: &Path, artist: &str, album: &str, disc: u32, discs: u32, n: u32, title: &str) -> PathBuf {
    let prefix = if discs > 1 { format!("{disc}-{n:02}") } else { format!("{n:02}") };
    album_dir(root, artist, album).join(format!("{prefix} - {}.flac", sanitise(title)))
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
    fn reads_season_and_disc_from_labels() {
        let p = parse_label("LITTLE_BRITAIN_DISC_1");
        assert_eq!((p.name.as_str(), p.season, p.disc), ("Little Britain", None, Some(1)));
        let p = parse_label("LIFE_ON_MARS_S2_D1");
        assert_eq!((p.name.as_str(), p.season, p.disc), ("Life On Mars", Some(2), Some(1)));
        let p = parse_label("THE_MIGHTY_BOOSH_SERIES_3_DISC2");
        assert_eq!((p.name.as_str(), p.season, p.disc), ("The Mighty Boosh", Some(3), Some(2)));
        assert_eq!(parse_label("SHERLOCK_SEASON1").season, Some(1));
    }

    #[test]
    fn misspelt_label_finds_the_show_already_filed() {
        let root = std::env::temp_dir().join(format!("discreep-show-{}", std::process::id()));
        std::fs::create_dir_all(root.join("Shows").join("Little Britain")).unwrap();
        std::fs::create_dir_all(root.join("Shows").join("Sherlock")).unwrap();
        assert_eq!(match_show(&root, "Little Britian").as_deref(), Some("Little Britain"));
        assert_eq!(match_show(&root, "little britain").as_deref(), Some("Little Britain"));
        assert_eq!(match_show(&root, "Sherlock").as_deref(), Some("Sherlock"));
        assert_eq!(match_show(&root, "Great Britain"), None);
        assert_eq!(match_show(&root, "Shrek"), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn spots_placeholder_names() {
        assert!(is_generic_name(&clean_label("DVD_VIDEO")));
        assert!(is_generic_name(&clean_label("DVDVOLUME")));
        assert!(is_generic_name("  "));
        assert!(!is_generic_name("Evolution"));
        assert!(!is_generic_name("Up"));
    }

    #[test]
    fn remembers_named_discs_by_fingerprint() {
        let root = std::env::temp_dir().join(format!("discreep-known-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(recall_disc(&root, "abc"), None);
        let disc = KnownDisc { kind: "movie".into(), name: "Evolution (2001)".into(), season: None };
        remember_disc(&root, "abc", disc.clone());
        assert_eq!(recall_disc(&root, "abc"), Some(disc));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn disc_one_of_a_known_show_starts_the_next_season() {
        let root = std::env::temp_dir().join(format!("discreep-season-{}", std::process::id()));
        assert_eq!(infer_season(&root, "Little Britain", Some(1)), 1);
        std::fs::create_dir_all(episode_path(&root, "Little Britain", 1, 1).parent().unwrap()).unwrap();
        assert_eq!(infer_season(&root, "Little Britain", Some(1)), 2);
        assert_eq!(infer_season(&root, "Little Britain", Some(2)), 1);
        assert_eq!(infer_season(&root, "Little Britain", None), 1);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn next_episode_continues_from_the_library() {
        let root = std::env::temp_dir().join(format!("discreep-test-{}", std::process::id()));
        assert_eq!(next_episode(&root, "Show", 1), 1);
        let ep = episode_path(&root, "Show", 1, 4);
        std::fs::create_dir_all(ep.parent().unwrap()).unwrap();
        std::fs::write(&ep, b"").unwrap();
        assert_eq!(next_episode(&root, "Show", 1), 5);
        assert_eq!(next_episode(&root, "Show", 2), 1);
        std::fs::remove_dir_all(&root).unwrap();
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
    fn builds_music_paths() {
        let root = Path::new("D:/Media");
        assert_eq!(
            track_path(root, "The Beatles", "1", 1, 1, 5, "Can't Buy Me Love"),
            Path::new("D:/Media/Music/The Beatles/1/05 - Can't Buy Me Love.flac")
        );
        assert_eq!(
            track_path(root, "AC/DC", "Live: 1992", 2, 2, 1, "Thunderstruck"),
            Path::new("D:/Media/Music/ACDC/Live 1992/2-01 - Thunderstruck.flac")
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
