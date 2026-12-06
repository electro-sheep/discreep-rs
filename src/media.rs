//! Everything ffmpeg/ffprobe: probing streams, choosing which to keep, remuxing losslessly,
//! finding black gaps, and cutting a combined title into episodes.
//!
//! Hard-won settings, kept from the Python version:
//! * probe limits 500 MB / 900 s - lower and sparse subtitle tracks are silently dropped;
//! * `-fflags +genpts+igndts` - some discs carry timestamps that jump by an hour, and
//!   without `igndts` the muxer buffers forever at full CPU.
//!
//! Added from real rips:
//! * only video/audio/subtitle streams are mapped (Matroska rejects the DVD nav stream);
//! * audio streams that probe with 0 channels or no sample rate are dropped - several Warner
//!   discs carry such a stub and it makes the whole remux fail ("sample rate not set").

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::tools::quiet_command;

pub const PROBE_SIZE: &str = "500M";
pub const ANALYZE_DURATION: &str = "900M";

#[derive(Debug, Clone, PartialEq)]
pub struct Stream {
    pub index: usize,
    pub kind: String,
    pub codec: String,
    pub dvd_id: Option<u32>,
    pub channels: Option<u32>,
    pub sample_rate: Option<u32>,
}

impl Stream {
    /// A stream ffmpeg found but cannot describe. Muxing it fails the whole file.
    pub fn is_malformed_audio(&self) -> bool {
        self.kind == "audio" && (self.channels.unwrap_or(0) == 0 || self.sample_rate.unwrap_or(0) == 0)
    }

    /// Which IFO attribute slot this stream corresponds to, from its MPEG stream id.
    /// AC-3 0x80-0x87, DTS 0x88-0x8F, LPCM 0xA0-0xA7, MPEG 0x1C0-0x1C7; subtitles 0x20-0x3F.
    pub fn ifo_index(&self) -> Option<usize> {
        let id = self.dvd_id?;
        let base = match (self.kind.as_str(), id) {
            ("audio", 0x80..=0x87) => 0x80,
            ("audio", 0x88..=0x8F) => 0x88,
            ("audio", 0xA0..=0xA7) => 0xA0,
            ("audio", 0x1C0..=0x1C7) => 0x1C0,
            ("subtitle", 0x20..=0x3F) => 0x20,
            _ => return None,
        };
        Some((id - base) as usize)
    }
}

fn parse_hex_or_dec(s: &str) -> Option<u32> {
    s.strip_prefix("0x").map_or_else(|| s.parse().ok(), |h| u32::from_str_radix(h, 16).ok())
}

/// Parse `ffprobe -show_streams -show_format -of json`. Pure, so it is unit-tested.
pub fn parse_probe(json: &str) -> (Vec<Stream>, Option<f64>) {
    let Ok(v) = serde_json::from_str::<Value>(json) else { return (vec![], None) };
    let num = |x: &Value| x.as_u64().map(|n| n as u32).or_else(|| x.as_str().and_then(|s| s.parse().ok()));
    let streams = v["streams"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|s| Stream {
                    index: s["index"].as_u64().unwrap_or(0) as usize,
                    kind: s["codec_type"].as_str().unwrap_or("unknown").into(),
                    codec: s["codec_name"].as_str().unwrap_or("unknown").into(),
                    dvd_id: s["id"].as_str().and_then(parse_hex_or_dec),
                    channels: num(&s["channels"]),
                    sample_rate: num(&s["sample_rate"]),
                })
                .collect()
        })
        .unwrap_or_default();
    let duration = v["format"]["duration"].as_str().and_then(|d| d.parse().ok());
    (streams, duration)
}

pub fn probe(ffprobe: &Path, file: &Path) -> Result<(Vec<Stream>, Option<f64>)> {
    let out = quiet_command(ffprobe)
        .args(["-v", "error", "-probesize", PROBE_SIZE, "-analyzeduration", ANALYZE_DURATION])
        .args(["-show_streams", "-show_format", "-of", "json"])
        .arg(file)
        .output()
        .context("could not run ffprobe")?;
    if !out.status.success() {
        bail!("ffprobe failed: {}", String::from_utf8_lossy(&out.stderr).chars().take(400).collect::<String>());
    }
    Ok(parse_probe(&String::from_utf8_lossy(&out.stdout)))
}

