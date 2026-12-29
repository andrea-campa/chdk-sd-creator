//! macOS implementation, built on `diskutil`.

use super::{plan, Card, FormatLayout, Partition};
use crate::bootsector::{self, FatKind};
use anyhow::{anyhow, bail, Context, Result};
use plist::{Dictionary, Value};
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::Command;

/// Refuse to format anything bigger than this: it is not an SD card.
const MAX_FORMAT_SIZE: u64 = 256_000_000_000;

fn run(cmd: &str, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new(cmd)
        .args(args)
        .output()
        .with_context(|| format!("running {cmd}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let msg = String::from_utf8_lossy(&out.stdout);
        bail!(
            "{cmd} {}: {}",
            args.join(" "),
            if err.trim().is_empty() { msg } else { err }.trim()
        );
    }
    Ok(out.stdout)
}

fn diskutil_plist(args: &[&str]) -> Result<Dictionary> {
    let out = run("diskutil", args)?;
    Value::from_reader(std::io::Cursor::new(out))?
        .into_dictionary()
        .ok_or_else(|| anyhow!("unexpected diskutil output"))
}

fn s(d: &Dictionary, k: &str) -> String {
    d.get(k)
        .and_then(Value::as_string)
        .unwrap_or_default()
        .to_string()
}
fn b(d: &Dictionary, k: &str) -> bool {
    d.get(k).and_then(Value::as_boolean).unwrap_or(false)
}
fn n(d: &Dictionary, k: &str) -> u64 {
    d.get(k).and_then(Value::as_unsigned_integer).unwrap_or(0)
}

fn check_device_name(dev: &str) -> Result<()> {
    let ok = dev.strip_prefix("disk").is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .split('s')
                .all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit()))
    });
    if !ok {
        bail!("invalid device name '{dev}'");
    }
    Ok(())
}

/// All partition `Content` types on a whole disk are FAT-like.
fn all_partitions_fat(whole: &str) -> Result<bool> {
    let list = diskutil_plist(&["list", "-plist", whole])?;
    let disks = list
        .get("AllDisksAndPartitions")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("unexpected diskutil list output"))?;
    let Some(disk) = disks.first().and_then(Value::as_dictionary) else {
        return Ok(false);
    };
    let fat = |c: &str| c.contains("FAT") || c == "Microsoft Basic Data";
    match disk.get("Partitions").and_then(Value::as_array) {
        Some(parts) if !parts.is_empty() => Ok(parts
            .iter()
            .filter_map(Value::as_dictionary)
            .all(|p| fat(&s(p, "Content")))),
        // Filesystem directly on the whole disk ("superfloppy").
        _ => Ok(fat(&s(disk, "Content"))),
    }
}

fn card_from_info(info: &Dictionary) -> Result<Option<Card>> {
    if s(info, "FilesystemType") != "msdos" {
        return Ok(None);
    }
    let protocol = s(info, "BusProtocol");
    let removable = b(info, "RemovableMedia")
        || b(info, "RemovableMediaOrExternalDevice")
        || protocol == "Secure Digital"
        || protocol == "Disk Image";
    if !removable {
        return Ok(None);
    }
    let fs_name = s(info, "FilesystemName");
    let fat = ["FAT12", "FAT16", "FAT32"]
        .into_iter()
        .find(|f| fs_name.contains(f))
        .unwrap_or("FAT")
        .to_string();
    let device = s(info, "DeviceIdentifier");
    let whole_disk = s(info, "ParentWholeDisk");
    let mount_point = s(info, "MountPoint");
    let whole = diskutil_plist(&["info", "-plist", &whole_disk])?;
    let disk_size = n(&whole, "Size").max(n(&whole, "TotalSize"));
    // Built-in SD readers report Internal=true, so allow them by protocol.
    let not_internal = !b(&whole, "Internal") || protocol == "Secure Digital";
    let formattable = not_internal
        && disk_size > 0
        && disk_size <= MAX_FORMAT_SIZE
        && all_partitions_fat(&whole_disk)?;
    Ok(Some(Card {
        has_chdk: Path::new(&mount_point).join("DISKBOOT.BIN").exists(),
        locked: !b(info, "WritableVolume"),
        name: s(info, "VolumeName"),
        size: n(info, "TotalSize").max(n(info, "Size")),
        free: n(info, "FreeSpace"),
        device,
        whole_disk,
        mount_point,
        fat,
        disk_size,
        protocol,
        formattable,
        other_partitions: Vec::new(),
    }))
}

