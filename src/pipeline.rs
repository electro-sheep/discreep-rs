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

pub fn run_scan(tools: Tools, drive: String, tx: Sender<Event>) {
    let ctx = Ctx { tx: &tx, cancel: &AtomicBool::new(false), log_file: None };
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
    let logs = library_root.join(".discreep-logs");
    let log_file = std::fs::create_dir_all(&logs).ok().map(|_| {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        logs.join(format!("{}_{stamp}.log", library::sanitise(&scan.label)))
    });
    let ctx = Ctx { tx: &tx, cancel: &cancel, log_file };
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
        let extracted = disc::extract(&mut css, ts, &stream, ctx.cancel, &mut |done, total, bad| {
            let label = format!(
                "{step}: decrypting {:.2}/{:.2} GB{}",
                done as f64 * 2048.0 / 1e9,
                total as f64 * 2048.0 / 1e9,
                if bad > 0 { format!(", {bad} bad sectors") } else { String::new() }
            );
            ctx.progress(done as f32 / total.max(1) as f32, label);
        });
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
                let first = next_episode.unwrap_or(*first_episode);
                let combined = staging.join(format!("{}_{}.mkv", library::sanitise(&scan.label), ts.name()));
                if *count == 1 {
                    let dest = library::episode_path(root, show, *season, first);
                    next_episode = Some(first + 1);
                    remux_and_verify(ctx, tools, ts, &stream, &dest, options, &step)
                        .map(|v| vec![format!("{show} S{season:02}E{first:02}: {v}")])
                } else {
                    remux_and_verify(ctx, tools, ts, &stream, &combined, options, &step).and_then(|_| {
                        let blacks = find_blacks(ctx, tools, &combined, &step)?;
                        let parts = plan_parts(ctx, ts, &combined, tools, &blacks, *count)?;
                        let (lines, next) =
                            split_episodes(ctx, tools, ts, &combined, root, show, *season, first, &parts, &step)?;
                        next_episode = Some(next);
                        if !options.keep_stream {
                            let _ = std::fs::remove_file(&combined);
                        }
                        Ok(lines)
                    })
                }
            }
            Target::Auto { name, season, first_episode } => {
                // Film or a run of episodes? Decided from the video: three or more parts of
                // matching length between long black gaps (or the disc's own episode chains).
                let combined = staging.join(format!("{}_{}.mkv", library::sanitise(&scan.label), ts.name()));
                remux_and_verify(ctx, tools, ts, &stream, &combined, options, &step).and_then(|_| {
                    let blacks = find_blacks(ctx, tools, &combined, &step)?;
                    let parts = plan_parts(ctx, ts, &combined, tools, &blacks, 0)?;
                    if parts.iter().filter(|p| p.episode).count() >= 3 {
                        let first = next_episode.unwrap_or(*first_episode);
                        ctx.log(format!("  looks like TV - filing as {name} season {season}"));
                        let (lines, next) =
                            split_episodes(ctx, tools, ts, &combined, root, name, *season, first, &parts, &step)?;
                        next_episode = Some(next);
                        let _ = std::fs::remove_file(&combined);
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

fn find_blacks(ctx: &Ctx, tools: &Tools, combined: &Path, step: &str) -> Result<Vec<media::Black>> {
    ctx.progress(0.0, format!("{step}: finding episode boundaries (scanning for black frames)"));
    media::detect_black(&tools.ffmpeg, combined)
}

/// Where the title divides. `count` >= 2: exactly that many episodes, placed by
/// chapters and black gaps. Otherwise worked out from the disc and the video.
fn plan_parts(
    ctx: &Ctx,
    ts: &TitleSet,
    combined: &Path,
    tools: &Tools,
    blacks: &[media::Black],
    count: usize,
) -> Result<Vec<split::Part>> {
    let (_, total) = media::probe(&tools.ffprobe, combined)?;
    let total = total.unwrap_or(ts.duration());
    let chapters = ts.chapters();
    let blacks = blacks.to_vec();
    Ok(if count >= 2 {
        let cuts = split::find_boundaries(total, count, &chapters, &blacks);
        let mut bounds = vec![0.0];
        bounds.extend(&cuts);
        bounds.push(total);
        bounds.windows(2).map(|w| split::Part { start: w[0], end: w[1], episode: true }).collect()
    } else {
        let lengths = ts.episode_lengths();
        let cuts = if lengths.is_empty() {
            ctx.log("  episode count not given - finding breaks from long black gaps");
            split::detect_breaks(total, &blacks)
        } else {
            ctx.log(format!(
                "  episode count not given - the disc lists {} episodes as separate chains",
                lengths.len()
            ));
            split::breaks_from_lengths(&lengths, &blacks)
        };
        split::classify(total, &cuts)
    })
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
    parts: &[split::Part],
    step: &str,
) -> Result<(Vec<String>, u32)> {
    let chapters = ts.chapters();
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
        if let Some(dir) = dest.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let length = part.end - part.start;
        let ch_file = combined.with_extension(format!("part{i}.chapters.txt"));
        let shifted = media::chapters_within(&chapters, part.start, part.end);
        std::fs::write(&ch_file, media::chapters_metadata(&shifted, length))?;
        let end = (i + 1 < parts.len()).then_some(part.end);
        let args = media::cut_args(combined, &dest, part.start, end, Some(&ch_file));
        let result = media::run_ffmpeg(&tools.ffmpeg, &args, &dest, ctx.cancel, &mut |_| {
            ctx.progress((i as f32 + 0.5) / parts.len() as f32, format!("{step}: writing {name}"));
        });
        let _ = std::fs::remove_file(&ch_file);
        result?;

        // Each part is checked against the length it was cut to, not just the whole title.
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
    Ok((lines, ep))
}

fn langs(v: &[(usize, Option<String>)]) -> String {
    v.iter().map(|(_, l)| l.clone().unwrap_or_else(|| "?".into())).collect::<Vec<_>>().join(", ")
}
