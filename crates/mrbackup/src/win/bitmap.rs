//! Which clusters of a volume are in use, from the file system's own allocation
//! bitmap. Works for NTFS and, where the driver supports it, FAT32 and exFAT.

use anyhow::Result;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceW;
use windows::Win32::System::Ioctl::{
    FSCTL_GET_NTFS_VOLUME_DATA, FSCTL_GET_RETRIEVAL_POINTER_BASE, FSCTL_GET_VOLUME_BITMAP,
    NTFS_VOLUME_DATA_BUFFER,
};
use windows::core::PCWSTR;

use super::{Handle, Ioctl, ioctl_grow, ioctl_raw, read_struct, wide};

pub struct Allocation {
    pub file_system: &'static str,
    /// Byte offset of cluster 0. Zero on NTFS; the start of the cluster heap on
    /// FAT and exFAT, where everything before it is boot sectors and FATs.
    pub base: u64,
    pub cluster_size: u64,
    pub total_clusters: u64,
    bits: Vec<u8>,
}

impl Allocation {
    fn is_used(&self, cluster: u64) -> bool {
        cluster >= self.total_clusters
            || self.bits[(cluster / 8) as usize] & (1 << (cluster % 8)) != 0
    }

    /// True if any byte in `[start, end)` may hold data: file-system metadata
    /// before the cluster heap, a used cluster, or the tail past the last cluster.
    pub fn any_used(&self, start: u64, end: u64) -> bool {
        if start < self.base {
            return true;
        }
        let first = (start - self.base) / self.cluster_size;
        let last = (end - self.base).div_ceil(self.cluster_size);
        if last > self.total_clusters {
            return true; // tail beyond the last cluster (e.g. NTFS backup boot sector): always copy
        }
        let mut c = first;
        while c < last {
            // Skip whole zero bytes quickly.
            if c.is_multiple_of(8) && c + 8 <= last && self.bits[(c / 8) as usize] == 0 {
                c += 8;
                continue;
            }
            if self.is_used(c) {
                return true;
            }
            c += 1;
        }
        false
    }

    /// Bytes in use inside the cluster area, plus the metadata before it.
    pub fn used_bytes(&self) -> u64 {
        let full = (self.total_clusters / 8) as usize;
        let mut n: u64 = self.bits[..full]
            .iter()
            .map(|b| b.count_ones() as u64)
            .sum();
        for c in (full as u64 * 8)..self.total_clusters {
            n += self.is_used(c) as u64;
        }
        self.base + n * self.cluster_size
    }
}

/// Reads the allocation bitmap. `Ok(Err(reason))` means this volume must be
/// copied sector by sector, and says why.
pub fn read(
    h: &Handle,
    device: &str,
    volume_bytes: u64,
) -> Result<std::result::Result<Allocation, String>> {
    let (file_system, base, cluster_size) = match ioctl_grow(h, FSCTL_GET_NTFS_VOLUME_DATA, 512) {
        Ok(data) => {
            let nv: NTFS_VOLUME_DATA_BUFFER = unsafe { read_struct(&data, 0) };
            ("NTFS", 0, nv.BytesPerCluster as u64)
        }
        Err(_) => {
            // FAT and exFAT: cluster size from the volume, cluster 0 from the driver.
            let root = wide(&format!("{}\\", device.trim_end_matches('\\')));
            let (mut spc, mut bps) = (0u32, 0u32);
            if unsafe {
                GetDiskFreeSpaceW(
                    PCWSTR(root.as_ptr()),
                    Some(&mut spc),
                    Some(&mut bps),
                    None,
                    None,
                )
            }
            .is_err()
            {
                return Ok(Err("the file system reports no cluster size".into()));
            }
            let mut out = [0u8; 8];
            match ioctl_raw(h, FSCTL_GET_RETRIEVAL_POINTER_BASE, None, &mut out) {
                Ok(Ioctl::Complete(8)) => {}
                _ => {
                    return Ok(Err(
                        "the file system does not report where its clusters start".into(),
                    ));
                }
            }
            let base_sectors = u64::from_le_bytes(out);
            (
                "FAT/exFAT",
                base_sectors * bps as u64,
                spc as u64 * bps as u64,
            )
        }
    };
    if cluster_size == 0 {
        return Ok(Err("the file system reports a zero cluster size".into()));
    }

    let mut bits: Vec<u8> = Vec::new();
    let mut total_clusters = 0u64;
    let mut out = vec![0u64; (4 << 20) / 8]; // 4 MiB covers 32M clusters per call
    let out =
        unsafe { std::slice::from_raw_parts_mut(out.as_mut_ptr().cast::<u8>(), out.len() * 8) };
    let mut lcn: i64 = 0;
    loop {
        let (n, more) = match ioctl_raw(h, FSCTL_GET_VOLUME_BITMAP, Some(&lcn.to_le_bytes()), out) {
            Ok(Ioctl::Complete(n)) => (n, false),
            Ok(Ioctl::More(n)) => (n, true),
            Err(e) => {
                return Ok(Err(format!(
                    "the file system has no allocation bitmap ({e})"
                )));
            }
        };
        if n < 16 {
            return Ok(Err(format!(
                "allocation bitmap reply too short ({n} bytes)"
            )));
        }
        let start = i64::from_le_bytes(out[0..8].try_into().unwrap()) as u64;
        let size = i64::from_le_bytes(out[8..16].try_into().unwrap()) as u64;
        if lcn == 0 {
            total_clusters = start + size;
            bits = vec![0u8; total_clusters.div_ceil(8) as usize];
        }
        let got_bits = size.min(((n - 16) * 8) as u64);
        let dst = (start / 8) as usize; // the driver rounds StartingLcn down to a multiple of 8
        let len = (got_bits.div_ceil(8) as usize).min(bits.len().saturating_sub(dst));
        bits[dst..dst + len].copy_from_slice(&out[16..16 + len]);
        if !more || got_bits == 0 {
            break;
        }
        lcn = (start + got_bits) as i64;
    }
    if total_clusters == 0 || base + total_clusters * cluster_size > volume_bytes {
        return Ok(Err(format!(
            "the allocation bitmap does not fit the volume ({total_clusters} clusters of {cluster_size} B at {base})"
        )));
    }
    Ok(Ok(Allocation {
        file_system,
        base,
        cluster_size,
        total_clusters,
        bits,
    }))
}
