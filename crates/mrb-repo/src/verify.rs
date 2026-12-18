//! Checking a repository's integrity.

use anyhow::Result;
use std::collections::HashSet;
use std::fs::File;

use crate::crypto::BlockId;
use crate::index;
use crate::io::read_exact_at;
use crate::pack;
use crate::repo::Repository;
use crate::snapshot::Snapshot;

#[derive(Debug, Default)]
pub struct Report {
    pub snapshots: usize,
    pub referenced_blocks: usize,
    pub indexed_blocks: usize,
    pub packs: usize,
    pub blocks_read: u64,
    pub bytes_read: u64,
    pub problems: Vec<String>,
}

impl Report {
    pub fn ok(&self) -> bool {
        self.problems.is_empty()
    }
}

/// Checks that every snapshot's blocks are indexed and their packs exist.
/// With `read_data`, also decrypts every block in every pack and checks its id.
pub fn verify(repo: &Repository, read_data: bool, progress: &dyn Fn(u64)) -> Result<Report> {
    let mut r = Report::default();
    let idx = index::load(repo)?;
    r.indexed_blocks = idx.len();
    let packs = pack::list_packs(repo)?;
    r.packs = packs.len();
    let pack_ids: HashSet<_> = packs.iter().map(|(id, _)| *id).collect();

    let mut referenced: HashSet<BlockId> = HashSet::new();
    for snap in Snapshot::list(repo)? {
        r.snapshots += 1;
        let mut missing = 0usize;
        for b in &snap.blocks {
            referenced.insert(b.id);
            match idx.get(&b.id) {
                None => missing += 1,
                Some(loc) if !pack_ids.contains(&loc.pack) => missing += 1,
                _ => {}
            }
        }
        if missing > 0 {
            r.problems.push(format!(
                "snapshot {}: {missing} blocks are missing",
                snap.info.id
            ));
        }
    }
    r.referenced_blocks = referenced.len();

    if read_data {
        for (pid, path) in &packs {
            let toc = match pack::read_trailer(repo, path) {
                Ok(t) => t,
                Err(e) => {
                    r.problems.push(format!("pack {pid:?}: {e:#}"));
                    continue;
                }
            };
            let f = File::open(path)?;
            for (id, off, len, raw) in toc {
                let mut sealed = vec![0u8; len as usize];
                let res = read_exact_at(&f, &mut sealed, off)
                    .map_err(anyhow::Error::from)
                    .and_then(|_| pack::decode_block(repo.keys(), &id, &sealed, raw));
                if let Err(e) = res {
                    r.problems.push(format!("pack {pid:?} at {off}: {e:#}"));
                }
                r.blocks_read += 1;
                r.bytes_read += raw as u64;
                progress(r.bytes_read);
            }
        }
    }
    Ok(r)
}
