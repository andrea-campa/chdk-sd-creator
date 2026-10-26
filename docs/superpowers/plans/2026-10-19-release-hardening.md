# Release Hardening (two-partition layout, UI step state, boot check) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Stop the app losing most of a big card when formatting for autoboot, stop the wizard short-cuts from skipping the per-camera state, and refuse to mark a card bootable unless CHDK can actually find its boot partition.

**Architecture:** Three independent fixes. (1) A pure, unit-tested partition-layout planner in `disks/mod.rs` feeds `disks/macos.rs`, which formats two-partition cards as a small FAT16 boot partition plus a FAT32 data partition instead of a 2 GB / rest split. (2) In the front end every step gets one `enterStep(step)` entry point so the panels are always rendered against the current camera and card. (3) A new pure check in `bootsector.rs` validates the MBR that precedes a volume boot sector, and `make_bootable` runs it before unmounting and patching.

**Tech Stack:** Rust 2021 (Tauri 2, anyhow, plist, zip), plain HTML/CSS/JS front end, `diskutil`, `hdiutil` for the opt-in disk-image test.

**Spec:** none. These are the three bugs agreed with the user on 2026-10-19 ("do 1 2 3" — two-partition format size, double-click state, autoboot partition-table check).

## Global Constraints

- Rust: `rustfmt` defaults, zero clippy warnings (`cargo clippy --all-targets -- -D warnings`), `anyhow` errors whose text says what happened and what to do next.
- Front end: plain HTML/CSS/JS, no framework, no build step. Strings live in the JS (`ui/app.js`), the HTML stays static.
- Camera-specific copy goes in `src-tauri/cameras.overrides.toml`, never in `cameras.toml` (generated).
- `cargo test --locked` must stay green; the tests in `tests/disk_image.rs` are `#[ignore]`d and need a mounted image.
- Commit messages: Conventional Commits 1.0.0, imperative, ≤72 chars.
- Nothing in this plan changes the CHDK build download or extraction path.

## Review Focus

- A 32 GB card formatted for autoboot ends up with a FAT16 boot partition of a few tens of MB and the rest as FAT32 where the camera stores photos; a user upgrading from 0.1.0 should not think their old big card is now "full".
- Running from the camera step with double-click through method → card → firmware → install shows the **new** camera's name, firmware list and file-system hint on every panel, never the previous camera's.
- Double-clicking from firmware straight to install with the camera unchanged keeps what the user already picked (method, firmware, package).
- A card whose FAT16 volume is not the first, active primary partition is rejected **before** anything is unmounted, with instructions, rather than producing a card that silently won't boot.
- A card with a FAT16 first active partition (the normal case, including the one the app writes) still goes through unchanged, and the existing `BOOTDISK` signature check still runs after patching.

---

### Task 1: Plan two-partition layouts in one place

**Files:**
- Modify: `src-tauri/src/disks/mod.rs` (new `plan`, `plan_args`, `FAT16_MAX`, `BOOT_PART_MB`, `DATA_PART_MB`)
- Modify: `src-tauri/src/disks/macos.rs:262-303` (`format`)
- Modify: `src-tauri/src/disks/unsupported.rs` (only if it re-exports `format` with its own body)
- Modify: `src-tauri/src/lib.rs:59-61` (`format_card` command) and `ui/app.js` (`formatCard`, `renderFormatBox`)

**Interfaces:**
- Consumes: nothing.
- Produces:
  - `pub const BOOT_PART_MB: u64 = 64;`
  - `pub const DATA_PART_MB: u64 = 32;`
  - `pub enum PartitionLayout { Single { kind: FatKind }, TwoPart { boot_mb: u64 } }` — `FatKind` is re-exported from `disks`.
  - `pub fn plan(layout: FormatLayout, disk_size: u64) -> PartitionLayout`
  - `pub struct DiskutilImage { pub boot_mb: Option<u64>, template: Vec<String> }` with
    `impl PartitionLayout { pub fn diskutil(self, volname: &str) -> DiskutilImage }` and
    `impl DiskutilImage { pub fn with_disk(&self, whole: &str) -> Vec<&str> }`.
    The template holds `/dev/diskX` as a placeholder; `with_disk` replaces it, so the
    argument list can be asserted anywhere, not only on macOS.

- [ ] **Step 1: Write the failing tests** in `src-tauri/src/disks/mod.rs`

```rust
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
                "partitionDisk", "/dev/disk4", "2", "MBR",
                "MS-DOS FAT16", "CANON_DC", "64M",
                "MS-DOS FAT32", "CHDK", "R"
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
            plan(FormatLayout::Fat32, 8 * GB).diskutil("CANON_DC").with_disk("/dev/disk4"),
            ["eraseDisk", "FAT32", "CANON_DC", "MBRFormat", "/dev/disk4"]
        );
    }

    #[test]
    fn cards_up_to_2gb_stay_a_single_fat16_partition() {
        let cmd = plan(FormatLayout::Fat16, 2_000_000_000).diskutil("CANON_DC");
        assert_eq!(cmd.boot_mb, None);
        assert_eq!(
            cmd.with_disk("/dev/disk4"),
            ["eraseDisk", "MS-DOS FAT16", "CANON_DC", "MBRFormat", "/dev/disk4"]
        );
    }
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test --locked --lib disks::tests`
Expected: compile error, `plan` not found.

