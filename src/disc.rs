//! Scanning a DVD into title sets, choosing the feature, and decrypting a title set to a
//! single program stream on disk.
//!
//! Two rules that are easy to get silently wrong:
//! * a keyed seek (`SEEK_KEY`) at each VOB's first sector, or the output plays as noise;
//! * unreadable sectors are zero-filled, never skipped, so the stream stays aligned and a
//!   bad sector costs a glitch rather than the rest of the title;
//! * damage is skipped over first and revisited at the end, so a scratch cannot stall the
//!   copy for hours on the drive's retries (see `extract_ranges`).

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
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

/// How far a copy has got, for the progress bar.
#[derive(Debug, Clone, Copy)]
pub struct Progress {
    /// Sectors through the title (first pass) or through the damage (second pass).
    pub done: u64,
    pub total: u64,
    /// Sectors blanked so far: on the first pass, damage skipped to come back to.
    pub bad: u64,
    /// The second pass: going back over damaged patches to recover their edges.
    pub rescuing: bool,
}

/// Where sectors come from: the disc through libdvdcss, or a fake in tests.
pub trait Sectors {
    /// Derive the title key for the VOB starting at `lba`.
    fn rekey(&mut self, lba: u32) -> bool;
    /// Read and decrypt `n` sectors at `lba` into `buf`, all or nothing.
    fn read(&mut self, lba: u32, n: u32, buf: &mut [u8]) -> bool;
}

impl Sectors for DvdCss {
    fn rekey(&mut self, lba: u32) -> bool {
        self.seek(lba, SEEK_KEY).is_ok()
    }
    fn read(&mut self, lba: u32, n: u32, buf: &mut [u8]) -> bool {
        self.seek(lba, NOFLAGS).is_ok()
            && matches!(DvdCss::read(self, buf, n as usize, READ_DECRYPT), Ok(r) if r == n as usize)
    }
}

/// 1 MB per read.
const CHUNK: u32 = 512;
/// The most a failed read skips over on the first pass (32 MB, under a minute of video).
const MAX_SKIP: u32 = 16_384;
/// Read size on the second pass, before falling back to single sectors.
const BLOCK: u32 = 32;
/// Bad sectors in a row before the second pass stops working into a patch from that side.
const GIVE_UP: u32 = 3;
/// Failed reads the second pass may spend across the whole title: on a damaged disc each
/// costs the drive about 7 s of retrying, so this bounds the pass to ~20 minutes.
const RESCUE_FAILS: u32 = 160;
/// ...but every patch gets at least this many.
const MIN_SHARE: u32 = 12;
/// Patches smaller than this are left blank rather than probed further.
const MIN_PROBE: u32 = 64;

/// One patch's share of failed reads on the second pass.
struct Rescue {
    budget: u32,
    fails: u32,
}

impl Rescue {
    fn spent(&self) -> bool {
        self.fails >= self.budget
    }

    fn read(&mut self, css: &mut impl Sectors, lba: u32, n: u32, buf: &mut [u8]) -> bool {
        let ok = css.read(lba, n, buf);
        self.fails += u32::from(!ok);
        ok
    }

