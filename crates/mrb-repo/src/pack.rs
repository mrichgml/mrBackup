//! Pack files: many sealed blocks in one file, with a sealed table of contents
//! at the end so the index can always be rebuilt from the packs alone.
//!
//! ```text
//! "MRBPACK1" | blob | blob | ... | trailer (sealed file) | trailer length u32 | "MRBPEND1"
//! blob    = nonce | AES-GCM(flag u8 | payload) | tag,  AAD = "MRBBLK1\0" | block id
//! flag    = 0 stored, 1 zstd
//! trailer = per blob: id [32] | offset u64 | length u32 | raw length u32
//! ```
//! A pack's id is the BLAKE3 hash of its whole file.

use anyhow::{Context, Result, bail};
use std::fmt;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::crypto::{self, BlockId, Keys};
use crate::io::{read_exact_at, u32_at, u64_at};
use crate::repo::Repository;

pub const PACK_MAGIC: &[u8; 8] = b"MRBPACK1";
const TRAILER_MAGIC: &[u8; 8] = b"MRBPTRL1";
const END_MAGIC: &[u8; 8] = b"MRBPEND1";
const BLOCK_AAD: &[u8; 8] = b"MRBBLK1\0";
const TRAILER_RECORD: usize = 48;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct PackId(pub [u8; 32]);

impl fmt::Display for PackId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl fmt::Debug for PackId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", &hex::encode(self.0)[..16])
    }
}

/// Where a block lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Location {
    pub pack: PackId,
    pub offset: u64,
    /// Sealed length in the pack.
    pub len: u32,
    /// Plaintext length.
    pub raw_len: u32,
}

fn block_aad(id: &BlockId) -> [u8; 40] {
    let mut a = [0u8; 40];
    a[..8].copy_from_slice(BLOCK_AAD);
    a[8..].copy_from_slice(&id.0);
    a
}

/// Compresses (if it helps) and seals one block.
pub fn encode_block(keys: &Keys, id: &BlockId, data: &[u8], level: i32) -> Result<Vec<u8>> {
    let compressed = if level > 0 {
        Some(zstd::bulk::compress(data, level)?)
    } else {
        None
    };
    let mut plain = Vec::with_capacity(data.len() + 1);
    match compressed {
        // Keep compression only when it saves at least ~3%.
        Some(c) if c.len() < data.len() - data.len() / 32 => {
            plain.push(1);
            plain.extend_from_slice(&c);
        }
        _ => {
            plain.push(0);
            plain.extend_from_slice(data);
        }
    }
    crypto::seal(&keys.data, &block_aad(id), &plain)
}

/// Opens, decompresses and checks one block against its id.
pub fn decode_block(keys: &Keys, id: &BlockId, sealed: &[u8], raw_len: u32) -> Result<Vec<u8>> {
    let plain = crypto::open(&keys.data, &block_aad(id), sealed)
        .with_context(|| format!("block {id:?}"))?;
    let data = match plain.first() {
        Some(0) => plain[1..].to_vec(),
        Some(1) => zstd::bulk::decompress(&plain[1..], raw_len as usize)?,
        _ => bail!("block {id:?}: unknown encoding"),
    };
    if data.len() != raw_len as usize || keys.block_id(&data) != *id {
        bail!("block {id:?}: content does not match its id");
    }
    Ok(data)
}

pub fn pack_path(repo: &Repository, id: &PackId) -> PathBuf {
    let h = id.to_string();
    repo.dir("packs").join(&h[..2]).join(format!("{h}.pack"))
}

/// Appends sealed blocks to a new pack file.
pub struct PackWriter {
    tmp: PathBuf,
    file: BufWriter<File>,
    hasher: blake3::Hasher,
    size: u64,
    entries: Vec<(BlockId, u64, u32, u32)>,
}

impl PackWriter {
    pub fn new(repo: &Repository) -> Result<Self> {
        let dir = repo.dir("packs");
        fs::create_dir_all(&dir)?;
        let tmp = dir.join(format!("{}.pack.tmp", hex::encode(crypto::random::<8>()?)));
        let file = BufWriter::with_capacity(
            1 << 20,
            File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?,
        );
        let mut w = PackWriter {
            tmp,
            file,
            hasher: blake3::Hasher::new(),
            size: 0,
            entries: Vec::new(),
        };
        w.write(PACK_MAGIC)?;
        Ok(w)
    }

