# mrBackup

A Windows disk-imaging backup tool: full and incremental images of a running
system through VSS, and bare-metal restore from a bootable USB stick.

Plan: [Windows disk-imaging backup tool: plan](https://claude.ai/artifact/6KTizfBRm1nbDpCRAwunAQ)

## Status

- **Phase 0 (done):** VSS snapshot reads at 5.9 GB/s on a 7.9 GB/s NVMe drive.
- **Phase 1 (in progress):** encrypted, deduplicated repository; `backup`,
  `list`, `verify` and `restore` of a volume.

## Layout

| Path | What |
| --- | --- |
| `crates/mrb-repo` | Repository format: block ids, AES-256-GCM, zstd, packs, index, snapshot manifests, restore, verify. Cross-platform, unit and round-trip tests. |
| `crates/mrbackup` | The `mrbackup` CLI. Windows parts in `src/win`: disks, volumes, VSS, NTFS bitmap, excluded files, fast reader, restore targets. |

## How a backup works

1. A COPY-type VSS snapshot of the volume is taken (writers flush, so it is
   application-consistent; other backup tools are unaffected).
2. The NTFS allocation bitmap says which clusters are in use; free space is skipped.
   `pagefile.sys`, `swapfile.sys` and `hiberfil.sys` are stored as zeros.
3. Used space is read with 4 parallel unbuffered reads and cut into 1 MiB blocks.
4. Each block is named by a keyed BLAKE3 hash. Blocks already in the repository
   (from any earlier backup) are not stored again, so the second backup of a
   volume only adds what changed.
5. New blocks are compressed with zstd, sealed with AES-256-GCM, and appended to
   64 MiB pack files. An index and then the snapshot manifest are written last;
   a backup that is interrupted leaves no half-written snapshot.

The passphrase unlocks the repository's keys through Argon2id. **There is no way
to recover backups without it.**

## Build

Rust (stable, MSVC toolchain) on Windows 10 or 11:

```powershell
cargo test
cargo build --release
```

CI builds and tests every push on `windows-latest` and uploads `mrbackup.exe`
as the `mrbackup-windows-x64` artifact.

## Use

Run from an **elevated** terminal (Run as Administrator). Set
`MRBACKUP_PASSWORD` to avoid the passphrase prompt in scripts.

```powershell
mrbackup init   --repo E:\mrBackup                 # once per backup drive
mrbackup backup C: --repo E:\mrBackup
mrbackup list   --repo E:\mrBackup
mrbackup verify --repo E:\mrBackup --read-data     # decrypt and check every block

# Restore to a raw image file (safe, writes nothing else)
mrbackup restore latest --repo E:\mrBackup --to D:\c-restored.img

# Restore over a whole volume (asks you to type the drive letter; never the running Windows volume)
mrbackup restore latest --repo E:\mrBackup --to F:
```

Diagnostics: `mrbackup disks`, `mrbackup volumes`, `mrbackup bench C:`.

## Not yet (later phases)

- EFI, MSR and Recovery partitions and the partition table (Phase 2, whole-disk images)
- Restoring the running Windows volume (Phase 2, from the rescue stick)
- Faster incrementals that read only changed blocks (Phase 3; today every
  backup reads all used space but stores only new blocks)
- Scheduling, tray, drive detection, retention and pruning (Phases 3 and 4)
