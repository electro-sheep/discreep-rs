//! The rip workflow, run on a worker thread and reporting back over a channel:
//! decrypt -> probe -> choose streams -> remux -> verify -> (split into episodes).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Sender;

use anyhow::{Context, Result, anyhow};

use crate::disc::{self, DiscScan, TitleSet};
use crate::dvdcss::DvdCss;
use crate::library::{self, Integrity};
use crate::media;
use crate::split;

#[derive(Debug, Clone)]
pub struct Tools {
    pub libdvdcss: PathBuf,
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
}

#[derive(Debug, Clone)]
pub enum Target {
    Movie { title: String },
    Episodes { show: String, season: u32, first_episode: u32, count: usize },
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
}

#[derive(Debug)]
pub enum Event {
    Log(String),
    Progress { fraction: f32, label: String },
    Scanned(DiscScan),
    Done { ok: bool, summary: String },
}

struct Ctx<'a> {
    tx: &'a Sender<Event>,
    cancel: &'a AtomicBool,
}

impl Ctx<'_> {
    fn log(&self, s: impl Into<String>) {
        let _ = self.tx.send(Event::Log(s.into()));
    }
    fn progress(&self, fraction: f32, label: impl Into<String>) {
        let _ = self.tx.send(Event::Progress { fraction: fraction.clamp(0.0, 1.0), label: label.into() });
    }
}

pub fn run_scan(tools: Tools, drive: String, tx: Sender<Event>) {
    let ctx = Ctx { tx: &tx, cancel: &AtomicBool::new(false) };
    ctx.progress(0.0, format!("Scanning {drive}..."));
    let result = DvdCss::open(&tools.libdvdcss, &drive).and_then(|mut css| disc::scan(&mut css, &mut |m| ctx.log(m)));
    match result {
        Ok(scan) => {
            ctx.log(format!(
                "{drive}: {} - {} title set(s), {}",
                scan.label,
                scan.title_sets.len(),
                if scan.encrypted { "CSS encrypted" } else { "not encrypted" }
            ));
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
    let ctx = Ctx { tx: &tx, cancel: &cancel };
    let result = rip_all(&ctx, &tools, &drive, &library_root, &scan, &items, &options);
    let (ok, summary) = match result {
        Ok(lines) => (true, lines.join("\n")),
        Err(e) => (false, format!("Rip failed: {e:#}")),
    };
    if options.eject_when_done && ok {
        crate::tools::eject(&drive);
    }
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

    for (n, item) in items.iter().enumerate() {
        let ts = scan.title_sets.get(item.title_set).ok_or_else(|| anyhow!("title set index out of range"))?;
        let step = format!("[{}/{}] {}", n + 1, items.len(), ts.name());
        ctx.log(format!("{step}: {:.1} min, {:.2} GB", ts.duration() / 60.0, ts.size_bytes() as f64 / 1e9));

        let stream = staging.join(format!("{}_{}.vob", library::sanitise(&scan.label), ts.name()));
        let extracted = disc::extract(&mut css, ts, &stream, ctx.cancel, &mut |done, total, bad| {
            let label = format!(
                "{step}: decrypting {:.2}/{:.2} GB{}",
                done as f64 * 2048.0 / 1e9,
                total as f64 * 2048.0 / 1e9,
                if bad > 0 { format!(", {bad} bad sectors") } else { String::new() }
            );
            ctx.progress(done as f32 / total.max(1) as f32, label);
        })?;
        if extracted.bad_sectors > 0 {
            let pct = extracted.bad_sectors as f64 / extracted.sectors.max(1) as f64 * 100.0;
            ctx.log(format!(
                "  {} unreadable sector(s) ({pct:.3}%) blanked - a brief glitch at most",
                extracted.bad_sectors
            ));
        } else {
            ctx.log("  no unreadable sectors");
        }

        let result = match &item.target {
            Target::Movie { title } => {
                let dest = library::movie_path(root, title);
                remux_and_verify(ctx, tools, ts, &stream, &dest, options, &step).map(|v| vec![format!("{title}: {v}")])
            }
            Target::Episodes { show, season, first_episode, count } => {
                let combined = staging.join(format!("{}_{}.mkv", library::sanitise(&scan.label), ts.name()));
                let mut lines = Vec::new();
                if *count <= 1 {
                    let dest = library::episode_path(root, show, *season, *first_episode);
                    let v = remux_and_verify(ctx, tools, ts, &stream, &dest, options, &step)?;
                    lines.push(format!("{show} S{season:02}E{first_episode:02}: {v}"));
                } else {
                    remux_and_verify(ctx, tools, ts, &stream, &combined, options, &step)?;
                    lines.extend(split_episodes(
                        ctx,
                        tools,
                        ts,
                        &combined,
                        root,
                        show,
                        *season,
                        *first_episode,
                        *count,
                        &step,
                    )?);
                    if !options.keep_stream {
                        let _ = std::fs::remove_file(&combined);
                    }
                }
                Ok(lines)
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

    let chapters = ts.info.chapters();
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

#[allow(clippy::too_many_arguments)]
fn split_episodes(
    ctx: &Ctx,
    tools: &Tools,
    ts: &TitleSet,
    combined: &Path,
    root: &Path,
    show: &str,
    season: u32,
    first: u32,
    count: usize,
    step: &str,
) -> Result<Vec<String>> {
    ctx.progress(0.0, format!("{step}: finding episode boundaries (scanning for black frames)"));
    let (_, total) = media::probe(&tools.ffprobe, combined)?;
    let total = total.unwrap_or(ts.duration());
    let blacks = media::detect_black(&tools.ffmpeg, combined)?;
    let cuts = split::find_boundaries(total, count, &ts.info.chapters(), &blacks);
    ctx.log(format!(
        "  boundaries at {}",
        cuts.iter().map(|c| format!("{:.2} min", c / 60.0)).collect::<Vec<_>>().join(", ")
    ));

    let mut bounds = vec![0.0];
    bounds.extend(&cuts);
    let mut lines = Vec::new();
    for (i, &start) in bounds.iter().enumerate().take(count) {
        let end = cuts.get(i).copied();
        let ep = first + i as u32;
        let dest = library::episode_path(root, show, season, ep);
        let args = media::cut_args(combined, &dest, start, end);
        media::run_ffmpeg(&tools.ffmpeg, &args, &dest, ctx.cancel, &mut |_| {
            ctx.progress((i as f32 + 0.5) / count as f32, format!("{step}: writing episode {ep}"));
        })?;
        let (_, d) = media::probe(&tools.ffprobe, &dest)?;
        let line = format!("{show} S{season:02}E{ep:02}: {:.1} min", d.unwrap_or(0.0) / 60.0);
        ctx.log(format!("  {line}"));
        lines.push(line);
    }
    Ok(lines)
}

fn langs(v: &[(usize, Option<String>)]) -> String {
    v.iter().map(|(_, l)| l.clone().unwrap_or_else(|| "?".into())).collect::<Vec<_>>().join(", ")
}
