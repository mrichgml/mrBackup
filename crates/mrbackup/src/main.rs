//! mrBackup command line.
//!
//! Back up a volume or a whole disk from VSS snapshots into an encrypted,
//! deduplicated repository; list, verify, restore and compare snapshots.

#[cfg(windows)]
mod win;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use mrb_repo::Repository;
use mrb_repo::snapshot::Snapshot;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

#[derive(Parser)]
#[command(
    name = "mrbackup",
    version,
    about = "mrBackup: disk and volume imaging for Windows"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Args)]
struct RepoArg {
    /// Backup repository folder, e.g. E:\mrBackup
    #[arg(long, env = "MRBACKUP_REPO")]
    repo: PathBuf,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a new, empty backup repository (asks for a passphrase)
    Init {
        #[command(flatten)]
        repo: RepoArg,
    },
    /// Back up a volume (e.g. C:) or a whole disk (e.g. disk0) into the repository
    Backup {
        /// Volume (C: or \\?\Volume{...}\) or whole disk (disk0, as `mrbackup disks` numbers them)
        volume: String,
        /// Whole-disk backups: leave out this partition number (repeatable)
        #[arg(long = "skip-partition")]
        skip_partition: Vec<u32>,
        #[command(flatten)]
        repo: RepoArg,
        /// zstd level 1 to 19 (0 = store only)
        #[arg(long, default_value_t = 3)]
        compression: i32,
        /// Also back up pagefile.sys, swapfile.sys and hiberfil.sys
        #[arg(long)]
        include_system_files: bool,
        /// Parallel disk reads in flight
        #[arg(long, default_value_t = 4)]
        readers: usize,
        /// Compression and encryption threads (default: number of CPUs)
        #[arg(long)]
        threads: Option<usize>,
    },
    /// List the snapshots in the repository
    List {
        #[command(flatten)]
        repo: RepoArg,
    },
    /// Check the repository; with --read-data, decrypt and check every block
    Verify {
        #[command(flatten)]
        repo: RepoArg,
        #[arg(long)]
        read_data: bool,
    },
    /// Restore a snapshot to an image file, over a volume, or over a whole disk
    Restore {
        /// Snapshot id (or a unique prefix), or "latest"
        snapshot: String,
        #[command(flatten)]
        repo: RepoArg,
        /// An image file to create (D:\c.img; a whole disk can also go to D:\disk.vhd),
        /// a volume to OVERWRITE (F:), or for whole-disk backups a disk to OVERWRITE (disk2)
        #[arg(long)]
        to: String,
        /// Repeat the target (e.g. F: or disk2) to skip the typed confirmation
        #[arg(long)]
        confirm: Option<String>,
        /// Whole-disk restores to a disk: give the disk and partitions new IDs
        /// (default: keep them, so Windows still boots)
        #[arg(long)]
        new_ids: bool,
        /// Whole-disk restores to a file: keep the original disk and partition IDs
        /// (default: new IDs, so the file can be attached next to the original disk)
        #[arg(long)]
        keep_ids: bool,
        /// Restore threads (default: 4, or 1 when a hard disk is involved)
        #[arg(long)]
        threads: Option<usize>,
    },
    /// Check a restored image (or volume) byte for byte against its snapshot
    Compare {
        /// Snapshot id (or a unique prefix), or "latest"
        snapshot: String,
        #[command(flatten)]
        repo: RepoArg,
        /// The restored image file, or a restored volume such as F:
        #[arg(long)]
        image: String,
        /// Also check that free space reads as zeros (image files only; reads the whole file)
        #[arg(long)]
        holes: bool,
        /// Read threads (default: 4, or 1 when a hard disk is involved)
        #[arg(long)]
        threads: Option<usize>,
    },
    /// Make the rescue USB stick from this PC's Windows Recovery Environment
    Rescue {
        /// USB disk to ERASE and make bootable, e.g. disk3 (see `mrbackup disks`)
        #[arg(long, conflicts_with = "folder", required_unless_present = "folder")]
        usb: Option<String>,
        /// Instead, write the rescue files into this folder (to test, or to copy by hand)
        #[arg(long)]
        folder: Option<PathBuf>,
        /// Folder of extra drivers (.inf) to add, e.g. for storage or network
        #[arg(long)]
        drivers: Option<PathBuf>,
        /// Repeat the disk (e.g. disk3) to skip the typed confirmation
        #[arg(long)]
        confirm: Option<String>,
    },
    /// List physical disks and their partition tables
    Disks,
    /// List volumes, file systems, drive letters and disk extents
    Volumes,
    /// Measure how fast a snapshot of a volume can be read (writes nothing)
    Bench {
        volume: String,
        #[arg(long, default_value_t = 4)]
        readers: usize,
        /// Stop after reading this many GiB
        #[arg(long)]
        limit_gib: Option<u64>,
    },
}

