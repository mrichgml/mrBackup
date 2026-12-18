//! Volumes, their mount points, file systems and where they sit on disk.

use anyhow::{Context, Result, bail};
use std::mem::{offset_of, size_of};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAGS_AND_ATTRIBUTES, FindFirstVolumeW, FindNextVolumeW, FindVolumeClose,
    GetVolumeInformationW, GetVolumeNameForVolumeMountPointW, GetVolumePathNamesForVolumeNameW,
    IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
};
use windows::Win32::System::Ioctl::{DISK_EXTENT, VOLUME_DISK_EXTENTS};
use windows::core::PCWSTR;

use super::{from_wide, human, ioctl_grow, open_device, read_struct, wide};

#[derive(Debug, Clone)]
pub struct Extent {
    pub disk: u32,
    pub offset: u64,
    pub length: u64,
}

#[derive(Debug, Clone)]
pub struct Volume {
    /// `\\?\Volume{guid}\` (with trailing backslash).
    pub guid_path: String,
    pub mount_points: Vec<String>,
    pub label: String,
    pub file_system: String,
    pub extents: Vec<Extent>,
}

impl Volume {
    pub fn size(&self) -> u64 {
        self.extents.iter().map(|e| e.length).sum()
    }
}

/// Turns `C:`, `C:\`, `D:\mnt\data\` or `\\?\Volume{..}\` into the volume GUID path.
pub fn resolve(spec: &str) -> Result<String> {
    if spec.starts_with(r"\\?\Volume{") {
        let mut s = spec.to_string();
        if !s.ends_with('\\') {
            s.push('\\');
        }
        return Ok(s);
    }
    let mut mp = spec.to_string();
    if !mp.ends_with('\\') {
        mp.push('\\');
    }
    let w = wide(&mp);
    let mut out = [0u16; 64];
    unsafe { GetVolumeNameForVolumeMountPointW(PCWSTR(w.as_ptr()), &mut out) }
        .with_context(|| format!("{spec} is not a mounted volume"))?;
    Ok(from_wide(&out))
}

fn mount_points(guid_path: &str) -> Vec<String> {
    let w = wide(guid_path);
    let mut buf = vec![0u16; 1024];
    let mut len = 0u32;
    if unsafe { GetVolumePathNamesForVolumeNameW(PCWSTR(w.as_ptr()), Some(&mut buf), &mut len) }
        .is_err()
    {
        return Vec::new();
    }
    buf.split(|&c| c == 0)
        .filter(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

fn fs_info(guid_path: &str) -> (String, String) {
    let w = wide(guid_path);
    let mut label = [0u16; 261];
    let mut fs = [0u16; 261];
    match unsafe {
        GetVolumeInformationW(
            PCWSTR(w.as_ptr()),
            Some(&mut label),
            None,
            None,
            None,
            Some(&mut fs),
        )
    } {
        Ok(()) => (from_wide(&label), from_wide(&fs)),
        Err(_) => (String::new(), "unknown".into()),
    }
}

fn extents(guid_path: &str) -> Result<Vec<Extent>> {
    let dev = guid_path.trim_end_matches('\\');
    let h = open_device(dev, FILE_FLAGS_AND_ATTRIBUTES(0))?;
    let buf = ioctl_grow(&h, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, 256)?;
    let head: VOLUME_DISK_EXTENTS = unsafe { read_struct(&buf, 0) };
    let base = offset_of!(VOLUME_DISK_EXTENTS, Extents);
    Ok((0..head.NumberOfDiskExtents as usize)
        .map(|i| {
            let e: DISK_EXTENT = unsafe { read_struct(&buf, base + i * size_of::<DISK_EXTENT>()) };
            Extent {
                disk: e.DiskNumber,
                offset: e.StartingOffset as u64,
                length: e.ExtentLength as u64,
            }
        })
        .collect())
}

pub fn describe(guid_path: &str) -> Result<Volume> {
    let (label, file_system) = fs_info(guid_path);
    Ok(Volume {
        guid_path: guid_path.to_string(),
        mount_points: mount_points(guid_path),
        label,
        file_system,
        extents: extents(guid_path).unwrap_or_default(),
    })
}

pub fn list() -> Result<Vec<Volume>> {
    let mut name = [0u16; 64];
    let find = unsafe { FindFirstVolumeW(&mut name) }.context("FindFirstVolumeW")?;
    let mut out = Vec::new();
    loop {
        out.push(describe(&from_wide(&name))?);
        if unsafe { FindNextVolumeW(find, &mut name) }.is_err() {
            break;
        }
    }
    unsafe {
        let _ = FindVolumeClose(find);
    }
    if out.is_empty() {
        bail!("no volumes found");
    }
    Ok(out)
}

pub fn print(vols: &[Volume]) {
    for v in vols {
        let mp = if v.mount_points.is_empty() {
            "(no drive letter)".to_string()
        } else {
            v.mount_points.join(" ")
        };
        let label = if v.label.is_empty() {
            String::new()
        } else {
            format!("  \"{}\"", v.label)
        };
        println!(
            "{}  {}  {}  {}{}",
            v.guid_path,
            mp,
            v.file_system,
            human(v.size()),
            label
        );
        for e in &v.extents {
            println!(
                "    on disk {} at offset {} ({})",
                e.disk,
                e.offset,
                human(e.length)
            );
        }
    }
}

/// Whether the disk under a volume is a spinning hard disk (has a seek penalty).
/// `None` if Windows cannot tell.
pub fn seek_penalty(guid_path: &str) -> Option<bool> {
    use windows::Win32::System::Ioctl::{
        DEVICE_SEEK_PENALTY_DESCRIPTOR, IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery,
        STORAGE_PROPERTY_QUERY, StorageDeviceSeekPenaltyProperty,
    };
    let h = open_device(
        guid_path.trim_end_matches('\\'),
        FILE_FLAGS_AND_ATTRIBUTES(0),
    )
    .ok()?;
    let q = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceSeekPenaltyProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let input = unsafe {
        std::slice::from_raw_parts(
            (&q as *const STORAGE_PROPERTY_QUERY).cast::<u8>(),
            size_of::<STORAGE_PROPERTY_QUERY>(),
        )
    };
    let mut out = [0u8; 64];
    match super::ioctl_raw(&h, IOCTL_STORAGE_QUERY_PROPERTY, Some(input), &mut out) {
        Ok(super::Ioctl::Complete(n)) if n >= size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() => {
            let d: DEVICE_SEEK_PENALTY_DESCRIPTOR = unsafe { read_struct(&out, 0) };
            Some(d.IncursSeekPenalty != 0)
        }
        _ => None,
    }
}
