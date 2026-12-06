//! The rip workflow, run on a worker thread and reporting back over a channel:
//! decrypt -> probe -> choose streams -> remux -> verify -> (split into episodes).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;

use anyhow::{Context, Result, anyhow, bail};

use crate::accuraterip;
use crate::cd;
use crate::disc::{self, DiscScan, TitleSet};
use crate::dvdcss::DvdCss;
use crate::library::{self, Integrity};
use crate::media;
use crate::musicbrainz::{self, Release};
use crate::repeats;
use crate::review::SplitPlan;
use crate::split;

#[derive(Debug, Clone)]
pub struct Tools {
    pub libdvdcss: PathBuf,
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
}

#[derive(Debug, Clone)]
pub enum Target {
    Movie {
        title: String,
    },
    /// `count` 0 = work it out from the disc (program chains, then black gaps). Later
    /// title sets carry on numbering from wherever the previous one stopped.
    Episodes {
        show: String,
        season: u32,
        first_episode: u32,
        count: usize,
    },
    /// Nobody said: a film unless the video splits into three or more even episodes.
    Auto {
        name: String,
        season: u32,
        first_episode: u32,
    },
}

#[derive(Debug, Clone)]
pub struct RipItem {
    pub title_set: usize,
    pub target: Target,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub english_only: bool,
    pub keep_stream: bool,
    pub eject_when_done: bool,
    /// After splitting episodes, keep the combined video and the split plan so the breaks
    /// can be reviewed and re-cut (see `review`).
    pub keep_for_review: bool,
    /// Where the rip reads the disc's name, if it may still be being typed (or looked up)
    /// while the disc decrypts. None: the targets' names are final.
    pub name: Option<PendingName>,
}

/// A name that can change while a rip runs. Decrypting takes ~25 minutes and needs no
/// name, so a disc with a placeholder label starts at once and the name is read only when
/// the result is filed - waiting there if nobody has given one yet.
#[derive(Debug, Clone, Default)]
pub struct PendingName(Arc<std::sync::Mutex<Option<String>>>);

impl PendingName {
    pub fn set(&self, name: Option<String>) {
        if let Ok(mut g) = self.0.lock() {
            *g = name.filter(|n| !n.trim().is_empty());
        }
    }
    pub fn get(&self) -> Option<String> {
        self.0.lock().ok().and_then(|g| g.clone())
    }
}

/// `target` with its film title or show name replaced.
fn renamed(target: &Target, name: String) -> Target {
    match target.clone() {
        Target::Movie { .. } => Target::Movie { title: name },
        Target::Episodes { season, first_episode, count, .. } => {
            Target::Episodes { show: name, season, first_episode, count }
        }
        Target::Auto { season, first_episode, .. } => Target::Auto { name, season, first_episode },
    }
}

/// The name to file under: from the pending slot, waiting for one if it's empty.
fn final_target(ctx: &Ctx, item: &RipItem, options: &Options, step: &str) -> Result<Target> {
    let Some(slot) = &options.name else { return Ok(item.target.clone()) };
    let mut asked = false;
    loop {
        if let Some(name) = slot.get() {
            if asked {
                ctx.log(format!("  name given: {name}"));
            }
            return Ok(renamed(&item.target, name));
        }
        if ctx.cancel.load(Ordering::Relaxed) {
            bail!("cancelled while waiting for the disc's name");
        }
        if !asked {
            ctx.log("  decrypted - waiting for the disc's name (type it in the window)");
            asked = true;
        }
        ctx.progress(1.0, format!("{step}: decrypted - waiting for a name"));
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
}

#[derive(Debug)]
pub enum Event {
    Log(String),
    Progress {
        fraction: f32,
        label: String,
    },
    Scanned(DiscScan),
    CdScanned(CdScan),
    /// The drive's read offset was worked out; remember it.
    DriveOffset(i32),
    Done {
        ok: bool,
        summary: String,
    },
}

/// An audio CD: its tracks, and what MusicBrainz knows about it.
#[derive(Debug, Clone)]
pub struct CdScan {
    pub toc: cd::Toc,
    pub release: Option<Release>,
    /// Why there are no names, if there aren't.
    pub note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CdTrackPlan {
    pub track: cd::Track,
    pub title: String,
    pub artist: String,
}

#[derive(Debug, Clone)]
pub struct CdPlan {
    pub label: String,
    pub artist: String,
    pub album: String,
    pub year: Option<String>,
    pub disc: u32,
    pub discs: u32,
    pub release_id: Option<String>,
    pub tracks: Vec<CdTrackPlan>,
    /// The whole disc's layout: AccurateRip keys on it.
    pub toc: cd::Toc,
    /// Samples the drive reads early (+) or late (-); None = detect from AccurateRip.
    pub read_offset: Option<i32>,
    /// Read every track AccurateRip can't vouch for twice and compare.
    pub secure: bool,
}

struct Ctx<'a> {
    tx: &'a Sender<Event>,
    cancel: &'a AtomicBool,
    /// Every log line is also appended here, so a rip can be reviewed after the window closes.
    log_file: Option<PathBuf>,
}

impl Ctx<'_> {
    fn log(&self, s: impl Into<String>) {
        let s = s.into();
        if let Some(path) = &self.log_file {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(f, "{s}");
            }
        }
        let _ = self.tx.send(Event::Log(s));
    }
    fn progress(&self, fraction: f32, label: impl Into<String>) {
        let _ = self.tx.send(Event::Progress { fraction: fraction.clamp(0.0, 1.0), label: label.into() });
    }
}

