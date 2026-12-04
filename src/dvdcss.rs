//! Binding to libdvdcss, loaded at runtime so the app starts (and can say what is
//! missing) on a machine without the DLL.
//!
//! The one rule that matters: before reading encrypted content, seek to the first sector
//! of each VOB with `SEEK_KEY`. That seek is what derives the title key. Reading with
//! `READ_DECRYPT` without it returns scrambled bytes that look plausible and play as noise.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use libloading::{Library, Symbol};

pub const SECTOR_SIZE: usize = 2048;
pub const NOFLAGS: c_int = 0;
pub const READ_DECRYPT: c_int = 1;
pub const SEEK_KEY: c_int = 1 << 1;

#[cfg(windows)]
pub const DLL_NAME: &str = "libdvdcss-2.dll";
#[cfg(not(windows))]
pub const DLL_NAME: &str = "libdvdcss.so.2";

type OpenFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type CloseFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type SeekFn = unsafe extern "C" fn(*mut c_void, c_int, c_int) -> c_int;
type ReadFn = unsafe extern "C" fn(*mut c_void, *mut c_void, c_int, c_int) -> c_int;
type ErrorFn = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type ScrambledFn = unsafe extern "C" fn(*mut c_void) -> c_int;

/// An open libdvdcss handle on one drive. Closed on drop.
pub struct DvdCss {
    _lib: Library,
    handle: *mut c_void,
    close: CloseFn,
    seek: SeekFn,
    read: ReadFn,
    error: ErrorFn,
    scrambled: ScrambledFn,
    target: String,
}

// The handle is only ever used from the one worker thread that opened it.
unsafe impl Send for DvdCss {}

impl DvdCss {
    /// Open `drive` (e.g. `E:`) using the DLL at `library`.
    pub fn open(library: &Path, drive: &str) -> Result<Self> {
        // SAFETY: loading a DLL runs its initialisers; libdvdcss is a known library.
        let lib = unsafe { Library::new(library) }.with_context(|| format!("could not load {}", library.display()))?;
        // SAFETY: the symbol types match libdvdcss's public C API (dvdcss.h).
        unsafe {
            let open: Symbol<OpenFn> = lib.get(b"dvdcss_open\0")?;
            let close = *lib.get::<CloseFn>(b"dvdcss_close\0")?;
            let seek = *lib.get::<SeekFn>(b"dvdcss_seek\0")?;
            let read = *lib.get::<ReadFn>(b"dvdcss_read\0")?;
            let error = *lib.get::<ErrorFn>(b"dvdcss_error\0")?;
            let scrambled = *lib.get::<ScrambledFn>(b"dvdcss_is_scrambled\0")?;

            let target = drive.trim_end_matches(['\\', '/']).to_string();
            let c_target = CString::new(target.clone())?;
            let handle = open(c_target.as_ptr());
            if handle.is_null() {
                bail!("libdvdcss could not open {target} (is a disc in the drive?)");
            }
            Ok(Self { _lib: lib, handle, close, seek, read, error, scrambled, target })
        }
    }

    pub fn is_scrambled(&self) -> bool {
        // SAFETY: handle is valid until drop.
        unsafe { (self.scrambled)(self.handle) != 0 }
    }

    fn last_error(&self) -> String {
        // SAFETY: libdvdcss returns a pointer to an internal NUL-terminated buffer or null.
        unsafe {
            let p = (self.error)(self.handle);
            if p.is_null() { String::new() } else { CStr::from_ptr(p).to_string_lossy().into_owned() }
        }
    }

    pub fn seek(&mut self, lba: u32, flags: c_int) -> Result<u32> {
        // SAFETY: handle is valid until drop.
        let pos = unsafe { (self.seek)(self.handle, lba as c_int, flags) };
        if pos < 0 {
            return Err(anyhow!("seek to block {lba} on {} failed: {}", self.target, self.last_error()));
        }
        Ok(pos as u32)
    }

    /// Read up to `blocks` sectors into `buf` (which must hold them). Returns sectors read.
    pub fn read(&mut self, buf: &mut [u8], blocks: usize, flags: c_int) -> Result<usize> {
        assert!(buf.len() >= blocks * SECTOR_SIZE);
        // SAFETY: buf is large enough for `blocks` sectors; handle is valid.
        let got = unsafe { (self.read)(self.handle, buf.as_mut_ptr().cast(), blocks as c_int, flags) };
        if got < 0 {
            return Err(anyhow!("read of {blocks} block(s) from {} failed: {}", self.target, self.last_error()));
        }
        Ok(got as usize)
    }

    /// One unencrypted sector, for filesystem and IFO reads. None if it will not read.
    pub fn read_plain_sector(&mut self, lba: u32) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; SECTOR_SIZE];
        self.seek(lba, NOFLAGS).ok()?;
        match self.read(&mut buf, 1, NOFLAGS) {
            Ok(1) => Some(buf),
            _ => None,
        }
    }
}

impl Drop for DvdCss {
    fn drop(&mut self) {
        // SAFETY: handle came from dvdcss_open and is closed exactly once.
        unsafe { (self.close)(self.handle) };
    }
}

/// Find the DLL: an explicit setting, then `vendor/` beside the executable or the working
/// directory, then PATH.
/// On Linux, also the system library folders a distribution package (`libdvdcss2`) uses.
pub fn find_library(configured: Option<&Path>) -> Option<PathBuf> {
    crate::tools::locate(configured, DLL_NAME).or_else(system_library)
}

#[cfg(unix)]
fn system_library() -> Option<PathBuf> {
    ["/usr/lib/x86_64-linux-gnu", "/usr/lib/aarch64-linux-gnu", "/usr/lib64", "/usr/lib", "/usr/local/lib"]
        .iter()
        .map(|d| Path::new(d).join(DLL_NAME))
        .find(|p| p.is_file())
}

#[cfg(not(unix))]
fn system_library() -> Option<PathBuf> {
    None
}
