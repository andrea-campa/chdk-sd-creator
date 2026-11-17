//! Making a FAT volume bootable for CHDK.
//!
//! Canon PowerShot firmware loads DISKBOOT.BIN at power-on when the card is
//! write-protected and the volume boot sector carries the "BOOTDISK"
//! signature: offset 0x40 on FAT12/16, offset 0x1E0 on FAT32.

use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};

pub const SIGNATURE: &[u8; 8] = b"BOOTDISK";
const SECTOR: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum FatKind {
    Fat16,
    Fat32,
}

impl FatKind {
    pub fn signature_offset(self) -> usize {
        match self {
            FatKind::Fat16 => 0x40,
            FatKind::Fat32 => 0x1E0,
        }
    }
}

/// Identify the FAT flavour from a volume boot sector.
pub fn detect(sector: &[u8]) -> Result<FatKind> {
    if sector.len() < SECTOR || sector[510] != 0x55 || sector[511] != 0xAA {
        bail!("not a FAT boot sector (missing 55 AA signature)");
    }
    if &sector[0x52..0x5A] == b"FAT32   " {
        return Ok(FatKind::Fat32);
    }
    // FAT12 boots like FAT16: same extended BPB layout.
    if &sector[0x36..0x3A] == b"FAT1" {
        return Ok(FatKind::Fat16);
    }
    bail!("unrecognised filesystem (only FAT12/16/32 can be made bootable)");
}

pub fn is_bootable(sector: &[u8]) -> Result<bool> {
    let off = detect(sector)?.signature_offset();
    Ok(&sector[off..off + 8] == SIGNATURE)
}

/// Write the signature into an in-memory boot sector.
pub fn patch(sector: &mut [u8]) -> Result<FatKind> {
    let kind = detect(sector)?;
    let off = kind.signature_offset();
    sector[off..off + 8].copy_from_slice(SIGNATURE);
    Ok(kind)
}

/// FAT partition types in an MBR entry.
const FAT_TYPES: [u8; 5] = [0x04, 0x06, 0x0B, 0x0C, 0x0E];

/// Check the partition table in front of a volume boot sector, which is what
/// the camera's firmware reads when it decides where to look for DISKBOOT.BIN.
///
/// `mbr` is the disk's first 512 bytes (or the volume's own boot sector when
/// the card has no partition table at all, i.e. a "superfloppy").
///
/// - FAT16: the first FAT partition must be the first entry and active.
/// - FAT32: some FAT partition must be active.
pub fn layout_ok(mbr: &[u8], kind: FatKind) -> Result<()> {
    if mbr.len() < SECTOR || mbr[510] != 0x55 || mbr[511] != 0xAA {
        return Ok(()); // no partition table to judge
    }
    let entries: Vec<&[u8]> = (0..4)
        .map(|i| &mbr[446 + 16 * i..446 + 16 * (i + 1)])
        .filter(|e| FAT_TYPES.contains(&e[4]))
        .collect();
    if entries.is_empty() {
        return Ok(()); // superfloppy: the volume boot sector's own bytes
    }
    let active = |e: &[u8]| e[0] == 0x80;
    match kind {
        FatKind::Fat16 => {
            if entries[0][4] != 0x06 && entries[0][4] != 0x0E && entries[0][4] != 0x04 {
                bail!(
                    "this card's FAT16 partition is not the first partition, so the camera \
                     won't find CHDK on it. Format the card with this app (Autoboot method) \
                     to fix it."
                );
            }
            if !active(entries[0]) {
                bail!(
                    "the card's FAT16 partition is not marked active, so the camera won't \
                     boot from it. Format the card with this app (Autoboot method) to fix it."
                );
            }
        }
        FatKind::Fat32 => {
            if !entries.iter().any(|e| active(e)) {
                bail!(
                    "no partition on this card is marked active, so the camera won't boot \
                     from it. Format the card with this app (Autoboot method) to fix it."
                );
            }
        }
    }
    Ok(())
}

/// Read a physical block device's first sector, read-only.
fn read_sector(path: &str) -> Result<[u8; SECTOR]> {
    let mut f = File::open(path).with_context(|| format!("opening {path}"))?;
    let mut sector = [0u8; SECTOR];
    f.read_exact(&mut sector)
        .with_context(|| format!("reading {path}"))?;
    Ok(sector)
}

/// The FAT flavour of the volume at `path`, without writing anything.
pub fn read_kind(path: &str) -> Result<FatKind> {
    detect(&read_sector(path)?)
}

/// Check the partition table of the whole disk that holds the volume at `path`.
pub fn check_layout(path: &str, kind: FatKind) -> Result<()> {
    layout_ok(&read_sector(path)?, kind)
}

/// The elevated helper re-runs as root, so only accept the devices the app
/// itself would patch: a whole card (`/dev/rdisk4`) or its first partition.
pub fn is_safe_patch_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/dev/rdisk") else {
        return false;
    };
    let (disk, part) = match rest.split_once('s') {
        Some((disk, part)) => (disk, Some(part)),
        None => (rest, None),
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    digits(disk) && part.map_or(true, |p| p == "1")
}

