//! Files whose contents are never worth backing up: the page file, swap file
//! and hibernation file. Their clusters are stored as zeros, which dedupe to a
//! single block and make Windows treat the restored files as empty.

use anyhow::Result;
use std::mem::{offset_of, size_of};
use windows::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
use windows::Win32::System::Ioctl::{
    FSCTL_GET_RETRIEVAL_POINTERS, RETRIEVAL_POINTERS_BUFFER, RETRIEVAL_POINTERS_BUFFER_0,
};

use super::{Ioctl, ioctl_raw, open_device, read_struct};

pub const FILES: [&str; 3] = ["pagefile.sys", "swapfile.sys", "hiberfil.sys"];

/// Byte ranges `[start, end)` of the excluded files on `device`, sorted and merged.
/// Files that do not exist (VSS may already have dropped them) are skipped.
pub fn ranges(device: &str, base: u64, cluster_size: u64) -> Result<Vec<(u64, u64)>> {
    let mut out = Vec::new();
    for name in FILES {
        let path = format!(r"{}\{name}", device.trim_end_matches('\\'));
        let Ok(h) = open_device(&path, FILE_FLAG_BACKUP_SEMANTICS) else {
            continue;
        };
        let mut vcn: i64 = 0;
        let mut buf = vec![0u64; 8192];
        let bytes =
            unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<u8>(), buf.len() * 8) };
        loop {
            let (n, more) = match ioctl_raw(
                &h,
                FSCTL_GET_RETRIEVAL_POINTERS,
                Some(&vcn.to_le_bytes()),
                bytes,
            ) {
                Ok(Ioctl::Complete(n)) => (n, false),
                Ok(Ioctl::More(n)) => (n, true),
                Err(_) => break, // resident or empty file: nothing on disk to exclude
            };
            let head: RETRIEVAL_POINTERS_BUFFER = unsafe { read_struct(bytes, 0) };
            let ext_base = offset_of!(RETRIEVAL_POINTERS_BUFFER, Extents);
            let mut prev = head.StartingVcn;
            for i in 0..head.ExtentCount as usize {
                let off = ext_base + i * size_of::<RETRIEVAL_POINTERS_BUFFER_0>();
                if off + size_of::<RETRIEVAL_POINTERS_BUFFER_0>() > n {
                    break;
                }
                let e: RETRIEVAL_POINTERS_BUFFER_0 = unsafe { read_struct(bytes, off) };
                if e.Lcn >= 0 {
                    let start = base + e.Lcn as u64 * cluster_size;
                    out.push((start, start + (e.NextVcn - prev) as u64 * cluster_size));
                }
                prev = e.NextVcn;
            }
            if !more || head.ExtentCount == 0 {
                break;
            }
            vcn = prev;
        }
    }
    Ok(merge(out))
}

pub fn merge(mut v: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    v.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(v.len());
    for (s, e) in v {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}

/// True if `[start, end)` lies entirely inside one excluded range.
pub fn covers(ranges: &[(u64, u64)], start: u64, end: u64) -> bool {
    let i = ranges.partition_point(|r| r.1 <= start);
    ranges.get(i).is_some_and(|r| r.0 <= start && end <= r.1)
}

/// The parts of `[start, end)` that are excluded.
pub fn overlaps(
    ranges: &[(u64, u64)],
    start: u64,
    end: u64,
) -> impl Iterator<Item = (u64, u64)> + '_ {
    let i = ranges.partition_point(|r| r.1 <= start);
    ranges[i..]
        .iter()
        .take_while(move |r| r.0 < end)
        .map(move |r| (r.0.max(start), r.1.min(end)))
}

pub fn total(ranges: &[(u64, u64)]) -> u64 {
    ranges.iter().map(|r| r.1 - r.0).sum()
}
