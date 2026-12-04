//! AccurateRip: proof that a CD rip is bit-perfect.
//!
//! Thousands of people rip the same discs and submit a checksum per track. If ours matches,
//! the rip is identical to theirs - not "probably fine", identical. The checksums assume
//! the drive's *read offset* (a fixed shift of a few samples, different per drive model)
//! has been corrected, so the offset is found by searching for the shift that makes a
//! track match, then applied to every track.
//!
//! Only the disc's track layout is sent (three IDs derived from the TOC).

use anyhow::Result;

use crate::cd::Toc;

/// Stereo samples per CD sector.
pub const SAMPLES_PER_SECTOR: usize = 588;
/// The first and last tracks skip 5 sectors at their outer ends: drives disagree there.
const SKIP: usize = 5 * SAMPLES_PER_SECTOR;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub confidence: u8,
    pub crc: u32,
}

/// Per track (0-based), every checksum the database holds for it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Database {
    pub tracks: Vec<Vec<Entry>>,
}

impl Database {
    /// The confidence of a database entry equal to either checksum, if any.
    pub fn matches(&self, track: usize, v1: u32, v2: u32) -> Option<u8> {
        self.tracks.get(track)?.iter().filter(|e| e.crc == v1 || e.crc == v2).map(|e| e.confidence).max()
    }
    pub fn knows(&self, track: usize) -> bool {
        self.tracks.get(track).is_some_and(|t| !t.is_empty())
    }
}

/// The disc's three AccurateRip IDs and its database path.
pub fn disc_ids(toc: &Toc) -> (u32, u32, u32) {
    let audio = toc.audio_tracks();
    let leadout = audio.last().map_or(0, |t| t.start + t.sectors);
    let mut id1: u32 = 0;
    let mut id2: u32 = 0;
    for (i, t) in audio.iter().enumerate() {
        id1 = id1.wrapping_add(t.start);
        id2 = id2.wrapping_add(t.start.max(1).wrapping_mul(i as u32 + 1));
    }
    id1 = id1.wrapping_add(leadout);
    id2 = id2.wrapping_add(leadout.wrapping_mul(audio.len() as u32 + 1));
    (id1, id2, cddb_id(toc))
}

/// The old freedb/CDDB disc ID, which AccurateRip also keys on.
pub fn cddb_id(toc: &Toc) -> u32 {
    let audio = toc.audio_tracks();
    let digits = |mut n: u32| {
        let mut s = 0;
        while n > 0 {
            s += n % 10;
            n /= 10;
        }
        s
    };
    let n: u32 = audio.iter().map(|t| digits((t.start + 150) / 75)).sum();
    let leadout = audio.last().map_or(0, |t| t.start + t.sectors);
    let first = audio.first().map_or(0, |t| t.start);
    let length = (leadout + 150) / 75 - (first + 150) / 75;
    ((n % 255) << 24) | (length << 8) | audio.len() as u32
}

pub fn url(toc: &Toc) -> String {
    let (id1, id2, cddb) = disc_ids(toc);
    format!(
        "http://www.accuraterip.com/accuraterip/{:x}/{:x}/{:x}/dBAR-{:03}-{id1:08x}-{id2:08x}-{cddb:08x}.bin",
        id1 & 0xF,
        (id1 >> 4) & 0xF,
        (id1 >> 8) & 0xF,
        toc.audio_tracks().len()
    )
}

/// The `.bin` response: one block per pressing/submission group - a 13-byte header (track
/// count, the three IDs) then 9 bytes per track (confidence, CRC, offset-finding CRC).
pub fn parse(data: &[u8], tracks: usize) -> Database {
    let mut db = Database { tracks: vec![Vec::new(); tracks] };
    let mut pos = 0;
    while pos + 13 <= data.len() {
        let count = data[pos] as usize;
        pos += 13;
        for t in 0..count {
            let Some(e) = data.get(pos..pos + 9) else { return db };
            pos += 9;
            let crc = u32::from_le_bytes([e[1], e[2], e[3], e[4]]);
            if t < tracks && e[0] > 0 {
                db.tracks[t].push(Entry { confidence: e[0], crc });
            }
        }
    }
    db
}

/// Fetch the database entry for this disc. `Ok(None)`: nobody has submitted it.
pub fn lookup(toc: &Toc) -> Result<Option<Database>> {
    let agent: ureq::Agent =
        ureq::Agent::config_builder().timeout_global(Some(std::time::Duration::from_secs(20))).build().into();
    match agent.get(&url(toc)).call() {
        Ok(mut r) => {
            let bytes = r.body_mut().with_config().limit(1024 * 1024).read_to_vec()?;
            let db = parse(&bytes, toc.audio_tracks().len());
            Ok(db.tracks.iter().any(|t| !t.is_empty()).then_some(db))
        }
        Err(ureq::Error::StatusCode(404)) => Ok(None),
        Err(e) => Err(anyhow::anyhow!("AccurateRip lookup failed: {e}")),
    }
}

/// Samples as AccurateRip sees them: each stereo pair one little-endian u32.
pub fn samples(pcm: &[u8]) -> Vec<u32> {
    pcm.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
}

/// The range of sample indices that count towards a track's checksum.
fn checked_range(len: usize, first: bool, last: bool) -> (usize, usize) {
    let start = if first { SKIP - 1 } else { 0 };
    let end = if last { len.saturating_sub(SKIP) } else { len };
    (start.min(end), end)
}