/// Which audio/subtitle streams to keep, with the language tag each should carry.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Selection {
    pub video: Option<usize>,
    pub audio: Vec<(usize, Option<String>)>,
    pub subtitles: Vec<(usize, Option<String>)>,
    pub dropped: Vec<String>,
}

/// Decide what goes into the MKV.
///
/// `audio_langs` / `subtitle_langs` are the IFO's languages by attribute slot.
/// With `english_only`, keep English audio (or the first track if none is tagged English)
/// and English subtitles - which includes forced English subs for foreign dialogue.
pub fn select_streams(
    streams: &[Stream],
    audio_langs: &[(usize, Option<String>)],
    subtitle_langs: &[(usize, Option<String>)],
    commentary: &[usize],
    english_only: bool,
) -> Selection {
    let lang_for = |s: &Stream, table: &[(usize, Option<String>)], position: usize| -> Option<String> {
        match s.ifo_index() {
            Some(i) => table.iter().find(|(slot, _)| *slot == i).and_then(|(_, l)| l.clone()),
            None => table.get(position).and_then(|(_, l)| l.clone()),
        }
    };
    let mut sel =
        Selection { video: streams.iter().find(|s| s.kind == "video").map(|s| s.index), ..Default::default() };

    for (audio_pos, s) in streams.iter().filter(|s| s.kind == "audio").enumerate() {
        let lang = lang_for(s, audio_langs, audio_pos);
        if s.is_malformed_audio() {
            sel.dropped.push(format!("audio #{} ({}) has no channels/sample rate - unmuxable stub", s.index, s.codec));
            continue;
        }
        if english_only && commentary.contains(&s.ifo_index().unwrap_or(audio_pos)) {
            sel.dropped.push(format!("audio #{} - commentary / audio description", s.index));
            continue;
        }
        sel.audio.push((s.index, lang));
    }
    for (sub_pos, s) in streams.iter().filter(|s| s.kind == "subtitle").enumerate() {
        let lang = lang_for(s, subtitle_langs, sub_pos);
        sel.subtitles.push((s.index, lang));
    }
    for s in streams.iter().filter(|s| !matches!(s.kind.as_str(), "video" | "audio" | "subtitle")) {
        sel.dropped.push(format!("{} #{} ({}) - not storable in MKV", s.kind, s.index, s.codec));
    }

    if english_only {
        let is_eng = |l: &Option<String>| l.as_deref() == Some("eng");
        if sel.audio.iter().any(|(_, l)| is_eng(l)) {
            let (keep, drop): (Vec<_>, Vec<_>) = sel.audio.into_iter().partition(|(_, l)| is_eng(l));
            sel.dropped.extend(
                drop.iter().map(|(i, l)| format!("audio #{i} ({}) - not English", l.as_deref().unwrap_or("?"))),
            );
            sel.audio = keep;
        } else if sel.audio.len() > 1 {
            let rest = sel.audio.split_off(1);
            sel.dropped.extend(rest.iter().map(|(i, _)| format!("audio #{i} - untagged, kept only the first track")));
        }
        // One track to watch with. Discs often carry an unflagged English commentary after
        // the main track; it is never the one with more channels and never listed first.
        if sel.audio.len() > 1 {
            let channels = |i: usize| streams.iter().find(|s| s.index == i).and_then(|s| s.channels).unwrap_or(0);
            let best = sel.audio.iter().map(|(i, _)| channels(*i)).max().unwrap_or(0);
            let pick = sel.audio.iter().position(|(i, _)| channels(*i) == best).unwrap_or(0);
            let main = sel.audio.remove(pick);
            sel.dropped
                .extend(sel.audio.iter().map(|(i, _)| format!("audio #{i} - extra English track (commentary?)")));
            sel.audio = vec![main];
        }
        let (keep, drop): (Vec<_>, Vec<_>) = sel.subtitles.into_iter().partition(|(_, l)| is_eng(l) || l.is_none());
        sel.dropped
            .extend(drop.iter().map(|(i, l)| format!("subtitle #{i} ({}) - not English", l.as_deref().unwrap_or("?"))));
        sel.subtitles = keep;
    }
    sel
}