fn passphrase(confirm: bool) -> Result<String> {
    if let Ok(p) = std::env::var("MRBACKUP_PASSWORD") {
        return Ok(p);
    }
    let p = rpassword::prompt_password("Repository passphrase: ")?;
    if confirm && rpassword::prompt_password("Repeat passphrase: ")? != p {
        bail!("the passphrases do not match");
    }
    Ok(p)
}

fn open_repo(path: &Path) -> Result<Repository> {
    Repository::read_header(path)?; // clear error for a wrong path before asking for a passphrase
    Repository::open(path, &passphrase(false)?)
}

fn human(bytes: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

fn when(t: u64) -> String {
    humantime::format_rfc3339_seconds(UNIX_EPOCH + Duration::from_secs(t)).to_string()
}

fn progress_printer(total: u64) -> impl Fn(u64) + Sync {
    let start = std::time::Instant::now();
    let last = std::sync::Mutex::new(std::time::Instant::now());
    move |done| {
        let mut l = last.lock().unwrap();
        if l.elapsed() >= Duration::from_secs(2) {
            eprint!(
                "\r  {:>5.1}%  {} of {}  {:.0} MB/s   ",
                done as f64 * 100.0 / total.max(1) as f64,
                human(done),
                human(total),
                done as f64 / start.elapsed().as_secs_f64() / 1e6
            );
            *l = std::time::Instant::now();
        }
    }
}

fn cmd_init(repo: &Path) -> Result<()> {
    eprintln!(
        "Choose a passphrase. Without it the backups cannot be read, by anyone. Keep it safe."
    );
    let r = Repository::init(repo, &passphrase(true)?)?;
    println!("Created repository {} at {}", r.header().id, repo.display());
    Ok(())
}

fn cmd_list(repo: &Path) -> Result<()> {
    let r = open_repo(repo)?;
    let snaps = Snapshot::list(&r)?;
    if snaps.is_empty() {
        println!("No snapshots yet.");
    }
    for s in snaps {
        let i = &s.info;
        println!(
            "{}  {}  {}  {} {}  used {}  added {}",
            i.id,
            when(i.time),
            i.host,
            i.source.name,
            human(i.source.size),
            human(i.source.used),
            human(i.stats.new_stored_bytes)
        );
    }
    Ok(())
}

fn cmd_verify(repo: &Path, read_data: bool) -> Result<()> {
    let r = open_repo(repo)?;
    let rep = mrb_repo::verify::verify(&r, read_data, &|n| {
        eprint!("\r  checked {}   ", human(n));
    })?;
    if read_data {
        eprintln!();
    }
    println!(
        "{} snapshots, {} blocks referenced, {} indexed, {} packs",
        rep.snapshots, rep.referenced_blocks, rep.indexed_blocks, rep.packs
    );
    if read_data {
        println!(
            "Decrypted and checked {} blocks ({})",
            rep.blocks_read,
            human(rep.bytes_read)
        );
    }
    if rep.ok() {
        println!("No problems found.");
        Ok(())
    } else {
        for p in &rep.problems {
            println!("PROBLEM: {p}");
        }
        bail!("{} problems found", rep.problems.len())
    }
}

/// Restores to an image file. Volume and disk targets are handled in the
/// Windows-only path. A whole-disk snapshot can go to a raw image or a fixed
/// VHD, which Windows can attach in Disk Management.
fn restore_to_file(
    r: &Repository,
    snap: &Snapshot,
    path: &Path,
    threads: usize,
    keep_ids: bool,
) -> Result<()> {
    let vhd = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("vhd"));
    let size = snap.info.source.size;
    if vhd {
        let Some(d) = &snap.info.disk else {
            bail!("only whole-disk backups can be restored to a .vhd file; use .img for a volume");
        };
        if d.sector_size != 512 {
            bail!(
                "this disk has {}-byte sectors, which a VHD file cannot hold; restore to .img instead",
                d.sector_size
            );
        }
        if size > mrb_repo::disk::VHD_MAX {
            bail!(
                "the disk is larger than a VHD file can hold (2040 GiB); restore to .img instead"
            );
        }
    }
    let file_size = size + if vhd { 512 } else { 0 };
    #[cfg(windows)]
    let target = win::target::sparse_file(path, file_size)?;
    #[cfg(not(windows))]
    let target = mrb_repo::restore::FileTarget::create(path, file_size)?;
    run_restore(r, snap, &target, threads)?;
    if snap.info.disk.is_some() {
        mrb_repo::restore::fix_partition_tables(r, snap, &target, size, !keep_ids)?;
        if !keep_ids {
            println!(
                "The disk and its partitions got new IDs, so the copy can sit next to the original."
            );
        }
    }
    if vhd {
        let footer = mrb_repo::disk::vhd_footer(size, mrb_repo::repo::now())?;
        mrb_repo::restore::Target::write_at(&target, &footer, size)?;
    }
    println!("Restored to {}", path.display());
    if vhd {
        println!(
            "To look inside: Disk Management > Action > Attach VHD, tick \"Read-only\", pick this file."
        );
    }
    Ok(())
}

