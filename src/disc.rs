//! Scanning a DVD into title sets, choosing the feature, and decrypting a title set to a
//! single program stream on disk.
//!
//! Two rules that are easy to get silently wrong:
//! * a keyed seek (`SEEK_KEY`) at each VOB's first sector, or the output plays as noise;
//! * unreadable sectors are zero-filled, never skipped, so the stream stays aligned and a
//!   bad sector costs a glitch rather than the rest of the title.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Result, bail};
use regex::Regex;

use crate::dvdcss::{DvdCss, NOFLAGS, READ_DECRYPT, SECTOR_SIZE, SEEK_KEY};
use crate::ifo::{Pgc, TitleSetInfo, parse_vts_ifo};
use crate::iso9660::{DirEntry, list_video_ts};

#[derive(Debug, Clone)]
pub struct TitleSet {
    pub number: u32,
    pub vobs: Vec<DirEntry>,
    pub info: TitleSetInfo,
}

impl TitleSet {
    pub fn name(&self) -> String {
        format!("VTS_{:02}", self.number)
    }
    pub fn sectors(&self) -> u64 {
        self.vobs.iter().map(|v| v.sectors() as u64).sum()
    }
    pub fn size_bytes(&self) -> u64 {
        self.vobs.iter().map(|v| v.size).sum()
    }
    /// When the title set plays several program chains back to back (episodes stored
    /// separately with no "play all"), those chains in order. Detected from the data: DVD
    /// video tops out at 10.08 Mbit/s, so more data than the longest chain could hold means
    /// the VOBs carry more than that chain. Little Britain S1 disc 2: 3.9 GB under a 28-min
    /// chain - 18 Mbit/s - was four 28-min episodes.
    pub fn separate_chains(&self) -> Option<Vec<&Pgc>> {
        let main = self.info.duration();
        if main <= 0.0 {
            return None;
        }
        let rate = self.size_bytes() as f64 * 8.0 / main / 1e6;
        let parts = distinct_chains(&self.info.chains);
        (rate > MAX_DVD_MBPS && parts.len() >= 2).then_some(parts)
    }

    /// Running time of everything the title set's VOBs hold.
    pub fn duration(&self) -> f64 {
        match self.separate_chains() {
            Some(parts) => parts.iter().map(|c| c.duration).sum(),
            None => self.info.duration(),
        }
    }

    /// Chapter starts across the whole title set, chains laid end to end.
    pub fn chapters(&self) -> Vec<f64> {
        let Some(parts) = self.separate_chains() else { return self.info.chapters() };
        let mut out = Vec::new();
        let mut offset = 0.0;
        for c in parts {
            if c.chapters.is_empty() {
                out.push(offset);
            }
            out.extend(c.chapters.iter().map(|t| t + offset));
            offset += c.duration;
        }
        out
    }

    /// Episode lengths in order if the disc spells them out (separate chains, or per-episode
    /// chains beside a "play all"); empty otherwise.
    pub fn episode_lengths(&self) -> Vec<f64> {
        match self.separate_chains() {
            Some(parts) => parts.iter().map(|c| c.duration).collect(),
            None => self.info.episode_lengths(),
        }
    }
}

const MAX_DVD_MBPS: f64 = 10.5;

/// The chains (a minute or longer) that hold video of their own, in disc order. Discs
/// reuse their video: Little Britain series 2 lists six episodes, then twelve character
/// compilations cut from those same episodes, then the six episodes again. Longest first,
/// a chain is kept only if none of its cells belongs to a chain already kept.
fn distinct_chains(chains: &[Pgc]) -> Vec<&Pgc> {
    let mut by_length: Vec<&Pgc> = chains.iter().filter(|c| c.duration >= 60.0).collect();
    by_length.sort_by(|a, b| b.duration.total_cmp(&a.duration));
    let mut seen = std::collections::HashSet::new();
    let mut kept: Vec<&Pgc> = Vec::new();
    for c in by_length {
        // No cell table (hand-built test data): nothing to compare, keep it.
        if c.cells.iter().all(|cell| !seen.contains(&cell.first_sector)) {
            seen.extend(c.cells.iter().map(|cell| cell.first_sector));
            kept.push(c);
        }
    }
    // Disc order, which is the order the decrypted stream holds them in.
    let first = |c: &Pgc| c.cells.iter().map(|cell| cell.first_sector).min().unwrap_or(u32::MAX);
    if kept.iter().all(|c| !c.cells.is_empty()) {
        kept.sort_by_key(|c| first(c));
    } else {
        // Without cell tables keep the IFO's own order.
        let pos = |c: &Pgc| chains.iter().position(|x| std::ptr::eq(x, c)).unwrap_or(usize::MAX);
        kept.sort_by_key(|c| pos(c));
    }
    kept
}

