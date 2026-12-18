# mrBackup

A Windows disk-imaging backup tool: full and incremental images of a running
system through VSS, and bare-metal restore from a bootable USB stick.

Plan: [Windows disk-imaging backup tool: plan](https://claude.ai/artifact/6KTizfBRm1nbDpCRAwunAQ)

## Status: Phase 0 spike

`imager-spike` proves the low-level pieces the engine depends on:

- list physical disks and their GPT/MBR partition tables
- list volumes with file system, drive letters and disk extents
- create an application-consistent VSS snapshot (COPY type, so other backup
  tools are unaffected) and read it through the shadow-copy device
- read only the clusters NTFS marks as used, with unbuffered 8 MiB reads, and
  BLAKE3-hash every 1 MiB block on worker threads

**Phase 0 gate:** reading a snapshot of the system volume runs at the disk's
own sequential read speed.

## Build

Needs Rust (stable, MSVC toolchain) on Windows 10 or 11:

```powershell
winget install Rustlang.Rustup        # if Rust is not installed yet
cargo build --release
```

CI builds every push on `windows-latest` and uploads `imager-spike.exe` as an
artifact, so you can also download it from the Actions tab.

## Run

Everything except `--help` needs an **elevated** terminal (Run as Administrator).
Nothing here writes to any disk unless you pass `--out`.

```powershell
.\target\release\imager-spike.exe disks
.\target\release\imager-spike.exe volumes

# Snapshot C:, read its used blocks, report MB/s (quick 20 GiB test)
.\target\release\imager-spike.exe read C: --limit-gib 20

# Full run, keeping the block hashes
.\target\release\imager-spike.exe read C: --manifest D:\c-blocks.csv

# Compare with the disk's raw sequential read speed
winsat disk -drive c -seq -read
```

Optional flags: `--all` (ignore the NTFS bitmap), `--block-kib`, `--read-mib`,
`--threads`, `--out D:\c.img` (sparse raw volume image; put it on another disk),
`--no-snapshot` (read the live volume, for comparison only).

## Known gaps (by design, handled in Phase 1)

- `pagefile.sys`, `hiberfil.sys` and `swapfile.sys` are still read
- EFI, MSR and Recovery partitions are not copied
- no compression, encryption or repository format yet
