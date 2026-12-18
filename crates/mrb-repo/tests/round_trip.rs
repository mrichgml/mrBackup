//! End-to-end: back up a fake volume, back it up again after small changes,
//! restore both, and check integrity checks catch damage.

use mrb_repo::Repository;
use mrb_repo::crypto::KdfParams;
use mrb_repo::restore::{FileTarget, restore};
use mrb_repo::snapshot::{BlockRef, Info, Snapshot, Source};
use mrb_repo::verify::verify;
use mrb_repo::writer::{BlockWriter, Options};
use std::sync::Arc;

const BS: usize = 64 * 1024;

/// Deterministic pseudo-random bytes (xorshift), so tests need no extra crates.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// 40 blocks: random, text-like (compressible), repeated, and a free hole.
fn volume() -> Vec<u8> {
    let mut v = Vec::new();
    for i in 0..40u64 {
        let block = match i % 5 {
            0 | 1 => noise(i + 1, BS),
            2 => b"mrBackup compressible text block. "
                .iter()
                .cycle()
                .take(BS)
                .copied()
                .collect(),
            3 => noise(999, BS), // the same content every time: dedupes
            _ => vec![0u8; BS],
        };
        v.extend(block);
    }
    v
}

/// Backs up `data`, skipping blocks `free` says are unused (like the NTFS bitmap).
fn backup(repo: &Arc<Repository>, data: &[u8], free: &dyn Fn(usize) -> bool) -> (String, u64) {
    let w = BlockWriter::new(
        Arc::clone(repo),
        Options {
            compression_level: 3,
            pack_size: 256 * 1024,
        },
    )
    .unwrap();
    let chunks: Vec<(usize, &[u8])> = data
        .chunks(BS)
        .enumerate()
        .filter(|(i, _)| !free(*i))
        .collect();
    let refs: Vec<BlockRef> = std::thread::scope(|s| {
        let hs: Vec<_> = chunks
            .chunks(7)
            .map(|part| {
                let w = &w;
                s.spawn(move || {
                    part.iter()
                        .map(|(i, c)| BlockRef {
                            offset: (*i * BS) as u64,
                            len: c.len() as u32,
                            id: w.add(c).unwrap(),
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    let stats = w.finish().unwrap();
    let mut snap = Snapshot {
        info: Info {
            time: mrb_repo::repo::now(),
            host: "test".into(),
            tool_version: "test".into(),
            source: Source {
                kind: "volume".into(),
                size: data.len() as u64,
                ..Default::default()
            },
            block_size: BS as u32,
            ..Default::default()
        },
        blocks: refs,
    };
    (snap.save(repo).unwrap(), stats.new_blocks)
}

fn restore_to_vec(repo: &Repository, id: &str, dir: &std::path::Path) -> Vec<u8> {
    let snap = Snapshot::find(repo, id).unwrap();
    let path = dir.join(format!("{id}.img"));
    let t = FileTarget::create(&path, snap.info.source.size).unwrap();
    restore(repo, &snap, &t, 4, &|_| {}).unwrap();
    drop(t);
    std::fs::read(path).unwrap()
}

#[test]
fn backup_incremental_restore_verify() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let repo = Arc::new(
        Repository::init_with(
            &root,
            "secret",
            KdfParams::new_insecure_for_tests().unwrap(),
        )
        .unwrap(),
    );

    // Block 39 is "free": not stored, restores as zeros (it is zeros here anyway).
    let v1 = volume();
    let free = |i: usize| i == 39;
    let (s1, new1) = backup(&repo, &v1, &free);
    // 39 stored blocks: 16 unique noise blocks, plus one each of text, noise(999)
    // and zeros, which repeat 7 or 8 times but are stored once.
    assert_eq!(new1, 19, "duplicates must be stored once");

    // Change two blocks and back up again: only those two are new.
    let mut v2 = v1.clone();
    v2[5 * BS..5 * BS + 10].copy_from_slice(b"CHANGED!!!");
    v2[11 * BS + 100] ^= 0xff;
    let (s2, new2) = backup(&repo, &v2, &free);
    assert_eq!(new2, 2);

    // Reopen with the passphrase and restore both versions.
    let repo = Repository::open(&root, "secret").unwrap();
    assert!(Repository::open(&root, "wrong").is_err());
    assert_eq!(restore_to_vec(&repo, &s1, tmp.path()), v1);
    assert_eq!(restore_to_vec(&repo, &s2, tmp.path()), v2);

    // compare: the restored image matches; a changed byte is found.
    let img = tmp.path().join(format!("{s2}.img"));
    let snap2 = Snapshot::find(&repo, &s2).unwrap();
    let f = std::fs::File::open(&img).unwrap();
    let rep = mrb_repo::restore::compare(&repo, &snap2, &f, 3, true, &|_| {}).unwrap();
    assert!(rep.ok(), "{rep:?}");
    assert_eq!(rep.blocks, 39);
    let mut bytes = std::fs::read(&img).unwrap();
    bytes[7 * BS + 3] ^= 1;
    std::fs::write(&img, &bytes).unwrap();
    let f = std::fs::File::open(&img).unwrap();
    let rep = mrb_repo::restore::compare(&repo, &snap2, &f, 3, false, &|_| {}).unwrap();
    assert_eq!(rep.mismatches, vec![(7 * BS) as u64]);
    assert_eq!(Snapshot::list(&repo).unwrap().len(), 2);

    let report = verify(&repo, true, &|_| {}).unwrap();
    assert!(report.ok(), "{:?}", report.problems);
    assert_eq!(report.snapshots, 2);

    // Flip one byte in a pack: verify must report it.
    let (_, path) = mrb_repo::pack::list_packs(&repo)
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[100] ^= 1;
    std::fs::write(&path, bytes).unwrap();
    let report = verify(&repo, true, &|_| {}).unwrap();
    assert!(!report.ok());
}

#[test]
fn interrupted_backup_is_reused() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let repo = Arc::new(
        Repository::init_with(&root, "pw", KdfParams::new_insecure_for_tests().unwrap()).unwrap(),
    );
    let v = volume();

    // Simulate a crash: blocks reach packs, but finish() never writes the index.
    {
        let w = BlockWriter::new(
            Arc::clone(&repo),
            Options {
                compression_level: 1,
                pack_size: 128 * 1024,
            },
        )
        .unwrap();
        for c in v.chunks(BS) {
            w.add(c).unwrap();
        }
        drop(w);
    }
    assert!(
        std::fs::read_dir(root.join("index"))
            .unwrap()
            .next()
            .is_none()
    );

    // The next backup adopts those packs and stores nothing new.
    let (_, new_blocks) = backup(&repo, &v, &|_| false);
    assert_eq!(new_blocks, 0);
}

/// A 4 MiB GPT disk with one partition at 1 MiB..3 MiB holding noise.
fn gpt_disk() -> Vec<u8> {
    let size = 4usize << 20;
    let mut d = vec![0u8; size];
    d[450] = 0xEE;
    d[510] = 0x55;
    d[511] = 0xAA;
    let last = (size / 512 - 1) as u64;
    let mut e = vec![0u8; 128 * 128];
    e[0] = 0xA2;
    e[16] = 0x11;
    e[32..40].copy_from_slice(&2048u64.to_le_bytes());
    e[40..48].copy_from_slice(&6143u64.to_le_bytes());
    let mut h = vec![0u8; 512];
    h[..8].copy_from_slice(b"EFI PART");
    h[12..16].copy_from_slice(&92u32.to_le_bytes());
    h[24..32].copy_from_slice(&1u64.to_le_bytes());
    h[32..40].copy_from_slice(&last.to_le_bytes());
    h[40..48].copy_from_slice(&34u64.to_le_bytes());
    h[48..56].copy_from_slice(&(last - 33).to_le_bytes());
    h[72..80].copy_from_slice(&2u64.to_le_bytes());
    h[80..84].copy_from_slice(&128u32.to_le_bytes());
    h[84..88].copy_from_slice(&128u32.to_le_bytes());
    h[88..92].copy_from_slice(&mrb_repo::disk::crc32(&e).to_le_bytes());
    let c = mrb_repo::disk::crc32(&h[..92]);
    h[16..20].copy_from_slice(&c.to_le_bytes());
    d[512..1024].copy_from_slice(&h);
    d[1024..1024 + e.len()].copy_from_slice(&e);
    d[1 << 20..3 << 20].copy_from_slice(&noise(77, 2 << 20));
    d
}

#[test]
fn whole_disk_restores_to_a_larger_file() {
    use mrb_repo::restore::{BlockReader, fix_partition_tables, read_range};
    use mrb_repo::snapshot::{DiskLayout, PartitionInfo};

    let tmp = tempfile::tempdir().unwrap();
    let repo = Arc::new(
        Repository::init_with(
            &tmp.path().join("repo"),
            "pw",
            KdfParams::new_insecure_for_tests().unwrap(),
        )
        .unwrap(),
    );
    let disk = gpt_disk();
    // Store the partition table area, the partition, and the disk's last block.
    let blocks = disk.len() / BS;
    let (id, _) = backup(&repo, &disk, &|i| (48..blocks - 1).contains(&i));
    let mut snap = Snapshot::find(&repo, &id).unwrap();
    snap.info.source.kind = "disk".into();
    snap.info.disk = Some(DiskLayout {
        style: "GPT".into(),
        size: disk.len() as u64,
        sector_size: 512,
        partitions: vec![PartitionInfo {
            number: 1,
            offset: 1 << 20,
            length: 2 << 20,
            method: "snapshot".into(),
            ..Default::default()
        }],
        raw_ranges: vec![(0, 1 << 20), (3 << 20, 4 << 20)],
    });

    let reader = BlockReader::new(&repo).unwrap();
    assert_eq!(
        read_range(&reader, &snap, 1000, 70_000).unwrap(),
        disk[1000..71_000]
    );

    let path = tmp.path().join("big.img");
    let target_size = 8u64 << 20;
    let t = FileTarget::create(&path, target_size).unwrap();
    restore(&repo, &snap, &t, 2, &|_| {}).unwrap();
    fix_partition_tables(&repo, &snap, &t, target_size, true).unwrap();
    drop(t);
    let out = std::fs::read(&path).unwrap();

    // Partition data is unchanged; both GPT headers are valid for 8 MiB.
    assert_eq!(out[1 << 20..3 << 20], disk[1 << 20..3 << 20]);
    let last = target_size / 512 - 1;
    for (at, my) in [(512usize, 1u64), (last as usize * 512, last)] {
        let h = &out[at..at + 512];
        assert_eq!(&h[..8], b"EFI PART");
        assert_eq!(u64::from_le_bytes(h[24..32].try_into().unwrap()), my);
        let mut hh = h[..92].to_vec();
        hh[16..20].fill(0);
        assert_eq!(
            mrb_repo::disk::crc32(&hh),
            u32::from_le_bytes(h[16..20].try_into().unwrap())
        );
    }
    assert_ne!(out[1024 + 16], 0x11, "partition got a new GUID");
}