    fn write(&mut self, b: &[u8]) -> Result<()> {
        self.file.write_all(b)?;
        self.hasher.update(b);
        self.size += b.len() as u64;
        Ok(())
    }

    pub fn add(&mut self, id: BlockId, sealed: &[u8], raw_len: u32) -> Result<()> {
        let offset = self.size;
        self.write(sealed)?;
        self.entries
            .push((id, offset, sealed.len() as u32, raw_len));
        Ok(())
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Writes the trailer, syncs, and moves the pack to its final name.
    pub fn finish(mut self, repo: &Repository) -> Result<Vec<(BlockId, Location)>> {
        let mut toc = Vec::with_capacity(self.entries.len() * TRAILER_RECORD);
        for (id, off, len, raw) in &self.entries {
            toc.extend_from_slice(&id.0);
            toc.extend_from_slice(&off.to_le_bytes());
            toc.extend_from_slice(&len.to_le_bytes());
            toc.extend_from_slice(&raw.to_le_bytes());
        }
        let trailer = repo.seal_file(TRAILER_MAGIC, &toc)?;
        self.write(&trailer)?;
        self.write(&(trailer.len() as u32).to_le_bytes())?;
        self.write(END_MAGIC)?;
        let file = self.file.into_inner().map_err(|e| e.into_error())?;
        file.sync_all()?;
        drop(file);

        let pack = PackId(*self.hasher.finalize().as_bytes());
        let dest = pack_path(repo, &pack);
        fs::create_dir_all(dest.parent().unwrap())?;
        fs::rename(&self.tmp, &dest)
            .with_context(|| format!("renaming pack to {}", dest.display()))?;
        Ok(self
            .entries
            .into_iter()
            .map(|(id, offset, len, raw_len)| {
                (
                    id,
                    Location {
                        pack,
                        offset,
                        len,
                        raw_len,
                    },
                )
            })
            .collect())
    }
}

/// Reads a pack's table of contents from its trailer.
pub fn read_trailer(repo: &Repository, path: &Path) -> Result<Vec<(BlockId, u64, u32, u32)>> {
    let f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let size = f.metadata()?.len();
    if size < 8 + 12 {
        bail!("{}: too short to be a pack", path.display());
    }
    let mut tail = [0u8; 12];
    read_exact_at(&f, &mut tail, size - 12)?;
    if &tail[4..] != END_MAGIC {
        bail!("{}: missing pack end marker", path.display());
    }
    let tlen = u32_at(&tail, 0) as u64;
    if tlen + 12 + 8 > size {
        bail!("{}: bad trailer length", path.display());
    }
    let mut trailer = vec![0u8; tlen as usize];
    read_exact_at(&f, &mut trailer, size - 12 - tlen)?;
    let toc = repo
        .open_file(TRAILER_MAGIC, &trailer)
        .with_context(|| path.display().to_string())?;
    if !toc.len().is_multiple_of(TRAILER_RECORD) {
        bail!("{}: corrupt trailer", path.display());
    }
    Ok(toc
        .as_chunks::<TRAILER_RECORD>()
        .0
        .iter()
        .map(|r| {
            (
                BlockId(r[..32].try_into().unwrap()),
                u64_at(r, 32),
                u32_at(r, 40),
                u32_at(r, 44),
            )
        })
        .collect())
}

/// All pack files in the repository.
pub fn list_packs(repo: &Repository) -> Result<Vec<(PackId, PathBuf)>> {
    let mut out = Vec::new();
    let dir = repo.dir("packs");
    if !dir.exists() {
        return Ok(out);
    }
    for sub in fs::read_dir(&dir)? {
        let sub = sub?.path();
        if !sub.is_dir() {
            continue;
        }
        for e in fs::read_dir(&sub)? {
            let p = e?.path();
            if p.extension().is_some_and(|x| x == "pack")
                && let Some(stem) = p.file_stem().and_then(|s| s.to_str())
                && let Ok(b) = hex::decode(stem)
                && let Ok(id) = <[u8; 32]>::try_from(b.as_slice())
            {
                out.push((PackId(id), p));
            }
        }
    }
    Ok(out)
}
