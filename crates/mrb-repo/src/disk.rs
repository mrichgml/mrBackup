//! Whole-disk helpers that need no Windows APIs: fixing up GPT and MBR
//! partition tables for a restore target, and the footer of a fixed VHD.

use anyhow::{Result, bail};

use crate::crypto;

/// CRC-32 (IEEE 802.3), as GPT uses for its header and partition array.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn le64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}
fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// A random version-4 GUID in the mixed-endian layout GPT stores.
fn new_guid() -> Result<[u8; 16]> {
    let mut g = crypto::random::<16>()?;
    g[7] = (g[7] & 0x0f) | 0x40;
    g[8] = (g[8] & 0x3f) | 0x80;
    Ok(g)
}

/// How many bytes from the start of the disk [`fixups`] needs to see: the
/// protective MBR, the primary GPT header and the whole partition array.
pub fn head_len(sector: u64) -> u64 {
    // 34 sectors hold a standard GPT (MBR, header, 128 x 128-byte entries) at
    // 512-byte sectors; 6 at 4 KiB. Read a generous 1 MiB either way.
    (1 << 20).max(sector * 34)
}

/// Writes that turn the partition tables copied from the source into correct
/// ones for a target of `target_size` bytes. `head` holds the first
/// [`head_len`] bytes of the restored disk.
///
/// GPT: the backup header and partition array move to the end of the target,
/// the last usable sector grows with the disk, and the protective MBR covers
/// the new size. With `new_ids`, the disk and every partition get new GUIDs
/// (MBR: a new disk signature), so the copy can be attached next to the
/// original without Windows taking one of them offline.
pub fn fixups(
    style: &str,
    head: &[u8],
    sector: u64,
    target_size: u64,
    new_ids: bool,
) -> Result<Vec<(u64, Vec<u8>)>> {
    let s = sector as usize;
    if head.len() < 2 * s {
        bail!("partition table area is too short");
    }
    let mut mbr = head[..s].to_vec();
    match style {
        "MBR" => {
            if new_ids {
                let mut sig = [0u8; 4];
                while sig == [0; 4] {
                    sig = crypto::random::<4>()?;
                }
                mbr[440..444].copy_from_slice(&sig);
                return Ok(vec![(0, mbr)]);
            }
            Ok(Vec::new())
        }
        "GPT" => {
            let mut hdr = head[s..2 * s].to_vec();
            if &hdr[..8] != b"EFI PART" {
                bail!("the backup has no GPT header where its layout says there is one");
            }
            let hsize = le32(&hdr, 12) as usize;
            if !(92..=s).contains(&hsize) {
                bail!("GPT header size {hsize} is invalid");
            }
            let entries_lba = le64(&hdr, 72);
            let count = le32(&hdr, 80) as usize;
            let esize = le32(&hdr, 84) as usize;
            let alen = count * esize;
            let astart = entries_lba as usize * s;
            if esize < 128 || alen == 0 || astart + alen > head.len() {
                bail!("GPT partition array is outside the expected area");
            }
            let mut entries = head[astart..astart + alen].to_vec();
            if crc32(&entries) != le32(&hdr, 88) {
                bail!("GPT partition array checksum does not match; the backup's table is damaged");
            }

            let total = target_size / sector;
            let last = total - 1;
            let array_sectors = alen.div_ceil(s) as u64;
            let backup_array = last - array_sectors;
            let last_usable = backup_array - 1;
            let max_used = entries
                .chunks(esize)
                .filter(|e| e[..16] != [0; 16])
                .map(|e| le64(e, 40))
                .max()
                .unwrap_or(0);
            if max_used > last_usable {
                bail!("the target disk is too small for the partitions in this backup");
            }

            if new_ids {
                hdr[56..72].copy_from_slice(&new_guid()?);
                for e in entries.chunks_mut(esize) {
                    if e[..16] != [0; 16] {
                        e[16..32].copy_from_slice(&new_guid()?);
                    }
                }
            }
            put32(&mut hdr, 88, crc32(&entries));
            put64(&mut hdr, 32, last);
            put64(&mut hdr, 48, last_usable);
            let seal = |h: &mut Vec<u8>| {
                put32(h, 16, 0);
                let c = crc32(&h[..hsize]);
                put32(h, 16, c);
            };
            let mut backup = hdr.clone();
            seal(&mut hdr);
            put64(&mut backup, 24, last);
            put64(&mut backup, 32, 1);
            put64(&mut backup, 72, backup_array);
            seal(&mut backup);

            // Protective MBR: one 0xEE entry covering the disk (capped at 2 TiB of sectors).
            if mbr[450] == 0xEE {
                put32(&mut mbr, 458, last.min(u32::MAX as u64) as u32);
            }
            let mut padded = entries.clone();
            padded.resize(array_sectors as usize * s, 0);
            Ok(vec![
                (0, mbr),
                (sector, hdr),
                (entries_lba * sector, entries),
                (backup_array * sector, padded),
                (last * sector, backup),
            ])
        }
        other => bail!("cannot restore a disk with a {other} partition table"),
    }
}

/// Largest disk a fixed VHD can describe.
pub const VHD_MAX: u64 = 2040 << 30;