- [ ] **Step 3: Implement the planner in `src-tauri/src/disks/mod.rs`**

- `BOOT_PART_MB = 64` (CHDK needs a few MB; 64 MB covers the full package, settings and scripts). No other new constant.
- `plan(FormatLayout::Fat32, _)` → `Single { kind: Fat32 }`.
- `plan(FormatLayout::Fat16, size)` → `Single { kind: Fat16 }` when `size <= FAT16_MAX + FAT16_MAX / 20` (the unchanged rule from `macos.rs`), otherwise `TwoPart { boot_mb: BOOT_PART_MB }`.
- `diskutil` templates:
  - single: `["eraseDisk", FS, volname, "MBRFormat", "/dev/diskX"]` where `FS` is `"FAT32"` or `"MS-DOS FAT16"`;
  - two-part: `["partitionDisk", "/dev/diskX", "2", "MBR", "MS-DOS FAT16", volname, "64M", "MS-DOS FAT32", "CHDK", "R"]`, with the size formatted as `format!("{boot_mb}M")`.
- `with_disk` maps each element, replacing `"/dev/diskX"`, and returns `Vec<&str>` borrowed from the template.

- [ ] **Step 4: Use the planner in `disks/macos.rs`**

`format()` keeps the `writable_card` + `formattable` guards, then calls `plan(layout, card.disk_size).diskutil("CANON_DC").with_disk(&whole)` and runs `diskutil` with those args. The FAT32 case must produce the exact same call as today (`eraseDisk … MBRFormat`). Remove the hard-coded `"2000M"`.

- [ ] **Step 5: Run the tests to verify they pass**

Run: `cargo test --locked --lib disks`
Expected: PASS.

- [ ] **Step 6: Tell the user the truth about the new layout in the UI**

In `ui/app.js` `renderFormatBox()` the `multipart` branch of `format-desc` currently promises "a 2 GB FAT16 partition … and a FAT32 partition with the rest": change it to say a **small FAT16 boot partition** the camera starts from and a FAT32 partition with almost the whole card, where CHDK and photos live. Keep the non-multipart branch's "2 GB FAT16" wording *only* for cameras without `cam.multipart`, since those get a single FAT16 volume when the card is ≤2 GB and the two-partition layout (boot part + data part the computer sees) otherwise.

- [ ] **Step 7: Opt-in end-to-end check on a disk image**

Extend `tests/disk_image.rs::install_on_disk_image` after `disks::format(&c.device, disks::FormatLayout::Fat16)`:
- for a ≥ 4 GB image, assert the resulting FAT16 volume is smaller than 256 MB and that `c.data_partition()` is `Some`;
- keep the ≤ 2 GB path asserting a single FAT16 volume.
README's "Tests" section: update the `hdiutil create` size from `64m` to `4g` in the second example if one is added; leave the 64m example as is.

- [ ] **Step 8: Run the full check and commit**

Run: `cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked`
Expected: all clean.

```bash
git commit -am "fix(disks): give two-partition cards a small FAT16 boot volume"
```

---

### Task 2: One entry point per wizard step

**Files:**
- Modify: `ui/app.js` (`go`, `enterStep`, `renderFirmwares`, `renderMethod`)

**Interfaces:**
- Consumes: `state.camera`, `state.card`, `state.method`, `state.firmware`.
- Produces: `async function enterStep(step)`, used by the footer buttons, the rail, and the keyboard handlers. `go(step)` becomes an alias kept for existing call sites that only have a step name.

- [ ] **Step 1: Reproduce the bug by hand**

Run: `cd src-tauri && cargo tauri dev`. Search `G12`, double-click it — the camera panel never moves, the method panel opens when you press Continue; then search `IXUS 90 IS`, double-click it: the method panel (already rendered for the G12) appears with the G12's name in its file-system hint. Confirm on screen.

- [ ] **Step 2: Write `enterStep` and route every path through it**

`enterStep(step)` replaces the body of `go`:

```js
async function enterStep(step) {
  if (state.busy || !reachable(step)) return;
  state.step = step;
  $$("[data-panel]").forEach((p) => (p.hidden = p.dataset.panel !== step));
  if (step === "method") renderMethod();
  if (step === "card") loadCards();
  if (step === "firmware") { renderFirmwares(state.builds); await loadBuilds(); }
  if (step === "install") renderInstall();
  renderRail();
}
const go = enterStep;
```

Also remove the duplicated `renderMethod()` in `selectCamera` (the `go("method")` double-click now renders it) and keep the `localStorage` write.

- [ ] **Step 3: Fix the firmware panel showing stale builds**

`loadBuilds()` currently clears the "Checking…" status but not the previous camera's `state.builds`. At its start, set `state.builds = []` before `renderFirmwares(null)` so the tiles show "checking" until the new camera's builds arrive. The existing `buildsReq` counter already discards out-of-order responses.

