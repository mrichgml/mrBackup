//! Which clusters of a volume are in use, from the file system's own allocation bitmap.

use anyhow::{Result, bail};
use windows::Win32::System::Ioctl::{
    FSCTL_GET_NTFS_VOLUME_DATA, FSCTL_GET_VOLUME_BITMAP, NTFS_VOLUME_DATA_BUFFER,
};

use super::{Handle, Ioctl, ioctl_grow, ioctl_raw, read_struct};

pub struct Allocation {
    pub cluster_size: u64,
    pub total_clusters: u64,
    bits: Vec<u8>,
}

impl Allocation {
    pub fn is_used(&self, cluster: u64) -> bool {
        cluster >= self.total_clusters
            || self.bits[(cluster / 8) as usize] & (1 << (cluster % 8)) != 0
    }

    /// True if any cluster overlapping byte range `[start, end)` is in use.
    pub fn any_used(&self, start: u64, end: u64) -> bool {
        let first = start / self.cluster_size;
        let last = end.div_ceil(self.cluster_size);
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

    pub fn used_bytes(&self) -> u64 {
        let full = (self.total_clusters / 8) as usize;
        let mut n: u64 = self.bits[..full]
            .iter()
            .map(|b| b.count_ones() as u64)
            .sum();
        for c in (full as u64 * 8)..self.total_clusters {
            n += self.is_used(c) as u64;
        }
        n * self.cluster_size
    }
}

/// Reads the allocation bitmap of an NTFS volume. Returns `None` for other file
/// systems, which the caller then copies sector by sector.
pub fn read(h: &Handle) -> Result<Option<Allocation>> {
    let Ok(data) = ioctl_grow(h, FSCTL_GET_NTFS_VOLUME_DATA, 512) else {
        return Ok(None);
    };
    let nv: NTFS_VOLUME_DATA_BUFFER = unsafe { read_struct(&data, 0) };
    let cluster_size = nv.BytesPerCluster as u64;
    let total_clusters = nv.TotalClusters as u64;
    if cluster_size == 0 || total_clusters == 0 {
        bail!("volume reports zero clusters");
    }

    let mut bits = vec![0u8; total_clusters.div_ceil(8) as usize];
    let mut out = vec![0u64; (4 << 20) / 8]; // 4 MiB covers 32M clusters (128 GiB at 4 KiB) per call
    let out =
        unsafe { std::slice::from_raw_parts_mut(out.as_mut_ptr().cast::<u8>(), out.len() * 8) };
    let mut lcn: i64 = 0;
    loop {
        let (n, more) = match ioctl_raw(h, FSCTL_GET_VOLUME_BITMAP, Some(&lcn.to_le_bytes()), out)?
        {
            Ioctl::Complete(n) => (n, false),
            Ioctl::More(n) => (n, true),
        };
        if n < 16 {
            bail!("FSCTL_GET_VOLUME_BITMAP returned {n} bytes");
        }
        let start = i64::from_le_bytes(out[0..8].try_into().unwrap()) as u64;
        let size = i64::from_le_bytes(out[8..16].try_into().unwrap()) as u64;
        let got_bits = size.min(((n - 16) * 8) as u64);
        let dst = (start / 8) as usize; // the driver rounds StartingLcn down to a multiple of 8
        let len = (got_bits.div_ceil(8) as usize).min(bits.len() - dst);
        bits[dst..dst + len].copy_from_slice(&out[16..16 + len]);
        if !more || got_bits == 0 {
            break;
        }
        lcn = (start + got_bits) as i64;
    }
    Ok(Some(Allocation {
        cluster_size,
        total_clusters,
        bits,
    }))
}
