//! Finding external tools (ffmpeg, ffprobe, libdvdcss) and running processes quietly.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Look for `name` at a configured path, in `vendor/` (or `vendor/ffmpeg/bin/`) beside the
/// executable and the working directory, then on PATH.
pub fn locate(configured: Option<&Path>, name: &str) -> Option<PathBuf> {
    if let Some(p) = configured {
        if p.is_file() {
            return Some(p.to_path_buf());
        }
        let joined = p.join(name);
        if joined.is_file() {
            return Some(joined);
        }
    }

    let mut roots = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        for dir in exe.ancestors().skip(1).take(4) {
            roots.push(dir.to_path_buf());
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }
    for root in roots {
        for sub in ["vendor", "vendor/ffmpeg/bin", ""] {
            let candidate = root.join(sub).join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| p.is_file())
}

/// A `Command` that will not flash a console window when launched from the GUI.
pub fn quiet_command(program: &Path) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// `ffmpeg` -> `ffmpeg.exe` on Windows, unchanged elsewhere.
pub fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// Where the library goes unless the user says otherwise.
pub fn default_library() -> String {
    if cfg!(windows) {
        r"D:\Media".into()
    } else {
        std::env::var("HOME").map_or("Media".into(), |h| format!("{h}/Media"))
    }
}

/// The drive to use when none has been picked.
pub fn default_drive() -> String {
    optical_drives().into_iter().next().unwrap_or_else(|| if cfg!(windows) { "E:".into() } else { "/dev/sr0".into() })
}

/// Optical drives: letters on Windows (`["E:"]`), device nodes on Linux (`["/dev/sr0"]`).
pub fn optical_drives() -> Vec<String> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        unsafe extern "system" {
            fn GetLogicalDrives() -> u32;
            fn GetDriveTypeW(root: *const u16) -> u32;
        }
        const DRIVE_CDROM: u32 = 5;
        let mut found = Vec::new();
        // SAFETY: plain Win32 queries with a NUL-terminated wide string.
        let mask = unsafe { GetLogicalDrives() };
        for i in 0..26u32 {
            if mask & (1 << i) == 0 {
                continue;
            }
            let letter = (b'A' + i as u8) as char;
            let root: Vec<u16> = std::ffi::OsStr::new(&format!("{letter}:\\")).encode_wide().chain(Some(0)).collect();
            if unsafe { GetDriveTypeW(root.as_ptr()) } == DRIVE_CDROM {
                found.push(format!("{letter}:"));
            }
        }
        found
    }
    #[cfg(not(windows))]
    {
        let mut found: Vec<String> = (0..10).map(|i| format!("/dev/sr{i}")).filter(|p| Path::new(p).exists()).collect();
        if found.is_empty() && Path::new("/dev/cdrom").exists() {
            found.push("/dev/cdrom".into());
        }
        found
    }
}

/// Eject the tray. Best effort: failure is reported, not fatal.
pub fn eject(drive: &str) -> bool {
    if !cfg!(windows) {
        return Command::new("eject").arg(drive).status().is_ok_and(|s| s.success());
    }
    let script = format!(
        "(New-Object -ComObject Shell.Application).Namespace(17).ParseName('{}').InvokeVerb('Eject')",
        drive.trim_end_matches(['\\', '/'])
    );
    quiet_command(Path::new("powershell"))
        .args(["-NoProfile", "-Command", &script])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// The disc currently in `drive` as "label/serial", or None with the tray empty or open.
/// Used to notice a newly inserted disc; may block for a few seconds while a disc spins up,
/// so call it off the UI thread.
pub fn disc_identity(drive: &str) -> Option<String> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        unsafe extern "system" {
            fn GetVolumeInformationW(
                root: *const u16,
                name: *mut u16,
                name_len: u32,
                serial: *mut u32,
                max_component: *mut u32,
                flags: *mut u32,
                fs_name: *mut u16,
                fs_len: u32,
            ) -> i32;
            fn SetErrorMode(mode: u32) -> u32;
        }
        const SEM_FAILCRITICALERRORS: u32 = 0x0001;
        let root: Vec<u16> = std::ffi::OsStr::new(&format!("{}\\", drive.trim_end_matches(['\\', '/'])))
            .encode_wide()
            .chain(Some(0))
            .collect();
        let mut name = [0u16; 261];
        let (mut serial, mut max, mut flags) = (0u32, 0u32, 0u32);
        // SAFETY: buffers are sized as passed; SetErrorMode stops Windows showing a
        // "no disc in drive" dialog for an empty tray.
        let ok = unsafe {
            let old = SetErrorMode(SEM_FAILCRITICALERRORS);
            let ok = GetVolumeInformationW(
                root.as_ptr(),
                name.as_mut_ptr(),
                name.len() as u32,
                &mut serial,
                &mut max,
                &mut flags,
                std::ptr::null_mut(),
                0,
            );
            SetErrorMode(old);
            ok
        };
        (ok != 0).then(|| {
            let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            format!("{}/{serial:08X}", String::from_utf16_lossy(&name[..end]))
        })
    }
    #[cfg(not(windows))]
    {
        // No volume label to read for an audio CD or before mounting: the table of contents
        // identifies the disc just as well, and fails cleanly with the tray empty.
        let toc = crate::cd::CdDrive::open(drive).and_then(|d| d.read_toc()).ok()?;
        Some(format!("{}/{}", toc.tracks.len(), toc.leadout))
    }
}
