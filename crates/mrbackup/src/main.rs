//! mrBackup command line.
//!
//! Phase 1: back up a volume from a VSS snapshot into an encrypted, deduplicated
//! repository; list, verify and restore snapshots.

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
    /// Back up a volume (e.g. C:) from a VSS snapshot into the repository
    Backup {
        /// Volume to back up, e.g. C: or \\?\Volume{...}\
        volume: String,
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
    /// Restore a snapshot to a raw image file, or over a whole volume
    Restore {
        /// Snapshot id (or a unique prefix), or "latest"
        snapshot: String,
        #[command(flatten)]
        repo: RepoArg,
        /// An image file to create (e.g. D:\c.img), or a volume to OVERWRITE (e.g. F:)
        #[arg(long)]
        to: String,
        /// For volume targets: repeat the target (e.g. F:) to skip the typed confirmation
        #[arg(long)]
        confirm: Option<String>,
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

/// Restores to an image file. Volume targets are handled in the Windows-only path.
fn restore_to_file(r: &Repository, snap: &Snapshot, path: &Path, threads: usize) -> Result<()> {
    #[cfg(windows)]
    let target = win::target::sparse_file(path, snap.info.source.size)?;
    #[cfg(not(windows))]
    let target = mrb_repo::restore::FileTarget::create(path, snap.info.source.size)?;
    run_restore(r, snap, &target, threads)?;
    println!("Restored to {}", path.display());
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
    let rep = mrb_repo::restore::compare(r, snap, &f, threads, holes, &progress_printer(total))?;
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
            ..
        } if !looks_like_volume(&to) => {
            let r = open_repo(&repo.repo)?;
            let snap = Snapshot::find(&r, &snapshot)?;
            restore_to_file(&r, &snap, Path::new(&to), threads.unwrap_or(4))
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
        Cmd::Volumes => volumes::print(&volumes::list()?),
        Cmd::Backup {
            volume,
            repo,
            compression,
            include_system_files,
            readers,
            threads,
        } => {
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
            let opts = reader::Options {
                readers,
                threads: threads.unwrap_or(reader::Options::default().threads),
                exclude_system_files: !include_system_files,
                ..Default::default()
            };
            let refs = std::sync::Mutex::new(Vec::new());
            let stats = reader::scan(&snap.device, &opts, &|offset, data| {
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
        } => {
            let r = open_repo(&repo.repo)?;
            let snap = Snapshot::find(&r, &snapshot)?;
            let threads = threads.unwrap_or_else(|| default_threads(&[&repo.repo, Path::new(&to)]));
            if !looks_like_volume(&to) {
                if let (Some(a), Some(b)) = (volume_of(&repo.repo), volume_of(Path::new(&to)))
                    && a.eq_ignore_ascii_case(&b)
                {
                    eprintln!(
                        "Note: the image is going to the same drive as the backup; on a hard disk this is slow."
                    );
                }
                return restore_to_file(&r, &snap, Path::new(&to), threads);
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
            eprintln!("Snapshot {:?} at {}", snap.snapshot_id, snap.device);
            let opts = reader::Options {
                readers,
                limit: limit_gib.map(|g| g << 30),
                ..Default::default()
            };
            let stats = reader::scan(&snap.device, &opts, &|_, data| {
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
