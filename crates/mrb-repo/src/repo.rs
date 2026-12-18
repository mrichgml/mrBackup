//! Creating and opening a repository.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::crypto::{self, KdfParams, Keys};
use crate::io::write_atomic;

pub const FORMAT_VERSION: u32 = 1;
const HEADER_FILE: &str = "repo.json";

/// Plaintext header stored in `repo.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Header {
    pub format: u32,
    /// Random repository id; also used to recognise the drive a repository is on.
    pub id: String,
    pub created: u64,
    pub kdf: KdfParams,
    /// Data and id keys, sealed with the passphrase-derived key.
    pub key: String,
}

pub struct Repository {
    root: PathBuf,
    header: Header,
    keys: Keys,
}

fn key_aad(id: &str) -> Vec<u8> {
    format!("mrBackup repo key v1 {id}").into_bytes()
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Repository {
    /// Creates a new, empty repository in `root`, which must be empty or absent.
    pub fn init(root: &Path, passphrase: &str) -> Result<Repository> {
        Self::init_with(root, passphrase, KdfParams::new_random()?)
    }

    #[doc(hidden)]
    pub fn init_with(root: &Path, passphrase: &str, kdf: KdfParams) -> Result<Repository> {
        if passphrase.is_empty() {
            bail!("the passphrase must not be empty");
        }
        if root.join(HEADER_FILE).exists() {
            bail!("{} already holds a repository", root.display());
        }
        if root.exists() && fs::read_dir(root)?.next().is_some() {
            bail!("{} is not empty", root.display());
        }
        for d in ["packs", "index", "snapshots"] {
            fs::create_dir_all(root.join(d))
                .with_context(|| format!("creating {}", root.join(d).display()))?;
        }
        let id = hex::encode(crypto::random::<16>()?);
        let keys = Keys::generate()?;
        let kek = kdf.derive(passphrase)?;
        let header = Header {
            format: FORMAT_VERSION,
            key: hex::encode(keys.wrap(&kek, &key_aad(&id))?),
            id,
            created: now(),
            kdf,
        };
        write_atomic(
            &root.join(HEADER_FILE),
            serde_json::to_string_pretty(&header)?.as_bytes(),
        )?;
        Ok(Repository {
            root: root.to_path_buf(),
            header,
            keys,
        })
    }

    /// Reads the header without unlocking the keys (for drive recognition).
    pub fn read_header(root: &Path) -> Result<Header> {
        let p = root.join(HEADER_FILE);
        let text = fs::read_to_string(&p)
            .with_context(|| format!("no repository at {}", root.display()))?;
        let h: Header =
            serde_json::from_str(&text).with_context(|| format!("reading {}", p.display()))?;
        if h.format != FORMAT_VERSION {
            bail!(
                "repository format {} is not supported (this build reads {FORMAT_VERSION})",
                h.format
            );
        }
        Ok(h)
    }

    pub fn open(root: &Path, passphrase: &str) -> Result<Repository> {
        let header = Self::read_header(root)?;
        let kek = header.kdf.derive(passphrase)?;
        let keys = Keys::unwrap(&kek, &key_aad(&header.id), &hex::decode(&header.key)?)?;
        Ok(Repository {
            root: root.to_path_buf(),
            header,
            keys,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    pub fn keys(&self) -> &Keys {
        &self.keys
    }

    pub(crate) fn dir(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// Seals `payload` (compressed first) into a self-describing file body.
    pub(crate) fn seal_file(&self, magic: &[u8; 8], payload: &[u8]) -> Result<Vec<u8>> {
        let compressed = zstd::bulk::compress(payload, 3)?;
        let mut out = magic.to_vec();
        out.extend(crypto::seal(&self.keys.data, magic, &compressed)?);
        Ok(out)
    }

    pub(crate) fn open_file(&self, magic: &[u8; 8], body: &[u8]) -> Result<Vec<u8>> {
        if body.len() < 8 || &body[..8] != magic {
            bail!("not a {} file", String::from_utf8_lossy(magic));
        }
        let compressed = crypto::open(&self.keys.data, magic, &body[8..])?;
        Ok(zstd::stream::decode_all(&compressed[..])?)
    }

    /// Ids (file stems) of the files in a repository subdirectory.
    pub(crate) fn list_ids(&self, dir: &str, ext: &str) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        let d = self.dir(dir);
        if !d.exists() {
            return Ok(ids);
        }
        for e in fs::read_dir(&d)? {
            let p = e?.path();
            if p.extension().is_some_and(|x| x == ext)
                && let Some(s) = p.file_stem().and_then(|s| s.to_str())
            {
                ids.push(s.to_string());
            }
        }
        ids.sort();
        Ok(ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_and_open() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("r");
        let kdf = KdfParams::new_insecure_for_tests().unwrap();
        let r = Repository::init_with(&root, "pw", kdf).unwrap();
        let r2 = Repository::open(&root, "pw").unwrap();
        assert_eq!(r.keys().data, r2.keys().data);
        assert!(Repository::open(&root, "wrong").is_err());
        assert!(Repository::init(&root, "pw").is_err());
    }
}