/// What to treat the disc in the drive as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum DiscKind {
    /// Audio CD if the table of contents says so, otherwise DVD.
    #[default]
    Auto,
    Dvd,
    Cd,
}

pub fn run_scan(tools: Tools, drive: String, kind: DiscKind, tx: Sender<Event>, cancel: Arc<AtomicBool>) {
    let ctx = Ctx { tx: &tx, cancel: &cancel, log_file: None };
    ctx.progress(0.0, format!("Scanning {drive}..."));
    // An audio CD has no filesystem to scan - recognise it by its table of contents.
    let toc = if kind == DiscKind::Dvd { None } else { cd::CdDrive::open(&drive).and_then(|d| d.read_toc()).ok() };
    if kind == DiscKind::Cd && !toc.as_ref().is_some_and(|t| t.is_audio_cd()) {
        let _ = tx.send(Event::Done {
            ok: false,
            summary: "Scan failed: no audio CD in the drive (set Disc to Auto or DVD for a DVD)".into(),
        });
        return;
    }
    if let Some(toc) = toc
        && toc.is_audio_cd()
    {
        ctx.log(format!("{drive}: audio CD, {} tracks, {:.1} min", toc.audio_tracks().len(), toc.seconds() / 60.0));
        ctx.progress(0.5, "Looking the disc up on MusicBrainz...");
        let (release, note) = match musicbrainz::lookup(&toc) {
            Ok(Some(r)) => {
                ctx.log(format!(
                    "  MusicBrainz: {} - {} ({})",
                    r.artist,
                    r.album,
                    r.year.as_deref().unwrap_or("no year")
                ));
                (Some(r), None)
            }
            Ok(None) => (None, Some("Not in MusicBrainz - enter the names by hand.".to_string())),
            Err(e) => (None, Some(format!("{e:#} - enter the names by hand."))),
        };
        if let Some(n) = &note {
            ctx.log(format!("  {n}"));
        }
        let _ = tx.send(Event::CdScanned(CdScan { toc, release, note }));
        let _ = tx.send(Event::Done { ok: true, summary: "Scan complete".into() });
        return;
    }
    if cancel.load(Ordering::Relaxed) {
        let _ = tx.send(Event::Done { ok: false, summary: "Cancelled".into() });
        return;
    }
    let result = DvdCss::open(&tools.libdvdcss, &drive).and_then(|mut css| disc::scan(&mut css, &mut |m| ctx.log(m)));
    if cancel.load(Ordering::Relaxed) {
        let _ = tx.send(Event::Done { ok: false, summary: "Cancelled".into() });
        return;
    }
    match result {
        Ok(scan) => {
            ctx.log(format!(
                "{drive}: {} - {} title set(s), {}",
                scan.label,
                scan.title_sets.len(),
                if scan.encrypted { "CSS encrypted" } else { "not encrypted" }
            ));
            for line in scan.identity.describe() {
                ctx.log(format!("  {line}"));
            }
            let _ = tx.send(Event::Scanned(scan));
            let _ = tx.send(Event::Done { ok: true, summary: "Scan complete".into() });
        }
        Err(e) => {
            let _ = tx.send(Event::Done { ok: false, summary: format!("Scan failed: {e:#}") });
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_rip(
    tools: Tools,
    drive: String,
    library_root: PathBuf,
    scan: DiscScan,
    items: Vec<RipItem>,
    options: Options,
    tx: Sender<Event>,
    cancel: Arc<AtomicBool>,
) {
    let ctx = Ctx { tx: &tx, cancel: &cancel, log_file: log_path(&library_root, &scan.label) };
    ctx.log(format!("=== {} on {drive} ===", scan.label));
    for item in &items {
        ctx.log(format!("  plan: title set {} -> {:?}", item.title_set + 1, item.target));
    }
    let result = rip_all(&ctx, &tools, &drive, &library_root, &scan, &items, &options);
    let (ok, summary) = match result {
        Ok(lines) => (true, lines.join("\n")),
        Err(e) => (false, format!("Rip failed: {e:#}")),
    };
    if options.eject_when_done && ok {
        crate::tools::eject(&drive);
    }
    ctx.log(format!(
        "=== {} ===
{summary}",
        if ok { "finished" } else { "FAILED" }
    ));
    let _ = tx.send(Event::Done { ok, summary });
}

fn rip_all(
    ctx: &Ctx,
    tools: &Tools,
    drive: &str,
    root: &Path,
    scan: &DiscScan,
    items: &[RipItem],
    options: &Options,
) -> Result<Vec<String>> {
    let staging = root.join(".discreep-staging");
    std::fs::create_dir_all(&staging).with_context(|| format!("cannot create {}", staging.display()))?;
    let mut css = DvdCss::open(&tools.libdvdcss, drive)?;
    let mut summary = Vec::new();
    let mut next_episode: Option<u32> = None;

    for (n, item) in items.iter().enumerate() {
        let ts = scan.title_sets.get(item.title_set).ok_or_else(|| anyhow!("title set index out of range"))?;
        let step = format!("[{}/{}] {}", n + 1, items.len(), ts.name());
        ctx.log(format!("{step}: {:.1} min, {:.2} GB", ts.duration() / 60.0, ts.size_bytes() as f64 / 1e9));

        let stream = staging.join(format!("{}_{}.vob", library::sanitise(&scan.label), ts.name()));
        // A stream kept from a failed attempt is reused if it is whole: it saves ~25 minutes
        // of drive time. (A partial stream is always deleted, so full size means complete.)
        let kept = std::fs::metadata(&stream).is_ok_and(|m| m.len() == ts.size_bytes() && m.len() > 0);
        let mut report = |p: disc::Progress| {
            let mb = |s: u64| s as f64 * 2048.0 / 1e6;
            let label = if p.rescuing {
                format!("{step}: going back over the damaged parts - {:.0} MB still unreadable", mb(p.bad))
            } else {
                format!(
                    "{step}: decrypting {:.2}/{:.2} GB{}",
                    mb(p.done) / 1e3,
                    mb(p.total) / 1e3,
                    if p.bad > 0 { format!(", {:.0} MB damaged skipped for now", mb(p.bad)) } else { String::new() }
                )
            };
            ctx.progress(p.done as f32 / p.total.max(1) as f32, label);
        };
        let extracted = if kept {
            ctx.log(format!("  reusing the decrypted stream kept from an earlier attempt: {}", stream.display()));
            ctx.progress(0.0, format!("{step}: checking the kept stream for parts the last attempt could not read"));
            match disc::blank_runs(&stream) {
                Ok(runs) if runs.is_empty() => {
                    Ok(disc::ExtractResult { sectors: ts.size_bytes() / 2048, bad_sectors: 0 })
                }
                Ok(runs) => {
                    let blank: u64 = runs.iter().map(|r| r.1).sum();
                    ctx.log(format!(
                        "  {} part(s), {:.0} MB, were unreadable last time - re-reading just those from the disc",
                        runs.len(),
                        blank as f64 * 2048.0 / 1e6
                    ));
                    disc::mend(&mut css, ts, &stream, &runs, ctx.cancel, &mut report).inspect(|r| {
                        ctx.log(format!("  recovered {:.0} MB of them", (blank - r.bad_sectors) as f64 * 2048.0 / 1e6))
                    })
                }
                Err(e) => Err(e),
            }
        } else {
            disc::extract(&mut css, ts, &stream, ctx.cancel, &mut report)
        };
        // A partial stream is useless (it can't be resumed) - don't leave it in staging.
        let extracted = match extracted {
            Ok(e) => e,
            Err(e) => {
                let _ = std::fs::remove_file(&stream);
                return Err(e);
            }
        };
        if extracted.bad_sectors > 0 {
            let pct = extracted.bad_sectors as f64 / extracted.sectors.max(1) as f64 * 100.0;
            // Seconds of picture lost, roughly: the title's length in proportion.
            let secs = pct / 100.0 * ts.duration();
            ctx.log(format!(
                "  {} unreadable sector(s) ({pct:.3}%, about {secs:.1} s of video) blanked - {}",
                extracted.bad_sectors,
                if secs < 2.0 {
                    "a brief glitch at most"
                } else {
                    "the disc is damaged there; cleaning it and re-ripping may recover more"
                }
            ));
        } else {
            ctx.log("  no unreadable sectors");
        }

        let target = match final_target(ctx, item, options, &step) {
            Ok(t) => t,
            Err(e) => {
                ctx.log(format!("  kept decrypted stream: {}", stream.display()));
                return Err(e);
            }
        };
        let result = match &target {
            Target::Movie { title } => {
                let dest = library::movie_path(root, title);
                remux_and_verify(ctx, tools, ts, &stream, &dest, options, &step).map(|v| vec![format!("{title}: {v}")])
            }
            Target::Episodes { show, season, first_episode, count } => {
                let first = never_overwrite(ctx, root, show, *season, next_episode.unwrap_or(*first_episode));
                let combined = staging.join(format!("{}_{}.mkv", library::sanitise(&scan.label), ts.name()));
                if *count == 1 {
                    let dest = library::episode_path(root, show, *season, first);
                    next_episode = Some(first + 1);
                    remux_and_verify(ctx, tools, ts, &stream, &dest, options, &step)
                        .map(|v| vec![format!("{show} S{season:02}E{first:02}: {v}")])
                } else {
                    remux_and_verify(ctx, tools, ts, &stream, &combined, options, &step).and_then(|_| {
                        let scanned = scan_combined(ctx, tools, ts, &combined, &step)?;
                        let parts = plan_parts(ctx, ts, &scanned, *count);
                        let plan = new_plan(scan, ts, &combined, root, show, *season, first, scanned, parts);
                        let (lines, next) = cut_and_keep(ctx, tools, plan, options, &step)?;
                        next_episode = Some(next);
                        Ok(lines)
                    })
                }
            }
            Target::Auto { name, season, first_episode } => {
                // Film or a run of episodes? Decided from the video: three or more parts of
                // matching length between long black gaps (or the disc's own episode chains).
                let combined = staging.join(format!("{}_{}.mkv", library::sanitise(&scan.label), ts.name()));
                remux_and_verify(ctx, tools, ts, &stream, &combined, options, &step).and_then(|_| {
                    let scanned = scan_combined(ctx, tools, ts, &combined, &step)?;
                    let parts = plan_parts(ctx, ts, &scanned, 0);
                    if parts.iter().filter(|p| p.episode).count() >= 3 {
                        let first = never_overwrite(ctx, root, name, *season, next_episode.unwrap_or(*first_episode));
                        ctx.log(format!("  looks like TV - filing as {name} season {season}"));
                        let plan = new_plan(scan, ts, &combined, root, name, *season, first, scanned, parts);
                        let (lines, next) = cut_and_keep(ctx, tools, plan, options, &step)?;
                        next_episode = Some(next);
                        Ok(lines)
                    } else {
                        let dest = library::movie_path(root, name);
                        ctx.log(format!("  looks like a film - {}", dest.display()));
                        if let Some(dir) = dest.parent() {
                            std::fs::create_dir_all(dir)?;
                        }
                        std::fs::rename(&combined, &dest)
                            .or_else(|_| {
                                std::fs::copy(&combined, &dest).map(|_| std::fs::remove_file(&combined)).map(|_| ())
                            })
                            .with_context(|| format!("cannot move the film to {}", dest.display()))?;
                        Ok(vec![format!("{name}: filed as a film")])
                    }
                })
            }
        };
        // A failed remux keeps the decrypted stream, so retrying does not cost another
        // 25 minutes of drive time.
        if options.keep_stream || result.is_err() {
            ctx.log(format!("  kept decrypted stream: {}", stream.display()));
        } else {
            let _ = std::fs::remove_file(&stream);
        }
        summary.extend(result?);
    }
    Ok(summary)
}

fn remux_and_verify(
    ctx: &Ctx,
    tools: &Tools,
    ts: &TitleSet,
    stream: &Path,
    dest: &Path,
    options: &Options,
    step: &str,
) -> Result<String> {
    ctx.progress(0.0, format!("{step}: probing streams"));
    let (streams, _) = media::probe(&tools.ffprobe, stream)?;
    let sel = media::select_streams(
        &streams,
        &ts.info.audio_languages(),
        &ts.info.subtitle_languages(),
        &ts.info.commentary_slots(),
        options.english_only,
    );
    for d in &sel.dropped {
        ctx.log(format!("  dropped {d}"));
    }
    let expected_subs = ts.info.subtitle_languages().len();
    let found_subs = streams.iter().filter(|s| s.kind == "subtitle").count();
    if !options.english_only && found_subs < expected_subs {
        ctx.log(format!("  warning: disc declares {expected_subs} subtitle track(s), ffmpeg found {found_subs}"));
    }
    ctx.log(format!(
        "  keeping {} audio [{}], {} subtitle [{}]",
        sel.audio.len(),
        langs(&sel.audio),
        sel.subtitles.len(),
        langs(&sel.subtitles)
    ));

    let chapters = ts.chapters();
    let chapters_file = (!chapters.is_empty())
        .then(|| {
            let p = stream.with_extension("chapters.txt");
            std::fs::write(&p, media::chapters_metadata(&chapters, ts.duration())).map(|_| p)
        })
        .transpose()?;

    let args = media::remux_args(stream, dest, &sel, chapters_file.as_deref());
    let expected = ts.duration();
    media::run_ffmpeg(&tools.ffmpeg, &args, dest, ctx.cancel, &mut |secs| {
        ctx.progress(
            (secs / expected.max(1.0)) as f32,
            format!("{step}: remuxing {:.0} / {:.0} min", secs / 60.0, expected / 60.0),
        );
    })?;
    if let Some(c) = chapters_file {
        let _ = std::fs::remove_file(c);
    }

    let (_, duration) = media::probe(&tools.ffprobe, dest)?;
    let (integrity, line) = library::verify(expected, duration);
    ctx.log(format!("  {} -> {}", dest.display(), line));
    if integrity == Integrity::Truncated {
        return Err(anyhow!("{line}"));
    }
    Ok(line)
}

/// What one pass over the combined video found.
struct Scanned {
    total: f64,
    blacks: Vec<media::Black>,
    /// Opening titles and end credits that recur in each episode.
    seqs: Vec<repeats::Recurring>,
}

fn scan_combined(ctx: &Ctx, tools: &Tools, ts: &TitleSet, combined: &Path, step: &str) -> Result<Scanned> {
    let (_, total) = media::probe(&tools.ffprobe, combined)?;
    let total = total.unwrap_or(ts.duration());
    ctx.progress(0.0, format!("{step}: finding episode breaks (black gaps, recurring titles and credits)"));
    let (blacks, prints, rate) = media::scan_video(&tools.ffmpeg, combined, total, ctx.cancel)?;
    let seqs = repeats::recurring(&repeats::find_runs(&prints, rate), total);
    let count = |k: repeats::Kind| seqs.iter().filter(|r| r.kind == k).count();
    let (openings, credits) = (count(repeats::Kind::Opening), count(repeats::Kind::Credits));
    if openings + credits > 0 {
        ctx.log(format!("  recurring sequences: opening titles x{openings}, end credits x{credits}"));
    }
    Ok(Scanned { total, blacks, seqs })
}

/// Where the title divides. `count` >= 2: exactly that many episodes. Otherwise worked out
/// from the disc and the video. Recurring opening titles and credits, where found, decide:
/// they mark every episode, where black gaps and chapters only mark places one could end.
fn plan_parts(ctx: &Ctx, ts: &TitleSet, scanned: &Scanned, count: usize) -> Vec<split::Part> {
    let Scanned { total, blacks, seqs } = scanned;
    let total = *total;
    let chapters = ts.chapters();
    let landmarks: Vec<f64> = repeats::breaks(total, seqs, blacks).iter().map(|b| b.at).collect();
    if count >= 2 {
        let mut cuts = split::find_boundaries(total, count, &chapters, blacks);
        if landmarks.len() + 1 == count {
            ctx.log("  breaks placed by the recurring titles and credits");
            cuts = landmarks;
        }
        let mut bounds = vec![0.0];
        bounds.extend(&cuts);
        bounds.push(total);
        return bounds.windows(2).map(|w| split::Part { start: w[0], end: w[1], episode: true }).collect();
    }
    let lengths = ts.episode_lengths();
    let mut cuts = if !landmarks.is_empty() {
        ctx.log(format!("  {} break(s) placed by the recurring titles and credits", landmarks.len()));
        // After the last episode, black gaps still divide any extras.
        let last = seqs.iter().map(|r| r.end).fold(0.0, f64::max);
        let mut cuts = landmarks;
        cuts.extend(split::detect_breaks(total, blacks).into_iter().filter(|&c| c > last + 60.0));
        cuts
    } else if lengths.is_empty() {
        ctx.log("  episode count not given - finding breaks from long black gaps");
        split::detect_breaks(total, blacks)
    } else {
        ctx.log(format!("  episode count not given - the disc lists {} episodes as separate chains", lengths.len()));
        split::breaks_from_lengths(&lengths, blacks)
    };
    cuts.sort_by(f64::total_cmp);
    repeats::mark_extras(split::classify(total, &cuts), seqs)
}

#[allow(clippy::too_many_arguments)]
fn new_plan(
    scan: &DiscScan,
    ts: &TitleSet,
    combined: &Path,
    root: &Path,
    show: &str,
    season: u32,
    first: u32,
    scanned: Scanned,
    parts: Vec<split::Part>,
) -> SplitPlan {
    SplitPlan {
        label: scan.label.clone(),
        source: combined.to_path_buf(),
        library: root.to_path_buf(),
        show: show.to_string(),
        season,
        first_episode: first,
        total: parts.last().map_or(0.0, |p| p.end),
        widescreen: ts.info.widescreen,
        chapters: ts.chapters(),
        blacks: scanned.blacks.iter().map(|b| (b.start, b.end)).collect(),
        recurring: scanned.seqs,
        parts,
        files: Vec::new(),
    }
}

/// Cut the episodes, then either keep the combined video and the plan for review or
/// delete the video. Returns the summary lines and the next episode number.
fn cut_and_keep(
    ctx: &Ctx,
    tools: &Tools,
    mut plan: SplitPlan,
    options: &Options,
    step: &str,
) -> Result<(Vec<String>, u32)> {
    let (lines, next, files) = split_episodes(ctx, tools, &plan, step)?;
    plan.files = files;
    if options.keep_for_review && !plan.confident() {
        plan.save()?;
        ctx.log("  some breaks rest on black gaps alone - combined video kept so they can be checked");
    } else if options.keep_for_review {
        ctx.log("  every break sits between one episode's credits and the next one's titles - no review needed");
        if !options.keep_stream {
            let _ = std::fs::remove_file(&plan.source);
        }
    } else if !options.keep_stream {
        let _ = std::fs::remove_file(&plan.source);
    }
    Ok((lines, next))
}

/// Re-cut a reviewed split: the files the last cut wrote are replaced by the plan's parts.
pub fn run_resplit(tools: Tools, mut plan: SplitPlan, tx: Sender<Event>, cancel: Arc<AtomicBool>) {
    let ctx = Ctx { tx: &tx, cancel: &cancel, log_file: log_path(&plan.library, &format!("{}_recut", plan.label)) };
    ctx.log(format!("=== re-cutting {} season {} from {} ===", plan.show, plan.season, plan.source.display()));
    let old = std::mem::take(&mut plan.files);
    for f in &old {
        let _ = std::fs::remove_file(f);
    }
    let step = format!("Re-cutting {}", plan.show);
    let result = split_episodes(&ctx, &tools, &plan, &step).and_then(|(lines, _, files)| {
        plan.files = files;
        plan.save()?;
        Ok(lines)
    });
    let (ok, summary) = match result {
        Ok(lines) => (true, lines.join("\n")),
        Err(e) => {
            // Keep the list of what was there so nothing is orphaned by a second attempt.
            plan.files = old;
            let _ = plan.save();
            (false, format!("Re-cut failed: {e:#}"))
        }
    };
    ctx.log(format!("=== {} ===\n{summary}", if ok { "finished" } else { "FAILED" }));
    let _ = tx.send(Event::Done { ok, summary });
}

/// The first episode number to use: `wanted`, unless the season already has that episode
/// (another disc of it was ripped, and the season or first episode wasn't changed) - then
/// the next free number, so nothing already in the library is overwritten.
fn never_overwrite(ctx: &Ctx, root: &Path, show: &str, season: u32, wanted: u32) -> u32 {
    let free = library::next_episode(root, show, season);
    if wanted >= free {
        return wanted;
    }
    ctx.log(format!(
        "  {show} season {season} already has episodes up to E{:02} - numbering this disc from E{free:02} so nothing is overwritten",
        free - 1
    ));
    free
}

/// Cut `plan`'s parts out of its combined video into the library. Returns the summary
/// lines, the next episode number and the files written.
fn split_episodes(ctx: &Ctx, tools: &Tools, plan: &SplitPlan, step: &str) -> Result<(Vec<String>, u32, Vec<PathBuf>)> {
    let (combined, root, show, season, first) =
        (&plan.source, &plan.library, plan.show.as_str(), plan.season, plan.first_episode);
    let parts = &plan.parts;
    let chapters = &plan.chapters;
    let mut files = Vec::new();
    let episodes = parts.iter().filter(|p| p.episode).count();
    ctx.log(format!(
        "  {episodes} episode(s), {} extra(s); parts: {}",
        parts.len() - episodes,
        parts
            .iter()
            .map(|p| format!("{:.1}{}", (p.end - p.start) / 60.0, if p.episode { "" } else { " (extra)" }))
            .collect::<Vec<_>>()
            .join(", ")
    ));

    let mut lines = Vec::new();
    let (mut ep, mut extra) = (first, 1);
    for (i, part) in parts.iter().enumerate() {
        let (dest, name) = if part.episode {
            (library::episode_path(root, show, season, ep), format!("{show} S{season:02}E{ep:02}"))
        } else {
            (library::extra_path(root, show, season, extra), format!("{show} S{season:02} extra {extra}"))
        };
        if dest.exists() {
            bail!("{} already exists - not overwriting it (change the season or first episode)", dest.display());
        }
        if let Some(dir) = dest.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let length = part.end - part.start;
        let ch_file = combined.with_extension(format!("part{i}.chapters.txt"));
        let shifted = media::chapters_within(chapters, part.start, part.end);
        std::fs::write(&ch_file, media::chapters_metadata(&shifted, length))?;
        let end = (i + 1 < parts.len()).then_some(part.end);
        let args = media::cut_args(combined, &dest, part.start, end, Some(&ch_file));
        let result = media::run_ffmpeg(&tools.ffmpeg, &args, &dest, ctx.cancel, &mut |_| {
            ctx.progress((i as f32 + 0.5) / parts.len() as f32, format!("{step}: writing {name}"));
        });
        let _ = std::fs::remove_file(&ch_file);
        result?;

        // Each part is checked against the length it was cut to, not just the whole title.
        files.push(dest.clone());
        let (_, d) = media::probe(&tools.ffprobe, &dest)?;
        let (integrity, verdict) = library::verify(length, d);
        let line = format!("{name}: {verdict}");
        ctx.log(format!("  {line}"));
        if integrity == Integrity::Truncated {
            return Err(anyhow!("{line}"));
        }
        lines.push(line);
        if part.episode {
            ep += 1;
        } else {
            extra += 1;
        }
    }
    Ok((lines, ep, files))
}

fn langs(v: &[(usize, Option<String>)]) -> String {
    v.iter().map(|(_, l)| l.clone().unwrap_or_else(|| "?".into())).collect::<Vec<_>>().join(", ")
}

fn log_path(root: &Path, label: &str) -> Option<PathBuf> {
    let logs = root.join(".discreep-logs");
    std::fs::create_dir_all(&logs).ok().map(|_| {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        logs.join(format!("{}_{stamp}.log", library::sanitise(label)))
    })
}

/// Rip an audio CD to FLAC, one file per track, tagged and checked.
pub fn run_cd_rip(
    tools: Tools,
    drive: String,
    library_root: PathBuf,
    plan: CdPlan,
    options: Options,
    tx: Sender<Event>,
    cancel: Arc<AtomicBool>,
) {
    let ctx = Ctx { tx: &tx, cancel: &cancel, log_file: log_path(&library_root, &plan.label) };
    ctx.log(format!("=== {} on {drive}: {} - {} ===", plan.label, plan.artist, plan.album));
    let (ok, summary) = match rip_cd(&ctx, &tools, &drive, &library_root, &plan) {
        Ok(lines) => (true, lines.join("\n")),
        Err(e) => (false, format!("Rip failed: {e:#}")),
    };
    if options.eject_when_done && ok {
        crate::tools::eject(&drive);
    }
    ctx.log(format!("=== {} ===\n{summary}", if ok { "finished" } else { "FAILED" }));
    let _ = tx.send(Event::Done { ok, summary });
}

/// What AccurateRip said about one track.
#[derive(Debug, Clone, PartialEq)]
enum Verdict {
    /// Matches this many other people's rips: bit-perfect.
    Verified(u8),
    /// No match, but two reads agreed - probably a pressing nobody has submitted.
    Consistent,
    /// No match and the reads disagreed or failed.
    Unverified,
    /// AccurateRip has nothing for this track, and it was read once.
    Unknown,
}

impl Verdict {
    fn tag(&self) -> String {
        match self {
            Verdict::Verified(c) => format!("verified, confidence {c}"),
            Verdict::Consistent => "consistent (read twice, identical; not in AccurateRip)".into(),
            Verdict::Unverified => "UNVERIFIED".into(),
            Verdict::Unknown => "not in AccurateRip".into(),
        }
    }
    /// Good enough to skip on a re-rip.
    fn trusted(tag: &str) -> bool {
        tag.starts_with("verified") || tag.starts_with("consistent")
    }
}

/// Raw audio sectors read off the disc, with what went wrong.
struct Read {
    pcm: Vec<u8>,
    bad: u64,
}

/// Sectors outside the disc read as silence - the first and last tracks' checksums skip
/// them anyway.
const MARGIN_SECTORS: u32 = 4;
/// This many unreadable sectors in a row (4 s of audio) means the drive may have lost the
/// disc; check before grinding on.
const LOST_STREAK: u64 = 4 * 75;
/// Past this (30 s unreadable) the disc is too damaged here to carry on.
const DAMAGED_STREAK: u64 = 30 * 75;

fn read_sectors(
    ctx: &Ctx,
    device: &cd::CdDrive,
    toc: &cd::Toc,
    from: i64,
    to: i64,
    progress: &mut dyn FnMut(u64),
) -> Result<Read> {
    let leadout = toc.audio_tracks().last().map_or(0, |t| t.start + t.sectors) as i64;
    let mut pcm = vec![0u8; (to - from) as usize * cd::RAW_SECTOR];
    let mut bad = 0u64;
    let mut streak = 0u64;
    let mut lba = from;
    while lba < to {
        if ctx.cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        let count = (cd::READ_CHUNK as i64).min(to - lba) as u32;
        let off = (lba - from) as usize * cd::RAW_SECTOR;
        let chunk = &mut pcm[off..off + count as usize * cd::RAW_SECTOR];
        if lba >= 0 && lba + count as i64 <= leadout {
            let failed = read_audio_with_retry(device, lba as u32, count, chunk);
            bad += failed;
            streak = if failed == count as u64 { streak + failed } else { failed };
            if streak >= LOST_STREAK && device.read_toc().is_err() {
                bail!(
                    "the drive stopped reading the disc (at {:.0}:{:02.0}). Clean the disc, reinsert it and rip again - finished tracks are kept and skipped",
                    lba as f64 / 75.0 / 60.0,
                    (lba as f64 / 75.0) % 60.0
                );
            }
            if streak >= DAMAGED_STREAK {
                bail!("30 seconds in a row would not read - the disc is too damaged at this point");
            }
        } else {
            // Partly outside the disc: read what's inside one sector at a time.
            for k in 0..count as i64 {
                let at = lba + k;
                if at >= 0 && at < leadout {
                    let sector = &mut chunk[k as usize * cd::RAW_SECTOR..(k as usize + 1) * cd::RAW_SECTOR];
                    bad += read_audio_with_retry(device, at as u32, 1, sector);
                }
            }
        }
        lba += count as i64;
        progress(count as u64);
    }
    Ok(Read { pcm, bad })
}

/// Read a chunk; on failure retry it, then sector by sector, silencing only what never
/// reads. Returns how many sectors were silenced.
fn read_audio_with_retry(device: &cd::CdDrive, lba: u32, count: u32, buf: &mut [u8]) -> u64 {
    for _ in 0..2 {
        if device.read_audio(lba, count, buf).is_ok() {
            return 0;
        }
    }
    let mut bad = 0;
    for k in 0..count {
        let sector = &mut buf[k as usize * cd::RAW_SECTOR..(k as usize + 1) * cd::RAW_SECTOR];
        if !(0..3).any(|_| device.read_audio(lba + k, 1, sector).is_ok()) {
            sector.fill(0);
            bad += 1;
        }
    }
    bad
}

/// Where a re-read disagrees with the first, keep reading those sectors until some value
/// turns up twice. Returns the number of sectors that never settled.
fn settle_differences(device: &cd::CdDrive, from: i64, first: &mut Read, second: &Read) -> u64 {
    let mut unsettled = 0;
    let sectors = first.pcm.len() / cd::RAW_SECTOR;
    for k in 0..sectors {
        let range = k * cd::RAW_SECTOR..(k + 1) * cd::RAW_SECTOR;
        if first.pcm[range.clone()] == second.pcm[range.clone()] {
            continue;
        }
        let lba = from + k as i64;
        let mut seen: Vec<Vec<u8>> = vec![first.pcm[range.clone()].to_vec(), second.pcm[range.clone()].to_vec()];
        let mut settled = None;
        let mut buf = vec![0u8; cd::RAW_SECTOR];
        for _ in 0..6 {
            if lba < 0 || device.read_audio(lba as u32, 1, &mut buf).is_err() {
                continue;
            }
            if seen.contains(&buf) {
                settled = Some(buf.clone());
                break;
            }
            seen.push(buf.clone());
        }
        match settled {
            Some(v) => first.pcm[range].copy_from_slice(&v),
            None => unsettled += 1,
        }
    }
    unsettled
}

fn rip_cd(ctx: &Ctx, tools: &Tools, drive: &str, root: &Path, plan: &CdPlan) -> Result<Vec<String>> {
    use std::io::{Read as _, Write};
    use std::process::Stdio;

    let device = cd::CdDrive::open(drive)?;
    let dir = library::album_dir(root, &plan.artist, &plan.album);
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let cover = dir.join("folder.jpg");
    if let Some(id) = plan.release_id.as_deref().filter(|_| !cover.exists()) {
        match musicbrainz::cover_art(id) {
            Some(bytes) => {
                std::fs::write(&cover, bytes)?;
                ctx.log("  cover art saved as folder.jpg");
            }
            None => ctx.log("  no cover art available"),
        }
    }

    let db = match accuraterip::lookup(&plan.toc) {
        Ok(Some(db)) => {
            let most = db.tracks.iter().map(|t| t.len()).max().unwrap_or(0);
            ctx.log(format!("  AccurateRip: disc found, up to {most} submissions per track"));
            Some(db)
        }
        Ok(None) => {
            ctx.log("  AccurateRip: nobody has submitted this disc - tracks are read twice and compared instead");
            None
        }
        Err(e) => {
            ctx.log(format!("  {e:#} - tracks are read twice and compared instead"));
            None
        }
    };
    let mut offset = plan.read_offset;
    match offset {
        Some(o) => ctx.log(format!("  drive read offset: {o:+} samples")),
        None => ctx.log("  drive read offset not known yet - will detect it from AccurateRip"),
    }

    let audio = plan.toc.audio_tracks();
    let (first_no, last_no) = (audio.first().map_or(1, |t| t.number), audio.last().map_or(1, |t| t.number));
    let margin = MARGIN_SECTORS as usize * accuraterip::SAMPLES_PER_SECTOR;
    let total: u64 = plan.tracks.iter().map(|t| t.track.sectors as u64).sum();
    let mut done = 0u64;
    let mut lines = Vec::new();
    let mut damaged = Vec::new();
    for (i, t) in plan.tracks.iter().enumerate() {
        let n = t.track.number;
        let index = audio.iter().position(|a| a.number == n).unwrap_or(i);
        let dest = library::track_path(root, &plan.artist, &plan.album, plan.disc, plan.discs, n, &t.title);

        if let Some(tag) = media::file_tag(&tools.ffprobe, &dest, "ACCURATERIP").filter(|t| Verdict::trusted(t)) {
            let line = format!("{n:02} {}: already ripped ({tag}) - skipped", t.title);
            ctx.log(format!("  {line}"));
            lines.push(line);
            done += t.track.sectors as u64;
            continue;
        }

        let label = format!("Track {}/{}: {}", i + 1, plan.tracks.len(), t.title);
        let from = t.track.start as i64 - MARGIN_SECTORS as i64;
        let to = (t.track.start + t.track.sectors) as i64 + MARGIN_SECTORS as i64;
        let started = std::time::Instant::now();
        let mut read_so_far = 0u64;
        let mut first_read = read_sectors(ctx, &device, &plan.toc, from, to, &mut |c| {
            read_so_far += c;
            let speed = read_so_far as f64 / 75.0 / started.elapsed().as_secs_f64().max(0.01);
            ctx.progress(
                (done + read_so_far.min(t.track.sectors as u64)) as f32 / total.max(1) as f32,
                format!("{label} - {speed:.1}x"),
            );
        })?;
        done += t.track.sectors as u64;

        let (is_first, is_last) = (n == first_no, n == last_no);
        let len = t.track.sectors as usize * accuraterip::SAMPLES_PER_SECTOR;
        let check = |pcm: &[u8], offset: i32| {
            let s = accuraterip::samples(pcm);
            let w = &s[(margin as i32 + offset) as usize..][..len];
            accuraterip::checksums(w, is_first, is_last)
        };
        if offset.is_none()
            && let Some(db) = &db
            && db.knows(index)
        {
            let s = accuraterip::samples(&first_read.pcm);
            if let Some(o) = accuraterip::find_offset(&s, margin, len, is_first, is_last, &db.tracks[index]) {
                ctx.log(format!("  drive read offset detected: {o:+} samples (matched AccurateRip on track {n})"));
                let _ = ctx.tx.send(Event::DriveOffset(o));
                offset = Some(o);
            }
        }
        let o = offset.unwrap_or(0).clamp(-(margin as i32), margin as i32);
        let lookup = |v: (u32, u32)| db.as_ref().and_then(|d| d.matches(index, v.0, v.1));
        let known = db.as_ref().is_some_and(|d| d.knows(index));

        let mut verdict = match lookup(check(&first_read.pcm, o)) {
            Some(c) => Verdict::Verified(c),
            None => Verdict::Unknown,
        };
        let mut unsettled = first_read.bad;
        // Second opinion: a known track that doesn't match, any read error, or (secure
        // mode) a track AccurateRip can't vouch for.
        let reread = !matches!(verdict, Verdict::Verified(_)) && (known || first_read.bad > 0 || plan.secure);
        if reread {
            ctx.progress(done as f32 / total.max(1) as f32, format!("{label} - reading again to compare"));
            let second = read_sectors(ctx, &device, &plan.toc, from, to, &mut |_| {})?;
            let identical = second.pcm == first_read.pcm && first_read.bad == 0 && second.bad == 0;
            unsettled = if identical { 0 } else { settle_differences(&device, from, &mut first_read, &second) };
            verdict = match lookup(check(&first_read.pcm, o)) {
                Some(c) => Verdict::Verified(c),
                None if unsettled == 0 => Verdict::Consistent,
                None => Verdict::Unverified,
            };
        }

        let start = (margin as i32 + o) as usize * 4;
        let pcm = &first_read.pcm[start..start + len * 4];
        let tags = [
            ("title", t.title.clone()),
            ("artist", t.artist.clone()),
            ("album", plan.album.clone()),
            ("album_artist", plan.artist.clone()),
            ("date", plan.year.clone().unwrap_or_default()),
            ("track", format!("{n}/{last_no}")),
            ("disc", format!("{}/{}", plan.disc, plan.discs)),
            ("MUSICBRAINZ_ALBUMID", plan.release_id.clone().unwrap_or_default()),
            ("ACCURATERIP", verdict.tag()),
        ];
        let mut child = crate::tools::quiet_command(&tools.ffmpeg)
            .args(media::flac_args(&dest, &tags))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("could not run ffmpeg")?;
        let written = child.stdin.take().expect("piped").write_all(pcm);
        let mut errors = String::new();
        if let Some(mut e) = child.stderr.take() {
            let _ = e.read_to_string(&mut errors);
        }
        let status = child.wait()?;
        if written.is_err() || !status.success() {
            bail!("ffmpeg failed on track {n}: {}", errors.lines().last().unwrap_or("no message"));
        }
        let (_, duration) = media::probe(&tools.ffprobe, &dest)?;
        let (integrity, length) = library::verify(t.track.seconds(), duration);
        if integrity == Integrity::Truncated {
            bail!("{n:02} {}: {length}", t.title);
        }

        let line = match &verdict {
            Verdict::Verified(c) => format!("{n:02} {}: AccurateRip verified (confidence {c})", t.title),
            Verdict::Consistent => format!("{n:02} {}: read twice, identical - not in AccurateRip", t.title),
            Verdict::Unknown => format!("{n:02} {}: not in AccurateRip, read once", t.title),
            Verdict::Unverified => {
                damaged.push(n);
                format!("{n:02} {}: DAMAGED - {unsettled} sector(s) could not be read reliably", t.title)
            }
        };
        ctx.log(format!("  {line} [{:.1}x]", t.track.seconds() / started.elapsed().as_secs_f64().max(0.01)));
        lines.push(line);
    }
    if !damaged.is_empty() {
        bail!(
            "{}\n{} damaged track(s): {}. Clean the disc and rip again - verified tracks are skipped.",
            lines.join("\n"),
            damaged.len(),
            damaged.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", ")
        );
    }
    lines.push(format!("{} tracks -> {}", plan.tracks.len(), dir.display()));
    Ok(lines)
}
