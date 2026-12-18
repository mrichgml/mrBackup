//! Snapshot manifests: what was imaged, when, and which block holds each range.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs;

use crate::crypto::{self, BlockId};
use crate::io::{u32_at, u64_at, write_atomic};
use crate::repo::Repository;

const MAGIC: &[u8; 8] = b"MRBSNAP1";
const RECORD: usize = 44;

/// What was backed up.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Source {
    /// "volume" or "disk".
    pub kind: String,
    /// What the user named, e.g. `C:\`.
    pub name: String,
    /// `\\?\Volume{...}\`
    pub guid: String,
    pub label: String,
    pub file_system: String,
    /// Size in bytes of the imaged device.
    pub size: u64,
    pub cluster_size: Option<u64>,
    /// Bytes the file system reported in use.
    pub used: u64,
}

/// The layout of an imaged disk. Block offsets in a disk snapshot are offsets
/// on the disk, so partitions sit where they were.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DiskLayout {
    /// "GPT" or "MBR".
    pub style: String,
    pub size: u64,
    pub sector_size: u32,
    pub partitions: Vec<PartitionInfo>,
    /// Ranges outside partitions copied sector by sector: the partition
    /// tables, boot code, and the backup GPT at the end of the disk.
    pub raw_ranges: Vec<(u64, u64)>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PartitionInfo {
    pub number: u32,
    pub offset: u64,
    pub length: u64,
    /// "EFI System", "Basic data", "Windows Recovery", ...
    pub kind: String,
    /// GPT partition name.
    pub name: String,
    pub file_system: String,
    pub label: String,
    /// Drive letter or mount point at backup time, if any.
    pub mount: String,
    /// "snapshot" (read from VSS, free space skipped), "raw" (every sector)
    /// or "skipped" (left out; restores as zeros).
    pub method: String,
    pub used: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Stats {
    pub read_bytes: u64,
    pub blocks: u64,
    pub new_blocks: u64,
    /// Bytes added to the repository by this backup (after dedupe and compression).
    pub new_stored_bytes: u64,
    pub seconds: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Info {
    #[serde(default)]
    pub id: String,
    pub time: u64,
    pub host: String,
    pub tool_version: String,
    pub source: Source,
    pub block_size: u32,
    /// Ranges left out on purpose (page file, hibernation file), stored as zeros.
    #[serde(default)]
    pub excluded_bytes: u64,
    pub stats: Stats,
    /// Set for whole-disk snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk: Option<DiskLayout>,
}

/// One stored range. Ranges not listed were free space and restore as zeros.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockRef {
    pub offset: u64,
    pub len: u32,
    pub id: BlockId,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub info: Info,
    pub blocks: Vec<BlockRef>,
}

impl Snapshot {
    /// Writes the manifest. This is the commit point of a backup: until it
    /// exists, the packs written by the run belong to no snapshot.
    pub fn save(&mut self, repo: &Repository) -> Result<String> {
        self.blocks.sort_unstable_by_key(|b| b.offset);
        let id = format!(
            "{:x}-{}",
            self.info.time,
            hex::encode(crypto::random::<4>()?)
        );
        self.info.id = id.clone();
        let json = serde_json::to_vec(&self.info)?;
        let mut buf = Vec::with_capacity(4 + json.len() + self.blocks.len() * RECORD);
        buf.extend_from_slice(&(json.len() as u32).to_le_bytes());
        buf.extend_from_slice(&json);
        for b in &self.blocks {
            buf.extend_from_slice(&b.offset.to_le_bytes());
            buf.extend_from_slice(&b.len.to_le_bytes());
            buf.extend_from_slice(&b.id.0);
        }
        let body = repo.seal_file(MAGIC, &buf)?;
        write_atomic(&repo.dir("snapshots").join(format!("{id}.snap")), &body)?;
        Ok(id)
    }

    pub fn load(repo: &Repository, id: &str) -> Result<Snapshot> {
        let p = repo.dir("snapshots").join(format!("{id}.snap"));
        let body = fs::read(&p).with_context(|| format!("reading snapshot {id}"))?;
        let buf = repo
            .open_file(MAGIC, &body)
            .with_context(|| format!("snapshot {id}"))?;
        if buf.len() < 4 {
            bail!("snapshot {id} is corrupt");
        }
        let jl = u32_at(&buf, 0) as usize;
        if 4 + jl > buf.len() || !(buf.len() - 4 - jl).is_multiple_of(RECORD) {
            bail!("snapshot {id} is corrupt");
        }
        let mut info: Info = serde_json::from_slice(&buf[4..4 + jl])?;
        info.id = id.to_string();
        let blocks = buf[4 + jl..]
            .as_chunks::<RECORD>()
            .0
            .iter()
            .map(|r| BlockRef {
                offset: u64_at(r, 0),
                len: u32_at(r, 8),
                id: BlockId(r[12..44].try_into().unwrap()),
            })
            .collect();
        Ok(Snapshot { info, blocks })
    }

    /// All snapshots, oldest first.
    pub fn list(repo: &Repository) -> Result<Vec<Snapshot>> {
        let mut v = repo
            .list_ids("snapshots", "snap")?
            .iter()
            .map(|id| Snapshot::load(repo, id))
            .collect::<Result<Vec<_>>>()?;
        v.sort_by_key(|s| s.info.time);
        Ok(v)
    }

    /// Finds a snapshot by id prefix, or `latest`.
    pub fn find(repo: &Repository, spec: &str) -> Result<Snapshot> {
        let ids = repo.list_ids("snapshots", "snap")?;
        if spec == "latest" {
            let all = Snapshot::list(repo)?;
            return all
                .into_iter()
                .last()
                .context("the repository has no snapshots");
        }
        let hits: Vec<_> = ids.iter().filter(|i| i.starts_with(spec)).collect();
        match hits.as_slice() {
            [one] => Snapshot::load(repo, one),
            [] => bail!("no snapshot matches {spec}"),
            _ => bail!(
                "{spec} matches {} snapshots; give more characters",
                hits.len()
            ),
        }
    }
}