fn run_restore(
    r: &Repository,
    snap: &Snapshot,
    target: &dyn mrb_repo::restore::Target,
    threads: usize,
) -> Result<()> {
    let total: u64 = snap.blocks.iter().map(|b| b.len as u64).sum();
    eprintln!(
        "Restoring snapshot {} ({} of data) ...",
        snap.info.id,
        human(total)
    );
    let t = std::time::Instant::now();
    let st = mrb_repo::restore::restore(r, snap, target, threads, &progress_printer(total))?;
    eprintln!();
    println!(
        "Wrote {} in {:.1} s ({:.0} MB/s); every block was checked against its hash",
        human(st.bytes),
        t.elapsed().as_secs_f64(),
        st.bytes as f64 / t.elapsed().as_secs_f64() / 1e6
    );
    Ok(())
}

fn cmd_compare(
    r: &Repository,
    snap: &Snapshot,
    image: &str,
    holes: bool,
    threads: usize,
) -> Result<()> {
    let path = if looks_like_volume(image) {
        format!(r"\\.\{}", image.trim_end_matches('\\'))
    } else if let Some(n) = parse_disk(image) {
        format!(r"\\.\PhysicalDrive{n}")
    } else {
        image.to_string()
    };
    let f = std::fs::File::open(&path).map_err(|e| anyhow::anyhow!("opening {image}: {e}"))?;
    let total: u64 = snap.blocks.iter().map(|b| b.len as u64).sum();
    eprintln!(
        "Comparing {image} with snapshot {} ({} of data) ...",
        snap.info.id,
        human(total)
    );
    let t = std::time::Instant::now();
    let mut rep =
        mrb_repo::restore::compare(r, snap, &f, threads, holes, &progress_printer(total))?;
    // Partition-table areas of a disk are rewritten on restore (new size, new IDs).
    let mut table_diffs = 0;
    if let Some(d) = &snap.info.disk {
        let before = rep.mismatches.len();
        rep.mismatches
            .retain(|&o| !d.raw_ranges.iter().any(|&(a, b)| o >= a && o < b));
        table_diffs = before - rep.mismatches.len();
    }
    eprintln!();
    println!(
        "Checked {} blocks ({}) in {:.1} s",
        rep.blocks,
        human(rep.bytes),
        t.elapsed().as_secs_f64()
    );
    if holes {
        println!(
            "Checked {} of free space reads as zeros",
            human(rep.holes_checked)
        );
    }
    if table_diffs > 0 {
        println!(
            "Note: {table_diffs} blocks in the partition-table areas differ; expected when the restore gave the disk new IDs or a different size."
        );
    }
    if rep.ok() {
        println!("Identical: the restore matches the snapshot.");
        return Ok(());
    }
    for off in rep.mismatches.iter().take(20) {
        println!("DIFFERENT: block at offset {off}");
    }
    for off in rep.nonzero_holes.iter().take(20) {
        println!("DIFFERENT: free space at offset {off} is not zero");
    }
    bail!(
        "{} blocks and {} free ranges differ",
        rep.mismatches.len(),
        rep.nonzero_holes.len()
    )
}

