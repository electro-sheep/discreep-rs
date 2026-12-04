//! Parse `VTS_nn_0.IFO`: track languages, chapter marks, durations and aspect ratio.
//!
//! Offsets follow the DVD-Video spec / libdvdread's `ifo_types.h`. They are named constants
//! because a one-byte error here yields plausible nonsense rather than an obvious failure.

const VTS_IDENTIFIER: &[u8] = b"DVDVIDEO-VTS";
const SECTOR: usize = 2048;

const OFF_VTS_PGCIT: usize = 0x0CC;
const OFF_VIDEO_ATTR: usize = 0x200;
const OFF_AUDIO_COUNT: usize = 0x203;
const OFF_AUDIO_ATTR: usize = 0x204;
const AUDIO_ATTR_SIZE: usize = 8;
const MAX_AUDIO: usize = 8;
const OFF_SUBP_COUNT: usize = 0x255;
const OFF_SUBP_ATTR: usize = 0x256;
const SUBP_ATTR_SIZE: usize = 6;
const MAX_SUBP: usize = 32;

const PGC_NR_PROGRAMS: usize = 0x02;
const PGC_NR_CELLS: usize = 0x03;
const PGC_PLAYBACK_TIME: usize = 0x04;
const PGC_AUDIO_CONTROL: usize = 0x0C;
const PGC_SUBP_CONTROL: usize = 0x1C;
const PGC_PROGRAM_MAP: usize = 0x0E6;
const PGC_CELL_PLAYBACK: usize = 0x0E8;
const CELL_SIZE: usize = 24;