/// Patch the boot sector of a block device (or image file) in place.
/// Raw devices need whole-sector I/O, so read, patch and write 512 bytes.
pub fn patch_device(path: &str) -> Result<FatKind> {
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("opening {path}"))?;
    let mut sector = [0u8; SECTOR];
    f.read_exact(&mut sector).context("reading boot sector")?;
    let kind = patch(&mut sector)?;
    f.seek(SeekFrom::Start(0))?;
    f.write_all(&sector).context("writing boot sector")?;
    // Raw (character) devices are unbuffered and reject the F_FULLFSYNC
    // ioctl behind sync_all ("Inappropriate ioctl for device").
    #[cfg(unix)]
    let is_char_device = {
        use std::os::unix::fs::FileTypeExt;
        f.metadata()?.file_type().is_char_device()
    };
    #[cfg(not(unix))]
    let is_char_device = false;
    if !is_char_device {
        f.sync_all()?;
    }

    // Read it back to be sure the signature landed.
    let mut check = [0u8; SECTOR];
    f.seek(SeekFrom::Start(0))?;
    f.read_exact(&mut check).context("re-reading boot sector")?;
    if !is_bootable(&check)? {
        bail!("wrote the boot sector but the BOOTDISK signature is not there");
    }
    Ok(kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blank(kind: FatKind) -> Vec<u8> {
        let mut s = vec![0u8; SECTOR];
        s[510] = 0x55;
        s[511] = 0xAA;
        match kind {
            FatKind::Fat16 => s[0x36..0x3E].copy_from_slice(b"FAT16   "),
            FatKind::Fat32 => s[0x52..0x5A].copy_from_slice(b"FAT32   "),
        }
        s
    }

    #[test]
    fn patches_fat16_at_0x40() {
        let mut s = blank(FatKind::Fat16);
        assert!(!is_bootable(&s).unwrap());
        assert_eq!(patch(&mut s).unwrap(), FatKind::Fat16);
        assert_eq!(&s[0x40..0x48], SIGNATURE);
        assert!(is_bootable(&s).unwrap());
    }

    #[test]
    fn patches_fat32_at_0x1e0() {
        let mut s = blank(FatKind::Fat32);
        assert_eq!(patch(&mut s).unwrap(), FatKind::Fat32);
        assert_eq!(&s[0x1E0..0x1E8], SIGNATURE);
        assert_eq!(&s[0x40..0x48], &[0u8; 8]);
    }

    #[test]
    fn rejects_non_fat() {
        let mut s = vec![0u8; SECTOR];
        assert!(patch(&mut s).is_err());
        s[510] = 0x55;
        s[511] = 0xAA;
        assert!(patch(&mut s).is_err());
    }

    /// One 16-byte MBR partition entry: `(status, type, start_lba)`.
    fn part(status: u8, ty: u8, start_lba: u32) -> [u8; 16] {
        let mut e = [0u8; 16];
        e[0] = status;
        e[4] = ty;
        e[8..12].copy_from_slice(&start_lba.to_le_bytes());
        e
    }

    fn mbr(entries: &[[u8; 16]]) -> Vec<u8> {
        let mut b = vec![0u8; SECTOR];
        for (i, e) in entries.iter().enumerate() {
            b[446 + 16 * i..446 + 16 * (i + 1)].copy_from_slice(e);
        }
        b[510] = 0x55;
        b[511] = 0xAA;
        b
    }

    #[test]
    fn accepts_fat16_first_and_active() {
        assert!(layout_ok(&mbr(&[part(0x80, 0x06, 63)]), FatKind::Fat16).is_ok());
    }

    #[test]
    fn rejects_fat16_not_first() {
        let err = layout_ok(
            &mbr(&[part(0x80, 0x0C, 63), part(0x00, 0x06, 2048)]),
            FatKind::Fat16,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("first"), "{err}");
    }

    #[test]
    fn rejects_inactive_boot_partition() {
        assert!(layout_ok(&mbr(&[part(0x00, 0x06, 63)]), FatKind::Fat16).is_err());
    }

    #[test]
    fn fat32_cards_only_need_an_active_partition() {
        // On FAT32-autoboot cameras the boot volume may sit anywhere.
        let anywhere = mbr(&[part(0x80, 0x0C, 63), part(0x00, 0x06, 0)]);
        assert!(layout_ok(&anywhere, FatKind::Fat32).is_ok());
        assert!(layout_ok(&mbr(&[part(0x00, 0x0C, 63)]), FatKind::Fat32).is_err());
    }

    #[test]
    fn no_partition_table_is_fine() {
        // A "superfloppy" card has no MBR: its first 512 bytes are the boot
        // sector itself, which only carries 55 AA at the end.
        let mut s = vec![0u8; SECTOR];
        s[510] = 0x55;
        s[511] = 0xAA;
        assert!(layout_ok(&s, FatKind::Fat16).is_ok());
    }

    #[test]
    fn unsafe_patch_paths_are_refused() {
        assert!(is_safe_patch_path("/dev/rdisk4"));
        assert!(is_safe_patch_path("/dev/rdisk4s1"));
        assert!(!is_safe_patch_path("/dev/rdisk4s2"));
        assert!(!is_safe_patch_path("/dev/disk4s1"));
        assert!(!is_safe_patch_path("/Users/me/file.img"));
        assert!(!is_safe_patch_path("/dev/rdisk4; rm -rf /"));
    }
}
