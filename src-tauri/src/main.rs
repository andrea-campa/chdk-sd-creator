// Prevents an extra console window on Windows in release.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use chdk_sd_creator_lib::bootsector::{
    is_safe_patch_path, patch_checked, set_active_device, FatKind,
};

/// `/dev/rdiskN` with no partition suffix.
fn is_whole_disk(path: &str) -> bool {
    path.strip_prefix("/dev/rdisk")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

enum Job {
    /// Patch a volume's boot sector, after checking `whole`'s table if given.
    Patch {
        volume: String,
        whole: Option<String>,
    },
    /// Set the active flag on the first partition of a whole disk.
    SetActive { disk: String, slot: usize },
}

/// What the re-run was asked to do. `None` plus the message to print when
/// the arguments are wrong: this copy runs as the administrator, so it must
/// refuse rather than guess.
fn parse_job(args: &[String]) -> Result<Job, String> {
    let mut rest = args.iter().skip(2).map(String::as_str);
    let path = rest
        .next()
        .filter(|p| !p.starts_with("--"))
        .ok_or_else(|| {
            format!(
                "usage: {} {} <device> [--whole <disk> | --set-active <slot>]",
                args[0],
                chdk_sd_creator_lib::PATCH_FLAG
            )
        })?;
    if !is_safe_patch_path(path) {
        return Err(format!(
            "refusing to write to {path}: only a whole SD card (/dev/rdiskN) or its first partition (/dev/rdiskN s1) is allowed"
        ));
    }
    let mut whole = None;
    let mut set_active = None;
    while let Some(flag) = rest.next() {
        let value = rest.next();
        match (flag, value) {
            ("--whole", Some(disk)) if is_whole_disk(disk) => whole = Some(disk.to_string()),
            ("--set-active", Some(slot)) if is_whole_disk(path) => {
                set_active = Some(
                    slot.parse::<usize>()
                        .ok()
                        .filter(|s| *s < 4)
                        .ok_or_else(|| format!("partition slot {slot} does not exist"))?,
                );
            }
            _ => return Err(format!("unknown or invalid option {flag}")),
        }
    }
    Ok(match set_active {
        Some(slot) => Job::SetActive {
            disk: path.to_string(),
            slot,
        },
        None => Job::Patch {
            volume: path.to_string(),
            whole,
        },
    })
}

fn main() {
    // `<app> --patch-bootsector <device> [--whole <disk> | --set-active <slot>]`
    // is how the app re-runs itself with administrator rights to write the
    // boot sector or the partition table; no UI is started.
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some(chdk_sd_creator_lib::PATCH_FLAG) {
        chdk_sd_creator_lib::run();
        return;
    }
    // This process is root for as long as it runs, so it must not outlive the
    // one write: dropping the saved administrator session first means it
    // cannot be run again without a password.
    chdk_sd_creator_lib::leave_admin_session();
    let result = match parse_job(&args) {
        Ok(Job::Patch { volume, whole }) => {
            patch_checked(&volume, whole.as_deref()).map(|kind| match kind {
                FatKind::Fat32 => "FAT32",
                FatKind::Fat16 => "FAT16",
            })
        }
        Ok(Job::SetActive { disk, slot }) => set_active_device(&disk, slot).map(|_| "ok"),
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    match result {
        Ok(text) => println!("{text}"),
        Err(e) => {
            eprintln!("{e:#}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(extra: &[&str]) -> Vec<String> {
        let mut v = vec![
            "app".to_string(),
            chdk_sd_creator_lib::PATCH_FLAG.to_string(),
        ];
        v.extend(extra.iter().map(|s| s.to_string()));
        v
    }

    #[test]
    fn accepts_the_calls_the_app_makes() {
        assert!(matches!(
            parse_job(&args(&["/dev/rdisk4s1"])),
            Ok(Job::Patch { whole: None, .. })
        ));
        assert!(matches!(
            parse_job(&args(&["/dev/rdisk4s1", "--whole", "/dev/rdisk4"])),
            Ok(Job::Patch { whole: Some(_), .. })
        ));
        assert!(matches!(
            parse_job(&args(&["/dev/rdisk4", "--set-active", "0"])),
            Ok(Job::SetActive { slot: 0, .. })
        ));
    }

    #[test]
    fn refuses_anything_else() {
        for bad in [
            vec!["/etc/hosts"],
            vec!["/dev/rdisk4s2"],
            vec!["/dev/rdisk4s1", "--set-active", "0"],
            vec!["/dev/rdisk4", "--set-active", "9"],
            vec!["/dev/rdisk4", "--whole", "/dev/rdisk4s1"],
            vec!["/dev/rdisk4", "extra"],
            vec!["/dev/rdisk4", "--set-active"],
        ] {
            assert!(parse_job(&args(&bad)).is_err(), "{bad:?} was accepted");
        }
        assert!(parse_job(&args(&[])).is_err());
    }
}
