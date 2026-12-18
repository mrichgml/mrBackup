//! Whole-disk backups: every partition, the partition tables and boot areas,
//! with the file-system partitions read from one VSS snapshot set.

use anyhow::{Result, bail};
use mrb_repo::snapshot::{DiskLayout, PartitionInfo};
use std::time::{Duration, Instant};

use super::disks::{self, Disk};
use super::{human, reader, volumes};

/// File systems VSS can snapshot.
const SNAPSHOT_FS: &[&str] = &["NTFS", "ReFS", "exFAT"];
/// Gaps between partitions up to this size are copied whole; larger ones
/// only at their start and end (where boot records and the backup GPT live).
const SMALL_GAP: u64 = 16 << 20;
const EDGE: u64 = 1 << 20;

pub fn device(number: u32) -> String {
    format!(r"\\.\PhysicalDrive{number}")
}

pub struct Part {
    pub info: PartitionInfo,
    /// Volume GUID path, for partitions read from a snapshot.
    pub volume: Option<String>,
}

pub struct Plan {
    pub disk: Disk,
    pub parts: Vec<Part>,
    pub raw_ranges: Vec<(u64, u64)>,
}

impl Plan {
    pub fn layout(&self) -> DiskLayout {
        DiskLayout {
            style: self.disk.style.into(),
            size: self.disk.size,
            sector_size: self.disk.sector_size,
            partitions: self.parts.iter().map(|p| p.info.clone()).collect(),
            raw_ranges: self.raw_ranges.clone(),
        }
    }

    pub fn print(&self) {
        println!(
            "Disk {}  {}  {}",
            self.disk.number,
            human(self.disk.size),
            self.disk.style
        );
        for p in &self.parts {
            print_part(&p.info);
        }
    }
}

pub fn print_part(i: &PartitionInfo) {
    let what = match i.method.as_str() {
        "snapshot" => "snapshot, free space skipped",
        "raw" => "every sector",
        _ => "LEFT OUT",
    };
    let mount = if i.mount.is_empty() {
        String::new()
    } else {
        format!(" {}", i.mount)
    };
    let fs = if i.file_system.is_empty() || i.file_system == "unknown" {
        String::new()
    } else {
        format!(" {}", i.file_system)
    };
    println!(
        "  #{:<2} {:>10}  {}{fs}{mount}  ({what})",
        i.number,
        human(i.length),
        i.kind
    );
}

/// Decides how each partition of disk `number` is read. Partitions in `skip`
/// (by number) and the one holding `repo_volume` are left out.
pub fn plan(number: u32, skip: &[u32], repo_volume: Option<&str>) -> Result<Plan> {
    let Some(disk) = disks::read_disk(number)? else {
        bail!("there is no disk {number}; run `mrbackup disks` to see them");
    };
    if disk.style == "RAW" {
        bail!("disk {number} has no partition table");
    }
    let vols = volumes::list()?;
    let mut parts = Vec::new();
    for p in disk
        .partitions
        .iter()
        .filter(|p| !p.kind.starts_with("Extended"))
    {
        let vol = vols.iter().find(|v| {
            v.extents
                .iter()
                .any(|e| e.disk == number && e.offset == p.offset)
        });
        if let Some(v) = vol
            && v.extents.len() > 1
        {
            bail!(
                "partition {} is part of a volume that spans several disks; dynamic and spanned volumes are not supported yet",
                p.number
            );
        }
        let mut info = PartitionInfo {
            number: p.number,
            offset: p.offset,
            length: p.length,
            kind: p.kind.clone(),
            name: p.name.clone(),
            file_system: vol.map(|v| v.file_system.clone()).unwrap_or_default(),
            label: vol.map(|v| v.label.clone()).unwrap_or_default(),
            mount: vol
                .and_then(|v| v.mount_points.first().cloned())
                .unwrap_or_default(),
            method: String::new(),
            used: 0,
        };
        let holds_repo =
            vol.is_some_and(|v| repo_volume.is_some_and(|r| r.eq_ignore_ascii_case(&v.guid_path)));
        let special = ["EFI System", "Microsoft Reserved", "Windows Recovery"]
            .iter()
            .any(|k| p.kind.starts_with(k));
        let mut volume = None;
        info.method = if holds_repo {
            eprintln!(
                "Partition {} ({}) holds the backup repository and is left out.",
                p.number, info.mount
            );
            "skipped".into()
        } else if skip.contains(&p.number) {
            "skipped".into()
        } else if let Some(v) = vol
            && !special
            && SNAPSHOT_FS
                .iter()
                .any(|f| v.file_system.eq_ignore_ascii_case(f))
        {
            volume = Some(v.guid_path.clone());
            "snapshot".into()
        } else {
            info.used = p.length;
            "raw".into()
        };
        parts.push(Part { info, volume });
    }
    parts.sort_by_key(|p| p.info.offset);

    // Areas outside partitions: partition tables, boot code, extended boot
    // records, the backup GPT.
    let mut raw_ranges = Vec::new();
    let mut at = 0u64;
    let ends = parts
        .iter()
        .map(|p| (p.info.offset, p.info.offset + p.info.length))
        .chain(std::iter::once((disk.size, disk.size)));
    for (start, end) in ends {
        if start > at {
            if start - at <= SMALL_GAP {
                raw_ranges.push((at, start));
            } else {
                raw_ranges.push((at, at + EDGE));
                raw_ranges.push((start - EDGE, start));
            }
        }
        at = at.max(end);
    }
    Ok(Plan {
        disk,
        parts,
        raw_ranges,
    })
}