pub fn list_cards() -> Result<Vec<Card>> {
    let mut cards = Vec::new();
    for entry in std::fs::read_dir("/Volumes")? {
        let path = entry?.path();
        let Some(p) = path.to_str() else { continue };
        // Volumes diskutil can't describe (network shares, …) are skipped.
        let Ok(info) = diskutil_plist(&["info", "-plist", p]) else {
            continue;
        };
        if let Some(card) = card_from_info(&info)? {
            cards.push(card);
        }
    }
    // The camera only reads the first partition, so offer one entry per card.
    let is_first = |c: &Card| c.device == c.whole_disk || c.device == format!("{}s1", c.whole_disk);
    let (mut firsts, rest): (Vec<Card>, Vec<Card>) = cards.into_iter().partition(is_first);
    let part_no = |dev: &str| {
        dev.rsplit('s')
            .next()
            .and_then(|n| n.parse::<u32>().ok())
            .unwrap_or(0)
    };
    for card in &mut firsts {
        let mut others: Vec<&Card> = rest
            .iter()
            .filter(|o| o.whole_disk == card.whole_disk)
            .collect();
        others.sort_by_key(|o| part_no(&o.device));
        card.other_partitions = others
            .into_iter()
            .map(|o| Partition {
                device: o.device.clone(),
                name: o.name.clone(),
                mount_point: o.mount_point.clone(),
                fat: o.fat.clone(),
                free: o.free,
            })
            .collect();
    }
    firsts.sort_by(|a, b| a.device.cmp(&b.device));
    Ok(firsts)
}

/// Re-check a device the UI handed us: it must still be a FAT card.
pub fn card(device: &str) -> Result<Card> {
    check_device_name(device)?;
    // Going through the full listing also re-applies its rules (first partition only).
    list_cards()?
        .into_iter()
        .find(|c| c.device == device)
        .ok_or_else(|| anyhow!("{device} is not the first FAT partition of a removable card"))
}

/// Like [`card`], but refuses a locked card.
pub fn writable_card(device: &str) -> Result<Card> {
    let card = card(device)?;
    if card.locked {
        bail!("“{}” is locked. Slide the card’s lock switch up (towards the contacts), then reinsert it.", card.name);
    }
    Ok(card)
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn applescript_string(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', r"\\").replace('"', "\\\""))
}

/// Re-run this executable as root (via the standard macOS password prompt),
/// just to patch the boot sector. Returns the FAT flavour it found.
///
/// A failure here is reported only if nothing else can work: callers keep
/// trying other ways and show their own error when all of them fail.
pub fn patch_elevated(path: &str) -> Result<FatKind> {
    let exe = std::env::current_exe()?;
    let shell = format!(
        "{} {} {}",
        sh_quote(&exe.to_string_lossy()),
        crate::PATCH_FLAG,
        sh_quote(path)
    );
    let script = format!(
        "do shell script {} with administrator privileges with prompt {}",
        applescript_string(&shell),
        applescript_string("CHDK SD Creator needs your password to mark the SD card as bootable.")
    );
    let out = Command::new("osascript").args(["-e", &script]).output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let err = err.trim();
        if err.contains("-128") {
            bail!("password prompt was cancelled; the card was not made bootable");
        }
        bail!("{err}");
    }
    match String::from_utf8_lossy(&out.stdout).trim() {
        "FAT32" => Ok(FatKind::Fat32),
        _ => Ok(FatKind::Fat16),
    }
}