/// `disk2`, `Disk 2`, `\\.\PhysicalDrive2` -> 2.
fn parse_disk(spec: &str) -> Option<u32> {
    let s = spec.trim().to_ascii_lowercase();
    let rest = s
        .strip_prefix(r"\\.\physicaldrive")
        .or_else(|| s.strip_prefix("disk"))?;
    rest.trim().parse().ok()
}

fn looks_like_volume(s: &str) -> bool {
    let b = s.as_bytes();
    (b.len() == 2 || (b.len() == 3 && b[2] == b'\\')) && b[0].is_ascii_alphabetic() && b[1] == b':'
        || s.starts_with(r"\\?\Volume{")
}

#[cfg(not(windows))]
fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Init { repo } => cmd_init(&repo.repo),
        Cmd::List { repo } => cmd_list(&repo.repo),
        Cmd::Verify { repo, read_data } => cmd_verify(&repo.repo, read_data),
        Cmd::Restore {
            snapshot,
            repo,
            to,
            threads,
            keep_ids,
            ..
        } if !looks_like_volume(&to) && parse_disk(&to).is_none() => {
            let r = open_repo(&repo.repo)?;
            let snap = Snapshot::find(&r, &snapshot)?;
            restore_to_file(&r, &snap, Path::new(&to), threads.unwrap_or(4), keep_ids)
        }
        Cmd::Compare {
            snapshot,
            repo,
            image,
            holes,
            threads,
        } => {
            let r = open_repo(&repo.repo)?;
            let snap = Snapshot::find(&r, &snapshot)?;
            cmd_compare(&r, &snap, &image, holes, threads.unwrap_or(4))
        }
        _ => bail!("this command needs Windows"),
    }
}