    /// Read inwards from both edges of `[lo, hi)` until sectors stop reading; returns what
    /// is still blank.
    #[allow(clippy::too_many_arguments)]
    fn trim(
        &mut self,
        css: &mut impl Sectors,
        out: &mut BufWriter<File>,
        g: &Span,
        mut lo: u32,
        mut hi: u32,
        buf: &mut [u8],
        one: &mut [u8],
        bad: &mut u64,
        cancel: &AtomicBool,
    ) -> Result<(u32, u32)> {
        // Forwards from the leading edge.
        let mut misses = 0;
        while lo < hi && misses < GIVE_UP && !self.spent() {
            if cancel.load(Ordering::Relaxed) {
                bail!("cancelled");
            }
            let n = BLOCK.min(hi - lo);
            if self.read(css, lo, n, buf) {
                *bad -= put(out, g, lo, &buf[..n as usize * SECTOR_SIZE])?;
                lo += n;
                misses = 0;
            } else {
                let stop = lo + n;
                while lo < stop && misses < GIVE_UP && !self.spent() {
                    if self.read(css, lo, 1, one) {
                        *bad -= put(out, g, lo, one)?;
                        misses = 0;
                    } else {
                        misses += 1;
                    }
                    lo += 1;
                }
            }
        }
        // Backwards from the trailing edge.
        let mut misses = 0;
        while lo < hi && misses < GIVE_UP && !self.spent() {
            if cancel.load(Ordering::Relaxed) {
                bail!("cancelled");
            }
            let n = BLOCK.min(hi - lo);
            if self.read(css, hi - n, n, buf) {
                *bad -= put(out, g, hi - n, &buf[..n as usize * SECTOR_SIZE])?;
                hi -= n;
                misses = 0;
            } else {
                let stop = hi - n;
                while hi > stop && misses < GIVE_UP && !self.spent() {
                    if self.read(css, hi - 1, 1, one) {
                        *bad -= put(out, g, hi - 1, one)?;
                        misses = 0;
                    } else {
                        misses += 1;
                    }
                    hi -= 1;
                }
            }
        }
        Ok((lo, hi))
    }
}

/// A run of sectors on the disc and where it goes in the output.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Span {
    /// The first sector of the VOB it lies in, which keys the decryption.
    key: u32,
    lba: u32,
    len: u32,
    /// Its position in the output, in sectors.
    at: u64,
}

/// Write sectors read for `span` at their place in the output; returns how many.
fn put(out: &mut BufWriter<File>, span: &Span, lba: u32, data: &[u8]) -> Result<u64> {
    out.seek(SeekFrom::Start((span.at + (lba - span.lba) as u64) * SECTOR_SIZE as u64))?;
    out.write_all(data)?;
    Ok((data.len() / SECTOR_SIZE) as u64)
}

/// The whole title set, VOB by VOB, laid end to end.
fn title_spans(ts: &TitleSet) -> Vec<Span> {
    let mut at = 0;
    ts.vobs
        .iter()
        .map(|v| {
            let span = Span { key: v.lba, lba: v.lba, len: v.sectors(), at };
            at += v.sectors() as u64;
            span
        })
        .collect()
}

/// Decrypt a title set into one continuous program stream.
pub fn extract(
    css: &mut impl Sectors,
    ts: &TitleSet,
    dest: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Result<ExtractResult> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let spans = title_spans(ts);
    let file = File::create(dest)?;
    // Zero-filled to full size up front: whatever is never read stays blank.
    file.set_len(spans.iter().map(|s| s.len as u64).sum::<u64>() * SECTOR_SIZE as u64)?;
    copy_spans(css, &spans, file, cancel, progress)
}

/// Runs of blank (all-zero) sectors in a stream, as (first sector, count). A real DVD
/// sector never is all zeros - each starts with a pack header - so these are exactly the
/// sectors an earlier copy could not read.
pub fn blank_runs(path: &Path) -> Result<Vec<(u64, u64)>> {
    use std::io::Read;
    let mut file = std::io::BufReader::with_capacity(8 << 20, File::open(path)?);
    let mut sector = vec![0u8; SECTOR_SIZE];
    let (mut runs, mut i, mut start) = (Vec::new(), 0u64, None);
    while file.read_exact(&mut sector).is_ok() {
        let blank = sector.iter().all(|&b| b == 0);
        match (blank, start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => {
                runs.push((s, i - s));
                start = None;
            }
            _ => {}
        }
        i += 1;
    }
    if let Some(s) = start {
        runs.push((s, i - s));
    }
    Ok(runs)
}