pub fn make_bootable(device: &str) -> Result<FatKind> {
    let card = writable_card(device)?;
    let whole = format!("/dev/{}", card.whole_disk);
    let raw = format!("/dev/r{}", card.device);
    let raw_whole = format!("/dev/r{}", card.whole_disk);
    // Before unmounting anything: the camera finds CHDK through the partition
    // table, so check it while the card is still mounted and can be left useful.
    // One password prompt covers both raw reads and the patch: with Full Disk
    // Access the app reads directly; without it the administrator re-run does.
    let check = read_raw(&raw, &card)
        .and_then(|path| bootsector::read_kind(&path))
        .and_then(|kind| {
            read_raw(&raw_whole, &card).and_then(|path| bootsector::check_layout(&path, kind))?;
            Ok(kind)
        });
    let kind = match check {
        Ok(kind) => Some(kind),
        Err(e) if is_permission_denied(&e) => None,
        Err(e) => return Err(e),
    };
    // Unmount every partition: while any is mounted (FSKit holds the whole
    // device open), macOS refuses raw writes even as root.
    run("diskutil", &["unmountDisk", &whole])?;
    let result = match kind {
        Some(_) => bootsector::patch_device(&raw)
            .or_else(|e| patch_elevated(&raw).map_err(|_| e))
            .or_else(|e| patch_elevated(&format!("/dev/{}", card.device)).map_err(|_| e)),
        // Nothing readable yet: check the layout before writing anything.
        None => patch_elevated_checked(&raw, &raw_whole),
    };
    // Remount even if patching failed, so the card doesn't vanish.
    let remount = run("diskutil", &["mountDisk", &whole]);
    let kind = result?;
    remount?;
    Ok(kind)
}

/// The administrator path for a card the app cannot read itself: one root
/// re-run checks the partition table, then patches the boot sector.
fn patch_elevated_checked(raw: &str, raw_whole: &str) -> Result<FatKind> {
    patch_elevated(&format!("{raw} --whole {raw_whole}"))
}

fn is_permission_denied(e: &anyhow::Error) -> bool {
    e.chain()
        .filter_map(|c| c.downcast_ref::<std::io::Error>())
        .any(|io| io.kind() == std::io::ErrorKind::PermissionDenied)
}