- [ ] **Step 4: Verify by hand and with the DOM**

Run `cargo tauri dev`. Repeat the Step 1 sequence with the other order: `IXUS 90 IS` → double-click; then go back, search `G12`, double-click. The method hint must name the camera on screen each time. Then double-click a camera, press Continue twice, pick a firmware with a double-click: the install step must show that camera and that firmware.

- [ ] **Step 5: Commit**

```bash
git commit -am "fix(ui): render every wizard step against the current camera"
```

---

### Task 3: Check the partition table before making a card bootable

**Files:**
- Modify: `src-tauri/src/bootsector.rs` (new `layout_ok`, `read_mbr_ok`)
- Modify: `src-tauri/src/disks/macos.rs:241-260` (`make_bootable`)

**Interfaces:**
- Consumes: `FatKind::{Fat16, Fat32}`, `SIGNATURE`.
- Produces:
  - `pub fn layout_ok(mbr: &[u8], kind: FatKind) -> Result<()>` — `mbr` is the 512-byte partition table, zero-padded if the card has none.
  - `pub fn check_layout(path: &str, kind: FatKind) -> Result<()>` — reads those 512 bytes from a device path.
  - `pub fn read_kind(path: &str) -> Result<FatKind>` — read-only open, 512 bytes, `detect`.

- [ ] **Step 1: Write the failing tests** in `src-tauri/src/bootsector.rs`

```rust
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
```

```rust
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
    assert!(layout_ok(&mbr(&[part(0x80, 0x0C, 63), part(0x00, 0x06, 0)]), FatKind::Fat32).is_ok());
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
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test --locked --lib bootsector`
Expected: compile error, `layout_ok` not found.

- [ ] **Step 3: Implement `layout_ok`**

- Treat the block as an MBR only when it ends in `55 AA` **and** at least one entry has a recognised FAT type (`0x04`, `0x06`, `0x0B`, `0x0C`, `0x0E`); otherwise return `Ok(())` (superfloppy). A real partition table whose entry is hidden (type `0x00`) *is* an MBR and must be judged.
- For `FatKind::Fat16`: the first entry with a FAT type must be entry 0 and must have status `0x80`. Otherwise bail with: "this card's FAT16 partition is not the MBR's first partition, or is not marked active, so the camera won't find CHDK on it. Format the card with this app (Autoboot method) to fix it." The message must contain the word "first" (the test checks for it).
- For `FatKind::Fat32`: some FAT entry must have status `0x80`.

- [ ] **Step 4: Call it from `make_bootable` before unmounting**

`make_bootable` currently learns the FAT kind only from the patch result, i.e. after unmounting. Change it to:
1. `let kind = bootsector::read_kind(&format!("/dev/r{}", card.device))?;` — new in `bootsector.rs`; opens read-only, reads 512 bytes, calls `detect`.
2. `bootsector::check_layout(&format!("/dev/r{}", card.whole_disk), kind)?;` — reads 512 bytes and calls `layout_ok`. An IO error here (Full Disk Access) bails with "macOS blocked reading the card; give CHDK SD Creator Full Disk Access, then run Install again", rather than skipping the check.
3. Only then `unmountDisk`, `patch_device` / `patch_elevated`, `mountDisk` exactly as today, returning `kind`.

- [ ] **Step 5: Run the tests and commit**

Run: `cargo test --locked --lib bootsector`
Expected: PASS.

```bash
git commit -am "fix(bootsector): refuse to make a card bootable when CHDK can't find it"
```

---

### Task 4: Changelog and camera notes

**Files:**
- Modify: `CHANGELOG.md` (`[Unreleased]`)
- Modify: `src-tauri/cameras.overrides.toml` (IXUS 90 IS notes, only if a note is now false)

**Interfaces:** none.

- [ ] **Step 1:** Under `## [Unreleased]` add `### Fixed` with: two-partition cards keep the whole card for photos (the FAT16 boot partition is small); every wizard step re-renders for the camera you picked; autoboot refuses a card whose boot partition isn't first and active.
- [ ] **Step 2:** Check each IXUS 90 note against Task 1's new layout — none mention partition sizes today, so expect no change; say so in the commit body rather than editing for the sake of it.
- [ ] **Step 3: Commit**

```bash
git commit -am "docs: note the release fixes in the changelog"
```

---

## Verification

Run the whole gate from `src-tauri`:

```bash
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

Then, with a 4 GB image, the opt-in flow:

```bash
hdiutil create -size 4g -fs "MS-DOS FAT16" -volname CHDKTEST -layout MBRSPUD /tmp/t4g.dmg
hdiutil attach /tmp/t4g.dmg
CHDK_TEST_DEVICE=diskNs1 cargo test --test disk_image -- --ignored --nocapture
```

Expect: `after FAT16 format` shows a FAT16 volume under 256 MB with a FAT32 data partition; the install lands on both; the boot-sector test still passes. Then delete `/tmp/t4g.dmg` and detach.