/// AccurateRip v1 and v2 checksums of one track's samples.
pub fn checksums(track: &[u32], first: bool, last: bool) -> (u32, u32) {
    let (start, end) = checked_range(track.len(), first, last);
    let (mut v1, mut v2) = (0u32, 0u32);
    for (i, &s) in track.iter().enumerate().take(end).skip(start) {
        let product = s as u64 * (i as u64 + 1);
        v1 = v1.wrapping_add(product as u32);
        v2 = v2.wrapping_add(product as u32).wrapping_add((product >> 32) as u32);
    }
    (v1, v2)
}

/// Find the read offset (the one with the most agreeing submissions): `padded` holds the track with `margin` extra samples read on each
/// side. Returns the shift (in samples, within +/- margin) whose v1 checksum matches the
/// database, trying them all in one pass: moving the window one sample along changes the
/// sum by a closed-form amount, so each offset costs O(1) after the first.
pub fn find_offset(
    padded: &[u32],
    margin: usize,
    len: usize,
    first: bool,
    last: bool,
    wanted: &[Entry],
) -> Option<i32> {
    if wanted.is_empty() || padded.len() < len + 2 * margin {
        return None;
    }
    let (a, b) = checked_range(len, first, last);
    let at = |p: usize, k: usize| padded[p + k];
    // Window starting at p = margin + offset, beginning with offset = -margin (p = 0).
    let mut c: u32 = 0;
    let mut s: u32 = 0;
    for k in a..b {
        c = c.wrapping_add(at(0, k).wrapping_mul(k as u32 + 1));
        s = s.wrapping_add(at(0, k));
    }
    // Several offsets can match (rips from other drives, uncorrected); the one the most
    // people agree on is the true one.
    let mut best: Option<(u8, i32)> = None;
    for p in 0..=2 * margin {
        if let Some(conf) = wanted.iter().filter(|e| e.crc == c).map(|e| e.confidence).max()
            && best.is_none_or(|(b, _)| conf > b)
        {
            best = Some((conf, p as i32 - margin as i32));
        }
        if p == 2 * margin {
            break;
        }
        // Slide one sample: C' = C - s[p+a](a+1) + s[p+b](b+1) - (S - s[p+a] + s[p+b]).
        let (out, inn) = (at(p, a), at(p, b));
        c = c.wrapping_sub(out.wrapping_mul(a as u32 + 1)).wrapping_add(inn.wrapping_mul(b as u32 + 1));
        s = s.wrapping_sub(out).wrapping_add(inn);
        c = c.wrapping_sub(s);
    }
    best.map(|(_, offset)| offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cd::Track;

    fn noise(n: usize, seed: u32) -> Vec<u32> {
        let mut x = seed;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x
            })
            .collect()
    }

    #[test]
    fn finds_the_drive_offset_by_sliding_the_checksum() {
        let len = 50_000;
        let margin = 2 * SAMPLES_PER_SECTOR;
        let disc = noise(len + 2 * margin, 7);
        // The "true" track starts 6 samples later than where the drive put it.
        for (first, last) in [(false, false), (true, false), (false, true)] {
            let truth = &disc[margin + 6..margin + 6 + len];
            let (v1, _) = checksums(truth, first, last);
            let db = [Entry { confidence: 5, crc: v1 }];
            assert_eq!(find_offset(&disc, margin, len, first, last, &db), Some(6));
            let truth = &disc[margin - 667..margin - 667 + len];
            let db = [Entry { confidence: 5, crc: checksums(truth, first, last).0 }];
            assert_eq!(find_offset(&disc, margin, len, first, last, &db), Some(-667));
        }
    }

    #[test]
    fn checksums_skip_the_outer_sectors_of_first_and_last_tracks() {
        let t = noise(20_000, 3);
        let mut damaged = t.clone();
        damaged[100] ^= 1; // inside the first track's skipped lead
        assert_eq!(checksums(&t, true, false), checksums(&damaged, true, false));
        assert_ne!(checksums(&t, false, false), checksums(&damaged, false, false));
    }

    #[test]
    fn parses_database_blocks() {
        let mut bin = vec![2u8];
        bin.extend([0u8; 12]);
        bin.extend([12, 0x78, 0x56, 0x34, 0x12, 0, 0, 0, 0]);
        bin.extend([0, 1, 0, 0, 0, 0, 0, 0, 0]); // confidence 0: ignored
        bin.push(2);
        bin.extend([0u8; 12]);
        bin.extend([3, 1, 0, 0, 0, 0, 0, 0, 0]);
        bin.extend([4, 2, 0, 0, 0, 0, 0, 0, 0]);
        let db = parse(&bin, 2);
        assert_eq!(db.matches(0, 0x1234_5678, 0), Some(12));
        assert_eq!(db.matches(0, 1, 9), Some(3));
        assert_eq!(db.matches(1, 1, 2), Some(4));
        assert!(!db.knows(5));
    }

    #[test]
    fn disc_ids_and_url_follow_the_scheme() {
        let starts = [0u32, 10_000, 25_000];
        let tracks = starts
            .iter()
            .enumerate()
            .map(|(i, &s)| Track {
                number: i as u32 + 1,
                start: s,
                sectors: starts.get(i + 1).copied().unwrap_or(40_000) - s,
                audio: true,
            })
            .collect();
        let toc = Toc { tracks, leadout: 40_000 };
        let (id1, id2, _) = disc_ids(&toc);
        assert_eq!(id1, 75_000);
        assert_eq!(id2, 1 + 20_000 + 75_000 + 160_000);
        assert!(url(&toc).contains(&format!("dBAR-003-{id1:08x}-{id2:08x}-")));
        // CDDB: track seconds 2, 135, 335 -> digit sums 2+9+11 = 22; length 535-2 = 533 s.
        assert_eq!(cddb_id(&toc), (22 << 24) | (533 << 8) | 3);
    }
}