#[derive(Default)]
pub struct Stats {
    pub read_bytes: u64,
    pub used_bytes: u64,
    pub excluded_bytes: u64,
    pub block_size: u64,
    pub elapsed: Duration,
}

/// Reads the disk as planned and hands each block to `sink` at its disk
/// offset. `shadow` maps each snapshot partition's volume to its shadow device.
pub fn scan(
    plan: &mut Plan,
    shadow: &dyn Fn(&str) -> Option<String>,
    base: &reader::Options,
    sink: &reader::Sink,
) -> Result<Stats> {
    let disk_dev = device(plan.disk.number);
    let mut st = Stats::default();
    let t = Instant::now();

    // Raw pieces: special partitions plus the areas between partitions, merged
    // where they touch, so the disk is read front to back.
    enum Item {
        Part(usize),
        Raw(u64, u64),
    }
    let mut items: Vec<(u64, Item)> = plan
        .raw_ranges
        .iter()
        .map(|&(a, b)| (a, Item::Raw(a, b)))
        .collect();
    for (i, p) in plan.parts.iter().enumerate() {
        match p.info.method.as_str() {
            "snapshot" => items.push((p.info.offset, Item::Part(i))),
            "raw" => items.push((
                p.info.offset,
                Item::Raw(p.info.offset, p.info.offset + p.info.length),
            )),
            _ => {}
        }
    }
    items.sort_by_key(|(o, _)| *o);
    let mut merged: Vec<Item> = Vec::new();
    for (_, it) in items {
        if let (Some(Item::Raw(_, e)), Item::Raw(a, b)) = (merged.last_mut(), &it)
            && *e == *a
        {
            *e = *b;
            continue;
        }
        merged.push(it);
    }

    for it in merged {
        let s = match it {
            Item::Raw(a, b) => {
                eprintln!("Disk area {}..{} ({}), every sector:", a, b, human(b - a));
                let opts = reader::Options {
                    use_bitmap: false,
                    exclude_system_files: false,
                    start: a,
                    end: Some(b),
                    sink_offset: 0,
                    limit: None,
                    ..*base
                };
                reader::scan(&disk_dev, &opts, sink)?
            }
            Item::Part(i) => {
                let p = &mut plan.parts[i];
                let vol = p.volume.as_deref().unwrap_or_default();
                let Some(dev) = shadow(vol) else {
                    bail!("no snapshot for partition {}", p.info.number);
                };
                eprintln!(
                    "Partition {} ({} {}):",
                    p.info.number,
                    if p.info.mount.is_empty() {
                        "no drive letter"
                    } else {
                        &p.info.mount
                    },
                    p.info.file_system
                );
                let opts = reader::Options {
                    sink_offset: p.info.offset,
                    start: 0,
                    end: Some(p.info.length),
                    limit: None,
                    ..*base
                };
                let s = reader::scan(&dev, &opts, sink)?;
                p.info.used = s.used_bytes;
                st.used_bytes += s.used_bytes;
                s
            }
        };
        st.read_bytes += s.read_bytes;
        st.excluded_bytes += s.excluded_bytes;
        st.block_size = st.block_size.max(s.block_size);
    }
    st.used_bytes += plan
        .parts
        .iter()
        .filter(|p| p.info.method == "raw")
        .map(|p| p.info.length)
        .sum::<u64>();
    st.elapsed = t.elapsed();
    Ok(st)
}
