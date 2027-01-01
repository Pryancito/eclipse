//! `mkfs.eclipsefs [-f] [-q] [-L LABEL] [-U UUID] [-b 4096] DEVICE [SIZE]`:
//! make an empty EclipseFS on `DEVICE` (an image file or a block device),
//! as the installer and `make image` do (`eclipsefs::mkfs::format`).
//!
//! SIZE, if given, uses only the start of the device: a number of KiB, as
//! `mkfs.ext4` takes it, or bytes with a suffix k, m, g, t. A device that
//! already holds a filesystem (EclipseFS, ext2/3/4, btrfs, xfs, ntfs, vfat
//! or swap) is left alone unless `-f` is given, as `mkfs.xfs` and
//! `mkfs.btrfs` do (generic/740); `-q` prints nothing on success. Exit
//! status: 0 done, 1 bad arguments, a filesystem in the way, or the device
//! could not be formatted.

use btrfsserve::progs::{
    device_head, error_text, existing_filesystem, parse_size, parse_uuid, random_uuid, Device,
};
use eclipsefs::device::BlockDevice;
use eclipsefs::format::BLOCK_SIZE;
use eclipsefs::mkfs::{self, MkfsOptions};
use eclipsefs::EclipseFS;
use std::path::PathBuf;
use std::process::exit;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const USAGE: &str = "usage: mkfs.eclipsefs [-f] [-q] [-L LABEL] [-U UUID] [-b 4096] DEVICE [SIZE]";

fn fail(msg: &str) -> ! {
    eprintln!("mkfs.eclipsefs: {msg}");
    exit(1)
}

fn main() {
    let mut label = String::new();
    let mut uuid = None;
    let mut quiet = false;
    let mut force = false;
    let mut pos = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = |name: &str| {
            args.next()
                .unwrap_or_else(|| fail(&format!("{name} needs a value\n{USAGE}")))
        };
        match a.as_str() {
            "-f" | "--force" => force = true,
            "-q" | "--quiet" => quiet = true,
            "-L" | "--label" => label = value("-L"),
            "-U" | "--uuid" => {
                let v = value("-U");
                uuid = Some(parse_uuid(&v).unwrap_or_else(|| fail(&format!("bad UUID {v}"))));
            }
            "-b" | "--block-size" => {
                let v = value("-b");
                if v.parse::<u64>().ok() != Some(BLOCK_SIZE) {
                    fail(&format!("EclipseFS blocks are {BLOCK_SIZE} bytes, not {v}"));
                }
            }
            "-V" | "--version" => {
                println!("mkfs.eclipsefs (EclipseFS format v0.4)");
                return;
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return;
            }
            "--" => pos.extend(args.by_ref()),
            s if s.starts_with('-') && s.len() > 1 => fail(&format!("unknown option {s}\n{USAGE}")),
            _ => pos.push(a),
        }
    }
    let (dev_path, size) = match pos.as_slice() {
        [d] => (PathBuf::from(d), None),
        [d, s] => (
            PathBuf::from(d),
            Some(parse_size(s).unwrap_or_else(|| fail(&format!("bad size {s}")))),
        ),
        _ => fail(USAGE),
    };
    if label.len() >= 64 {
        fail("the label is 63 bytes at most");
    }
    let mut dev = Device::open(&dev_path, true)
        .unwrap_or_else(|e| fail(&format!("{}: {e}", dev_path.display())));
    if let Some(size) = size {
        if !dev.limit(size) {
            fail(&format!(
                "{}: size {size} is past the end of the device ({} bytes)",
                dev_path.display(),
                dev.size()
            ));
        }
    }
    if !force {
        let head = device_head(&dev).unwrap_or_else(|e| {
            fail(&format!(
                "{}: cannot read it to see what it holds ({}); use -f to format it anyway",
                dev_path.display(),
                error_text(&e)
            ))
        });
        if let Some(fs) = existing_filesystem(&head) {
            fail(&format!(
                "{} already holds a filesystem ({fs}); use -f to overwrite it",
                dev_path.display()
            ));
        }
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let fsid = uuid.unwrap_or_else(random_uuid);
    let opts = MkfsOptions {
        label: label.clone(),
        fsid,
        chunk_uuid: random_uuid(),
        dev_uuid: random_uuid(),
        subvol_uuid: random_uuid(),
        now: (now.as_secs(), now.subsec_nanos()),
    };
    let dev: Arc<Device> = Arc::new(dev);
    if let Err(e) = mkfs::format(&*dev, &opts) {
        fail(&format!("{}: {}", dev_path.display(), error_text(&e)));
    }
    if let Err(e) = dev.sync() {
        fail(&format!("{}: {}", dev_path.display(), error_text(&e)));
    }
    // What was written must mount and pass its own check, or it is not a
    // filesystem to hand to anyone.
    let checked = EclipseFS::mount(dev.clone(), true).and_then(|mut fs| fs.check());
    let report = match checked {
        Ok(r) => r,
        Err(e) => fail(&format!(
            "{}: the new filesystem does not check: {}",
            dev_path.display(),
            error_text(&e)
        )),
    };
    if !quiet {
        let u: String = fsid.iter().map(|b| format!("{b:02x}")).collect();
        println!(
            "EclipseFS on {}: {} MiB, {} blocks of {BLOCK_SIZE} bytes, {} in use, label '{label}', UUID {}-{}-{}-{}-{}",
            dev_path.display(),
            dev.size() >> 20,
            dev.size() / BLOCK_SIZE,
            report.blocks_used,
            &u[0..8],
            &u[8..12],
            &u[12..16],
            &u[16..20],
            &u[20..32]
        );
    }
}