#[cfg(windows)]
fn main() -> Result<()> {
    use win::{reader, volumes, vss};

    match Cli::parse().cmd {
        Cmd::Init { repo } => cmd_init(&repo.repo)?,
        Cmd::List { repo } => cmd_list(&repo.repo)?,
        Cmd::Verify { repo, read_data } => cmd_verify(&repo.repo, read_data)?,
        Cmd::Disks => win::disks::print(&win::disks::list()?),
        Cmd::Rescue {
            usb,
            folder,
            drivers,
            confirm,
        } => {
            let dest = match (usb, folder) {
                (Some(u), _) => match parse_disk(&u) {
                    Some(n) => win::rescue::Dest::Usb(n),
                    None => bail!("--usb takes a disk such as disk3 (see `mrbackup disks`)"),
                },
                (None, Some(f)) => win::rescue::Dest::Folder(f),
                (None, None) => bail!("give --usb diskN or --folder PATH"),
            };
            win::rescue::build(dest, drivers.as_deref(), confirm.as_deref())?;
        }
        Cmd::Volumes => volumes::print(&volumes::list()?),
        Cmd::Backup {
            volume,
            skip_partition,
            repo,
            compression,
            include_system_files,
            readers,
            threads,
        } => {
            let opts = reader::Options {
                readers,
                threads: threads.unwrap_or(reader::Options::default().threads),
                exclude_system_files: !include_system_files,
                ..Default::default()
            };
            if let Some(n) = parse_disk(&volume) {
                return backup_disk(n, &skip_partition, &repo.repo, compression, &opts);
            }
            let guid = volumes::resolve(&volume)?;
            let vol = volumes::describe(&guid)?;
            if volume_of(&repo.repo).is_some_and(|g| g.eq_ignore_ascii_case(&guid)) {
                bail!("the repository is on the volume being backed up; put it on another drive");
            }
            let r = std::sync::Arc::new(open_repo(&repo.repo)?);
            let writer = mrb_repo::writer::BlockWriter::new(
                std::sync::Arc::clone(&r),
                mrb_repo::writer::Options {
                    compression_level: compression.clamp(0, 19),
                    ..Default::default()
                },
            )?;

            eprintln!(
                "Creating snapshot of {} ...",
                vol.mount_points.first().unwrap_or(&guid)
            );
            let mut snap = vss::Snapshot::create(&guid)?;
            let refs = std::sync::Mutex::new(Vec::new());
            let stats = reader::scan(&snap.devices[0], &opts, &|offset, data| {
                let id = writer.add(data)?;
                refs.lock().unwrap().push(mrb_repo::snapshot::BlockRef {
                    offset,
                    len: data.len() as u32,
                    id,
                });
                Ok(())
            })?;
            let ws = writer.finish()?;
            snap.complete()?;

            let mut manifest = Snapshot {
                info: mrb_repo::snapshot::Info {
                    id: String::new(),
                    time: mrb_repo::repo::now(),
                    host: std::env::var("COMPUTERNAME").unwrap_or_default(),
                    tool_version: env!("CARGO_PKG_VERSION").into(),
                    source: mrb_repo::snapshot::Source {
                        kind: "volume".into(),
                        name: vol
                            .mount_points
                            .first()
                            .cloned()
                            .unwrap_or_else(|| guid.clone()),
                        guid: guid.clone(),
                        label: vol.label.clone(),
                        file_system: vol.file_system.clone(),
                        size: stats.volume_bytes,
                        cluster_size: stats.cluster_size,
                        used: stats.used_bytes,
                    },
                    block_size: stats.block_size as u32,
                    excluded_bytes: stats.excluded_bytes,
                    stats: mrb_repo::snapshot::Stats {
                        read_bytes: stats.read_bytes,
                        blocks: ws.blocks,
                        new_blocks: ws.new_blocks,
                        new_stored_bytes: ws.new_stored_bytes,
                        seconds: stats.elapsed.as_secs_f64(),
                    },
                    disk: None,
                },
                blocks: refs.into_inner().unwrap(),
            };
            let id = manifest.save(&r)?;
            let secs = stats.elapsed.as_secs_f64();
            println!();
            println!("Snapshot         {id}");
            println!(
                "Volume           {} ({}), {} used",
                manifest.info.source.name,
                human(stats.volume_bytes),
                human(stats.used_bytes)
            );
            println!(
                "Excluded         {} (page, swap, hibernation files)",
                human(stats.excluded_bytes)
            );
            println!(
                "Read             {} in {secs:.1} s ({:.0} MB/s)",
                human(stats.read_bytes),
                stats.read_bytes as f64 / secs / 1e6
            );
            println!(
                "New data         {} in {} new blocks",
                human(ws.new_raw_bytes),
                ws.new_blocks
            );
            println!(
                "Stored           {} ({:.0}% of new data after compression and encryption)",
                human(ws.new_stored_bytes),
                100.0 * ws.new_stored_bytes as f64 / ws.new_raw_bytes.max(1) as f64
            );
        }
        Cmd::Compare {
            snapshot,
            repo,
            image,
            holes,
            threads,
        } => {
            let r = open_repo(&repo.repo)?;
            let snap = Snapshot::find(&r, &snapshot)?;
            let threads =
                threads.unwrap_or_else(|| default_threads(&[&repo.repo, Path::new(&image)]));
            cmd_compare(&r, &snap, &image, holes, threads)?;
        }
        Cmd::Restore {
            snapshot,
            repo,
            to,
            confirm,
            threads,
            new_ids,
            keep_ids,
        } => {
            let r = open_repo(&repo.repo)?;
            let snap = Snapshot::find(&r, &snapshot)?;
            let threads = threads.unwrap_or_else(|| default_threads(&[&repo.repo, Path::new(&to)]));
            if let Some(n) = parse_disk(&to) {
                return restore_to_disk(&r, &snap, n, confirm, threads, new_ids, &repo.repo);
            }
            if !looks_like_volume(&to) {
                if let (Some(a), Some(b)) = (volume_of(&repo.repo), volume_of(Path::new(&to)))
                    && a.eq_ignore_ascii_case(&b)
                {
                    eprintln!(
                        "Note: the image is going to the same drive as the backup; on a hard disk this is slow."
                    );
                }
                return restore_to_file(&r, &snap, Path::new(&to), threads, keep_ids);
            }
            if snap.info.disk.is_some() {
                bail!(
                    "this is a whole-disk backup: restore it to a disk (--to disk2) or to a .vhd or .img file"
                );
            }
            let guid = volumes::resolve(&to)?;
            if system_volume().is_some_and(|g| g.eq_ignore_ascii_case(&guid)) {
                bail!(
                    "{to} is the running Windows volume; restore it from the recovery USB stick instead"
                );
            }
            if volume_of(&repo.repo).is_some_and(|g| g.eq_ignore_ascii_case(&guid)) {
                bail!("{to} holds the repository; it cannot be the restore target");
            }
            let vol = volumes::describe(&guid)?;
            if vol.size() < snap.info.source.size {
                bail!(
                    "{to} is {} but the snapshot needs {}; pick a larger volume",
                    human(vol.size()),
                    human(snap.info.source.size)
                );
            }
            let shown = vol
                .mount_points
                .first()
                .cloned()
                .unwrap_or_else(|| guid.clone());
            println!(
                "This will ERASE everything on {shown} (\"{}\", {}, {}) and replace it with snapshot {} of {} from {}.",
                vol.label,
                vol.file_system,
                human(vol.size()),
                snap.info.id,
                snap.info.source.name,
                when(snap.info.time)
            );
            let norm = |s: &str| s.trim_end_matches('\\').to_ascii_uppercase();
            let ok = match &confirm {
                Some(c) => norm(c) == norm(&to),
                None => {
                    eprint!("Type {} to continue: ", norm(&to));
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line)?;
                    norm(line.trim()) == norm(&to)
                }
            };
            if !ok {
                bail!("not confirmed; nothing was written");
            }
            let target = win::target::VolumeTarget::open(guid.trim_end_matches('\\'))?;
            if target.size < snap.info.source.size {
                bail!("{to} is smaller than the snapshot; nothing was written");
            }
            run_restore(&r, &snap, &target, threads)?;
            drop(target);
            println!("Restored to {shown}.");
            if vol.size() > snap.info.source.size {
                println!(
                    "The volume is larger than the original; extend it in Disk Management to use the extra {}.",
                    human(vol.size() - snap.info.source.size)
                );
            }
        }
        Cmd::Bench {
            volume,
            readers,
            limit_gib,
        } => {
            let guid = volumes::resolve(&volume)?;
            eprintln!("Creating snapshot of {guid} ...");
            let t = std::time::Instant::now();
            let mut snap = vss::Snapshot::create(&guid)?;
            let snap_secs = t.elapsed().as_secs_f64();
            eprintln!("Snapshot at {}", snap.devices[0]);
            let opts = reader::Options {
                readers,
                limit: limit_gib.map(|g| g << 30),
                ..Default::default()
            };
            let stats = reader::scan(&snap.devices[0], &opts, &|_, data| {
                std::hint::black_box(blake3::hash(data));
                Ok(())
            })?;
            snap.complete()?;
            let secs = stats.elapsed.as_secs_f64();
            println!("Snapshot took    {snap_secs:.1} s");
            println!(
                "Read             {} in {secs:.1} s",
                human(stats.read_bytes)
            );
            println!(
                "Throughput       {:.0} MB/s",
                stats.read_bytes as f64 / secs / 1e6
            );
        }
    }
    Ok(())
}