#[derive(Debug, Clone)]
pub struct DiscScan {
    pub label: String,
    pub encrypted: bool,
    pub title_sets: Vec<TitleSet>,
    pub identity: crate::identity::DiscIdentity,
}

/// Group `VTS_nn_m.VOB` files into title sets, in part order, dropping menus (`_0`).
pub fn group_title_sets(files: &[DirEntry]) -> Vec<(u32, Vec<DirEntry>)> {
    let re = Regex::new(r"(?i)^VTS_(\d{2})_(\d)\.VOB$").unwrap();
    let mut groups: std::collections::BTreeMap<u32, Vec<(u32, DirEntry)>> = Default::default();
    for f in files {
        let Some(c) = re.captures(&f.name) else { continue };
        let (n, part): (u32, u32) = (c[1].parse().unwrap(), c[2].parse().unwrap());
        if part == 0 || f.size == 0 {
            continue;
        }
        groups.entry(n).or_default().push((part, f.clone()));
    }
    groups
        .into_iter()
        .map(|(n, mut parts)| {
            parts.sort_by_key(|(p, _)| *p);
            (n, parts.into_iter().map(|(_, e)| e).collect())
        })
        .collect()
}

/// Read the disc's filesystem and IFOs. Retries a few times, because a freshly inserted
/// disc often answers "nothing here" until it has finished spinning up.
pub fn scan(css: &mut DvdCss, log: &mut dyn FnMut(String)) -> Result<DiscScan> {
    let mut listing = None;
    for attempt in 1..=6 {
        listing = list_video_ts(&mut |lba| css.read_plain_sector(lba));
        if listing.is_some() {
            break;
        }
        log(format!("no VIDEO_TS yet (attempt {attempt}/6) - waiting for the disc to spin up"));
        std::thread::sleep(Duration::from_secs(5));
    }
    let Some((volume, files)) = listing else {
        bail!("no VIDEO_TS found - this may not be a video DVD, or the disc is unreadable");
    };

    let mut title_sets = Vec::new();
    for (number, vobs) in group_title_sets(&files) {
        let ifo_name = format!("VTS_{number:02}_0.IFO");
        let info = files
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(&ifo_name))
            .and_then(|f| {
                let mut data = Vec::with_capacity(f.size as usize);
                for i in 0..f.sectors() {
                    data.extend(css.read_plain_sector(f.lba + i)?);
                }
                parse_vts_ifo(&data)
            })
            .unwrap_or_default();
        title_sets.push(TitleSet { number, vobs, info });
    }
    let identity = crate::identity::read_identity(&mut |lba| css.read_plain_sector(lba), &files);
    Ok(DiscScan { label: volume.label, encrypted: css.is_scrambled(), title_sets, identity })
}

/// Longest wins; among titles within 2% of the longest, widescreen wins (old discs carry
/// the film twice and the 4:3 copy is cropped); then the larger. Falls back to size when
/// the IFOs said nothing.
pub fn choose_feature(sets: &[TitleSet]) -> Option<usize> {
    // Obfuscated discs (Disney, Sony) carry decoy titles whose IFO claims a long running
    // time over a few hundred MB - an impossible bitrate for DVD video. Ignore those.
    let real = genuine(sets);
    let plausible: Vec<usize> = (0..sets.len()).filter(|&i| real[i]).collect();
    let candidates = if plausible.is_empty() { (0..sets.len()).collect() } else { plausible };

    let longest = candidates.iter().map(|&i| sets[i].duration()).fold(0.0, f64::max);
    if longest <= 0.0 {
        return candidates.into_iter().max_by_key(|&i| sets[i].size_bytes());
    }
    let contenders: Vec<usize> = candidates.into_iter().filter(|&i| sets[i].duration() >= longest * 0.98).collect();
    let wide: Vec<usize> = contenders.iter().copied().filter(|&i| sets[i].info.widescreen).collect();
    let pool = if wide.is_empty() { contenders } else { wide };
    pool.into_iter().max_by(|&a, &b| {
        sets[a].duration().total_cmp(&sets[b].duration()).then(sets[a].size_bytes().cmp(&sets[b].size_bytes()))
    })
}

/// How much of a title set's main chain plays in disc order: 1.0 when every cell follows
/// the one before it on the disc.
pub fn disc_order(ts: &TitleSet) -> f64 {
    let Some(main) = ts.info.main_chain() else { return 0.0 };
    let steps: Vec<bool> = main.cells.windows(2).map(|w| w[1].first_sector > w[0].first_sector).collect();
    if steps.is_empty() { 1.0 } else { steps.iter().filter(|&&up| up).count() as f64 / steps.len() as f64 }
}

