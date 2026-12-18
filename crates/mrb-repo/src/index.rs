//! The block index: block id -> pack location. One sealed file per backup run.

use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::fs;

use crate::crypto::{self, BlockId};
use crate::io::{u32_at, u64_at, write_atomic};
use crate::pack::{Location, PackId};
use crate::repo::Repository;

const MAGIC: &[u8; 8] = b"MRBINDX1";
const RECORD: usize = 80;

pub type Index = HashMap<BlockId, Location>;

/// Writes a new index file holding `entries`.
pub fn write(repo: &Repository, entries: &[(BlockId, Location)]) -> Result<String> {
    let mut buf = Vec::with_capacity(entries.len() * RECORD);
    for (id, l) in entries {
        buf.extend_from_slice(&id.0);
        buf.extend_from_slice(&l.pack.0);
        buf.extend_from_slice(&l.offset.to_le_bytes());
        buf.extend_from_slice(&l.len.to_le_bytes());
        buf.extend_from_slice(&l.raw_len.to_le_bytes());
    }
    let name = hex::encode(crypto::random::<16>()?);
    let body = repo.seal_file(MAGIC, &buf)?;
    write_atomic(&repo.dir("index").join(format!("{name}.idx")), &body)?;
    Ok(name)
}

/// Loads every index file into one map.
pub fn load(repo: &Repository) -> Result<Index> {
    let mut idx = Index::new();
    for name in repo.list_ids("index", "idx")? {
        let p = repo.dir("index").join(format!("{name}.idx"));
        let body = fs::read(&p).with_context(|| format!("reading {}", p.display()))?;
        let buf = repo
            .open_file(MAGIC, &body)
            .with_context(|| p.display().to_string())?;
        if !buf.len().is_multiple_of(RECORD) {
            bail!("{}: corrupt index", p.display());
        }
        for r in buf.as_chunks::<RECORD>().0.iter() {
            let id = BlockId(r[..32].try_into().unwrap());
            let loc = Location {
                pack: PackId(r[32..64].try_into().unwrap()),
                offset: u64_at(r, 64),
                len: u32_at(r, 72),
                raw_len: u32_at(r, 76),
            };
            idx.insert(id, loc);
        }
    }
    Ok(idx)
}

/// Indexes packs that no index file mentions, e.g. those left by a backup that
/// was interrupted after writing them. Their blocks become usable for dedupe,
/// so the next backup does not store them again. Returns the packs adopted.
pub fn adopt_orphan_packs(repo: &Repository) -> Result<usize> {
    let indexed: std::collections::HashSet<PackId> = load(repo)?.values().map(|l| l.pack).collect();
    let mut entries = Vec::new();
    let mut adopted = 0;
    for (pack, path) in crate::pack::list_packs(repo)? {
        if indexed.contains(&pack) {
            continue;
        }
        // A pack without a readable trailer was cut off mid-write; leave it.
        let Ok(toc) = crate::pack::read_trailer(repo, &path) else {
            continue;
        };
        entries.extend(toc.into_iter().map(|(id, offset, len, raw_len)| {
            (
                id,
                Location {
                    pack,
                    offset,
                    len,
                    raw_len,
                },
            )
        }));
        adopted += 1;
    }
    if !entries.is_empty() {
        write(repo, &entries)?;
    }
    Ok(adopted)
}
