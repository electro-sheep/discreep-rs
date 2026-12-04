//! Everything on a DVD that might say what it is, plus a fingerprint to recognise it again.
//!
//! The ISO 9660 volume label is often a placeholder (`DVD_VIDEO`). A DVD also carries a
//! UDF filesystem with its own volume names, a few ISO text fields, and a "provider ID" in
//! VIDEO_TS.IFO naming the studio or authoring house. None is guaranteed to hold the
//! title, so they are tried in order and generic ones are ignored.
//!
//! The fingerprint is a hash of the disc's IFO files: they hold every title, chapter
//! and sector address, so two discs with the same fingerprint are the same master.
//! Once a disc has been named, the library remembers its fingerprint, so the same disc
//! never has to be named twice.

use crate::iso9660::DirEntry;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DiscIdentity {
    pub iso_label: String,
    pub iso_volume_set: String,
    pub iso_publisher: String,
    pub iso_preparer: String,
    pub iso_application: String,
    /// `YYYY-MM-DD` the image was mastered, if recorded.
    pub created: Option<String>,
    pub udf_volume: String,
    pub udf_volume_set: String,
    pub udf_logical_volume: String,
    /// VIDEO_TS.IFO's provider ID - usually the studio or authoring house.
    pub provider: String,
    /// Hex SHA-1 of VIDEO_TS.IFO and every VTS IFO, in order.
    pub fingerprint: String,
}

impl DiscIdentity {
    /// The first of the disc's names that isn't a placeholder, as written on the disc -
    /// still carrying any series and disc numbers, for `library::parse_label`.
    pub fn best_name(&self) -> Option<String> {
        [&self.iso_label, &self.udf_logical_volume, &self.udf_volume, &self.iso_volume_set]
            .into_iter()
            .find(|n| !crate::library::is_generic_name(&crate::library::clean_label(n)))
            .cloned()
    }

    /// One line per non-empty field, for the log.
    pub fn describe(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (k, v) in [
            ("ISO volume label", &self.iso_label),
            ("ISO volume set", &self.iso_volume_set),
            ("ISO publisher", &self.iso_publisher),
            ("ISO data preparer", &self.iso_preparer),
            ("ISO application", &self.iso_application),
            ("UDF volume", &self.udf_volume),
            ("UDF volume set", &self.udf_volume_set),
            ("UDF logical volume", &self.udf_logical_volume),
            ("Provider ID", &self.provider),
            ("Fingerprint", &self.fingerprint),
        ] {
            if !v.trim().is_empty() {
                out.push(format!("{k}: {v}"));
            }
        }
        if let Some(d) = &self.created {
            out.push(format!("Mastered: {d}"));
        }
        out
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).trim_matches(|c: char| c == '\0' || c.is_whitespace()).to_string()
}

/// UDF `dstring`: compression ID (8 = one byte per char, 16 = UTF-16BE), the characters,
/// and the used length in the last byte.
pub fn dstring(d: &[u8]) -> String {
    let Some((&len, body)) = d.split_last() else { return String::new() };
    let used = (len as usize).min(d.len() - 1);
    if used < 1 {
        return String::new();
    }
    let chars = &body[1..used];
    let s = match body[0] {
        8 => chars.iter().map(|&c| c as char).collect::<String>(),
        16 => {
            let units: Vec<u16> = chars.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)).collect();
            String::from_utf16_lossy(&units)
        }
        _ => String::new(),
    };
    s.trim_matches(|c: char| c == '\0' || c.is_whitespace()).to_string()
}

/// ISO 9660 primary volume descriptor text fields (sector 16).
pub fn read_iso_fields(pvd: &[u8], id: &mut DiscIdentity) {
    if pvd.len() < 830 || &pvd[1..6] != b"CD001" {
        return;
    }
    id.iso_label = text(&pvd[40..72]);
    id.iso_volume_set = text(&pvd[190..318]);
    id.iso_publisher = text(&pvd[318..446]);
    id.iso_preparer = text(&pvd[446..574]);
    id.iso_application = text(&pvd[574..702]);
    let date = &pvd[813..821];
    if date.iter().all(u8::is_ascii_digit) && date != b"00000000" {
        let d = String::from_utf8_lossy(date);
        id.created = Some(format!("{}-{}-{}", &d[0..4], &d[4..6], &d[6..8]));
    }
}