/// Title sets that are copies of another's video with a scrambled playback order - Disney's
/// protection (Wall-E carries eleven, all pointing at the same 5.86 GB). Title sets whose
/// VOBs start at the same sector share their video; of each such group only the one that
/// plays it most nearly in disc order is real.
pub fn decoy_copies(sets: &[TitleSet]) -> Vec<bool> {
    let start = |t: &TitleSet| t.vobs.first().filter(|v| v.size > 0).map(|v| v.lba);
    let mut decoy = vec![false; sets.len()];
    for (i, t) in sets.iter().enumerate() {
        let Some(lba) = start(t) else { continue };
        let group: Vec<usize> = (0..sets.len()).filter(|&j| start(&sets[j]) == Some(lba)).collect();
        if group.len() < 2 {
            continue;
        }
        // Best order wins; ties go to the lowest-numbered title set.
        let best = group
            .iter()
            .copied()
            .max_by(|&a, &b| disc_order(&sets[a]).total_cmp(&disc_order(&sets[b])).then(b.cmp(&a)));
        decoy[i] = best != Some(i);
    }
    decoy
}

/// Title sets worth offering: not an impossible-bitrate decoy, not a scrambled copy.
pub fn genuine(sets: &[TitleSet]) -> Vec<bool> {
    let copies = decoy_copies(sets);
    sets.iter().zip(copies).map(|(t, copy)| is_plausible(t) && !copy).collect()
}

/// Average bitrate in megabits per second, if the IFO gave a duration.
pub fn bitrate_mbps(ts: &TitleSet) -> Option<f64> {
    let d = ts.duration();
    (d > 0.0).then(|| ts.size_bytes() as f64 * 8.0 / d / 1e6)
}

