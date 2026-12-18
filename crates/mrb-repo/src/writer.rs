//! Writing blocks into a repository during a backup, from many threads at once.

use anyhow::{Context, Result, anyhow};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crate::crypto::BlockId;
use crate::index;
use crate::pack::{self, PackWriter};
use crate::repo::Repository;

pub struct Options {
    pub compression_level: i32,
    /// Start a new pack once the current one reaches this size.
    pub pack_size: u64,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            compression_level: 3,
            pack_size: 64 << 20,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct WriteStats {
    pub blocks: u64,
    pub new_blocks: u64,
    pub new_raw_bytes: u64,
    pub new_stored_bytes: u64,
    pub packs: u64,
}

type PackerResult = Result<(Vec<(BlockId, pack::Location)>, u64)>;

struct Item {
    id: BlockId,
    sealed: Vec<u8>,
    raw_len: u32,
}

/// Accepts blocks from any number of threads; stores each distinct block once.
///
/// Call [`BlockWriter::add`] concurrently, then [`BlockWriter::finish`] once to
/// flush packs and write the index. Save the snapshot manifest only after
/// `finish` succeeds.
pub struct BlockWriter {
    repo: Arc<Repository>,
    level: i32,
    known: Mutex<HashSet<BlockId>>,
    tx: Option<SyncSender<Item>>,
    packer: Option<JoinHandle<PackerResult>>,
    packer_failure: Arc<Mutex<Option<String>>>,
    blocks: AtomicU64,
    new_blocks: AtomicU64,
    new_raw: AtomicU64,
    new_stored: AtomicU64,
}

impl BlockWriter {
    pub fn new(repo: Arc<Repository>, opts: Options) -> Result<Self> {
        index::adopt_orphan_packs(&repo)?;
        let known: HashSet<BlockId> = index::load(&repo)?.into_keys().collect();
        let (tx, rx) = sync_channel::<Item>(64);
        let prepo = Arc::clone(&repo);
        let pack_size = opts.pack_size;
        let packer_failure = Arc::new(Mutex::new(None));
        let failure = Arc::clone(&packer_failure);
        let packer = std::thread::Builder::new()
            .name("packer".into())
            .spawn(move || {
                let r = run_packer(&prepo, rx, pack_size);
                if let Err(e) = &r {
                    *failure.lock().unwrap() = Some(format!("{e:#}"));
                }
                r
            })?;
        Ok(BlockWriter {
            repo,
            level: opts.compression_level,
            known: Mutex::new(known),
            tx: Some(tx),
            packer: Some(packer),
            packer_failure,
            blocks: AtomicU64::new(0),
            new_blocks: AtomicU64::new(0),
            new_raw: AtomicU64::new(0),
            new_stored: AtomicU64::new(0),
        })
    }

    /// Stores `data` unless an identical block is already in the repository.
    pub fn add(&self, data: &[u8]) -> Result<BlockId> {
        let id = self.repo.keys().block_id(data);
        self.blocks.fetch_add(1, Ordering::Relaxed);
        if !self.known.lock().unwrap().insert(id) {
            return Ok(id);
        }
        let sealed = pack::encode_block(self.repo.keys(), &id, data, self.level)?;
        self.new_blocks.fetch_add(1, Ordering::Relaxed);
        self.new_raw.fetch_add(data.len() as u64, Ordering::Relaxed);
        self.new_stored
            .fetch_add(sealed.len() as u64, Ordering::Relaxed);
        let tx = self.tx.as_ref().context("writer already finished")?;
        if tx
            .send(Item {
                id,
                sealed,
                raw_len: data.len() as u32,
            })
            .is_err()
        {
            let why = self
                .packer_failure
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| "unknown error".into());
            return Err(anyhow!("writing packs failed: {why}"));
        }
        Ok(id)
    }

    pub fn stats(&self) -> WriteStats {
        WriteStats {
            blocks: self.blocks.load(Ordering::Relaxed),
            new_blocks: self.new_blocks.load(Ordering::Relaxed),
            new_raw_bytes: self.new_raw.load(Ordering::Relaxed),
            new_stored_bytes: self.new_stored.load(Ordering::Relaxed),
            packs: 0,
        }
    }

    /// Flushes the last pack and writes this run's index file.
    pub fn finish(mut self) -> Result<WriteStats> {
        drop(self.tx.take());
        let (entries, packs) = self
            .packer
            .take()
            .unwrap()
            .join()
            .map_err(|_| anyhow!("pack writer panicked"))??;
        if !entries.is_empty() {
            index::write(&self.repo, &entries)?;
        }
        Ok(WriteStats {
            packs,
            ..self.stats()
        })
    }
}

impl Drop for BlockWriter {
    fn drop(&mut self) {
        // Abandoned without finish(): stop the packer; its packs stay unindexed
        // and are picked up by a later repair or pruned.
        drop(self.tx.take());
        if let Some(h) = self.packer.take() {
            let _ = h.join();
        }
    }
}

fn run_packer(
    repo: &Repository,
    rx: std::sync::mpsc::Receiver<Item>,
    pack_size: u64,
) -> PackerResult {
    let mut entries = Vec::new();
    let mut packs = 0u64;
    let mut current: Option<PackWriter> = None;
    for item in rx {
        let w = match current.as_mut() {
            Some(w) => w,
            None => current.insert(PackWriter::new(repo)?),
        };
        w.add(item.id, &item.sealed, item.raw_len)?;
        if w.size() >= pack_size {
            entries.extend(current.take().unwrap().finish(repo)?);
            packs += 1;
        }
    }
    if let Some(w) = current.filter(|w| !w.is_empty()) {
        entries.extend(w.finish(repo)?);
        packs += 1;
    }
    Ok((entries, packs))
}
