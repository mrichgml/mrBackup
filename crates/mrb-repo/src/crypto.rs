//! Keys, block ids, and authenticated encryption.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::fmt;

const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;
/// Bytes a sealed message adds to its plaintext.
pub const SEAL_OVERHEAD: usize = NONCE_LEN + TAG_LEN;

/// Identifies a block by the keyed BLAKE3 hash of its plaintext.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BlockId(pub [u8; 32]);

impl fmt::Debug for BlockId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", &hex::encode(self.0)[..16])
    }
}

impl fmt::Display for BlockId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

/// Argon2id parameters used to turn the passphrase into a key-encryption key.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct KdfParams {
    pub algorithm: String,
    pub memory_kib: u32,
    pub iterations: u32,
    pub parallelism: u32,
    pub salt: String,
}

impl KdfParams {
    /// Defaults: 64 MiB, 3 passes, 4 lanes (about 0.3 s on a desktop CPU).
    pub fn new_random() -> Result<Self> {
        Ok(KdfParams {
            algorithm: "argon2id".into(),
            memory_kib: 64 * 1024,
            iterations: 3,
            parallelism: 4,
            salt: hex::encode(random::<16>()?),
        })
    }

    /// Cheap parameters for tests only.
    #[doc(hidden)]
    pub fn new_insecure_for_tests() -> Result<Self> {
        Ok(KdfParams {
            memory_kib: 64,
            iterations: 1,
            parallelism: 1,
            ..Self::new_random()?
        })
    }

    pub fn derive(&self, passphrase: &str) -> Result<[u8; 32]> {
        if self.algorithm != "argon2id" {
            bail!("unsupported key derivation {}", self.algorithm);
        }
        let salt = hex::decode(&self.salt)?;
        let params =
            argon2::Params::new(self.memory_kib, self.iterations, self.parallelism, Some(32))
                .map_err(|e| anyhow!("argon2 parameters: {e}"))?;
        let a = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
        let mut out = [0u8; 32];
        a.hash_password_into(passphrase.as_bytes(), &salt, &mut out)
            .map_err(|e| anyhow!("argon2: {e}"))?;
        Ok(out)
    }
}

pub fn random<const N: usize>() -> Result<[u8; N]> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).map_err(|e| anyhow!("random: {e}"))?;
    Ok(b)
}

/// Seals `plaintext` with AES-256-GCM: `nonce || ciphertext || tag`.
pub fn seal(key: &[u8; 32], aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>> {
    let cipher = Aes256Gcm::new(key.into());
    let nonce = random::<NONCE_LEN>()?;
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| anyhow!("encryption failed"))?;
    let mut out = Vec::with_capacity(NONCE_LEN + ct.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

/// Opens a message made by [`seal`]; fails if the key, AAD or bytes are wrong.
pub fn open(key: &[u8; 32], aad: &[u8], sealed: &[u8]) -> Result<Vec<u8>> {
    if sealed.len() < SEAL_OVERHEAD {
        bail!("sealed data too short");
    }
    let cipher = Aes256Gcm::new(key.into());
    let (nonce, ct) = sealed.split_at(NONCE_LEN);
    cipher
        .decrypt(Nonce::from_slice(nonce), Payload { msg: ct, aad })
        .map_err(|_| anyhow!("authentication failed: wrong passphrase, or the data is corrupt"))
}

/// The repository's secret keys, kept wrapped in `repo.json`.
#[derive(Clone)]
pub struct Keys {
    /// Encrypts blocks, indexes and manifests.
    pub data: [u8; 32],
    /// Keys the BLAKE3 hash that names blocks.
    pub id: [u8; 32],
}

impl Keys {
    pub fn generate() -> Result<Self> {
        Ok(Keys {
            data: random()?,
            id: random()?,
        })
    }

    pub fn block_id(&self, data: &[u8]) -> BlockId {
        BlockId(*blake3::keyed_hash(&self.id, data).as_bytes())
    }

    pub fn wrap(&self, kek: &[u8; 32], aad: &[u8]) -> Result<Vec<u8>> {
        let mut raw = [0u8; 64];
        raw[..32].copy_from_slice(&self.data);
        raw[32..].copy_from_slice(&self.id);
        seal(kek, aad, &raw)
    }

    pub fn unwrap(kek: &[u8; 32], aad: &[u8], wrapped: &[u8]) -> Result<Self> {
        let raw = open(kek, aad, wrapped).map_err(|_| anyhow!("wrong passphrase"))?;
        if raw.len() != 64 {
            bail!("wrapped key has the wrong length");
        }
        Ok(Keys {
            data: raw[..32].try_into().unwrap(),
            id: raw[32..].try_into().unwrap(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_round_trip_and_tamper() {
        let k = random::<32>().unwrap();
        let s = seal(&k, b"aad", b"hello").unwrap();
        assert_eq!(open(&k, b"aad", &s).unwrap(), b"hello");
        assert!(open(&k, b"other", &s).is_err());
        let mut bad = s.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(open(&k, b"aad", &bad).is_err());
    }

    #[test]
    fn key_wrap() {
        let p = KdfParams::new_insecure_for_tests().unwrap();
        let kek = p.derive("pw").unwrap();
        let keys = Keys::generate().unwrap();
        let w = keys.wrap(&kek, b"r").unwrap();
        let back = Keys::unwrap(&kek, b"r", &w).unwrap();
        assert_eq!(back.data, keys.data);
        assert!(Keys::unwrap(&p.derive("nope").unwrap(), b"r", &w).is_err());
    }

    #[test]
    fn ids_depend_on_key() {
        let a = Keys::generate().unwrap();
        let b = Keys::generate().unwrap();
        assert_ne!(a.block_id(b"x"), b.block_id(b"x"));
        assert_eq!(a.block_id(b"x"), a.block_id(b"x"));
    }
}
