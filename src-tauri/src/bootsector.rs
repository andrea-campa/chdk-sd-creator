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

/// FAT partition types: hidden FAT12 (0x01), FAT16 (0x04/0x06/0x0E) and FAT32
/// (0x0B/0x0C).
const FAT_TYPES: [u8; 6] = [0x01, 0x04, 0x06, 0x0B, 0x0C, 0x0E];

/// Check the partition table in front of a volume boot sector, which is what
/// the camera's firmware reads when it decides where to look for DISKBOOT.BIN.
///
/// `mbr` is the disk's first 512 bytes (or the volume's own boot sector when
/// the card has no partition table at all, i.e. a "superfloppy").
///
/// - FAT16: the first partition slot must be the FAT16 volume (and must not be
///   hidden with type 0x00), because older firmware only looks there.
/// - FAT32: the volume must be an ordinary (unhidden) FAT partition somewhere.
///
/// The active (0x80) flag is deliberately not required: `diskutil`, which
/// formats every card for this app, never sets it, and the cameras that
/// autoboot from FAT16 boot from the first slot whether it is flagged or not.
pub fn layout_ok(mbr: &[u8], kind: FatKind) -> Result<()> {
    if mbr.len() < SECTOR || mbr[510] != 0x55 || mbr[511] != 0xAA {
        return Ok(()); // no partition table to judge
    }
    let slot = |i: usize| &mbr[446 + 16 * i..446 + 16 * (i + 1)];
    // Used means the slot is not empty: a hidden (type 0x00) partition keeps
    // its boot indicator, CHS start and start LBA in a real table.
    let present = |e: &[u8]| e.iter().any(|&b| b != 0);
    let fat = |e: &[u8]| FAT_TYPES.contains(&e[4]);
    let fat16 = |e: &[u8]| matches!(e[4], 0x04 | 0x06 | 0x0E);
    if (0..4).all(|i| !present(slot(i))) {
        return Ok(()); // superfloppy: the volume boot sector's own bytes
    }
    match kind {
        FatKind::Fat16 => {
            if !fat16(slot(0)) {
                bail!(
                    "the FAT16 partition on this card is not the first partition, so the \
                     camera won't find CHDK on it. Format the card with this app (Autoboot \
                     method), or use the Firmware Update method, which doesn't need it."
                );
            }
        }
        FatKind::Fat32 => {
            if !(0..4).any(|i| fat(slot(i))) {
                bail!(
                    "no FAT32 partition on this card is visible to the camera, so it won't \
                     boot from it. Format the card with this app (Autoboot method)."
                );
            }
        }
    }
    Ok(())
}

/// Read a physical block device's first sector, read-only.
pub fn read_sector(path: &str) -> Result<[u8; SECTOR]> {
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

/// Set the active flag on partition `slot` of a whole disk, in place.
/// Used by the administrator re-run when macOS refuses the direct write.
pub fn set_active_device(path: &str, slot: usize) -> Result<()> {
    if slot > 3 {
        bail!("partition slot {slot} does not exist");
    }
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("opening {path}"))?;
    let mut sector = [0u8; SECTOR];
    f.read_exact(&mut sector)
        .context("reading the partition table")?;
    sector[446 + 16 * slot] = 0x80;
    f.seek(SeekFrom::Start(0))?;
    f.write_all(&sector)
        .context("writing the partition table")?;
    // Raw devices reject the F_FULLFSYNC ioctl behind sync_all; a returned
    // write is as durable as the kernel lets them be.
    let _ = f.sync_all();
    Ok(())
}

/// Patch a volume's boot sector, first checking the partition table of
/// `whole` (the disk that holds it) when one is given. The camera only boots
/// from a layout it can find, so refusing beats writing a signature that
/// never gets used.
pub fn patch_checked(volume: &str, whole: Option<&str>) -> Result<FatKind> {
    let kind = read_kind(volume)?;
    if let Some(whole) = whole {
        check_layout(whole, kind)?;
    }
    patch_device(volume)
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
        e[1..4].copy_from_slice(&[0x01, 0x01, 0x00]); // CHS start, non-zero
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
    fn accepts_the_layout_diskutil_writes() {
        // `diskutil partitionDisk … MBR` writes no 0x80 status byte (checked on
        // macOS 27.0.1). The app's own cards must pass its own check, or every
        // autoboot install asks the user to reformat a card that is already fine.
        let two_part = mbr(&[part(0x00, 0x06, 63), part(0x00, 0x0B, 131_103)]);
        assert!(layout_ok(&two_part, FatKind::Fat16).is_ok());
        let one_fat16 = mbr(&[part(0x00, 0x06, 63)]);
        assert!(layout_ok(&one_fat16, FatKind::Fat16).is_ok());
        let one_fat32 = mbr(&[part(0x00, 0x0B, 63)]);
        assert!(layout_ok(&one_fat32, FatKind::Fat32).is_ok());
    }

    #[test]
    fn accepts_fat32_hidden_behind_another_type() {
        // `diskutil` marks the type as FAT32_LBA (0x0C); 0x0B and 0x0C both count.
        let m = mbr(&[part(0x00, 0x0C, 63)]);
        assert!(layout_ok(&m, FatKind::Fat32).is_ok());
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
    fn rejects_hidden_boot_partition() {
        // Type 0x00: the entry is hidden from the OS, so the camera can't see it.
        assert!(layout_ok(&mbr(&[part(0x00, 0x00, 63)]), FatKind::Fat16).is_err());
    }

    #[test]
    fn fat32_cards_only_need_a_visible_fat_partition() {
        // On FAT32-autoboot cameras the boot volume may sit anywhere.
        let anywhere = mbr(&[part(0x00, 0x83, 63), part(0x80, 0x0C, 0)]);
        assert!(layout_ok(&anywhere, FatKind::Fat32).is_ok());
        assert!(layout_ok(&mbr(&[part(0x00, 0x00, 63)]), FatKind::Fat32).is_err());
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

    #[test]
    fn root_helper_only_patches_card_devices() {
        // The admin re-run accepts any argv[2]; nothing but these two calls
        // stops it writing to another disk as root, and keeps it root.
        let source = include_str!("main.rs");
        assert!(
            source.contains("!chdk_sd_creator_lib::bootsector::is_safe_patch_path(path)"),
            "main.rs no longer calls is_safe_patch_path"
        );
        assert!(
            source.contains("leave_admin_session()"),
            "the root re-run must drop its admin session before patching"
        );
    }
}
