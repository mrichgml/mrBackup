//! Physical disks and their partition tables.

use anyhow::Result;
use std::mem::{offset_of, size_of};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};
use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
use windows::Win32::System::Ioctl::{
    DISK_GEOMETRY_EX, DRIVE_LAYOUT_INFORMATION_EX, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
    IOCTL_DISK_GET_DRIVE_LAYOUT_EX, PARTITION_INFORMATION_EX, PARTITION_STYLE_GPT,
    PARTITION_STYLE_MBR,
};
use windows::core::GUID;

use super::{from_wide, human, ioctl_grow, open_device, read_struct};

#[derive(Debug, Clone)]
pub struct Partition {
    pub number: u32,
    pub offset: u64,
    pub length: u64,
    pub kind: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct Disk {
    pub number: u32,
    pub size: u64,
    pub sector_size: u32,
    pub style: &'static str,
    pub partitions: Vec<Partition>,
}

const GPT_KINDS: &[(u128, &str)] = &[
    (0xc12a7328_f81f_11d2_ba4b_00a0c93ec93b, "EFI System"),
    (0xe3c9e316_0b5c_4db8_817d_f92df00215ae, "Microsoft Reserved"),
    (0xebd0a0a2_b9e5_4433_87c0_68b6b72699c7, "Basic data"),
    (0xde94bba4_06d1_4d40_a16a_bfd50179d6ac, "Windows Recovery"),
    (0x5808c8aa_7e8f_42e0_85d2_e1e90434cfb3, "LDM metadata"),
    (0xaf9b60a0_1431_4f62_bc68_3311714a69ad, "LDM data"),
    (0xe75caf8f_f680_4cee_afa3_b001e56efc2d, "Storage Spaces"),
    (0x0fc63daf_8483_4772_8e79_3d69d8477de4, "Linux filesystem"),
];

fn gpt_kind(g: GUID) -> String {
    let v = g.to_u128();
    GPT_KINDS
        .iter()
        .find(|(k, _)| *k == v)
        .map(|(_, n)| (*n).to_string())
        .unwrap_or_else(|| format!("{g:?}"))
}

fn mbr_kind(t: u8) -> String {
    match t {
        0x07 => "NTFS/exFAT".into(),
        0x0b | 0x0c => "FAT32".into(),
        0x27 => "Windows Recovery".into(),
        0xee => "GPT protective".into(),
        0x83 => "Linux".into(),
        0x05 | 0x0f => "Extended".into(),
        t => format!("type 0x{t:02x}"),
    }
}

pub fn read_disk(number: u32) -> Result<Option<Disk>> {
    let path = format!(r"\\.\PhysicalDrive{number}");
    let h = match open_device(&path, FILE_FLAGS_AND_ATTRIBUTES(0)) {
        Ok(h) => h,
        Err(e) => {
            let missing = e.chain().any(|c| {
                c.downcast_ref::<windows::core::Error>().is_some_and(|w| {
                    w.code() == super::hr_win32(ERROR_FILE_NOT_FOUND.0)
                        || w.code() == super::hr_win32(ERROR_PATH_NOT_FOUND.0)
                })
            });
            return if missing { Ok(None) } else { Err(e) };
        }
    };

    let geo = ioctl_grow(&h, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, 256)?;
    let geo: DISK_GEOMETRY_EX = unsafe { read_struct(&geo, 0) };

    let layout = ioctl_grow(&h, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, 4096)?;
    let head: DRIVE_LAYOUT_INFORMATION_EX = unsafe { read_struct(&layout, 0) };
    let style = match head.PartitionStyle {
        s if s == PARTITION_STYLE_GPT.0 as u32 => "GPT",
        s if s == PARTITION_STYLE_MBR.0 as u32 => "MBR",
        _ => "RAW",
    };

    let base = offset_of!(DRIVE_LAYOUT_INFORMATION_EX, PartitionEntry);
    let mut partitions = Vec::new();
    for i in 0..head.PartitionCount as usize {
        let off = base + i * size_of::<PARTITION_INFORMATION_EX>();
        if off + size_of::<PARTITION_INFORMATION_EX>() > layout.len() {
            break;
        }
        let p: PARTITION_INFORMATION_EX = unsafe { read_struct(&layout, off) };
        if p.PartitionLength == 0 {
            continue;
        }
        let (kind, name) = if p.PartitionStyle == PARTITION_STYLE_GPT {
            let g = unsafe { p.Anonymous.Gpt };
            (gpt_kind(g.PartitionType), from_wide(&g.Name))
        } else {
            let m = unsafe { p.Anonymous.Mbr };
            if m.PartitionType == 0 {
                continue;
            }
            let boot = if m.BootIndicator != 0 {
                " (active)"
            } else {
                ""
            };
            (
                format!("{}{boot}", mbr_kind(m.PartitionType)),
                String::new(),
            )
        };
        partitions.push(Partition {
            number: p.PartitionNumber,
            offset: p.StartingOffset as u64,
            length: p.PartitionLength as u64,
            kind,
            name,
        });
    }

    Ok(Some(Disk {
        number,
        size: geo.DiskSize as u64,
        sector_size: geo.Geometry.BytesPerSector,
        style,
        partitions,
    }))
}

pub fn list() -> Result<Vec<Disk>> {
    let mut out = Vec::new();
    let mut misses = 0;
    for n in 0..64 {
        match read_disk(n)? {
            Some(d) => {
                out.push(d);
                misses = 0;
            }
            // Disk numbers can have gaps (removed USB drives); stop after a long run of misses.
            None => {
                misses += 1;
                if misses >= 8 {
                    break;
                }
            }
        }
    }
    Ok(out)
}

pub fn print(disks: &[Disk]) {
    for d in disks {
        println!(
            "Disk {}  {}  {}  {}-byte sectors",
            d.number,
            human(d.size),
            d.style,
            d.sector_size
        );
        for p in &d.partitions {
            let name = if p.name.is_empty() {
                String::new()
            } else {
                format!("  \"{}\"", p.name)
            };
            println!(
                "  #{:<2} offset {:>14}  size {:>10}  {}{}",
                p.number,
                p.offset,
                human(p.length),
                p.kind,
                name
            );
        }
    }
}
