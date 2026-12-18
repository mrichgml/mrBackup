//! Reading blocks back and writing a snapshot to a target.

use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashMap;
use std::fs::File;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::crypto::BlockId;
use crate::index::{self, Index};
use crate::io::{read_exact_at, write_all_at};
use crate::pack::{self, PackId};
use crate::repo::Repository;
use crate::snapshot::Snapshot;

/// Fetches and checks blocks by id. Safe to share between threads.
pub struct BlockReader<'a> {
    repo: &'a Repository,
    index: Index,
    packs: Mutex<HashMap<PackId, Arc<File>>>,
}

impl<'a> BlockReader<'a> {
    pub fn new(repo: &'a Repository) -> Result<Self> {
        Ok(BlockReader {
            repo,
            index: index::load(repo)?,
            packs: Mutex::new(HashMap::new()),
        })
    }

    pub fn contains(&self, id: &BlockId) -> bool {
        self.index.contains_key(id)
    }

    fn pack(&self, id: &PackId) -> Result<Arc<File>> {
        let mut packs = self.packs.lock().unwrap();
        if let Some(f) = packs.get(id) {
            return Ok(Arc::clone(f));
        }
        if packs.len() >= 256 {
            packs.clear(); // keep the number of open handles bounded
        }
        let p = pack::pack_path(self.repo, id);
        let f = Arc::new(File::open(&p).with_context(|| format!("opening pack {}", p.display()))?);
        packs.insert(*id, Arc::clone(&f));
        Ok(f)
    }

    pub fn read(&self, id: &BlockId) -> Result<Vec<u8>> {
        let loc = self
            .index
            .get(id)
            .ok_or_else(|| anyhow!("block {id:?} is missing from the index"))?;
        let f = self.pack(&loc.pack)?;
        let mut sealed = vec![0u8; loc.len as usize];
        read_exact_at(&f, &mut sealed, loc.offset)
            .with_context(|| format!("reading pack {:?}", loc.pack))?;
        pack::decode_block(self.repo.keys(), id, &sealed, loc.raw_len)
    }
}

/// The bytes of `snap` in `[offset, offset + len)`, with zeros where nothing
/// was stored.
pub fn read_range(
    reader: &BlockReader,
    snap: &Snapshot,
    offset: u64,
    len: usize,
) -> Result<Vec<u8>> {
    let mut out = vec![0u8; len];
    let end = offset + len as u64;
    let first = snap
        .blocks
        .partition_point(|b| b.offset + b.len as u64 <= offset);
    for b in &snap.blocks[first..] {
        if b.offset >= end {
            break;
        }
        let data = reader.read(&b.id)?;
        let (s, e) = (b.offset.max(offset), (b.offset + b.len as u64).min(end));
        out[(s - offset) as usize..(e - offset) as usize]
            .copy_from_slice(&data[(s - b.offset) as usize..(e - b.offset) as usize]);
    }
    Ok(out)
}

/// Writes the partition-table fixups for a whole-disk snapshot restored to a
/// target of `target_size` bytes (see [`crate::disk::fixups`]).
pub fn fix_partition_tables(
    repo: &Repository,
    snap: &Snapshot,
    target: &dyn Target,
    target_size: u64,
    new_ids: bool,
) -> Result<()> {
    let Some(layout) = &snap.info.disk else {
        return Ok(());
    };
    let reader = BlockReader::new(repo)?;
    let sector = layout.sector_size as u64;
    let head_len = crate::disk::head_len(sector).min(layout.size) as usize;
    let head = read_range(&reader, snap, 0, head_len)?;
    for (off, data) in crate::disk::fixups(&layout.style, &head, sector, target_size, new_ids)? {
        target.write_at(&data, off)?;
    }
    Ok(())
}

/// Where restored data goes.
pub trait Target: Sync {
    /// Writes `data` at byte `offset`. May be called from several threads.
    fn write_at(&self, data: &[u8], offset: u64) -> Result<()>;
    /// Whether ranges the snapshot did not store (free space) must be zeroed.
    /// False for fresh sparse files, which already read as zeros.
    fn zero_holes(&self) -> bool {
        false
    }
}

#[derive(Debug, Default, Clone)]
pub struct RestoreStats {
    pub blocks: u64,
    pub bytes: u64,
}