/// Where blank output runs lie on the disc, split at VOB boundaries.
fn spans_for(ts: &TitleSet, runs: &[(u64, u64)]) -> Vec<Span> {
    let mut spans = Vec::new();
    for v in title_spans(ts) {
        let (v_start, v_end) = (v.at, v.at + v.len as u64);
        for &(s, n) in runs {
            let (a, b) = (s.max(v_start), (s + n).min(v_end));
            if a < b {
                spans.push(Span { key: v.key, lba: v.lba + (a - v_start) as u32, len: (b - a) as u32, at: a });
            }
        }
    }
    spans
}

/// Re-read only the sectors an earlier copy left blank (after the disc has been cleaned,
/// say), writing them into the kept stream in place. Minutes rather than a full rip.
pub fn mend(
    css: &mut impl Sectors,
    ts: &TitleSet,
    stream: &Path,
    runs: &[(u64, u64)],
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Result<ExtractResult> {
    let file = std::fs::OpenOptions::new().write(true).open(stream)?;
    let r = copy_spans(css, &spans_for(ts, runs), file, cancel, progress)?;
    Ok(ExtractResult { sectors: title_spans(ts).iter().map(|s| s.len as u64).sum(), bad_sectors: r.bad_sectors })
}

/// Copy each span into the (already full-size, zero-filled) output, like a data-recovery
/// tool: a scratch must not stall the copy, because on a damaged disc every failed read can
/// take the drive many seconds of retrying. So the first pass skips over damage (further
/// each time a read in a row fails), leaves it blank and carries on. The second pass goes
/// back to each blank patch and reads inwards from both edges until the sectors stop
/// reading, so only the core of a scratch stays blank. Blanks keep the stream aligned: a
/// glitch, not a lost title.
fn copy_spans(
    css: &mut impl Sectors,
    spans: &[Span],
    file: File,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Result<ExtractResult> {
    let mut out = BufWriter::with_capacity(4 << 20, file);
    let total: u64 = spans.iter().map(|r| r.len as u64).sum();
    let mut buf = vec![0u8; CHUNK as usize * SECTOR_SIZE];
    let mut gaps: Vec<Span> = Vec::new();
    let (mut done, mut bad) = (0u64, 0u64);
    let check = |cancel: &AtomicBool| if cancel.load(Ordering::Relaxed) { bail!("cancelled") } else { Ok(()) };

    let mut keyed_for = None;
    for span in spans {
        let end = span.lba + span.len;
        let mut pos = span.lba;
        let mut skip = CHUNK;
        if keyed_for != Some(span.key) {
            keyed_for = css.rekey(span.key).then_some(span.key); // this VOB's title key
        }
        while pos < end {
            check(cancel)?;
            let want = CHUNK.min(end - pos);
            let n = if keyed_for.is_some() && css.read(pos, want, &mut buf) {
                put(&mut out, span, pos, &buf[..want as usize * SECTOR_SIZE])?;
                skip = CHUNK;
                want
            } else {
                // Left as it is: zeros.
                let n = skip.min(end - pos);
                match gaps.last_mut() {
                    Some(g) if g.key == span.key && g.lba + g.len == pos => g.len += n,
                    _ => gaps.push(Span { key: span.key, lba: pos, len: n, at: span.at + (pos - span.lba) as u64 }),
                }
                bad += n as u64;
                skip = (skip * 2).min(MAX_SKIP);
                n
            };
            pos += n;
            done += n as u64;
            progress(Progress { done, total, bad, rescuing: false });
        }
    }

    // Second pass: work into each patch. Damage is often patchy - clusters of bad sectors
    // with good ones between - so after trimming a patch from both edges its middle is
    // probed too, and whatever reads splits it into smaller patches to trim in turn.
    // Failed reads are what cost time, so they are rationed, each patch getting its share.
    let damaged = bad;
    let mut one = vec![0u8; SECTOR_SIZE];
    for g in &gaps {
        if !css.rekey(g.key) {
            continue;
        }
        let share = (RESCUE_FAILS as u64 * g.len as u64 / damaged.max(1)) as u32;
        let mut r = Rescue { budget: share.max(MIN_SHARE), fails: 0 };
        let mut todo = vec![(g.lba, g.lba + g.len)];
        while let Some((lo, hi)) = todo.pop() {
            if r.spent() {
                break;
            }
            let (lo, hi) = r.trim(css, &mut out, g, lo, hi, &mut buf, &mut one, &mut bad, cancel)?;
            if hi - lo < MIN_PROBE || r.spent() {
                continue;
            }
            let mid = lo + (hi - lo) / 2;
            let n = BLOCK.min(hi - mid);
            check(cancel)?;
            if r.read(css, mid, n, &mut buf) {
                bad -= put(&mut out, g, mid, &buf[..n as usize * SECTOR_SIZE])?;
                todo.push((mid + n, hi));
                todo.push((lo, mid));
            } else {
                todo.push((mid + 1, hi));
                todo.push((lo, mid));
            }
            progress(Progress { done: damaged - bad, total: damaged, bad, rescuing: true });
        }
        progress(Progress { done: damaged - bad, total: damaged, bad, rescuing: true });
    }
    out.flush()?;
    Ok(ExtractResult { sectors: done, bad_sectors: bad })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A disc whose sectors hold their own LBA, with some that never read.
    struct Fake {
        bad: Vec<(u32, u32)>,
        reads: u32,
    }

    impl Sectors for Fake {
        fn rekey(&mut self, _: u32) -> bool {
            true
        }
        fn read(&mut self, lba: u32, n: u32, buf: &mut [u8]) -> bool {
            self.reads += 1;
            if (lba..lba + n).any(|s| self.bad.iter().any(|&(a, b)| (a..b).contains(&s))) {
                return false;
            }
            for (i, sector) in buf.chunks_mut(SECTOR_SIZE).take(n as usize).enumerate() {
                sector.fill(0);
                sector[..4].copy_from_slice(&(lba + i as u32 + 1).to_le_bytes());
            }
            true
        }
    }

    fn copy(name: &str, fake: &mut Fake, ranges: &[(u32, u32)]) -> (ExtractResult, Vec<u32>) {
        let dest = std::env::temp_dir().join(format!("discreep-extract-{}-{name}.vob", std::process::id()));
        let ts = title(ranges);
        let r = extract(fake, &ts, &dest, &AtomicBool::new(false), &mut |_| {}).unwrap();
        let data = std::fs::read(&dest).unwrap();
        let _ = std::fs::remove_file(&dest);
        // 0 marks a blanked sector; otherwise the LBA it came from, plus one.
        let tags = data.chunks(SECTOR_SIZE).map(|s| u32::from_le_bytes(s[..4].try_into().unwrap())).collect();
        (r, tags)
    }

    fn title(ranges: &[(u32, u32)]) -> TitleSet {
        let mut ts = set(1, 90.0, true, 0);
        ts.vobs = ranges
            .iter()
            .enumerate()
            .map(|(i, &(lba, n))| DirEntry {
                name: format!("VTS_01_{}.VOB", i + 1),
                lba,
                size: n as u64 * SECTOR_SIZE as u64,
                is_dir: false,
            })
            .collect();
        ts
    }

    #[test]
    fn a_cleaned_disc_mends_only_the_blanks() {
        let dest = std::env::temp_dir().join(format!("discreep-mend-{}.vob", std::process::id()));
        let ts = title(&[(0, 2000), (2600, 3000)]);
        let no = AtomicBool::new(false);
        // Scratched across the VOB boundary and further in.
        let mut dirty = Fake { bad: vec![(1900, 2000), (2600, 2700), (4000, 4100)], reads: 0 };
        let r = extract(&mut dirty, &ts, &dest, &no, &mut |_| {}).unwrap();
        assert_eq!(r.bad_sectors, 300);
        let runs = blank_runs(&dest).unwrap();
        assert_eq!(runs, vec![(1900, 200), (3400, 100)]);
        // Cleaned: every blank reads now, and only the blanks are read.
        let mut clean = Fake { bad: vec![], reads: 0 };
        let r = mend(&mut clean, &ts, &dest, &runs, &no, &mut |_| {}).unwrap();
        assert_eq!((r.sectors, r.bad_sectors), (5000, 0));
        assert!(clean.reads <= 4, "{} reads", clean.reads);
        assert!(blank_runs(&dest).unwrap().is_empty());
        let data = std::fs::read(&dest).unwrap();
        let _ = std::fs::remove_file(&dest);
        let tag = |i: usize| u32::from_le_bytes(data[i * SECTOR_SIZE..i * SECTOR_SIZE + 4].try_into().unwrap());
        assert_eq!((tag(1950), tag(2050), tag(3450)), (1951, 2651, 4051));
    }

    #[test]
    fn patchy_damage_is_recovered_from_the_middle_too() {
        // As on a real disc: bad clusters at both ends of a 20 000-sector patch, good
        // sectors between them that the edge trimming alone never reaches.
        let bad = vec![(8374, 8390), (9000, 9004), (12_000, 12_002), (28_920, 28_934)];
        let mut fake = Fake { bad: bad.clone(), reads: 0 };
        let (r, tags) = copy("patchy", &mut fake, &[(0, 40_000)]);
        let truly_bad: u64 = bad.iter().map(|&(a, b)| (b - a) as u64).sum();
        // Everything readable comes back; a little around each cluster may stay blank.
        assert!(r.bad_sectors < truly_bad + 200, "{} blank, {truly_bad} truly bad", r.bad_sectors);
        assert_eq!(tags[20_000], 20_001);
        assert_eq!(tags[9500], 9501);
    }

    #[test]
    fn a_scratch_is_skipped_then_trimmed_to_its_core() {
        // A 2000-sector VOB and a 3000-sector one, with a 300-sector scratch in the second.
        let mut fake = Fake { bad: vec![(3500, 3800)], reads: 0 };
        let (r, tags) = copy("scratch", &mut fake, &[(0, 2000), (2600, 3000)]);
        assert_eq!(r.sectors, 5000);
        assert_eq!(tags.len(), 5000);
        assert_eq!(r.bad_sectors, 300);
        for (i, &t) in tags.iter().enumerate() {
            let lba = if i < 2000 { i as u32 } else { 2600 + (i as u32 - 2000) };
            let expect = if (3500..3800).contains(&lba) { 0 } else { lba + 1 };
            assert_eq!(t, expect, "output sector {i}");
        }
        // Bounded by the second pass's ration of failed reads, not by the patch's size.
        assert!(fake.reads < 300, "{} reads", fake.reads);
    }

    #[test]
    fn a_long_scratch_costs_few_failed_reads() {
        // 100 MB unreadable: skipping further each time keeps the failures down.
        let mut fake = Fake { bad: vec![(1000, 52_200)], reads: 0 };
        let (r, tags) = copy("long", &mut fake, &[(0, 60_000)]);
        assert_eq!(r.bad_sectors, 51_200);
        assert_eq!(tags[999], 1000);
        assert_eq!(tags[52_200], 52_201);
        assert!(fake.reads < 600, "{} reads", fake.reads);
    }

    #[test]
    fn scattered_bad_sectors_are_all_recovered_around() {
        let mut fake = Fake { bad: vec![(700, 701), (1500, 1502)], reads: 0 };
        let (r, tags) = copy("scattered", &mut fake, &[(0, 2048)]);
        assert_eq!(r.bad_sectors, 3);
        assert_eq!(tags.iter().filter(|&&t| t == 0).count(), 3);
        assert_eq!(tags[701], 702);
    }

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
