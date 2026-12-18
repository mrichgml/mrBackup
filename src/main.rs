//! Imager Phase 0 spike.
//!
//! Proves the riskiest low-level pieces before the real engine is designed around
//! them: enumerating disks and volumes, taking a VSS snapshot of a live volume,
//! reading only its used clusters, and doing that at full disk speed.

#[cfg(windows)]
mod win;

use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "imager-spike",
    version,
    about = "Phase 0 spike: VSS snapshot and raw volume read"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List physical disks and their partition tables
    Disks,
    /// List volumes, file systems, drive letters and disk extents
    Volumes,
    /// Create a VSS snapshot of a volume, print its device path, and hold it until Enter
    Snapshot {
        /// Volume to snapshot, e.g. C: or \\?\Volume{...}\
        volume: String,
    },
    /// Snapshot a volume and read its used blocks, reporting throughput
    Read {
        /// Volume to read, e.g. C: or \\?\Volume{...}\
        volume: String,
        /// Read the live volume instead of a snapshot (inconsistent; for comparison only)
        #[arg(long)]
        no_snapshot: bool,
        /// Read every sector, ignoring the NTFS allocation bitmap
        #[arg(long)]
        all: bool,
        /// Dedupe/hash block size in KiB
        #[arg(long, default_value_t = 1024)]
        block_kib: u64,
        /// Size of each disk read in MiB
        #[arg(long, default_value_t = 8)]
        read_mib: u64,
        /// Parallel disk reads in flight (NVMe needs several for full speed)
        #[arg(long, default_value_t = 4)]
        readers: usize,
        /// Hashing threads (default: number of CPUs)
        #[arg(long)]
        threads: Option<usize>,
        /// Also write a sparse raw image of the volume to this file (use another disk)
        #[arg(long)]
        out: Option<PathBuf>,
        /// Write a CSV of block offsets and BLAKE3 hashes to this file
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// Stop after reading this many GiB (quick tests)
        #[arg(long)]
        limit_gib: Option<u64>,
    },
}

#[cfg(not(windows))]
fn main() {
    let _ = Cli::parse();
    eprintln!("imager-spike runs on Windows only");
    std::process::exit(1);
}

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    use win::{human, reader, volumes, vss};

    match Cli::parse().cmd {
        Cmd::Disks => win::disks::print(&win::disks::list()?),
        Cmd::Volumes => volumes::print(&volumes::list()?),
        Cmd::Snapshot { volume } => {
            let guid = volumes::resolve(&volume)?;
            eprintln!("Creating snapshot of {guid} ...");
            let t = std::time::Instant::now();
            let mut snap = vss::Snapshot::create(&guid)?;
            println!(
                "Snapshot {:?} ready in {:.1}s",
                snap.snapshot_id,
                t.elapsed().as_secs_f64()
            );
            println!("Device: {}", snap.device);
            println!("Press Enter to release it.");
            let mut s = String::new();
            std::io::stdin().read_line(&mut s)?;
            snap.complete()?;
        }
        Cmd::Read {
            volume,
            no_snapshot,
            all,
            block_kib,
            read_mib,
            readers,
            threads,
            out,
            manifest,
            limit_gib,
        } => {
            let guid = volumes::resolve(&volume)?;
            if let Some(o) = &out {
                warn_if_same_volume(o, &guid);
            }
            let opts = reader::Options {
                readers,
                block_size: block_kib.max(4) * 1024,
                read_size: read_mib.max(1) * 1024 * 1024,
                threads: threads
                    .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get())),
                use_bitmap: !all,
                out,
                manifest,
                limit: limit_gib.map(|g| g << 30),
            };

            let (stats, snap_secs) = if no_snapshot {
                (reader::run(guid.trim_end_matches('\\'), &opts)?, None)
            } else {
                eprintln!("Creating snapshot of {guid} ...");
                let t = std::time::Instant::now();
                let mut snap = vss::Snapshot::create(&guid)?;
                let snap_secs = t.elapsed().as_secs_f64();
                eprintln!("Reading {}", snap.device);
                let stats = reader::run(&snap.device, &opts)?;
                snap.complete()?;
                (stats, Some(snap_secs))
            };

            let secs = stats.elapsed.as_secs_f64();
            println!();
            println!("Volume size      {}", human(stats.volume_bytes));
            if let Some(cs) = stats.cluster_size {
                println!("Cluster size     {cs} B");
            }
            println!("Used (bitmap)    {}", human(stats.used_bytes));
            println!("Read             {}", human(stats.read_bytes));
            if let Some(s) = snap_secs {
                println!("Snapshot took    {s:.1} s");
            }
            println!("Read time        {secs:.1} s");
            println!(
                "Throughput       {:.0} MB/s",
                stats.read_bytes as f64 / secs / 1e6
            );
            println!(
                "Blocks           {} ({} unique, {:.1}% duplicate)",
                stats.blocks,
                stats.unique_blocks,
                100.0 * (stats.blocks - stats.unique_blocks) as f64 / stats.blocks.max(1) as f64
            );
            println!("Manifest digest  {}", stats.digest.to_hex());
        }
    }
    Ok(())
}

#[cfg(windows)]
fn warn_if_same_volume(out: &std::path::Path, source_guid: &str) {
    let Ok(abs) = std::path::absolute(out) else {
        return;
    };
    let Some(std::path::Component::Prefix(p)) = abs.components().next() else {
        return;
    };
    let Some(root) = p.as_os_str().to_str() else {
        return;
    };
    if win::volumes::resolve(root).is_ok_and(|g| g.eq_ignore_ascii_case(source_guid)) {
        eprintln!(
            "warning: --out is on the volume being imaged; writes will grow the snapshot and slow the read. Use another disk."
        );
    }
}