/// Restores every block of `snap` into `target` using `threads` workers.
/// `progress` is called with bytes written so far, roughly every block.
pub fn restore(
    repo: &Repository,
    snap: &Snapshot,
    target: &dyn Target,
    threads: usize,
    progress: &(dyn Fn(u64) + Sync),
) -> Result<RestoreStats> {
    let reader = BlockReader::new(repo)?;
    if let Some(b) = snap.blocks.iter().find(|b| !reader.contains(&b.id)) {
        bail!(
            "snapshot {} refers to block {:?}, which is not in the repository",
            snap.info.id,
            b.id
        );
    }
    let next = AtomicUsize::new(0);
    let done = AtomicU64::new(0);
    let failed = AtomicBool::new(false);
    let zero_holes = target.zero_holes();
    let zeros = vec![0u8; snap.info.block_size.max(1) as usize];

    std::thread::scope(|s| -> Result<()> {
        let mut handles = Vec::new();
        for _ in 0..threads.max(1) {
            handles.push(s.spawn(|| -> Result<()> {
                let r = (|| -> Result<()> {
                    loop {
                        if failed.load(Ordering::Relaxed) {
                            return Ok(());
                        }
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(b) = snap.blocks.get(i) else {
                            return Ok(());
                        };
                        let data = reader.read(&b.id)?;
                        if data.len() != b.len as usize {
                            bail!(
                                "block at {} has length {} but the manifest says {}",
                                b.offset,
                                data.len(),
                                b.len
                            );
                        }
                        target.write_at(&data, b.offset)?;
                        if zero_holes {
                            // Zero the gap between this block and the next stored one.
                            let end = b.offset + b.len as u64;
                            let next_start = snap
                                .blocks
                                .get(i + 1)
                                .map_or(snap.info.source.size, |n| n.offset);
                            let mut off = end;
                            while off < next_start {
                                let n = ((next_start - off) as usize).min(zeros.len());
                                target.write_at(&zeros[..n], off)?;
                                off += n as u64;
                            }
                        }
                        progress(done.fetch_add(b.len as u64, Ordering::Relaxed) + b.len as u64);
                    }
                })();
                if r.is_err() {
                    failed.store(true, Ordering::Relaxed);
                }
                r
            }));
        }
        if zero_holes && let Some(first) = snap.blocks.first() {
            let mut off = 0;
            while off < first.offset {
                let n = ((first.offset - off) as usize).min(zeros.len());
                target.write_at(&zeros[..n], off)?;
                off += n as u64;
            }
        }
        let mut first_err = None;
        for h in handles {
            if let Err(e) = h.join().map_err(|_| anyhow!("restore worker panicked"))? {
                first_err.get_or_insert(e);
            }
        }
        first_err.map_or(Ok(()), Err)
    })?;

    Ok(RestoreStats {
        blocks: snap.blocks.len() as u64,
        bytes: done.load(Ordering::Relaxed),
    })
}

/// Restores into a plain file (a raw image), created at the snapshot's size.
pub struct FileTarget(pub File);

impl FileTarget {
    pub fn create(path: &std::path::Path, size: u64) -> Result<Self> {
        let f = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
            .with_context(|| format!("creating {} (it must not exist yet)", path.display()))?;
        f.set_len(size)?;
        Ok(FileTarget(f))
    }
}

impl Target for FileTarget {
    fn write_at(&self, data: &[u8], offset: u64) -> Result<()> {
        Ok(write_all_at(&self.0, data, offset)?)
    }
}

#[derive(Debug, Default, Clone)]
pub struct CompareReport {
    pub blocks: u64,
    pub bytes: u64,
    /// Offsets of stored blocks whose content on the target differs.
    pub mismatches: Vec<u64>,
    /// Bytes of free space (not stored) checked to be zero, if requested.
    pub holes_checked: u64,
    /// Offsets of free-space ranges that were not all zeros.
    pub nonzero_holes: Vec<u64>,
}

impl CompareReport {
    pub fn ok(&self) -> bool {
        self.mismatches.is_empty() && self.nonzero_holes.is_empty()
    }
}

/// Re-reads a restored image (or volume) and checks every stored block against
/// the snapshot by recomputing its id. With `check_holes`, also checks that the
/// free space between blocks reads as zeros (only meaningful for image files).
pub fn compare(
    repo: &Repository,
    snap: &Snapshot,
    image: &File,
    threads: usize,
    check_holes: bool,
    progress: &(dyn Fn(u64) + Sync),
) -> Result<CompareReport> {
    let next = AtomicUsize::new(0);
    let done = AtomicU64::new(0);
    let report = Mutex::new(CompareReport::default());
    let size = snap.info.source.size;
    std::thread::scope(|s| -> Result<()> {
        let mut hs = Vec::new();
        for _ in 0..threads.max(1) {
            hs.push(s.spawn(|| -> Result<()> {
                let mut buf = vec![0u8; snap.info.block_size.max(1) as usize];
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(b) = snap.blocks.get(i) else {
                        return Ok(());
                    };
                    let data = &mut buf[..b.len as usize];
                    read_exact_at(image, data, b.offset)
                        .with_context(|| format!("reading the image at {}", b.offset))?;
                    if repo.keys().block_id(data) != b.id {
                        report.lock().unwrap().mismatches.push(b.offset);
                    }
                    if check_holes {
                        let start = b.offset + b.len as u64;
                        let end = snap.blocks.get(i + 1).map_or(size, |n| n.offset);
                        let mut off = start;
                        while off < end {
                            let n = ((end - off) as usize).min(buf.len());
                            read_exact_at(image, &mut buf[..n], off)?;
                            if buf[..n].iter().any(|&x| x != 0) {
                                report.lock().unwrap().nonzero_holes.push(off);
                                break;
                            }
                            off += n as u64;
                        }
                        report.lock().unwrap().holes_checked += off - start;
                    }
                    progress(done.fetch_add(b.len as u64, Ordering::Relaxed) + b.len as u64);
                }
            }));
        }
        for h in hs {
            h.join().map_err(|_| anyhow!("compare worker panicked"))??;
        }
        Ok(())
    })?;
    let mut r = report.into_inner().unwrap();
    r.blocks = snap.blocks.len() as u64;
    r.bytes = done.load(Ordering::Relaxed);
    r.mismatches.sort_unstable();
    Ok(r)
}
