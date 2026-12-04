//! Minimal ISO 9660 reader: where does each VIDEO_TS file physically live?
//!
//! libdvdcss must be told where each VOB begins to derive its key, and Windows will list
//! files but not their sector addresses. DVDs carry a UDF *and* an ISO 9660 filesystem
//! describing the same files; ISO 9660 is far simpler to parse.
//!
//! Everything is a pure function over a sector-reading closure, so it is tested with
//! synthetic sectors and no disc.

use crate::dvdcss::SECTOR_SIZE;

const PVD_LBA: u32 = 16;
const STANDARD_ID: &[u8] = b"CD001";
const TYPE_PRIMARY: u8 = 1;
const TYPE_TERMINATOR: u8 = 255;
const MAX_DESCRIPTORS: u32 = 32;
const FLAG_DIRECTORY: u8 = 0x02;
const MIN_RECORD: usize = 34;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub lba: u32,
    pub size: u64,
    pub is_dir: bool,
}

impl DirEntry {
    pub fn sectors(&self) -> u32 {
        self.size.div_ceil(SECTOR_SIZE as u64) as u32
    }
}

#[derive(Debug, Clone)]
pub struct Volume {
    pub label: String,
    pub root: DirEntry,
    pub sectors: u32,
}

fn le32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// Parse one directory record at `offset`. None at padding or a malformed record.
pub fn parse_record(data: &[u8], offset: usize) -> Option<DirEntry> {
    let len = *data.get(offset)? as usize;
    if len < MIN_RECORD || offset + len > data.len() {
        return None;
    }
    let rec = &data[offset..offset + len];
    let name_len = rec[32] as usize;
    let raw = rec.get(33..33 + name_len)?;
    let name = if name_len == 1 && raw[0] <= 1 {
        if raw[0] == 0 { ".".into() } else { "..".into() }
    } else {
        let s = String::from_utf8_lossy(raw);
        s.split(';').next().unwrap_or("").to_string()
    };
    Some(DirEntry { name, lba: le32(rec, 2), size: le32(rec, 10) as u64, is_dir: rec[25] & FLAG_DIRECTORY != 0 })
}

/// Every record in a directory extent. Records never straddle sectors; a zero length byte
/// means "skip to the next sector".
pub fn parse_records(data: &[u8]) -> Vec<DirEntry> {
    let mut out = Vec::new();
    for sector in data.chunks(SECTOR_SIZE) {
        let mut off = 0;
        while off < sector.len() && sector[off] != 0 {
            let Some(entry) = parse_record(sector, off) else { break };
            off += sector[off] as usize;
            if entry.name != "." && entry.name != ".." {
                out.push(entry);
            }
        }
    }
    out
}

pub fn parse_pvd(sector: &[u8]) -> Option<Volume> {
    if sector.len() < SECTOR_SIZE || sector[0] != TYPE_PRIMARY || &sector[1..6] != STANDARD_ID {
        return None;
    }
    let label =
        String::from_utf8_lossy(&sector[40..72]).trim_matches(|c: char| c == '\0' || c.is_whitespace()).to_string();
    let root = parse_record(&sector[156..190], 0)?;
    Some(Volume { label, root, sectors: le32(sector, 80) })
}

pub fn read_volume(read: &mut impl FnMut(u32) -> Option<Vec<u8>>) -> Option<Volume> {
    for i in 0..MAX_DESCRIPTORS {
        let s = read(PVD_LBA + i)?;
        if s.len() < SECTOR_SIZE || &s[1..6] != STANDARD_ID || s[0] == TYPE_TERMINATOR {
            return None;
        }
        if s[0] == TYPE_PRIMARY {
            return parse_pvd(&s);
        }
    }
    None
}

pub fn read_dir(read: &mut impl FnMut(u32) -> Option<Vec<u8>>, dir: &DirEntry) -> Vec<DirEntry> {
    let mut data = Vec::new();
    for i in 0..dir.sectors() {
        match read(dir.lba + i) {
            Some(s) => data.extend_from_slice(&s),
            None => break,
        }
    }
    parse_records(&data)
}

/// The volume and every file in VIDEO_TS with its on-disc location.
pub fn list_video_ts(read: &mut impl FnMut(u32) -> Option<Vec<u8>>) -> Option<(Volume, Vec<DirEntry>)> {
    let volume = read_volume(read)?;
    let root = read_dir(read, &volume.root);
    let vts = root.iter().find(|e| e.is_dir && e.name.eq_ignore_ascii_case("VIDEO_TS"))?.clone();
    let files = read_dir(read, &vts).into_iter().filter(|e| !e.is_dir).collect();
    Some((volume, files))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(name: &[u8], lba: u32, size: u32, dir: bool) -> Vec<u8> {
        let len = 33 + name.len() + (name.len() + 1) % 2;
        let mut r = vec![0u8; len];
        r[0] = len as u8;
        r[2..6].copy_from_slice(&lba.to_le_bytes());
        r[10..14].copy_from_slice(&size.to_le_bytes());
        r[25] = if dir { FLAG_DIRECTORY } else { 0 };
        r[32] = name.len() as u8;
        r[33..33 + name.len()].copy_from_slice(name);
        r
    }

    #[test]
    fn strips_version_suffix_and_dot_entries() {
        let mut sector = Vec::new();
        sector.extend(record(&[0], 20, 2048, true));
        sector.extend(record(&[1], 18, 2048, true));
        sector.extend(record(b"VTS_01_1.VOB;1", 300, 1_073_739_776, false));
        sector.resize(SECTOR_SIZE, 0);
        let entries = parse_records(&sector);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "VTS_01_1.VOB");
        assert_eq!(entries[0].lba, 300);
        assert_eq!(entries[0].sectors(), 524_287);
    }

    #[test]
    fn finds_video_ts_through_synthetic_disc() {
        let mut pvd = vec![0u8; SECTOR_SIZE];
        pvd[0] = TYPE_PRIMARY;
        pvd[1..6].copy_from_slice(STANDARD_ID);
        pvd[40..48].copy_from_slice(b"MY_DISC ");
        pvd[80..84].copy_from_slice(&1000u32.to_le_bytes());
        let root_rec = record(&[0], 20, 2048, true);
        pvd[156..156 + root_rec.len()].copy_from_slice(&root_rec);

        let mut root = record(b"VIDEO_TS", 21, 2048, true);
        root.resize(SECTOR_SIZE, 0);
        let mut vts = record(b"VTS_01_1.VOB;1", 100, 4096, false);
        vts.resize(SECTOR_SIZE, 0);

        let mut read = |lba: u32| match lba {
            16 => Some(pvd.clone()),
            20 => Some(root.clone()),
            21 => Some(vts.clone()),
            _ => None,
        };
        let (vol, files) = list_video_ts(&mut read).unwrap();
        assert_eq!(vol.label, "MY_DISC");
        assert_eq!(vol.sectors, 1000);
        assert_eq!(files[0].name, "VTS_01_1.VOB");
        assert_eq!(files[0].sectors(), 2);
    }
}
