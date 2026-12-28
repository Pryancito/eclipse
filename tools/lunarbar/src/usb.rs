//! The USB sticks an image can be written to: what `lunarburner` lists.
//!
//! Three files, all read, none guessed:
//! - `/sys/block/<disk>/removable`, which is **1 for a disk somebody plugs
//!   in and pulls out** and 0 for one that is screwed in. The kernel
//!   answers it from the driver that found the disk
//!   (`linux-object/src/fs/sysfs.rs`); it was the constant `0` for every
//!   disk of every machine until #3279, which is why nothing in this system
//!   could tell a stick from the disk it boots off.
//! - `/sys/block/<disk>/size`, its size in **512-byte sectors**, as Linux
//!   has always counted it there, whatever the disk's own block size is.
//! - `/proc/mounts`, so a stick with something mounted says so before it is
//!   written (the writer unmounts it; a disk is not quietly pulled out from
//!   under a filesystem).
//! - `/sys/block/<disk>/device/{vendor,model}`, what the disk says it is,
//!   which is the only thing that tells one stick from another: `sdb` and
//!   `sdc` do not answer "which one is mine". Empty for a disk that does
//!   not say, and then its node is all there is to show.
//!
//! A disk with no size is left out: that is an empty card reader, with
//! nothing to write to.
//!
//! The scan takes the roots as arguments so the tests can lay out a machine
//! in a temporary directory. Nothing here opens a disk or writes a byte:
//! that is `popsicle`'s, through `lunarburner`.

use std::path::{Path, PathBuf};

/// Sectors of `/sys/block/<disk>/size`, which is 512 bytes whatever the
/// disk's logical block size is (`BLKGETSIZE`'s unit, not `BLKSSZGET`'s).
pub const SECTOR: u64 = 512;

/// A disk that can be written to, as the list shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stick {
    /// Its name in `/sys/block`, which is its node's in `/dev` (`sdb`).
    pub name: String,
    /// `/dev/<name>`, the whole disk and never a partition: an image is
    /// written over the partition table, not into a partition.
    pub dev: PathBuf,
    /// Its size in 512-byte sectors, as `size` gives it.
    pub sectors: u64,
    /// Where its partitions are mounted now, in the order `/proc/mounts`
    /// lists them. Empty for a stick nothing uses.
    pub mounted: Vec<String>,
    /// What the disk says it is, from
    /// `/sys/block/<disk>/device/{vendor,model}`: `SanDisk` and `Ultra`.
    /// Empty when the disk does not say or the driver never asked.
    pub maker: String,
    pub model: String,
}

impl Stick {
    /// Its size in bytes.
    pub fn bytes(&self) -> u64 {
        self.sectors.saturating_mul(SECTOR)
    }

    /// Whether an image of `bytes` fits on it.
    pub fn fits(&self, bytes: u64) -> bool {
        bytes <= self.bytes()
    }

    /// What to call it to a person: `SanDisk Ultra`, or just the model, or
    /// just the maker. Empty when the disk says neither, and then the only
    /// thing to show is its node.
    ///
    /// **It is a name and not an identity**: two sticks of the same model
    /// say the same thing, which is why the row keeps `sdb` and `/dev/sdb`
    /// beside it.
    pub fn label(&self) -> String {
        match (self.maker.is_empty(), self.model.is_empty()) {
            (false, false) => format!("{} {}", self.maker, self.model),
            (true, false) => self.model.clone(),
            (false, true) => self.maker.clone(),
            (true, true) => String::new(),
        }
    }
}

