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

/// Optical drive letters, e.g. `["E:"]`.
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
        Vec::new()
    }
}

/// Eject the tray. Best effort: failure is reported, not fatal.
pub fn eject(drive: &str) -> bool {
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