fn u16be(d: &[u8], o: usize) -> usize {
    d.get(o..o + 2).map_or(0, |b| u16::from_be_bytes([b[0], b[1]]) as usize)
}
fn u32be(d: &[u8], o: usize) -> u32 {
    d.get(o..o + 4).map_or(0, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}
fn bcd(v: u8) -> u32 {
    ((v >> 4) * 10 + (v & 0x0F)) as u32
}

/// Four-byte DVD time: BCD hours, minutes, seconds, then frame-rate code + BCD frames.
pub fn parse_bcd_time(d: &[u8]) -> f64 {
    if d.len() < 4 {
        return 0.0;
    }
    let rate = match (d[3] & 0xC0) >> 6 {
        3 => 30000.0 / 1001.0,
        _ => 25.0,
    };
    let frames = bcd(d[3] & 0x3F) as f64;
    (bcd(d[0]) * 3600 + bcd(d[1]) * 60 + bcd(d[2])) as f64 + frames / rate
}

/// ISO 639-1 (what IFOs store) to ISO 639-2/B (what Matroska wants).
pub fn to_iso639_2(code: &str) -> String {
    let map = [
        ("en", "eng"),
        ("fr", "fre"),
        ("de", "ger"),
        ("es", "spa"),
        ("it", "ita"),
        ("nl", "dut"),
        ("pt", "por"),
        ("sv", "swe"),
        ("no", "nor"),
        ("da", "dan"),
        ("fi", "fin"),
        ("pl", "pol"),
        ("ru", "rus"),
        ("ja", "jpn"),
        ("zh", "chi"),
        ("ko", "kor"),
        ("ar", "ara"),
        ("he", "heb"),
        ("iw", "heb"),
        ("hu", "hun"),
        ("cs", "cze"),
        ("el", "gre"),
        ("tr", "tur"),
        ("th", "tha"),
        ("hi", "hin"),
        ("is", "ice"),
        ("ro", "rum"),
        ("bg", "bul"),
        ("hr", "hrv"),
        ("uk", "ukr"),
    ];
    let lower = code.to_ascii_lowercase();
    map.iter().find(|(a, _)| *a == lower).map_or(lower, |(_, b)| (*b).to_string())
}

#[derive(Debug, Clone, Default)]
pub struct AudioAttr {
    pub coding: String,
    pub channels: u8,
    pub language: Option<String>,
    /// Code extension: 0 unspecified, 1 normal, 2 visually impaired, 3/4 director's comments.
    pub extension: u8,
}

impl AudioAttr {
    /// Commentary or audio description - never the track you watch the programme with.
    pub fn is_commentary(&self) -> bool {
        matches!(self.extension, 2..=4)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Pgc {
    pub duration: f64,
    /// Each cell's first and last sector (within the title set's VOBs) and running time.
    /// Chains can share cells, so these tell what is really distinct on the disc.
    pub cells: Vec<Cell>,
    pub chapters: Vec<f64>,
    pub audio_present: Vec<usize>,
    pub subp_present: Vec<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Cell {
    pub first_sector: u32,
    pub last_sector: u32,
    pub duration: f64,
}

#[derive(Debug, Clone, Default)]
pub struct TitleSetInfo {
    pub widescreen: bool,
    pub pal: bool,
    pub audio: Vec<AudioAttr>,
    pub subtitles: Vec<Option<String>>,
    pub chains: Vec<Pgc>,
}

fn language(d: &[u8]) -> Option<String> {
    let raw = d.get(0..2)?;
    raw.iter().all(u8::is_ascii_alphabetic).then(|| String::from_utf8_lossy(raw).to_ascii_lowercase())
}

fn parse_pgc(data: &[u8], offset: usize) -> Option<Pgc> {
    let pgc = data.get(offset..)?;
    if pgc.len() < PGC_CELL_PLAYBACK + 2 {
        return None;
    }
    let programs = pgc[PGC_NR_PROGRAMS] as usize;
    let cells = pgc[PGC_NR_CELLS] as usize;
    let duration = parse_bcd_time(&pgc[PGC_PLAYBACK_TIME..PGC_PLAYBACK_TIME + 4]);
    let map_off = u16be(pgc, PGC_PROGRAM_MAP);
    let cell_off = u16be(pgc, PGC_CELL_PLAYBACK);

    let mut cumulative = vec![0.0];
    let mut cell_list = Vec::new();
    if cell_off != 0 {
        for i in 0..cells {
            let start = cell_off + i * CELL_SIZE;
            let Some(block) = pgc.get(start..start + CELL_SIZE) else { break };
            let last = *cumulative.last().unwrap();
            let time = parse_bcd_time(&block[4..8]);
            cumulative.push(last + time);
            cell_list.push(Cell { first_sector: u32be(block, 8), last_sector: u32be(block, 20), duration: time });
        }
    }
    let mut chapters = Vec::new();
    if map_off != 0 {
        for i in 0..programs {
            let Some(&cell) = pgc.get(map_off + i) else { break };
            if let Some(&t) = (cell as usize).checked_sub(1).and_then(|c| cumulative.get(c)) {
                chapters.push(t);
            }
        }
    }
    let audio_present = (0..8).filter(|i| u16be(pgc, PGC_AUDIO_CONTROL + i * 2) & 0x8000 != 0).collect();
    let subp_present = (0..32).filter(|i| u32be(pgc, PGC_SUBP_CONTROL + i * 4) & 0x8000_0000 != 0).collect();
    Some(Pgc { duration, cells: cell_list, chapters, audio_present, subp_present })
}

pub fn parse_vts_ifo(data: &[u8]) -> Option<TitleSetInfo> {
    if !data.starts_with(VTS_IDENTIFIER) || data.len() < OFF_SUBP_ATTR {
        return None;
    }
    let video = u16be(data, OFF_VIDEO_ATTR);
    let audio_count = (data[OFF_AUDIO_COUNT] as usize).min(MAX_AUDIO);
    let audio = (0..audio_count)
        .filter_map(|i| data.get(OFF_AUDIO_ATTR + i * AUDIO_ATTR_SIZE..OFF_AUDIO_ATTR + (i + 1) * AUDIO_ATTR_SIZE))
        .map(|a| AudioAttr {
            coding: match (a[0] & 0xE0) >> 5 {
                0 => "ac3",
                2 => "mpeg1",
                3 => "mpeg2",
                4 => "lpcm",
                6 => "dts",
                _ => "?",
            }
            .into(),
            channels: (a[1] & 0x07) + 1,
            language: if (a[0] & 0x0C) >> 2 == 1 { language(&a[2..4]) } else { None },
            extension: a[5],
        })
        .collect();
    let subp_count = (data.get(OFF_SUBP_COUNT).copied().unwrap_or(0) as usize).min(MAX_SUBP);
    let subtitles = (0..subp_count)
        .map(|i| {
            data.get(OFF_SUBP_ATTR + i * SUBP_ATTR_SIZE..OFF_SUBP_ATTR + (i + 1) * SUBP_ATTR_SIZE)
                .and_then(|s| if s[0] & 0x03 == 1 { language(&s[2..4]) } else { None })
        })
        .collect();

    let mut chains = Vec::new();
    let pgcit_sector = u32be(data, OFF_VTS_PGCIT) as usize;
    if let Some(pgcit) = data.get(pgcit_sector * SECTOR..).filter(|_| pgcit_sector != 0) {
        let count = u16be(pgcit, 0);
        for i in 0..count {
            let pgc_off = u32be(pgcit, 8 + i * 8 + 4) as usize;
            if let Some(pgc) = parse_pgc(pgcit, pgc_off) {
                chains.push(pgc);
            }
        }
    }
    Some(TitleSetInfo {
        widescreen: (video >> 10) & 0x03 == 3,
        pal: (video >> 12) & 0x03 == 1,
        audio,
        subtitles,
        chains,
    })
}

impl TitleSetInfo {
    /// The longest program chain: on a film disc, the feature itself.
    pub fn main_chain(&self) -> Option<&Pgc> {
        self.chains.iter().max_by(|a, b| a.duration.total_cmp(&b.duration))
    }
    pub fn duration(&self) -> f64 {
        self.main_chain().map_or(0.0, |c| c.duration)
    }
    pub fn chapters(&self) -> Vec<f64> {
        self.main_chain().map(|c| c.chapters.clone()).unwrap_or_default()
    }
    /// Languages (ISO 639-2) of the audio tracks the main title actually carries, by IFO index.
    pub fn audio_languages(&self) -> Vec<(usize, Option<String>)> {
        let present = self.main_chain().map(|c| c.audio_present.clone()).filter(|v| !v.is_empty());
        let indices = present.unwrap_or_else(|| (0..self.audio.len()).collect());
        indices
            .into_iter()
            .filter(|&i| i < self.audio.len())
            .map(|i| (i, self.audio[i].language.as_deref().map(to_iso639_2)))
            .collect()
    }
    /// IFO slots of the audio tracks the disc marks as commentary or audio description.
    pub fn commentary_slots(&self) -> Vec<usize> {
        self.audio.iter().enumerate().filter(|(_, a)| a.is_commentary()).map(|(i, _)| i).collect()
    }

    /// When the title set holds each episode as its own program chain as well as a
    /// "play all" chain, the episode lengths in order. Empty if the chains don't add up.
    pub fn episode_lengths(&self) -> Vec<f64> {
        let total = self.duration();
        let parts: Vec<f64> =
            self.chains.iter().map(|c| c.duration).filter(|&d| d >= 5.0 * 60.0 && d < total * 0.9).collect();
        let sum: f64 = parts.iter().sum();
        if parts.len() >= 2 && (sum - total).abs() <= total * 0.03 { parts } else { Vec::new() }
    }

    pub fn subtitle_languages(&self) -> Vec<(usize, Option<String>)> {
        let present = self.main_chain().map(|c| c.subp_present.clone()).filter(|v| !v.is_empty());
        let indices = present.unwrap_or_else(|| (0..self.subtitles.len()).collect());
        indices
            .into_iter()
            .filter(|&i| i < self.subtitles.len())
            .map(|i| (i, self.subtitles[i].as_deref().map(to_iso639_2)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bcd_time_is_decimal_not_hex() {
        // 1:59:30 and 12 frames at PAL (code 1 in the top bits).
        let t = parse_bcd_time(&[0x01, 0x59, 0x30, 0x40 | 0x12]);
        assert!((t - (3600.0 + 59.0 * 60.0 + 30.0 + 12.0 / 25.0)).abs() < 1e-9);
    }

    #[test]
    fn language_codes_map_to_matroska() {
        assert_eq!(to_iso639_2("EN"), "eng");
        assert_eq!(to_iso639_2("iw"), "heb");
        assert_eq!(to_iso639_2("xx"), "xx");
    }

    #[test]
    fn rejects_non_vts_data() {
        assert!(parse_vts_ifo(b"DVDVIDEO-VMG....").is_none());
    }

    #[test]
    fn reads_attributes_and_chapters_from_synthetic_ifo() {
        let mut d = vec![0u8; SECTOR * 2];
        d[..12].copy_from_slice(VTS_IDENTIFIER);
        d[OFF_VIDEO_ATTR..OFF_VIDEO_ATTR + 2].copy_from_slice(&((1u16 << 12) | (3 << 10)).to_be_bytes());
        d[OFF_AUDIO_COUNT] = 1;
        d[OFF_AUDIO_ATTR] = 0x04; // ac3, language present
        d[OFF_AUDIO_ATTR + 1] = 5; // 6 channels
        d[OFF_AUDIO_ATTR + 2..OFF_AUDIO_ATTR + 4].copy_from_slice(b"en");
        d[OFF_SUBP_COUNT] = 1;
        d[OFF_SUBP_ATTR] = 1;
        d[OFF_SUBP_ATTR + 2..OFF_SUBP_ATTR + 4].copy_from_slice(b"de");
        d[OFF_VTS_PGCIT..OFF_VTS_PGCIT + 4].copy_from_slice(&1u32.to_be_bytes());

        let pgcit = SECTOR;
        d[pgcit..pgcit + 2].copy_from_slice(&1u16.to_be_bytes());
        d[pgcit + 12..pgcit + 16].copy_from_slice(&16u32.to_be_bytes());
        let pgc = pgcit + 16;
        d[pgc + PGC_NR_PROGRAMS] = 2;
        d[pgc + PGC_NR_CELLS] = 2;
        d[pgc + PGC_PLAYBACK_TIME..pgc + PGC_PLAYBACK_TIME + 4].copy_from_slice(&[0x00, 0x20, 0x00, 0x40]);
        d[pgc + PGC_AUDIO_CONTROL] = 0x80;
        d[pgc + PGC_SUBP_CONTROL] = 0x80;
        d[pgc + PGC_PROGRAM_MAP..pgc + PGC_PROGRAM_MAP + 2].copy_from_slice(&0x100u16.to_be_bytes());
        d[pgc + PGC_CELL_PLAYBACK..pgc + PGC_CELL_PLAYBACK + 2].copy_from_slice(&0x110u16.to_be_bytes());
        d[pgc + 0x100] = 1;
        d[pgc + 0x101] = 2;
        d[pgc + 0x110 + 4..pgc + 0x110 + 8].copy_from_slice(&[0x00, 0x10, 0x00, 0x40]);
        d[pgc + 0x110 + CELL_SIZE + 4..pgc + 0x110 + CELL_SIZE + 8].copy_from_slice(&[0x00, 0x10, 0x00, 0x40]);

        let info = parse_vts_ifo(&d).unwrap();
        assert!(info.widescreen && info.pal);
        assert_eq!(info.audio[0].channels, 6);
        assert_eq!(info.audio_languages(), vec![(0, Some("eng".into()))]);
        assert_eq!(info.subtitle_languages(), vec![(0, Some("ger".into()))]);
        assert_eq!(info.duration(), 1200.0);
        assert_eq!(info.chapters(), vec![0.0, 600.0]);
    }
}