/// The volume GUID path holding `path`, if it can be found.
#[cfg(windows)]
fn volume_of(path: &Path) -> Option<String> {
    let abs = std::path::absolute(path).ok()?;
    let std::path::Component::Prefix(p) = abs.components().next()? else {
        return None;
    };
    win::volumes::resolve(p.as_os_str().to_str()?).ok()
}

/// 4 threads on SSDs; 1 if any of the paths is on a hard disk, where parallel
/// I/O only makes the heads seek back and forth.
#[cfg(windows)]
fn default_threads(paths: &[&Path]) -> usize {
    let hdd = paths.iter().any(|p| {
        if let Some(n) = parse_disk(&p.to_string_lossy()) {
            return win::volumes::seek_penalty(&win::diskbackup::device(n)).unwrap_or(false);
        }
        let g = if looks_like_volume(&p.to_string_lossy()) {
            win::volumes::resolve(&p.to_string_lossy()).ok()
        } else {
            volume_of(p)
        };
        g.and_then(|g| win::volumes::seek_penalty(&g))
            .unwrap_or(false)
    });
    if hdd {
        eprintln!("A hard disk is involved: using 1 thread (override with --threads).");
        1
    } else {
        4
    }
}

#[cfg(windows)]
fn system_volume() -> Option<String> {
    let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    win::volumes::resolve(&drive).ok()
}

