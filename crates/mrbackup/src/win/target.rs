//! Restore targets on Windows: a sparse image file, or a whole volume.

use anyhow::{Context, Result, bail};
use mrb_repo::restore::{FileTarget, Target};
use std::fs::File;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{FILE_FLAGS_AND_ATTRIBUTES, WriteFile};
use windows::Win32::System::IO::{DeviceIoControl, OVERLAPPED};
use windows::Win32::System::Ioctl::{
    DISK_GEOMETRY_EX, FSCTL_DISMOUNT_VOLUME, FSCTL_LOCK_VOLUME, FSCTL_SET_SPARSE,
    FSCTL_UNLOCK_VOLUME, GET_LENGTH_INFORMATION, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
    IOCTL_DISK_GET_LENGTH_INFO, IOCTL_DISK_UPDATE_PROPERTIES,
};

use super::{Handle, Ioctl, ioctl_grow, ioctl_raw, open_device_rw, read_struct};

/// A new sparse file of `size` bytes, so free space costs nothing on disk.
pub fn sparse_file(path: &Path, size: u64) -> Result<FileTarget> {
    let f = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("creating {} (it must not exist yet)", path.display()))?;
    let mut ret = 0u32;
    unsafe {
        DeviceIoControl(
            HANDLE(f.as_raw_handle()),
            FSCTL_SET_SPARSE,
            None,
            0,
            None,
            0,
            Some(&mut ret),
            None,
        )
    }
    .context("marking the image file sparse (is the target drive NTFS?)")?;
    f.set_len(size)?;
    Ok(FileTarget(f))
}

/// A volume opened for exclusive raw writes. Locked and dismounted while open;
/// Windows remounts it on the next access after drop.
pub struct VolumeTarget {
    h: Handle,
    pub size: u64,
}

// Positional WriteFile calls on one handle are safe from several threads.
unsafe impl Sync for VolumeTarget {}

impl VolumeTarget {
    /// `device` is `\\?\Volume{...}` without the trailing backslash.
    pub fn open(device: &str) -> Result<Self> {
        let h = lock_volume(device)?;
        let len = ioctl_grow(&h, IOCTL_DISK_GET_LENGTH_INFO, 64)?;
        let size = unsafe { read_struct::<GET_LENGTH_INFORMATION>(&len, 0) }.Length as u64;
        Ok(VolumeTarget { h, size })
    }
}

fn write_at(h: &Handle, data: &[u8], offset: u64) -> Result<()> {
    let mut ov = OVERLAPPED::default();
    ov.Anonymous.Anonymous.Offset = offset as u32;
    ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
    let mut written = 0u32;
    unsafe { WriteFile(h.0, Some(data), Some(&mut written), Some(&mut ov)) }
        .with_context(|| format!("writing {} bytes at {offset}", data.len()))?;
    if written as usize != data.len() {
        bail!("short write at {offset}");
    }
    Ok(())
}

/// Locks and dismounts a volume, so that nothing else writes to it.
fn lock_volume(device: &str) -> Result<Handle> {
    let h = open_device_rw(device, FILE_FLAGS_AND_ATTRIBUTES(0))?;
    let mut none = [0u8; 0];
    match ioctl_raw(&h, FSCTL_LOCK_VOLUME, None, &mut none) {
        Ok(Ioctl::Complete(_)) => {}
        _ => bail!(
            "could not lock {device}: close any programs or windows using that drive and try again"
        ),
    }
    ioctl_raw(&h, FSCTL_DISMOUNT_VOLUME, None, &mut none)
        .context("dismounting the target volume")?;
    Ok(h)
}

impl Target for VolumeTarget {
    fn write_at(&self, data: &[u8], offset: u64) -> Result<()> {
        write_at(&self.h, data, offset)
    }
}

/// A whole physical disk opened for raw writes. Every volume on it is locked
/// and dismounted first; Windows re-reads the partition table on `finish`.
pub struct DiskTarget {
    h: Handle,
    _locks: Vec<Handle>,
    pub size: u64,
    pub sector_size: u32,
}

// Positional WriteFile calls on one handle are safe from several threads.
unsafe impl Sync for DiskTarget {}

impl DiskTarget {
    pub fn open(number: u32) -> Result<Self> {
        let mut locks = Vec::new();
        for v in super::volumes::list()? {
            if v.extents.iter().any(|e| e.disk == number) {
                locks.push(lock_volume(v.guid_path.trim_end_matches('\\'))?);
            }
        }
        let h = open_device_rw(
            &super::diskbackup::device(number),
            FILE_FLAGS_AND_ATTRIBUTES(0),
        )?;
        let geo = ioctl_grow(&h, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, 256)?;
        let geo: DISK_GEOMETRY_EX = unsafe { read_struct(&geo, 0) };
        Ok(DiskTarget {
            h,
            _locks: locks,
            size: geo.DiskSize as u64,
            sector_size: geo.Geometry.BytesPerSector,
        })
    }

    /// Makes Windows read the new partition table.
    pub fn finish(&self) -> Result<()> {
        let mut none = [0u8; 0];
        ioctl_raw(&self.h, IOCTL_DISK_UPDATE_PROPERTIES, None, &mut none)
            .context("asking Windows to re-read the partition table")?;
        Ok(())
    }
}

impl Target for DiskTarget {
    fn write_at(&self, data: &[u8], offset: u64) -> Result<()> {
        write_at(&self.h, data, offset)
    }
}

impl Drop for VolumeTarget {
    fn drop(&mut self) {
        let mut none = [0u8; 0];
        let _ = ioctl_raw(&self.h, FSCTL_UNLOCK_VOLUME, None, &mut none);
    }
}