/// DVD video runs ~3-10 Mbit/s. Below 1 Mbit/s over more than a few minutes is a decoy or
/// a still-image loop, not a programme.
pub fn is_plausible(ts: &TitleSet) -> bool {
    match bitrate_mbps(ts) {
        Some(rate) => ts.duration() < 300.0 || rate >= 1.0,
        None => true,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ExtractResult {
    pub sectors: u64,
    pub bad_sectors: u64,
}

const CHUNK: usize = 512; // 1 MB per read

/// Decrypt a title set into one continuous program stream.
pub fn extract(
    css: &mut DvdCss,
    ts: &TitleSet,
    dest: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, u64, u64),
) -> Result<ExtractResult> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut out = BufWriter::with_capacity(4 << 20, File::create(dest)?);
    let total = ts.sectors();
    let (mut done, mut bad) = (0u64, 0u64);
    let mut buf = vec![0u8; CHUNK * SECTOR_SIZE];

    for vob in &ts.vobs {
        css.seek(vob.lba, SEEK_KEY)?; // derives this VOB's title key
        let end = vob.lba + vob.sectors();
        let mut pos = vob.lba;
        while pos < end {
            if cancel.load(Ordering::Relaxed) {
                bail!("cancelled");
            }
            let want = CHUNK.min((end - pos) as usize);
            let ok =
                css.seek(pos, NOFLAGS).is_ok() && matches!(css.read(&mut buf, want, READ_DECRYPT), Ok(n) if n == want);
            if ok {
                out.write_all(&buf[..want * SECTOR_SIZE])?;
            } else {
                // Narrow the failure down one sector at a time, blanking only what fails.
                let mut one = vec![0u8; SECTOR_SIZE];
                for i in 0..want as u32 {
                    let good =
                        css.seek(pos + i, NOFLAGS).is_ok() && matches!(css.read(&mut one, 1, READ_DECRYPT), Ok(1));
                    if !good {
                        one.fill(0);
                        bad += 1;
                    }
                    out.write_all(&one)?;
                }
            }
            pos += want as u32;
            done += want as u64;
            progress(done, total, bad);
        }
    }
    out.flush()?;
    Ok(ExtractResult { sectors: done, bad_sectors: bad })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, size: u64) -> DirEntry {
        DirEntry { name: name.into(), lba: 0, size, is_dir: false }
    }

    fn set(n: u32, minutes: f64, wide: bool, size: u64) -> TitleSet {
        TitleSet {
            number: n,
            // Each title set its own video, as on an ordinary disc.
            vobs: vec![DirEntry { lba: n * 100_000, ..entry("VTS_01_1.VOB", size) }],
            info: TitleSetInfo {
                widescreen: wide,
                chains: vec![Pgc { duration: minutes * 60.0, ..Default::default() }],
                ..Default::default()
            },
        }
    }

    #[test]
    fn groups_parts_in_order_and_drops_menus() {
        let files = vec![
            entry("VTS_01_2.VOB", 10),
            entry("VTS_01_0.VOB", 10),
            entry("VTS_01_1.VOB", 10),
            entry("VTS_02_1.VOB", 10),
            entry("VTS_01_0.IFO", 10),
        ];
        let g = group_title_sets(&files);
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].1.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["VTS_01_1.VOB", "VTS_01_2.VOB"]);
    }

    #[test]
    fn longest_wins() {
        let sets = vec![set(1, 20.0, true, 900), set(2, 120.0, true, 100)];
        assert_eq!(choose_feature(&sets), Some(1));
    }

    #[test]
    fn widescreen_beats_pan_and_scan_of_same_length() {
        let sets = vec![set(1, 120.0, false, 999), set(2, 119.5, true, 100)];
        assert_eq!(choose_feature(&sets), Some(1));
    }

    #[test]
    fn decoy_with_impossible_bitrate_is_skipped() {
        // The Avengers disc: VTS_18 claimed 157 min in 0.24 GB; the real film was 137 min.
        let sets = vec![set(18, 157.0, true, 240_000_000), set(7, 137.0, true, 6_080_000_000)];
        assert_eq!(choose_feature(&sets), Some(1));
    }

    #[test]
    fn episodes_stored_as_separate_chains_count_in_full() {
        // Little Britain S1 disc 2: VTS_02 = four 28-min chains, 3.9 GB, no "play all";
        // VTS_04 = a 36-min extra. The episodes must win and read as 113 min.
        let chain = |m: f64| Pgc { duration: m * 60.0, chapters: vec![0.0, 300.0], ..Default::default() };
        let mut eps = set(2, 0.0, true, 3_900_000_000);
        eps.info.chains = vec![chain(28.5), chain(28.0), chain(28.4), chain(28.4)];
        let extra = set(4, 36.3, true, 2_300_000_000);
        assert!((eps.duration() / 60.0 - 113.3).abs() < 0.1);
        assert_eq!(eps.episode_lengths().len(), 4);
        assert_eq!(eps.chapters()[2], 28.5 * 60.0);
        assert_eq!(choose_feature(&[extra.clone(), eps]), Some(1));
        // An ordinary film's alternate chains (same cells, sane bitrate) are not summed.
        let mut film = set(1, 120.0, true, 5_000_000_000);
        film.info.chains.push(Pgc { duration: 118.0 * 60.0, ..Default::default() });
        assert_eq!(film.duration(), 120.0 * 60.0);
        assert!(extra.episode_lengths().is_empty());
    }

    #[test]
    fn scrambled_copies_of_the_same_video_are_decoys() {
        // Wall-E: every title set points at the same VOBs; only VTS_09 plays them in order.
        use crate::ifo::Cell;
        let film = |n: u32, minutes: f64, order: &[u32]| {
            let mut t = set(n, minutes, true, 5_860_000_000);
            for v in &mut t.vobs {
                v.lba = 7329;
            }
            t.info.chains[0].cells =
                order.iter().map(|&s| Cell { first_sector: s, last_sector: s + 9, duration: 1.0 }).collect();
            t
        };
        let sets = vec![
            film(3, 96.0, &[0, 10, 30, 20, 40]),
            film(7, 103.0, &[0, 30, 10, 20, 40]),
            film(9, 93.4, &[0, 10, 20, 30, 40]),
            film(13, 95.9, &[0, 20, 10, 30, 40]),
        ];
        assert_eq!(decoy_copies(&sets), vec![true, true, false, true]);
        assert_eq!(choose_feature(&sets), Some(2));
    }

    #[test]
    fn chains_that_reuse_episode_video_are_counted_once() {
        // Little Britain S2 disc 1: six episodes, character compilations cut from them,
        // then the six episodes again - 454 min of chains, 167 min of video.
        use crate::ifo::Cell;
        let chain = |minutes: f64, sectors: &[u32]| Pgc {
            duration: minutes * 60.0,
            cells: sectors.iter().map(|&s| Cell { first_sector: s, last_sector: s + 99, duration: 0.0 }).collect(),
            ..Default::default()
        };
        let episodes = [(28.4, [0, 100]), (28.3, [200, 300]), (28.2, [900, 400]), (27.8, [500, 600])];
        let mut ts = set(1, 0.0, true, 7_600_000_000);
        ts.info.chains = episodes.iter().map(|(m, c)| chain(*m, c)).collect();
        ts.info.chains.push(chain(10.5, &[1000, 100, 300, 1100])); // a compilation: own intro, reused sketches
        ts.info.chains.extend(episodes.iter().map(|(m, c)| chain(*m, c))); // the duplicate set
        assert!((ts.duration() / 60.0 - 112.7).abs() < 0.01, "{}", ts.duration() / 60.0);
        // Disc order: the third episode's first cell (900) is a late intro, but it starts at 400.
        assert_eq!(
            ts.episode_lengths().iter().map(|d| (d / 60.0 * 10.0).round()).collect::<Vec<_>>(),
            vec![284.0, 283.0, 282.0, 278.0]
        );
    }
}
