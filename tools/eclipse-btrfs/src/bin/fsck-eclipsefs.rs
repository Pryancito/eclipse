//! `fsck.eclipsefs [-n | -y | -a | -p] [-f] [-v] DEVICE`: check the
//! EclipseFS on `DEVICE` (an image file or a block device), and repair it
//! when asked.
//!
//! A check mounts the filesystem read-only and changes nothing: it walks
//! every tree, every inode and every block (`EclipseFS::check`) and then
//! reads every tree node and data block back and verifies its checksum
//! (`EclipseFS::scrub`). `-y`, `-a` and `-p` repair instead
//! (`EclipseFS::repair`, which goes through normal commits, so a crash in
//! the middle leaves a filesystem to repair again). With none of them it
//! only checks, as `-n`. `-f` and `-v` are taken for the callers that pass
//! them (`fsck -f`, xfstests); `-v` also prints what was counted.
//!
//! Exit status, as `fsck(8)` gives it: 0 clean, 1 errors corrected,
//! 4 errors left uncorrected, 8 operational error (the device could not be
//! read, or holds no EclipseFS), 16 usage error.

use btrfsserve::progs::{error_text, Device};
use eclipsefs::{EclipseFS, Error};
use std::path::PathBuf;
use std::process::exit;
use std::sync::Arc;

const USAGE: &str = "usage: fsck.eclipsefs [-n | -y | -a | -p] [-f] [-v] DEVICE";

const CLEAN: i32 = 0;
const CORRECTED: i32 = 1;
const UNCORRECTED: i32 = 4;
const OPERATIONAL: i32 = 8;
const USAGE_ERROR: i32 = 16;

fn main() {
    let mut repair = false;
    let mut verbose = false;
    let mut dev_path = None;
    for a in std::env::args().skip(1) {
        match a.as_str() {
            "-n" => repair = false,
            "-y" | "-a" | "-p" => repair = true,
            "-f" | "-t" => {}
            "-v" => verbose = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                exit(CLEAN);
            }
            // e2fsck-style flags glued together (`-fy`, `-fn`).
            s if s.starts_with('-')
                && s.len() > 2
                && s[1..].bytes().all(|b| b"nyapfv".contains(&b)) =>
            {
                for b in s[1..].bytes() {
                    match b {
                        b'n' => repair = false,
                        b'y' | b'a' | b'p' => repair = true,
                        b'v' => verbose = true,
                        _ => {}
                    }
                }
            }
            s if s.starts_with('-') => {
                eprintln!("fsck.eclipsefs: unknown option {s}\n{USAGE}");
                exit(USAGE_ERROR);
            }
            _ if dev_path.is_some() => {
                eprintln!("{USAGE}");
                exit(USAGE_ERROR);
            }
            _ => dev_path = Some(PathBuf::from(a)),
        }
    }
    let Some(dev_path) = dev_path else {
        eprintln!("{USAGE}");
        exit(USAGE_ERROR);
    };
    let name = dev_path.display().to_string();
    let dev = match Device::open(&dev_path, repair) {
        Ok(d) => Arc::new(d),
        Err(e) => {
            eprintln!("fsck.eclipsefs: {name}: {e}");
            exit(OPERATIONAL);
        }
    };
    exit(run(&name, dev, repair, verbose));
}

fn run(name: &str, dev: Arc<Device>, repair: bool, verbose: bool) -> i32 {
    let mut fs = match EclipseFS::mount(dev, !repair) {
        Ok(fs) => fs,
        Err(e @ (Error::Io | Error::BadSuperblock)) => {
            eprintln!("fsck.eclipsefs: {name}: {}", error_text(&e));
            return OPERATIONAL;
        }
        Err(e) => {
            // It is EclipseFS (the superblock read), but it does not mount:
            // nothing here can repair what keeps it from mounting.
            eprintln!("fsck.eclipsefs: {name}: does not mount: {}", error_text(&e));
            return UNCORRECTED;
        }
    };
    if repair {
        let r = match fs.repair() {
            Ok(r) => r,
            Err(e) => {
                eprintln!("fsck.eclipsefs: {name}: repair failed: {}", error_text(&e));
                return UNCORRECTED;
            }
        };
        if let Err(e) = fs.sync() {
            eprintln!(
                "fsck.eclipsefs: {name}: writing the repair failed: {}",
                error_text(&e)
            );
            return UNCORRECTED;
        }
        let fixed = r.scrub.repaired
            + r.refcounts_fixed
            + r.bitmap_blocks_fixed
            + r.items_removed
            + r.entries_removed
            + r.entries_fixed
            + r.inodes_fixed
            + r.lost_found
            + r.csums_dropped
            + r.csums_added;
        if verbose || fixed > 0 {
            println!("{name}: repair: {r:?}");
        }
        let left = r.unrepaired > 0 || r.still_damaged.is_some() || !r.scrub.is_clean();
        if left {
            eprintln!(
                "fsck.eclipsefs: {name}: damage left: {} unrepaired, {}, {} bad nodes, {} bad data blocks",
                r.unrepaired,
                r.still_damaged.unwrap_or("check clean"),
                r.scrub.bad_tree_nodes.len(),
                r.scrub.bad_data_blocks.len()
            );
            return UNCORRECTED;
        }
        println!(
            "{name}: clean{}",
            if fixed > 0 { " after repair" } else { "" }
        );
        return if fixed > 0 { CORRECTED } else { CLEAN };
    }
    let report = match fs.check() {
        Ok(r) => r,
        Err(e) => {
            println!("{name}: {}", error_text(&e));
            return UNCORRECTED;
        }
    };
    let scrub = match fs.scrub() {
        Ok(s) => s,
        Err(e) => {
            println!("{name}: scrub: {}", error_text(&e));
            return UNCORRECTED;
        }
    };
    if !scrub.is_clean() {
        println!(
            "{name}: checksums wrong in {} tree nodes {:?} and {} data blocks {:?}",
            scrub.bad_tree_nodes.len(),
            &scrub.bad_tree_nodes[..scrub.bad_tree_nodes.len().min(16)],
            scrub.bad_data_blocks.len(),
            &scrub.bad_data_blocks[..scrub.bad_data_blocks.len().min(16)]
        );
        return UNCORRECTED;
    }
    if verbose {
        println!(
            "{name}: clean, {} inodes, {} directories, {} blocks in use, {} tree nodes and {} data blocks read",
            report.inodes, report.directories, report.blocks_used, scrub.tree_nodes, scrub.data_blocks
        );
    } else {
        println!(
            "{name}: clean, {} inodes, {} blocks in use",
            report.inodes, report.blocks_used
        );
    }
    CLEAN
}