/// ffmetadata chapters file. Each chapter runs to the next; the last to the end.
pub fn chapters_metadata(starts: &[f64], total: f64) -> String {
    let mut s = String::from(";FFMETADATA1\n");
    for (i, &start) in starts.iter().enumerate() {
        let end = starts.get(i + 1).copied().unwrap_or(total);
        let (a, b) = ((start * 1000.0) as u64, (end * 1000.0) as u64);
        if b > a {
            s += &format!("[CHAPTER]\nTIMEBASE=1/1000\nSTART={a}\nEND={b}\ntitle=Chapter {:02}\n", i + 1);
        }
    }
    s
}

pub fn remux_args(source: &Path, dest: &Path, sel: &Selection, chapters: Option<&Path>) -> Vec<String> {
    let mut a: Vec<String> = ["-hide_banner", "-nostdin", "-v", "error", "-fflags", "+genpts+igndts"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    a.extend(["-probesize", PROBE_SIZE, "-analyzeduration", ANALYZE_DURATION].map(String::from));
    a.extend(["-i".into(), source.display().to_string()]);
    if let Some(c) = chapters {
        a.extend([
            "-i".into(),
            c.display().to_string(),
            "-map_metadata".into(),
            "1".into(),
            "-map_chapters".into(),
            "1".into(),
        ]);
    }
    if let Some(v) = sel.video {
        a.extend(["-map".into(), format!("0:{v}")]);
    }
    for (i, _) in sel.audio.iter().chain(&sel.subtitles) {
        a.extend(["-map".into(), format!("0:{i}")]);
    }
    a.extend(["-c".into(), "copy".into()]);
    for (n, (_, lang)) in sel.audio.iter().enumerate() {
        if let Some(l) = lang {
            a.extend([format!("-metadata:s:a:{n}"), format!("language={l}")]);
        }
    }
    for (n, (_, lang)) in sel.subtitles.iter().enumerate() {
        if let Some(l) = lang {
            a.extend([format!("-metadata:s:s:{n}"), format!("language={l}")]);
        }
    }
    a.extend(["-progress".into(), "pipe:1".into(), "-y".into(), dest.display().to_string()]);
    a
}

/// Run ffmpeg, reporting `out_time` progress in seconds. Fails if no output was produced.
pub fn run_ffmpeg(
    ffmpeg: &Path,
    args: &[String],
    dest: &Path,
    cancel: &AtomicBool,
    on_seconds: &mut dyn FnMut(f64),
) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut child = quiet_command(ffmpeg)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("could not run ffmpeg")?;
    let stderr = child.stderr.take().unwrap();
    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            s.push_str(&line);
            s.push('\n');
        }
        s
    });
    for line in BufReader::new(child.stdout.take().unwrap()).lines().map_while(Result::ok) {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            bail!("cancelled");
        }
        if let Some(us) = line.strip_prefix("out_time_us=").and_then(|v| v.trim().parse::<f64>().ok()) {
            on_seconds(us / 1e6);
        }
    }
    let status = child.wait()?;
    let errors = err_thread.join().unwrap_or_default();
    let size = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
    if !status.success() || size == 0 {
        bail!("ffmpeg produced no output: {}", errors.lines().rev().take(4).collect::<Vec<_>>().join(" | "));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Black {
    pub start: f64,
    pub end: f64,
}

pub fn parse_blackdetect(stderr: &str) -> Vec<Black> {
    let field = |line: &str, key: &str| -> Option<f64> {
        let rest = &line[line.find(key)? + key.len()..];
        rest.split_whitespace().next()?.parse().ok()
    };
    stderr
        .lines()
        .filter_map(|l| Some(Black { start: field(l, "black_start:")?, end: field(l, "black_end:")? }))
        .collect()
}

/// Every black gap of at least half a second in the file's video.
pub fn detect_black(ffmpeg: &Path, file: &Path) -> Result<Vec<Black>> {
    let out = quiet_command(ffmpeg)
        .args(["-hide_banner", "-nostdin", "-i"])
        .arg(file)
        .args(["-map", "0:v:0", "-vf", "blackdetect=d=0.5:pic_th=0.95", "-an", "-sn", "-f", "null", "-"])
        .output()
        .context("could not run ffmpeg blackdetect")?;
    Ok(parse_blackdetect(&String::from_utf8_lossy(&out.stderr)))
}

/// Black gaps, and a fingerprint of every frame (for finding the titles and credits that
/// recur in each episode), in one decoding pass. Returns the gaps, the fingerprints and
/// the frame rate they were taken at.
pub fn scan_video(
    ffmpeg: &Path,
    file: &Path,
    total: f64,
    cancel: &AtomicBool,
) -> Result<(Vec<Black>, Vec<crate::repeats::Print>, f64)> {
    use crate::repeats::{THUMB_H, THUMB_W, print};
    use std::io::Read;
    let mut child = quiet_command(ffmpeg)
        .args(["-hide_banner", "-nostdin", "-nostats", "-i"])
        .arg(file)
        .args(["-map", "0:v:0", "-an", "-sn", "-fps_mode", "passthrough", "-vf"])
        .arg(format!("blackdetect=d=0.5:pic_th=0.95,scale={THUMB_W}:{THUMB_H}:flags=area,format=gray"))
        .args(["-f", "rawvideo", "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("could not run ffmpeg")?;
    let mut stderr = child.stderr.take().context("no stderr")?;
    let log = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let mut stdout = child.stdout.take().context("no stdout")?;
    let mut prints = Vec::new();
    let mut thumb = vec![0u8; THUMB_W * THUMB_H];
    while stdout.read_exact(&mut thumb).is_ok() {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("cancelled");
        }
        prints.push(print(&thumb));
    }
    child.wait()?;
    let blacks = parse_blackdetect(&log.join().unwrap_or_default());
    let rate = if total > 0.0 { prints.len() as f64 / total } else { 25.0 };
    Ok((blacks, prints, rate))
}

/// One frame of `file` at `at` seconds, scaled to `width` x `height`, as RGBA bytes -
/// for the review timeline. Seeks to the keyframe before `at`, which on a DVD is within
/// half a second, then decodes forward to the exact time.
pub fn grab_frame(ffmpeg: &Path, file: &Path, at: f64, width: u32, height: u32) -> Result<Vec<u8>> {
    let coarse = (at - 2.0).max(0.0);
    let out = quiet_command(ffmpeg)
        .args(["-hide_banner", "-nostdin", "-v", "error", "-ss", &format!("{coarse:.3}"), "-i"])
        .arg(file)
        .args(["-ss", &format!("{:.3}", at - coarse), "-map", "0:v:0", "-frames:v", "1", "-an", "-sn"])
        .args(["-vf", &format!("scale={width}:{height}"), "-f", "rawvideo", "-pix_fmt", "rgba", "-"])
        .output()
        .context("could not run ffmpeg")?;
    let want = (width * height * 4) as usize;
    if out.stdout.len() < want {
        bail!("no frame at {at:.1} s");
    }
    Ok(out.stdout[..want].to_vec())
}

/// Cut `source` into `[start, end)` losslessly. `end` None runs to the end of the file.
/// Cut `[start, end)` out of a remuxed title, copying every stream. Chapters come from
/// `chapters` (an ffmetadata file already shifted to the cut) - ffmpeg drops the source's
/// own chapters from every cut that doesn't start at zero.
pub fn cut_args(source: &Path, dest: &Path, start: f64, end: Option<f64>, chapters: Option<&Path>) -> Vec<String> {
    let mut a: Vec<String> = vec!["-hide_banner".into(), "-nostdin".into(), "-v".into(), "error".into()];
    a.extend(["-fflags".into(), "+genpts+igndts".into(), "-ss".into(), format!("{start:.3}")]);
    a.extend(["-i".into(), source.display().to_string()]);
    if let Some(c) = chapters {
        a.extend(["-i".into(), c.display().to_string()]);
    }
    if let Some(e) = end {
        a.extend(["-t".into(), format!("{:.3}", e - start)]);
    }
    a.extend(["-map", "0:v", "-map", "0:a?", "-map", "0:s?", "-c", "copy"].map(String::from));
    if chapters.is_some() {
        a.extend(["-map_chapters", "1"].map(String::from));
    }
    a.extend(["-progress".into(), "pipe:1".into(), "-y".into(), dest.display().to_string()]);
    a
}

/// A tag from a media file's container metadata, matched case-insensitively. None if the
/// file or tag doesn't exist.
pub fn file_tag(ffprobe: &Path, file: &Path, key: &str) -> Option<String> {
    if !file.is_file() {
        return None;
    }
    let out = quiet_command(ffprobe)
        .args(["-v", "error", "-show_entries", "format_tags", "-of", "json"])
        .arg(file)
        .output()
        .ok()?;
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    json["format"]["tags"]
        .as_object()?
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .and_then(|(_, v)| v.as_str())
        .map(String::from)
}

/// ffmpeg reading raw CD audio (16-bit little-endian stereo, 44.1 kHz) on stdin and writing
/// FLAC with the given Vorbis comment tags.
pub fn flac_args(dest: &Path, tags: &[(&str, String)]) -> Vec<String> {
    let mut a: Vec<String> =
        ["-hide_banner", "-nostdin", "-v", "error", "-f", "s16le", "-ar", "44100", "-ac", "2", "-i", "pipe:0"]
            .map(String::from)
            .to_vec();
    a.extend(["-c:a", "flac", "-compression_level", "8"].map(String::from));
    for (k, v) in tags {
        if !v.is_empty() {
            a.extend(["-metadata".into(), format!("{k}={v}")]);
        }
    }
    a.extend(["-y".into(), dest.display().to_string()]);
    a
}

/// The title's chapter marks that fall inside `[start, end)`, shifted to start at zero.
/// Always begins with a chapter at 0 so the episode's opening is navigable.
pub fn chapters_within(chapters: &[f64], start: f64, end: f64) -> Vec<f64> {
    let mut out = vec![0.0];
    out.extend(chapters.iter().filter(|&&c| c > start + 5.0 && c < end - 5.0).map(|c| c - start));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(index: usize, kind: &str, id: u32, ch: u32) -> Stream {
        Stream {
            index,
            kind: kind.into(),
            codec: "ac3".into(),
            dvd_id: Some(id),
            channels: (kind == "audio").then_some(ch),
            sample_rate: (kind == "audio" && ch > 0).then_some(48000),
        }
    }

    #[test]
    fn parses_ffprobe_json_including_hex_ids() {
        let json = r#"{"streams":[{"index":0,"codec_type":"data","codec_name":"dvd_nav_packet","id":"0x1bf"},
            {"index":2,"codec_type":"audio","codec_name":"ac3","id":"0x82","channels":0}],
            "format":{"duration":"8136.5"}}"#;
        let (streams, d) = parse_probe(json);
        assert_eq!(d, Some(8136.5));
        assert_eq!(streams[1].dvd_id, Some(0x82));
        assert!(streams[1].is_malformed_audio());
        assert_eq!(streams[1].ifo_index(), Some(2));
    }

    #[test]
    fn drops_zero_channel_stub_and_nav_stream() {
        // Matrix Revolutions / Chamber of Secrets: a 0-channel AC-3 at 0x82 killed the remux.
        let streams =
            vec![s(0, "data", 0x1bf, 0), s(1, "video", 0x1e0, 0), s(2, "audio", 0x80, 6), s(3, "audio", 0x82, 0)];
        let sel = select_streams(&streams, &[(0, Some("eng".into())), (2, Some("eng".into()))], &[], &[], false);
        assert_eq!(sel.video, Some(1));
        assert_eq!(sel.audio, vec![(2, Some("eng".into()))]);
        assert_eq!(sel.dropped.len(), 2);
    }

    #[test]
    fn languages_follow_stream_id_not_discovery_order() {
        // ffmpeg discovered German (0x81) before English (0x80).
        let streams = vec![s(1, "audio", 0x81, 6), s(2, "audio", 0x80, 6)];
        let langs = [(0, Some("eng".into())), (1, Some("ger".into()))];
        let sel = select_streams(&streams, &langs, &[], &[], false);
        assert_eq!(sel.audio, vec![(1, Some("ger".into())), (2, Some("eng".into()))]);
    }

    #[test]
    fn english_only_keeps_english_audio_and_subs() {
        let streams =
            vec![s(1, "audio", 0x80, 6), s(2, "audio", 0x81, 6), s(3, "subtitle", 0x20, 0), s(4, "subtitle", 0x21, 0)];
        let a = [(0, Some("eng".into())), (1, Some("ger".into()))];
        let sub = [(0, Some("ger".into())), (1, Some("eng".into()))];
        let sel = select_streams(&streams, &a, &sub, &[], true);
        assert_eq!(sel.audio, vec![(1, Some("eng".into()))]);
        assert_eq!(sel.subtitles, vec![(4, Some("eng".into()))]);
    }

    #[test]
    fn chapters_are_shifted_into_each_episode() {
        let ch = [0.0, 229.3, 1651.9, 1894.9, 2706.9];
        assert_eq!(
            chapters_within(&ch, 1710.6, 3420.5).iter().map(|c| c.round()).collect::<Vec<_>>(),
            vec![0.0, 184.0, 996.0]
        );
        let args = cut_args(Path::new("a.mkv"), Path::new("b.mkv"), 10.0, Some(20.0), Some(Path::new("c.txt")));
        assert!(args.windows(2).any(|w| w == ["-map_chapters", "1"]));
    }

    #[test]
    fn flac_args_read_cd_audio_from_stdin_and_skip_empty_tags() {
        let args = flac_args(Path::new("t.flac"), &[("title", "Help!".into()), ("date", String::new())]);
        assert!(args.windows(2).any(|w| w == ["-f", "s16le"]));
        assert!(args.windows(2).any(|w| w == ["-metadata", "title=Help!"]));
        assert!(!args.iter().any(|a| a.starts_with("date=")));
    }

    #[test]
    fn english_only_drops_flagged_commentary() {
        let streams = vec![s(1, "audio", 0x80, 2), s(2, "audio", 0x81, 6)];
        let a = [(0, Some("eng".into())), (1, Some("eng".into()))];
        let sel = select_streams(&streams, &a, &[], &[1], true);
        assert_eq!(sel.audio, vec![(1, Some("eng".into()))]);
    }

    #[test]
    fn english_only_keeps_one_english_track_when_commentary_is_unflagged() {
        // Little Britain S1: two English stereo tracks, the second a commentary 5 dB quieter.
        let streams = vec![s(1, "audio", 0x80, 2), s(2, "audio", 0x81, 2)];
        let a = [(0, Some("eng".into())), (1, Some("eng".into()))];
        let sel = select_streams(&streams, &a, &[], &[], true);
        assert_eq!(sel.audio, vec![(1, Some("eng".into()))]);
        // ...but a 5.1 main track listed second wins over a stereo first track.
        let streams = vec![s(1, "audio", 0x80, 2), s(2, "audio", 0x81, 6)];
        assert_eq!(select_streams(&streams, &a, &[], &[], true).audio, vec![(2, Some("eng".into()))]);
    }

    #[test]
    fn english_only_with_untagged_audio_keeps_first_track() {
        let streams = vec![s(1, "audio", 0x80, 6), s(2, "audio", 0x81, 2)];
        let sel = select_streams(&streams, &[], &[], &[], true);
        assert_eq!(sel.audio.len(), 1);
        assert_eq!(sel.audio[0].0, 1);
    }

    #[test]
    fn remux_maps_selected_streams_with_probe_limits() {
        let sel = Selection {
            video: Some(1),
            audio: vec![(2, Some("eng".into()))],
            subtitles: vec![(5, None)],
            dropped: vec![],
        };
        let a = remux_args(Path::new("in.vob"), Path::new("out.mkv"), &sel, None).join(" ");
        assert!(a.contains("-probesize 500M -analyzeduration 900M"));
        assert!(a.contains("+genpts+igndts"));
        assert!(a.contains("-map 0:1 -map 0:2 -map 0:5"));
        assert!(a.contains("-metadata:s:a:0 language=eng"));
        assert!(!a.contains("0:a?"));
    }

    #[test]
    fn chapters_run_to_next_and_last_to_end() {
        let m = chapters_metadata(&[0.0, 60.0], 90.0);
        assert!(m.contains("START=0\nEND=60000"));
        assert!(m.contains("START=60000\nEND=90000"));
    }

    #[test]
    fn parses_blackdetect_lines() {
        let log = "[Parsed_blackdetect_0 @ 0x1] black_start:1546.9 black_end:1551.068 black_duration:4.168\nframe=1";
        assert_eq!(parse_blackdetect(log), vec![Black { start: 1546.9, end: 1551.068 }]);
    }
}
