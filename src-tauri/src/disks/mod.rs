//! Finding SD cards and doing the raw-disk work (unmount, boot sector, format).
//! Only FAT volumes on removable or external media are ever offered.

use crate::bootsector::FatKind;
use serde::{Deserialize, Serialize};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(not(target_os = "macos"))]
mod unsupported;
#[cfg(not(target_os = "macos"))]
pub use unsupported::*;

#[derive(Debug, Clone, Serialize)]
pub struct Card {
    /// Partition device, e.g. "disk4s1".
    pub device: String,
    /// Whole disk, e.g. "disk4".
    pub whole_disk: String,
    pub mount_point: String,
    pub name: String,
    /// "FAT12", "FAT16" or "FAT32".
    pub fat: String,
    pub size: u64,
    pub free: u64,
    pub disk_size: u64,
    /// e.g. "Secure Digital", "USB", "Disk Image".
    pub protocol: String,
    pub has_chdk: bool,
    /// Read-only: the card's lock switch is on (or the media is write-protected).
    pub locked: bool,
    /// Every partition on the disk is FAT, so formatting it cannot hit other data.
    pub formattable: bool,
    /// The card's other mounted FAT partitions, in partition order.
    pub other_partitions: Vec<Partition>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Partition {
    pub device: String,
    pub name: String,
    pub mount_point: String,
    pub fat: String,
    pub free: u64,
}

impl Card {
    /// Where a multi-partition camera keeps CHDK and photos after booting:
    /// the first FAT32 partition, if it isn't the boot partition itself.
    pub fn data_partition(&self) -> Option<&Partition> {
        if self.fat == "FAT32" {
            return None;
        }
        self.other_partitions.iter().find(|p| p.fat == "FAT32")
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum FormatLayout {
    /// One FAT32 partition over the whole card (Firmware Update method).
    Fat32,
    /// A FAT16 partition the camera can autoboot from: the whole card when
    /// it is up to ~2 GB, otherwise a small boot partition plus FAT32.
    Fat16,
}

/// Largest card that gets a single FAT16 partition with standard 32 KB clusters.
pub const FAT16_MAX: u64 = 2 * 1024 * 1024 * 1024;

/// Size of the FAT16 partition a big card boots from. CHDK's own files need a
/// few MB; 64 MB leaves room for the full package, settings and scripts.
pub const BOOT_PART_MB: u64 = 64;

/// Placeholder in a `diskutil` argument template; `with_disk` swaps it out.
const DISK_PLACEHOLDER: &str = "/dev/diskX";

/// How a card is laid out for a given format request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartitionLayout {
    /// One partition over the whole card.
    Single { kind: FatKind },
    /// A small FAT16 partition first (which older cameras boot from), the
    /// rest of the card as FAT32 where CHDK and photos live.
    TwoPart { boot_mb: u64 },
}

/// Choose the layout without looking at any disk, so it can be tested.
///
/// Cards up to (roughly) 2 GB stay one FAT16 partition. Bigger cards get a
/// small boot partition instead of the old fixed 2 GB one, which used to
/// swallow most of an SDHC card.
pub fn plan(layout: FormatLayout, disk_size: u64) -> PartitionLayout {
    match layout {
        FormatLayout::Fat32 => PartitionLayout::Single {
            kind: FatKind::Fat32,
        },
        FormatLayout::Fat16 if disk_size <= FAT16_MAX + FAT16_MAX / 20 => PartitionLayout::Single {
            kind: FatKind::Fat16,
        },
        FormatLayout::Fat16 => PartitionLayout::TwoPart {
            boot_mb: BOOT_PART_MB,
        },
    }
}

/// A `diskutil` call ready to run, except for the device name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskutilImage {
    /// Size of the FAT16 boot partition, when the layout has one.
    pub boot_mb: Option<u64>,
    template: Vec<String>,
}

impl PartitionLayout {
    /// Build the `diskutil` arguments (without `diskutil` itself).
    pub fn diskutil(self, volname: &str) -> DiskutilImage {
        let (boot_mb, template) = match self {
            PartitionLayout::Single { kind } => {
                let fs = match kind {
                    FatKind::Fat16 => "MS-DOS FAT16",
                    FatKind::Fat32 => "FAT32",
                };
                (
                    None,
                    vec![
                        "eraseDisk".to_string(),
                        fs.to_string(),
                        volname.to_string(),
                        "MBRFormat".to_string(),
                        DISK_PLACEHOLDER.to_string(),
                    ],
                )
            }
            PartitionLayout::TwoPart { boot_mb } => {
                let boot = format!("{boot_mb}M");
                (
                    Some(boot_mb),
                    vec![
                        "partitionDisk".to_string(),
                        DISK_PLACEHOLDER.to_string(),
                        "2".to_string(),
                        "MBR".to_string(),
                        "MS-DOS FAT16".to_string(),
                        volname.to_string(),
                        boot,
                        "MS-DOS FAT32".to_string(),
                        "CHDK".to_string(),
                        "R".to_string(),
                    ],
                )
            }
        };
        DiskutilImage { boot_mb, template }
    }
}

impl DiskutilImage {
    /// The arguments for one specific whole disk, e.g. `/dev/disk4`.
    pub fn with_disk<'a>(&'a self, whole: &'a str) -> Vec<&'a str> {
        self.template
            .iter()
            .map(|arg| {
                if arg == DISK_PLACEHOLDER {
                    whole
                } else {
                    arg.as_str()
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1_000_000_000;

    #[test]
    fn big_card_gets_small_boot_partition() {
        let cmd = plan(FormatLayout::Fat16, 8 * GB).diskutil("CANON_DC");
        assert_eq!(cmd.boot_mb, Some(64));
        assert_eq!(
            cmd.with_disk("/dev/disk4"),
            [
                "partitionDisk",
                "/dev/disk4",
                "2",
                "MBR",
                "MS-DOS FAT16",
                "CANON_DC",
                "64M",
                "MS-DOS FAT32",
                "CHDK",
                "R"
            ]
        );
    }

    #[test]
    fn big_cards_keep_almost_all_their_space() {
        // A 32 GB card (SDHC limit) formatted for autoboot must keep most of
        // its space on the partition the camera writes photos to.
        let cmd = plan(FormatLayout::Fat16, 32 * GB).diskutil("CANON_DC");
        let boot = cmd.boot_mb.unwrap() * 1_000_000;
        assert!(boot <= 128_000_000);
        assert!(32 * GB - boot > 20 * GB);
    }

    #[test]
    fn fat32_is_one_partition() {
        assert_eq!(
            plan(FormatLayout::Fat32, 8 * GB)
                .diskutil("CANON_DC")
                .with_disk("/dev/disk4"),
            ["eraseDisk", "FAT32", "CANON_DC", "MBRFormat", "/dev/disk4"]
        );
    }

    #[test]
    fn cards_up_to_2gb_stay_a_single_fat16_partition() {
        let cmd = plan(FormatLayout::Fat16, 2_000_000_000).diskutil("CANON_DC");
        assert_eq!(cmd.boot_mb, None);
        assert_eq!(
            cmd.with_disk("/dev/disk4"),
            [
                "eraseDisk",
                "MS-DOS FAT16",
                "CANON_DC",
                "MBRFormat",
                "/dev/disk4"
            ]
        );
    }
}