#[cfg(windows)]
fn backup_disk(
    n: u32,
    skip: &[u32],
    repo_path: &Path,
    compression: i32,
    opts: &win::reader::Options,
) -> Result<()> {
    use std::sync::{Arc, Mutex};
    use win::{diskbackup, vss};

    let repo_vol = volume_of(repo_path);
    let mut plan = diskbackup::plan(n, skip, repo_vol.as_deref())?;
    plan.print();
    let r = Arc::new(open_repo(repo_path)?);
    let writer = mrb_repo::writer::BlockWriter::new(
        Arc::clone(&r),
        mrb_repo::writer::Options {
            compression_level: compression.clamp(0, 19),
            ..Default::default()
        },
    )?;

    let vols: Vec<String> = plan.parts.iter().filter_map(|p| p.volume.clone()).collect();
    let mut snap = if vols.is_empty() {
        None
    } else {
        eprintln!("Creating a snapshot of {} volume(s) ...", vols.len());
        let names: Vec<&str> = vols.iter().map(|s| s.as_str()).collect();
        Some(vss::Snapshot::create_set(&names)?)
    };
    let shadows: Vec<(String, String)> = match &snap {
        Some(s) => vols
            .iter()
            .cloned()
            .zip(s.devices.iter().cloned())
            .collect(),
        None => Vec::new(),
    };
    let refs = Mutex::new(Vec::new());
    let stats = diskbackup::scan(
        &mut plan,
        &|v| {
            shadows
                .iter()
                .find(|(g, _)| g.eq_ignore_ascii_case(v))
                .map(|(_, d)| d.clone())
        },
        opts,
        &|offset, data| {
            let id = writer.add(data)?;
            refs.lock().unwrap().push(mrb_repo::snapshot::BlockRef {
                offset,
                len: data.len() as u32,
                id,
            });
            Ok(())
        },
    )?;
    let ws = writer.finish()?;
    if let Some(s) = snap.as_mut() {
        s.complete()?;
    }

    let mut manifest = Snapshot {
        info: mrb_repo::snapshot::Info {
            id: String::new(),
            time: mrb_repo::repo::now(),
            host: std::env::var("COMPUTERNAME").unwrap_or_default(),
            tool_version: env!("CARGO_PKG_VERSION").into(),
            source: mrb_repo::snapshot::Source {
                kind: "disk".into(),
                name: format!("Disk {n}"),
                file_system: plan.disk.style.into(),
                size: plan.disk.size,
                used: stats.used_bytes,
                ..Default::default()
            },
            block_size: stats.block_size as u32,
            excluded_bytes: stats.excluded_bytes,
            stats: mrb_repo::snapshot::Stats {
                read_bytes: stats.read_bytes,
                blocks: ws.blocks,
                new_blocks: ws.new_blocks,
                new_stored_bytes: ws.new_stored_bytes,
                seconds: stats.elapsed.as_secs_f64(),
            },
            disk: Some(plan.layout()),
        },
        blocks: refs.into_inner().unwrap(),
    };
    let id = manifest.save(&r)?;
    let secs = stats.elapsed.as_secs_f64();
    println!();
    println!("Snapshot         {id}");
    println!(
        "Disk             {} ({}, {}), {} used",
        n,
        human(plan.disk.size),
        plan.disk.style,
        human(stats.used_bytes)
    );
    println!(
        "Excluded         {} (page, swap, hibernation files)",
        human(stats.excluded_bytes)
    );
    println!(
        "Read             {} in {secs:.1} s ({:.0} MB/s)",
        human(stats.read_bytes),
        stats.read_bytes as f64 / secs / 1e6
    );
    println!(
        "New data         {} in {} new blocks",
        human(ws.new_raw_bytes),
        ws.new_blocks
    );
    println!(
        "Stored           {} ({:.0}% of new data after compression and encryption)",
        human(ws.new_stored_bytes),
        100.0 * ws.new_stored_bytes as f64 / ws.new_raw_bytes.max(1) as f64
    );
    Ok(())
}

