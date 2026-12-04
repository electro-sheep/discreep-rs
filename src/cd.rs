//! Audio CDs: the table of contents, raw CD-DA reads, and the MusicBrainz disc ID.
//!
//! An audio CD has no filesystem - just tracks of 16-bit stereo PCM at 44.1 kHz, in
//! 2352-byte sectors, 75 to the second. Windows hands them over through two IOCTLs on the
//! raw device: READ_TOC for the track list and RAW_READ (mode CDDA) for the audio.

use anyhow::{Result, anyhow, bail};
use base64::Engine;

/// Bytes of audio per CD sector: 588 stereo 16-bit samples.
pub const RAW_SECTOR: usize = 2352;
pub const SECTORS_PER_SECOND: u32 = 75;
/// Every disc starts with a 2-second pregap; TOC addresses count from before it.
const PREGAP: u32 = 150;
/// On an enhanced CD the data session starts this far after the last audio track ends.
const SESSION_GAP: u32 = 11_400;
/// Windows rejects raw reads over 64 KB: 27 sectors fit.
pub const READ_CHUNK: u32 = 26;

#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    pub number: u32,
    /// Logical block address of the first sector.
    pub start: u32,
    pub sectors: u32,
    pub audio: bool,
}

impl Track {
    pub fn seconds(&self) -> f64 {
        self.sectors as f64 / SECTORS_PER_SECOND as f64
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Toc {
    pub tracks: Vec<Track>,
    /// LBA where the last session's lead-out starts.
    pub leadout: u32,
}

impl Toc {
    pub fn audio_tracks(&self) -> Vec<&Track> {
        self.tracks.iter().filter(|t| t.audio).collect()
    }

    pub fn is_audio_cd(&self) -> bool {
        self.tracks.first().is_some_and(|t| t.audio)
    }

    pub fn seconds(&self) -> f64 {
        self.audio_tracks().iter().map(|t| t.seconds()).sum()
    }

    /// End of the audio: the lead-out, or on an enhanced CD where the data track begins
    /// less the gap between sessions.
    fn audio_leadout(&self) -> u32 {
        match self.tracks.iter().find(|t| !t.audio) {
            Some(data) if self.is_audio_cd() => data.start - SESSION_GAP,
            _ => self.leadout,
        }
    }

    /// MusicBrainz disc ID: SHA-1 over the first/last track numbers and the frame offsets
    /// of the lead-out and 99 track slots, base64 with `._-` for `+/=`.
    pub fn musicbrainz_id(&self) -> String {
        let audio = self.audio_tracks();
        let (first, last) = (audio.first().map_or(1, |t| t.number), audio.last().map_or(1, |t| t.number));
        let mut s = format!("{first:02X}{last:02X}{:08X}", self.audio_leadout() + PREGAP);
        for i in 1..=99 {
            let offset = audio.iter().find(|t| t.number == i).map_or(0, |t| t.start + PREGAP);
            s += &format!("{offset:08X}");
        }
        let digest = sha1_smol::Sha1::from(s.as_bytes()).digest().bytes();
        base64::engine::general_purpose::STANDARD.encode(digest).replace('+', ".").replace('/', "_").replace('=', "-")
    }

    /// The `toc` parameter for a MusicBrainz fuzzy lookup: first, last, lead-out, offsets.
    pub fn musicbrainz_toc(&self) -> String {
        let audio = self.audio_tracks();
        let mut parts = vec![
            audio.first().map_or(1, |t| t.number).to_string(),
            audio.last().map_or(1, |t| t.number).to_string(),
            (self.audio_leadout() + PREGAP).to_string(),
        ];
        parts.extend(audio.iter().map(|t| (t.start + PREGAP).to_string()));
        parts.join("+")
    }
}

/// Build the TOC from `(track number, start LBA, is audio)` entries in disc order,
/// the last being the lead-out.
pub fn toc_from_entries(entries: &[(u32, u32, bool)]) -> Option<Toc> {
    let &(_, leadout, _) = entries.last()?;
    let mut tracks = Vec::new();
    for (i, w) in entries.windows(2).enumerate() {
        let ((number, start, audio), (_, next, next_audio)) = (w[0], w[1]);
        let mut end = next;
        // An audio track followed by a data track (not the lead-out) ends a session.
        if audio && !next_audio && i + 2 < entries.len() {
            end = end.saturating_sub(SESSION_GAP);
        }
        tracks.push(Track { number, start, sectors: end.saturating_sub(start), audio });
    }
    (!tracks.is_empty()).then_some(Toc { tracks, leadout })
}

/// Parse a Windows `CDROM_TOC` (MSF addresses): 2 bytes length, first and last track
/// numbers, then 8-byte entries ending with the lead-out (track 0xAA).
pub fn parse_toc(buf: &[u8]) -> Option<Toc> {
    if buf.len() < 4 {
        return None;
    }
    let (first, last) = (buf[2] as usize, buf[3] as usize);
    if first == 0 || last < first || last > 99 {
        return None;
    }
    let mut entries = Vec::new();
    for i in 0..=(last - first + 1) {
        let e = buf.get(4 + i * 8..4 + i * 8 + 8)?;
        let control = e[1] & 0x0F;
        let lba = ((e[5] as u32 * 60 + e[6] as u32) * SECTORS_PER_SECOND + e[7] as u32).checked_sub(PREGAP)?;
        entries.push((e[2] as u32, lba, control & 0x04 == 0));
    }
    toc_from_entries(&entries)
}

/// The raw CD device: `E:` on Windows, `/dev/sr0` on Linux.
pub struct CdDrive {
    inner: platform::Device,
}

impl CdDrive {
    pub fn open(drive: &str) -> Result<Self> {
        Ok(Self { inner: platform::Device::open(drive)? })
    }

    /// The disc's track list, or an error if there is no disc or it has no TOC.
    pub fn read_toc(&self) -> Result<Toc> {
        self.inner.read_toc()
    }

    /// Read `count` (at most `READ_CHUNK`) raw audio sectors from `lba` into `buf`.
    pub fn read_audio(&self, lba: u32, count: u32, buf: &mut [u8]) -> Result<()> {
        if count > READ_CHUNK + 1 || buf.len() < count as usize * RAW_SECTOR {
            bail!("bad read request");
        }
        self.inner.read_audio(lba, count, buf)
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use core::ffi::c_void;

    unsafe extern "system" {
        fn CreateFileW(n: *const u16, a: u32, s: u32, sec: *const c_void, d: u32, f: u32, t: isize) -> isize;
        fn DeviceIoControl(
            h: isize,
            code: u32,
            inb: *const c_void,
            inl: u32,
            outb: *mut c_void,
            outl: u32,
            ret: *mut u32,
            ov: *mut c_void,
        ) -> i32;
        fn CloseHandle(h: isize) -> i32;
        fn GetLastError() -> u32;
    }
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ_WRITE: u32 = 0x3;
    const OPEN_EXISTING: u32 = 3;
    const IOCTL_CDROM_READ_TOC: u32 = 0x0002_4000;
    const IOCTL_CDROM_RAW_READ: u32 = 0x0002_403E;
    const CDDA: u32 = 2;

    #[repr(C)]
    struct RawReadInfo {
        disk_offset: i64,
        sector_count: u32,
        track_mode: u32,
    }

    pub struct Device(isize);

    impl Device {
        pub fn open(drive: &str) -> Result<Self> {
            let path = format!("\\\\.\\{}", drive.trim_end_matches(['\\', '/']));
            let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
            // SAFETY: NUL-terminated path; the handle is closed in Drop.
            let h = unsafe {
                CreateFileW(wide.as_ptr(), GENERIC_READ, FILE_SHARE_READ_WRITE, std::ptr::null(), OPEN_EXISTING, 0, 0)
            };
            if h == -1 {
                bail!("cannot open {path} (error {})", unsafe { GetLastError() });
            }
            Ok(Self(h))
        }

        fn ioctl(&self, code: u32, input: &[u8], output: &mut [u8]) -> Result<usize> {
            let mut got = 0u32;
            // SAFETY: both buffers are valid for the lengths passed.
            let ok = unsafe {
                DeviceIoControl(
                    self.0,
                    code,
                    input.as_ptr().cast(),
                    input.len() as u32,
                    output.as_mut_ptr().cast(),
                    output.len() as u32,
                    &mut got,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                bail!("error {}", unsafe { GetLastError() });
            }
            Ok(got as usize)
        }

        pub fn read_toc(&self) -> Result<Toc> {
            let mut buf = [0u8; 804];
            let got =
                self.ioctl(IOCTL_CDROM_READ_TOC, &[], &mut buf).map_err(|e| anyhow!("no table of contents ({e})"))?;
            parse_toc(&buf[..got]).ok_or_else(|| anyhow!("unreadable table of contents"))
        }

        pub fn read_audio(&self, lba: u32, count: u32, buf: &mut [u8]) -> Result<()> {
            let info = RawReadInfo { disk_offset: lba as i64 * 2048, sector_count: count, track_mode: CDDA };
            // SAFETY: RawReadInfo is plain repr(C) data.
            let input = unsafe {
                std::slice::from_raw_parts(
                    (&info as *const RawReadInfo).cast::<u8>(),
                    std::mem::size_of::<RawReadInfo>(),
                )
            };
            let need = count as usize * RAW_SECTOR;
            let got = self
                .ioctl(IOCTL_CDROM_RAW_READ, input, &mut buf[..need])
                .map_err(|e| anyhow!("read failed at sector {lba} ({e})"))?;
            if got < need {
                bail!("short read at sector {lba}");
            }
            Ok(())
        }
    }

    impl Drop for Device {
        fn drop(&mut self) {
            // SAFETY: handle from CreateFileW, closed once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;

    // <linux/cdrom.h>
    const CDROMREADTOCHDR: libc::c_ulong = 0x5305;
    const CDROMREADTOCENTRY: libc::c_ulong = 0x5306;
    const CDROMREADAUDIO: libc::c_ulong = 0x530e;
    const CDROM_LBA: u8 = 0x01;
    const CDROM_LEADOUT: u8 = 0xAA;
    const CDROM_DATA_TRACK: u8 = 0x04;

    #[repr(C)]
    struct TocHeader {
        first: u8,
        last: u8,
    }

    #[repr(C)]
    struct TocEntry {
        track: u8,
        adr_ctrl: u8, // adr: low 4 bits, ctrl: high 4 bits
        format: u8,
        addr: i32, // lba with CDROM_LBA
        datamode: u8,
    }

    #[repr(C)]
    struct ReadAudio {
        addr: i32,
        addr_format: u8,
        nframes: libc::c_int,
        buf: *mut u8,
    }

    pub struct Device(libc::c_int);

    impl Device {
        pub fn open(drive: &str) -> Result<Self> {
            let path = std::ffi::CString::new(drive)?;
            // SAFETY: NUL-terminated path; closed in Drop. O_NONBLOCK lets an empty or
            // not-yet-ready drive open so its status can be read.
            let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK) };
            if fd < 0 {
                bail!("cannot open {drive}: {}", std::io::Error::last_os_error());
            }
            Ok(Self(fd))
        }

        pub fn read_toc(&self) -> Result<Toc> {
            let mut hdr = TocHeader { first: 0, last: 0 };
            // SAFETY: the kernel fills the struct passed.
            if unsafe { libc::ioctl(self.0, CDROMREADTOCHDR as _, &mut hdr) } < 0 {
                bail!("no table of contents: {}", std::io::Error::last_os_error());
            }
            let mut entries = Vec::new();
            for t in (hdr.first..=hdr.last).chain(Some(CDROM_LEADOUT)) {
                let mut e = TocEntry { track: t, adr_ctrl: 0, format: CDROM_LBA, addr: 0, datamode: 0 };
                // SAFETY: as above.
                if unsafe { libc::ioctl(self.0, CDROMREADTOCENTRY as _, &mut e) } < 0 {
                    bail!("cannot read track {t}: {}", std::io::Error::last_os_error());
                }
                entries.push((t as u32, e.addr.max(0) as u32, (e.adr_ctrl >> 4) & CDROM_DATA_TRACK == 0));
            }
            toc_from_entries(&entries).ok_or_else(|| anyhow!("empty table of contents"))
        }

        pub fn read_audio(&self, lba: u32, count: u32, buf: &mut [u8]) -> Result<()> {
            let mut req =
                ReadAudio { addr: lba as i32, addr_format: CDROM_LBA, nframes: count as _, buf: buf.as_mut_ptr() };
            // SAFETY: buf holds count * 2352 bytes (checked by the caller).
            if unsafe { libc::ioctl(self.0, CDROMREADAUDIO as _, &mut req) } < 0 {
                bail!("read failed at sector {lba}: {}", std::io::Error::last_os_error());
            }
            Ok(())
        }
    }

    impl Drop for Device {
        fn drop(&mut self) {
            // SAFETY: fd from open, closed once.
            unsafe { libc::close(self.0) };
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod platform {
    use super::*;
    pub struct Device;
    impl Device {
        pub fn open(_: &str) -> Result<Self> {
            bail!("audio CDs are supported on Windows and Linux")
        }
        pub fn read_toc(&self) -> Result<Toc> {
            unreachable!()
        }
        pub fn read_audio(&self, _: u32, _: u32, _: &mut [u8]) -> Result<()> {
            unreachable!()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(track: u8, control: u8, lba: u32) -> [u8; 8] {
        let f = lba + PREGAP;
        let (m, s, fr) = (f / (60 * 75), (f / 75) % 60, f % 75);
        [0, control, track, 0, 0, m as u8, s as u8, fr as u8]
    }

    fn toc_bytes(first: u8, last: u8, entries: &[[u8; 8]]) -> Vec<u8> {
        let mut b = vec![0, 0, first, last];
        for e in entries {
            b.extend(e);
        }
        b
    }

    #[test]
    fn parses_tracks_and_lengths() {
        let b = toc_bytes(1, 3, &[entry(1, 0, 0), entry(2, 0, 15_000), entry(3, 0, 30_000), entry(0xAA, 0, 50_000)]);
        let toc = parse_toc(&b).unwrap();
        assert_eq!(toc.tracks.len(), 3);
        assert_eq!(toc.tracks[1], Track { number: 2, start: 15_000, sectors: 15_000, audio: true });
        assert_eq!(toc.leadout, 50_000);
        assert!((toc.seconds() - 50_000.0 / 75.0).abs() < 1e-9);
    }

    #[test]
    fn enhanced_cd_data_track_is_not_audio() {
        let b = toc_bytes(1, 3, &[entry(1, 0, 0), entry(2, 0, 20_000), entry(3, 4, 60_000), entry(0xAA, 4, 90_000)]);
        let toc = parse_toc(&b).unwrap();
        assert_eq!(toc.audio_tracks().len(), 2);
        assert_eq!(toc.tracks[1].sectors, 60_000 - 20_000 - SESSION_GAP);
        assert!(toc.is_audio_cd());
    }

    #[test]
    fn a_dvd_is_not_an_audio_cd() {
        let b = toc_bytes(1, 1, &[entry(1, 4, 0), entry(0xAA, 4, 2_000_000)]);
        assert!(!parse_toc(&b).unwrap().is_audio_cd());
    }

    #[test]
    fn musicbrainz_disc_id_matches_reference() {
        // Example from the MusicBrainz disc ID spec: 6 tracks, lead-out 95462.
        let offsets = [150u32, 15363, 32314, 46592, 63414, 80489];
        let mut tracks = Vec::new();
        for (i, &o) in offsets.iter().enumerate() {
            let next = offsets.get(i + 1).copied().unwrap_or(95462);
            tracks.push(Track { number: i as u32 + 1, start: o - PREGAP, sectors: next - o, audio: true });
        }
        let toc = Toc { tracks, leadout: 95462 - PREGAP };
        assert_eq!(toc.musicbrainz_id(), "49HHV7Eb8UKF3aQiNmu1GR8vKTY-");
        assert_eq!(toc.musicbrainz_toc(), "1+6+95462+150+15363+32314+46592+63414+80489");
    }
}