/// The 512-byte footer that turns a raw disk image of `size` bytes into a
/// fixed VHD, which Windows can attach in Disk Management.
pub fn vhd_footer(size: u64, unix_time: u64) -> Result<[u8; 512]> {
    if size > VHD_MAX {
        bail!("a VHD file can hold at most 2040 GiB");
    }
    let mut f = [0u8; 512];
    f[0..8].copy_from_slice(b"conectix");
    f[8..12].copy_from_slice(&2u32.to_be_bytes());
    f[12..16].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    f[16..24].copy_from_slice(&u64::MAX.to_be_bytes());
    let since_2000 = unix_time.saturating_sub(946_684_800) as u32;
    f[24..28].copy_from_slice(&since_2000.to_be_bytes());
    f[28..32].copy_from_slice(b"mrb ");
    f[32..36].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    f[36..40].copy_from_slice(b"Wi2k");
    f[40..48].copy_from_slice(&size.to_be_bytes());
    f[48..56].copy_from_slice(&size.to_be_bytes());
    let (c, h, s) = chs(size / 512);
    f[56..58].copy_from_slice(&c.to_be_bytes());
    f[58] = h;
    f[59] = s;
    f[60..64].copy_from_slice(&2u32.to_be_bytes()); // fixed disk
    f[68..84].copy_from_slice(&new_guid()?);
    let sum: u32 = f.iter().map(|&b| b as u32).sum();
    f[64..68].copy_from_slice(&(!sum).to_be_bytes());
    Ok(f)
}

/// Cylinder/head/sector geometry, as the VHD specification computes it.
fn chs(sectors: u64) -> (u16, u8, u8) {
    let ts = sectors.min(65535 * 16 * 255);
    let (spt, heads, cth);
    if ts >= 65535 * 16 * 63 {
        spt = 255;
        heads = 16;
        cth = ts / spt;
    } else {
        let mut s = 17;
        let mut c = ts / s;
        let mut h = c.div_ceil(1024).max(4);
        if c >= h * 1024 || h > 16 {
            s = 31;
            h = 16;
            c = ts / s;
        }
        if c >= h * 1024 {
            s = 63;
            h = 16;
            c = ts / s;
        }
        spt = s;
        heads = h;
        cth = c;
    }
    ((cth / heads) as u16, heads as u8, spt as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_known_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    /// A minimal GPT disk of `size` bytes with one partition, as raw bytes.
    fn gpt_disk(size: u64) -> Vec<u8> {
        let s = 512usize;
        let mut d = vec![0u8; size as usize];
        d[450] = 0xEE;
        d[510] = 0x55;
        d[511] = 0xAA;
        let last = size / 512 - 1;
        let mut e = vec![0u8; 128 * 128];
        e[0] = 0xA2; // some type
        e[16] = 0x11;
        put64(&mut e, 32, 2048);
        put64(&mut e, 40, 4095);
        let mut h = vec![0u8; s];
        h[..8].copy_from_slice(b"EFI PART");
        put32(&mut h, 8, 0x0001_0000);
        put32(&mut h, 12, 92);
        put64(&mut h, 24, 1);
        put64(&mut h, 32, last);
        put64(&mut h, 40, 34);
        put64(&mut h, 48, last - 33);
        put64(&mut h, 72, 2);
        put32(&mut h, 80, 128);
        put32(&mut h, 84, 128);
        put32(&mut h, 88, crc32(&e));
        let c = crc32(&h[..92]);
        put32(&mut h, 16, c);
        d[s..2 * s].copy_from_slice(&h);
        d[2 * s..2 * s + e.len()].copy_from_slice(&e);
        d
    }

    #[test]
    fn gpt_grows_to_a_larger_disk() {
        let src = gpt_disk(4 << 20);
        let target = 8u64 << 20;
        let w = fixups("GPT", &src, 512, target, true).unwrap();
        let mut d = src.clone();
        d.resize(target as usize, 0);
        for (off, data) in &w {
            d[*off as usize..*off as usize + data.len()].copy_from_slice(data);
        }
        let last = target / 512 - 1;
        let check = |hoff: usize, my: u64, other: u64| {
            let h = &d[hoff..hoff + 512];
            assert_eq!(&h[..8], b"EFI PART");
            assert_eq!(le64(h, 24), my);
            assert_eq!(le64(h, 32), other);
            assert_eq!(le64(h, 48), last - 33);
            let mut hh = h[..92].to_vec();
            put32(&mut hh, 16, 0);
            assert_eq!(crc32(&hh), le32(h, 16));
            let a = le64(h, 72) as usize * 512;
            assert_eq!(crc32(&d[a..a + 128 * 128]), le32(h, 88));
        };
        check(512, 1, last);
        check(last as usize * 512, last, 1);
        // New partition GUID, same type and position.
        assert_ne!(d[1024 + 16], 0x11);
        assert_eq!(d[1024], 0xA2);
        assert_eq!(le32(&d, 458) as u64, last);
    }

    #[test]
    fn gpt_refuses_a_smaller_disk() {
        let src = gpt_disk(4 << 20);
        assert!(fixups("GPT", &src, 512, 1 << 20, false).is_err());
    }

    #[test]
    fn vhd_footer_checksum() {
        let f = vhd_footer(8 << 30, 1_700_000_000).unwrap();
        assert_eq!(&f[..8], b"conectix");
        let stored = u32::from_be_bytes(f[64..68].try_into().unwrap());
        let mut g = f;
        g[64..68].fill(0);
        let sum: u32 = g.iter().map(|&b| b as u32).sum();
        assert_eq!(stored, !sum);
    }
}