/// UDF names: the anchor at sector 256 points to the volume descriptor sequence, whose
/// primary (tag 1) and logical (tag 6) volume descriptors carry the names.
pub fn read_udf_fields(read: &mut dyn FnMut(u32) -> Option<Vec<u8>>, id: &mut DiscIdentity) {
    let Some(anchor) = read(256) else { return };
    if anchor.len() < 24 || u16::from_le_bytes([anchor[0], anchor[1]]) != 2 {
        return;
    }
    let length = u32::from_le_bytes([anchor[16], anchor[17], anchor[18], anchor[19]]);
    let start = u32::from_le_bytes([anchor[20], anchor[21], anchor[22], anchor[23]]);
    for lba in start..start + (length / 2048).min(64) {
        let Some(d) = read(lba) else { break };
        match u16::from_le_bytes([d[0], d[1]]) {
            1 => {
                id.udf_volume = dstring(&d[24..56]);
                id.udf_volume_set = dstring(&d[72..200]);
            }
            6 => id.udf_logical_volume = dstring(&d[84..212]),
            8 => break,
            _ => {}
        }
    }
}

/// Read a whole file's sectors.
fn read_file(read: &mut dyn FnMut(u32) -> Option<Vec<u8>>, f: &DirEntry) -> Option<Vec<u8>> {
    let mut data = Vec::with_capacity(f.size as usize);
    for i in 0..f.sectors() {
        data.extend(read(f.lba + i)?);
    }
    data.truncate(f.size as usize);
    Some(data)
}

/// Gather the identity of the disc whose VIDEO_TS listing is `files`.
pub fn read_identity(read: &mut dyn FnMut(u32) -> Option<Vec<u8>>, files: &[DirEntry]) -> DiscIdentity {
    let mut id = DiscIdentity::default();
    if let Some(pvd) = read(16) {
        read_iso_fields(&pvd, &mut id);
    }
    read_udf_fields(read, &mut id);

    let mut ifos: Vec<&DirEntry> = files.iter().filter(|f| f.name.to_uppercase().ends_with(".IFO")).collect();
    ifos.sort_by_key(|f| f.name.to_uppercase());
    let mut hasher = sha1_smol::Sha1::new();
    for f in ifos {
        if let Some(data) = read_file(read, f) {
            if f.name.eq_ignore_ascii_case("VIDEO_TS.IFO") && data.len() >= 0x60 {
                id.provider = text(&data[0x40..0x60]);
            }
            hasher.update(f.name.to_uppercase().as_bytes());
            hasher.update(&data);
        }
    }
    id.fingerprint = hasher.digest().to_string()[..16].to_string();
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_udf_dstrings() {
        let mut d = vec![0u8; 32];
        d[0] = 8;
        d[1..10].copy_from_slice(b"EVOLUTION");
        d[31] = 10;
        assert_eq!(dstring(&d), "EVOLUTION");
        let mut w = vec![0u8; 32];
        w[0] = 16;
        for (i, c) in "Évo".encode_utf16().enumerate() {
            w[1 + i * 2..3 + i * 2].copy_from_slice(&c.to_be_bytes());
        }
        w[31] = 7;
        assert_eq!(dstring(&w), "Évo");
        assert_eq!(dstring(&[0u8; 32]), "");
    }

    #[test]
    fn best_name_skips_placeholders() {
        let id = DiscIdentity {
            iso_label: "DVD_VIDEO".into(),
            udf_logical_volume: "EVOLUTION_UK".into(),
            ..Default::default()
        };
        assert_eq!(id.best_name().as_deref(), Some("EVOLUTION_UK"));
        let series = DiscIdentity { iso_label: "LITTLE_BRITAIN_SERIES_2_DISC_1".into(), ..Default::default() };
        assert_eq!(series.best_name().as_deref(), Some("LITTLE_BRITAIN_SERIES_2_DISC_1"));
        let none = DiscIdentity { iso_label: "DVD_VIDEO".into(), udf_volume: "DVDVOLUME".into(), ..Default::default() };
        assert_eq!(none.best_name(), None);
    }

    #[test]
    fn reads_iso_text_fields() {
        let mut pvd = vec![b' '; 2048];
        pvd[0] = 1;
        pvd[1..6].copy_from_slice(b"CD001");
        pvd[40..49].copy_from_slice(b"DVD_VIDEO");
        pvd[318..327].copy_from_slice(b"SONY DADC");
        pvd[813..821].copy_from_slice(b"20040312");
        let mut id = DiscIdentity::default();
        read_iso_fields(&pvd, &mut id);
        assert_eq!((id.iso_label.as_str(), id.iso_publisher.as_str()), ("DVD_VIDEO", "SONY DADC"));
        assert_eq!(id.created.as_deref(), Some("2004-03-12"));
    }
}
