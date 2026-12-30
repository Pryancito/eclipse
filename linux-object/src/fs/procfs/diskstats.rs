//! `/proc/diskstats`: what each disk has read and written since boot.
//!
//! One line per disk `/dev` has a node for, in the 20-field form of Linux 5.5
//! and later (`iostat`, `vmstat -d` and the desktop's system monitor read
//! it):
//!
//! ```text
//!    8       0 sda 1520 0 98144 0 311 0 6040 0 0 0 0 0 0 0 0 0 0
//! ```
//!
//! major, minor, name, then reads completed, reads merged, sectors read, ms
//! reading, writes completed, writes merged, sectors written, ms writing, I/Os
//! in flight, ms doing I/O, weighted ms, then discards completed, merged,
//! sectors and ms (4.18), then flushes completed and ms (5.5). No discard or
//! flush is counted here, so those read 0. The drivers count requests and
//! sectors ([`IoStats`](zcore_drivers::scheme::IoStats)); merging and time are
//! not measured and read 0, which every reader takes as "not known" (a rate
//! of sectors over a reader's own interval is what a throughput graph needs).
//! Partitions are counted in their disk and get no line of their own.

use alloc::{string::String, vec::Vec};
use core::fmt::Write as _;
use zcore_drivers::scheme::IoSnapshot;

/// The file, from `(minor, name, counts)` per disk.
pub(super) fn diskstats_text(disks: &[(usize, String, IoSnapshot)]) -> String {
    let mut s = String::new();
    for (minor, name, io) in disks {
        let _ = writeln!(
            s,
            "{:>4} {:>7} {} {} 0 {} 0 {} 0 {} 0 0 0 0 0 0 0 0 0 0",
            // The major `/dev`'s node carries (`BlockDev::metadata`).
            crate::fs::devfs::blockdev::block_major(name),
            minor,
            name,
            io.reads,
            io.read_sectors,
            io.writes,
            io.write_sectors
        );
    }
    s
}

/// `/proc/diskstats` now: every disk with a node, whose driver counts.
pub(super) fn proc_diskstats_content() -> String {
    let mut disks: Vec<(usize, String, IoSnapshot)> =
        crate::fs::devfs::blockhotplug::recorded_disks()
            .into_iter()
            .filter_map(|(block, name, minor)| Some((minor, name, block.io_stats()?)))
            .collect();
    disks.sort_by_key(|d| d.0);
    diskstats_text(&disks)
}

/// `/proc/partitions` from `(major, minor, sectors, name)` per disk or
/// partition: the size in 1 KiB blocks, under Linux's header.
pub(super) fn partitions_text(rows: &[(usize, usize, usize, String)]) -> String {
    let mut s = String::from("major minor  #blocks  name\n\n");
    for (major, minor, sectors, name) in rows {
        let _ = writeln!(s, "{:>4} {:>7} {:>10} {}", major, minor, sectors / 2, name);
    }
    s
}

/// `/proc/partitions` now: each disk with a node and its partitions, then
/// the loop devices with a size, as Linux skips a disk of capacity zero
/// (`show_partition`). `losetup -a` finds the used loop devices here.
pub(super) fn proc_partitions_content() -> String {
    use crate::fs::devfs::blockdev::{block_major, partition_node_name, MAX_PARTITIONS};
    let mut disks = crate::fs::devfs::blockhotplug::recorded_disks();
    disks.sort_by_key(|d| d.2);
    let devfs = crate::fs::DEVFS_ROOT.lock().clone();
    let mut rows = Vec::new();
    for (block, name, minor) in disks {
        let sectors = block.block_count();
        if sectors == 0 {
            continue;
        }
        rows.push((block_major(&name), minor, sectors, name.clone()));
        let Some(root) = devfs.as_ref() else { continue };
        for n in 1..=MAX_PARTITIONS {
            let part = partition_node_name(&name, n);
            if let Ok(md) = rcore_fs::vfs::INode::find(&**root, &part).and_then(|i| i.metadata()) {
                rows.push((block_major(&name), minor + n, md.size / 512, part));
            }
        }
    }
    for dev in crate::fs::loopdev::devices() {
        use zcore_drivers::scheme::BlockScheme;
        let sectors = dev.block_count();
        if sectors > 0 {
            rows.push((
                crate::fs::loopdev::LOOP_MAJOR,
                dev.index(),
                sectors,
                String::from(dev.node_name()),
            ));
        }
    }
    for dev in crate::fs::dm::devices() {
        use zcore_drivers::scheme::BlockScheme;
        let sectors = dev.block_count();
        if sectors > 0 {
            rows.push((
                crate::fs::dm::DM_MAJOR,
                dev.minor(),
                sectors,
                String::from(dev.node_name()),
            ));
        }
    }
    partitions_text(&rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partitions_reads_as_linux_prints_it() {
        let text = partitions_text(&[
            (7, 0, 524288, "loop0".into()),
            (259, 1, 2048, "nvme0n1p1".into()),
        ]);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "major minor  #blocks  name");
        assert_eq!(lines[1], "");
        let f: Vec<&str> = lines[2].split_whitespace().collect();
        assert_eq!(f, ["7", "0", "262144", "loop0"]);
        assert_eq!(lines[3].split_whitespace().nth(2), Some("1024"));
    }

    #[test]
    fn a_line_has_the_twenty_fields_of_linux_5_5() {
        let io = IoSnapshot {
            reads: 1520,
            read_sectors: 98144,
            writes: 311,
            write_sectors: 6040,
        };
        let text = diskstats_text(&[
            (0, "sda".into(), io),
            (16, "nvme0n1".into(), IoSnapshot::default()),
        ]);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let f: Vec<&str> = lines[0].split_whitespace().collect();
        assert_eq!(f.len(), 20);
        // `Documentation/admin-guide/devices.txt`: 8 is the SCSI disk
        // major (`sd*`, SATA and USB disks too); 3 is the first IDE disk,
        // `hda`. NVMe namespaces are 259, `blkext`.
        assert_eq!((f[0], f[1], f[2]), ("8", "0", "sda"));
        assert_eq!((f[3], f[5], f[7], f[9]), ("1520", "98144", "311", "6040"));
        let g: Vec<&str> = lines[1].split_whitespace().collect();
        assert_eq!((g[0], g[1], g[2]), ("259", "16", "nvme0n1"));
    }

    #[test]
    fn no_disks_is_an_empty_file() {
        assert_eq!(diskstats_text(&[]), "");
    }
}
