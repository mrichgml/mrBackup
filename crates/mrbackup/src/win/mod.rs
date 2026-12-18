//! Thin, Windows-only helpers shared by the spike's commands.

pub mod bitmap;
pub mod diskbackup;
pub mod disks;
pub mod exclude;
pub mod reader;
pub mod rescue;
pub mod target;
pub mod volumes;
pub mod vss;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{
    CloseHandle, E_ACCESSDENIED, ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA, GENERIC_READ,
    GENERIC_WRITE, HANDLE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::core::{HRESULT, PCWSTR};

/// Owned Win32 handle, closed on drop.
pub struct Handle(pub HANDLE);

// Win32 kernel handles may be used from any thread; each Handle is owned by one.
unsafe impl Send for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// UTF-16, NUL-terminated copy of `s`.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// String from a NUL-terminated UTF-16 buffer.
pub fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// String from a NUL-terminated UTF-16 pointer.
///
/// # Safety
/// `p` must be null or point at a NUL-terminated UTF-16 string.
pub unsafe fn from_wide_ptr(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0;
    unsafe {
        while *p.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
    }
}

/// HRESULT_FROM_WIN32.
pub fn hr_win32(code: u32) -> HRESULT {
    HRESULT((0x8007_0000 | (code & 0xffff)) as i32)
}

pub fn is_access_denied(e: &windows::core::Error) -> bool {
    e.code() == E_ACCESSDENIED
}

/// Opens a disk, volume or shadow-copy device read-only.
pub fn open_device(path: &str, flags: FILE_FLAGS_AND_ATTRIBUTES) -> Result<Handle> {
    open_device_access(path, GENERIC_READ.0, flags)
}

/// Opens a disk or volume for reading and writing.
pub fn open_device_rw(path: &str, flags: FILE_FLAGS_AND_ATTRIBUTES) -> Result<Handle> {
    open_device_access(path, GENERIC_READ.0 | GENERIC_WRITE.0, flags)
}

fn open_device_access(path: &str, access: u32, flags: FILE_FLAGS_AND_ATTRIBUTES) -> Result<Handle> {
    let w = wide(path);
    let h = unsafe {
        CreateFileW(
            PCWSTR(w.as_ptr()),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            flags,
            None,
        )
    };
    match h {
        Ok(h) => Ok(Handle(h)),
        Err(e) if is_access_denied(&e) => {
            bail!(
                "access denied opening {path}: run this from an elevated (Administrator) terminal"
            )
        }
        Err(e) => Err(e).with_context(|| format!("opening {path}")),
    }
}

/// Outcome of a DeviceIoControl call whose output may be partial.
pub enum Ioctl {
    Complete(usize),
    /// The driver filled the buffer and has more (ERROR_MORE_DATA).
    More(usize),
}

pub fn ioctl_raw(
    h: &Handle,
    code: u32,
    input: Option<&[u8]>,
    out: &mut [u8],
) -> windows::core::Result<Ioctl> {
    let mut returned = 0u32;
    let r = unsafe {
        DeviceIoControl(
            h.0,
            code,
            input.map(|i| i.as_ptr().cast()),
            input.map_or(0, |i| i.len() as u32),
            Some(out.as_mut_ptr().cast()),
            out.len() as u32,
            Some(&mut returned),
            None,
        )
    };
    match r {
        Ok(()) => Ok(Ioctl::Complete(returned as usize)),
        Err(e) if e.code() == hr_win32(ERROR_MORE_DATA.0) => Ok(Ioctl::More(returned as usize)),
        Err(e) => Err(e),
    }
}

/// Runs an IOCTL with no input, growing the output buffer until it fits.
pub fn ioctl_grow(h: &Handle, code: u32, initial: usize) -> Result<Vec<u8>> {
    let mut size = initial;
    loop {
        // u64 backing keeps the buffer 8-byte aligned for the structs we cast it to.
        let mut buf = vec![0u64; size.div_ceil(8)];
        let bytes = unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<u8>(), size) };
        match ioctl_raw(h, code, None, bytes) {
            Ok(Ioctl::Complete(n)) => return Ok(bytes[..n].to_vec()),
            Ok(Ioctl::More(_)) => {}
            Err(e) if e.code() == hr_win32(ERROR_INSUFFICIENT_BUFFER.0) => {}
            Err(e) => return Err(e).with_context(|| format!("DeviceIoControl 0x{code:08x}")),
        }
        if size > 64 << 20 {
            bail!("DeviceIoControl 0x{code:08x}: output larger than 64 MiB");
        }
        size *= 2;
    }
}

/// Reads a `T` out of the front of an IOCTL output buffer.
///
/// # Safety
/// `T` must be a plain-old-data struct valid for any bit pattern.
pub unsafe fn read_struct<T: Copy>(buf: &[u8], offset: usize) -> T {
    assert!(
        offset + std::mem::size_of::<T>() <= buf.len(),
        "IOCTL output too short"
    );
    unsafe { std::ptr::read_unaligned(buf.as_ptr().add(offset).cast::<T>()) }
}

pub fn human(bytes: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}
