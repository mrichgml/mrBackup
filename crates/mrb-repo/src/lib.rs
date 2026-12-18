//! mrBackup repository format.
//!
//! A repository is a directory that stores disk and volume images as
//! content-addressed blocks:
//!
//! ```text
//! <root>/repo.json             plaintext header: format, KDF parameters, wrapped keys
//! <root>/packs/ab/<id>.pack    packed blocks (compressed, then encrypted)
//! <root>/index/<id>.idx        block id -> pack location, one file per backup run
//! <root>/snapshots/<id>.snap   one manifest per backup: what was imaged and its blocks
//! ```
//!
//! Every block is identified by a keyed BLAKE3 hash of its plaintext, so equal
//! blocks are stored once across all backups and machines that share a
//! repository, and ids reveal nothing without the key. Each block is sealed
//! with AES-256-GCM, so any corruption or tampering is detected on read.

pub mod crypto;
pub mod disk;
pub mod index;
mod io;
pub mod pack;
pub mod repo;
pub mod restore;
pub mod snapshot;
pub mod verify;
pub mod writer;

pub use crypto::BlockId;
pub use repo::Repository;