/// The removable disks of `sys_block` (`/sys/block`), with what `mounts`
/// (`/proc/mounts`) says is mounted off each, sorted by name.
///
/// A disk whose `removable` cannot be read, or does not say 1, is not one of
/// these: the question is always asked of the kernel and never of the name,
/// because `sdb` is a SATA disk as readily as a stick.
pub fn sticks_in(sys_block: &Path, mounts: &Path) -> Vec<Stick> {
    let mounted = mounts_by_disk(&std::fs::read_to_string(mounts).unwrap_or_default());
    let Ok(entries) = sys_block.read_dir() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let at = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !attr(&at, "removable").is_some_and(|v| v == "1") {
            continue;
        }
        let sectors = attr(&at, "size")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        if sectors == 0 {
            continue;
        }
        let mut at_mount: Vec<String> = Vec::new();
        for (node, point) in &mounted {
            if part_of(node, &name) {
                at_mount.push(point.clone());
            }
        }
        out.push(Stick {
            dev: Path::new("/dev").join(&name),
            name,
            sectors,
            mounted: at_mount,
            maker: attr(&at, "device/vendor").unwrap_or_default(),
            model: attr(&at, "device/model").unwrap_or_default(),
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The sticks of this machine.
pub fn sticks() -> Vec<Stick> {
    sticks_in(Path::new("/sys/block"), Path::new("/proc/mounts"))
}

/// One line of `/sys/block/<disk>/<attr>`, trimmed.
fn attr(at: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(at.join(name))
        .ok()
        .map(|s| s.trim().to_string())
}

/// Each mounted `/dev/...` row of `/proc/mounts` as (its node name, where
/// it is mounted), in the order the file lists them.
fn mounts_by_disk(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(spec), Some(point)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Some(node) = spec.strip_prefix("/dev/") else {
            continue;
        };
        out.push((node.to_string(), unescape_mount(point)));
    }
    out
}

/// Whether `node` is `disk` itself or one of its partitions.
///
/// A partition is mounted, not a disk: what the list has to show on the
/// stick's row is every mount of every partition of it, and what the writer
/// has to unmount before erasing it is the same set.
///
/// **The question is asked of the DISK, never of the node alone**, because
/// a node's name does not say where it is cut: `sdb1` is a partition of
/// `sdb`, but `nvme0n1` is a whole disk and `mmcblk0` too, and no spelling
/// rule tells the three apart. Linux's own rule is the one used here, with
/// the disk already known: a partition is its disk's name plus its number,
/// with a `p` in between when the disk's name ends in a digit
/// (`nvme0n1p3`, `mmcblk0p1`). So the caller walks the disks it found in
/// `/sys/block` and asks this of each.
pub fn part_of(node: &str, disk: &str) -> bool {
    if node == disk {
        return true;
    }
    let Some(tail) = node.strip_prefix(disk) else {
        return false;
    };
    let digits = if disk.ends_with(|c: char| c.is_ascii_digit()) {
        // The `p` is not optional: without it `nvme0n11` would read as a
        // partition of `nvme0n1` instead of the other disk it is.
        match tail.strip_prefix('p') {
            Some(rest) => rest,
            None => return false,
        }
    } else {
        tail
    };
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
}

/// `/proc/mounts` escapes a space in a mount point as `\040` (and a tab, a
/// newline and a backslash the same way): a row would otherwise be
/// unparseable. `lsblk` and `findmnt` undo it; so does this.
fn unescape_mount(point: &str) -> String {
    let mut out = String::with_capacity(point.len());
    let mut rest = point.chars();
    while let Some(c) = rest.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let octal: String = rest.clone().take(3).collect();
        match u8::from_str_radix(&octal, 8) {
            Ok(b) if octal.len() == 3 => {
                out.push(b as char);
                for _ in 0..3 {
                    rest.next();
                }
            }
            _ => out.push('\\'),
        }
    }
    out
}

/// A size in bytes as a person reads it: `14 GiB`, `976 MiB`, `512 KiB`.
///
/// Powers of 1024 and said so, which is what every other part of this
/// desktop shows and what a stick's packaging does not: a "16 GB" stick is
/// 14 GiB here, and a line that says `16 GB` where the kernel counted
/// 15,032,385,536 bytes is a line that lies about which stick is which.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        return format!("{bytes} B");
    }
    if value < 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{} {}", value.round() as u64, UNITS[unit])
    }
}

#[cfg(test)]
#[path = "usb/tests.rs"]
mod tests;