#[cfg(windows)]
fn restore_to_disk(
    r: &Repository,
    snap: &Snapshot,
    n: u32,
    confirm: Option<String>,
    threads: usize,
    new_ids: bool,
    repo_path: &Path,
) -> Result<()> {
    let Some(layout) = &snap.info.disk else {
        bail!(
            "snapshot {} is a volume backup: restore it to a volume (--to F:) or an .img file",
            snap.info.id
        );
    };
    let vols = win::volumes::list()?;
    let on_disk = |g: &str| {
        vols.iter()
            .any(|v| v.guid_path.eq_ignore_ascii_case(g) && v.extents.iter().any(|e| e.disk == n))
    };
    if system_volume().is_some_and(|g| on_disk(&g)) {
        bail!("disk {n} holds the running Windows; restore it from the recovery USB stick instead");
    }
    if volume_of(repo_path).is_some_and(|g| on_disk(&g)) {
        bail!("disk {n} holds the repository; it cannot be the restore target");
    }
    let Some(d) = win::disks::read_disk(n)? else {
        bail!("there is no disk {n}; run `mrbackup disks` to see them");
    };
    if d.size < layout.size {
        bail!(
            "disk {n} is {} but the backup needs {}; pick a larger disk",
            human(d.size),
            human(layout.size)
        );
    }
    if d.sector_size != layout.sector_size {
        bail!(
            "disk {n} has {}-byte sectors but the backup was made from a disk with {}-byte sectors; that is not supported yet",
            d.sector_size,
            layout.sector_size
        );
    }
    println!("Disk {n} now:");
    win::disks::print(&[d]);
    println!(
        "Snapshot {} of {} from {}:",
        snap.info.id,
        snap.info.source.name,
        when(snap.info.time)
    );
    for p in &layout.partitions {
        win::diskbackup::print_part(p);
    }
    println!("This will ERASE EVERYTHING on disk {n} and replace it with the snapshot above.");
    let ok = match &confirm {
        Some(c) => parse_disk(c) == Some(n),
        None => {
            eprint!("Type DISK {n} to continue: ");
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            parse_disk(&line) == Some(n)
        }
    };
    if !ok {
        bail!("not confirmed; nothing was written");
    }
    let target = win::target::DiskTarget::open(n)?;
    if target.size < layout.size || target.sector_size != layout.sector_size {
        bail!("disk {n} changed while waiting for confirmation; nothing was written");
    }
    run_restore(r, snap, &target, threads)?;
    mrb_repo::restore::fix_partition_tables(r, snap, &target, target.size, new_ids)?;
    target.finish()?;
    let extra = target.size - layout.size;
    drop(target);
    println!("Restored disk {n}.");
    if extra > 0 {
        println!(
            "The disk is {} larger than the original; extend the last partition in Disk Management to use it.",
            human(extra)
        );
    }
    Ok(())
}