/// A raw device path this app can read, or an error saying what to do.
fn read_raw(path: &str, card: &Card) -> Result<String> {
    match std::fs::File::open(path) {
        Ok(_) => Ok(path.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => bail!(
            "macOS blocked reading “{}”. Give CHDK SD Creator Full Disk Access, \
             then run Install again. The CHDK files are already on the card.",
            card.name
        ),
        Err(e) => Err(e).with_context(|| format!("opening {path}")),
    }
}

pub fn format(device: &str, layout: FormatLayout) -> Result<()> {
    let card = writable_card(device)?;
    if !card.formattable {
        bail!(
            "{} is not a disk this app is willing to format",
            card.whole_disk
        );
    }
    let whole = format!("/dev/{}", card.whole_disk);
    let image = plan(layout, card.disk_size).diskutil("CANON_DC");
    let args = image.with_disk(&whole);
    run("diskutil", &args)?;
    // Old Canon firmware only boots from an active (0x80) first partition, and
    // no diskutil call sets that flag. Set it now, while the disk is unmounted.
    let raw_whole = format!("/dev/r{}", card.whole_disk);
    let mut mbr = bootsector::read_sector(&raw_whole).map_err(|e| anyhow!("{e:#}"))?;
    let Some(slot) = mark_boot_partition_active(&mut mbr)? else {
        return Ok(());
    };
    run("diskutil", &["unmountDisk", &whole])?;
    // macOS 26+ refuses writes to the whole device even on disk images, so
    // the administrator re-run is the usual path; the direct write is tried
    // only if it fails, and the unmount is undone whatever happens.
    let result = set_active_elevated(&whole, slot).or_else(|_| write_active_flag(&raw_whole));
    run("diskutil", &["mountDisk", &whole]).ok();
    result
}

/// Set the active (boot) flag on the first partition, in an in-memory MBR.
///
/// Returns the partition slot that was flagged, or `None` when the first slot
/// is not a FAT partition or is already active. Never invents a flag for a
/// layout the camera would not boot from anyway.
pub fn mark_boot_partition_active(mbr: &mut [u8]) -> Result<Option<usize>> {
    if mbr.len() < 512 || mbr[510] != 0x55 || mbr[511] != 0xAA {
        return Ok(None);
    }
    let entry = &mbr[446..446 + 16];
    // An empty slot: the volume boot sector's own bytes, so no table to edit.
    if entry.iter().all(|&b| b == 0) {
        return Ok(None);
    }
    if !matches!(entry[4], 0x01 | 0x04 | 0x06 | 0x0B | 0x0C | 0x0E) {
        return Ok(None);
    }
    // Only one entry may carry the flag; clear any stray ones first.
    for slot in 0..4 {
        mbr[446 + 16 * slot] = 0;
    }
    mbr[446] = 0x80;
    Ok(Some(0))
}

/// Mark the whole disk's first partition active through the administrator
/// prompt, which also carries the unmounted disk through the change.
fn set_active_elevated(whole: &str, slot: usize) -> Result<()> {
    patch_elevated(&format!("{whole} --set-active {slot}")).map(|_| ())
}

/// Write the active flag of partition 1 straight to the whole disk, for when
/// the administrator prompt is not needed.
fn write_active_flag(whole: &str) -> Result<()> {
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(whole)
        .with_context(|| format!("opening {whole}"))?;
    let mut sector = [0u8; 512];
    f.read_exact(&mut sector)?;
    mark_boot_partition_active(&mut sector)?;
    f.seek(SeekFrom::Start(0))?;
    f.write_all(&sector)?;
    f.sync_all()?;
    Ok(())
}

pub fn eject(device: &str) -> Result<()> {
    let card = card(device)?;
    run("diskutil", &["eject", &format!("/dev/{}", card.whole_disk)])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_names() {
        assert!(check_device_name("disk4").is_ok());
        assert!(check_device_name("disk12s1").is_ok());
        assert!(check_device_name("disk4s").is_err());
        assert!(check_device_name("disk").is_err());
        assert!(check_device_name("/dev/disk4").is_err());
        assert!(check_device_name("disk4; rm").is_err());
    }

    #[test]
    fn quoting() {
        assert_eq!(sh_quote("/a b/it's"), r"'/a b/it'\''s'");
        assert_eq!(applescript_string(r#"say "hi" \"#), r#""say \"hi\" \\""#);
    }

    fn mbr(entries: &[([u8; 3], u8, [u8; 4])]) -> Vec<u8> {
        let mut b = vec![0u8; 512];
        for (i, (chs, ty, start)) in entries.iter().enumerate() {
            let e = 446 + 16 * i;
            b[e + 1..e + 4].copy_from_slice(chs);
            b[e + 4] = *ty;
            b[e + 8..e + 12].copy_from_slice(start);
        }
        b[510] = 0x55;
        b[511] = 0xAA;
        b
    }

    const DISKUTIL_FAT16: ([u8; 3], u8, [u8; 4]) = ([0xfe, 0xff, 0xff], 0x06, [0, 8, 0, 0]);
    const DISKUTIL_FAT32: ([u8; 3], u8, [u8; 4]) = ([0xfe, 0xff, 0xff], 0x0b, [0, 0xf8, 1, 0]);

    #[test]
    fn marks_the_first_partition_active() {
        // What `diskutil partitionDisk ... MBR` leaves behind: no 0x80 flag.
        let mut b = mbr(&[DISKUTIL_FAT16, DISKUTIL_FAT32]);
        assert_eq!(mark_boot_partition_active(&mut b).unwrap(), Some(0));
        assert_eq!(b[446], 0x80);
        assert_eq!(mark_boot_partition_active(&mut b).unwrap(), Some(0));
        assert_eq!(b[446], 0x80);
    }

    #[test]
    fn refuses_layouts_without_a_fat_first_partition() {
        // A hidden first slot cannot be the boot partition.
        let mut b = mbr(&[([0xfe, 0xff, 0xff], 0x00, [0, 8, 0, 0]), DISKUTIL_FAT32]);
        assert_eq!(mark_boot_partition_active(&mut b).unwrap(), None);
        assert_eq!(b[446], 0x00);
        // Something else entirely in slot 0.
        let mut b = mbr(&[([0xfe, 0xff, 0xff], 0x83, [0, 8, 0, 0])]);
        assert_eq!(mark_boot_partition_active(&mut b).unwrap(), None);
        // No partition table at all.
        let mut b = vec![0u8; 512];
        b[510] = 0x55;
        b[511] = 0xAA;
        assert_eq!(mark_boot_partition_active(&mut b).unwrap(), None);
    }

    #[test]
    fn an_empty_partition_table_is_left_alone() {
        let mut b = mbr(&[]);
        assert_eq!(mark_boot_partition_active(&mut b).unwrap(), None);
        assert_eq!(b[446], 0);
    }
}
