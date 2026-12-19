#[macro_use]
extern crate thiserror;

pub extern crate mnt;

pub mod codec;

mod task;

pub use self::task::{Progress, process};

use anyhow::Context;
use as_result::MapResult;
use futures::prelude::*;
use mnt::MountEntry;
use std::{
    fs::{File, OpenOptions, canonicalize},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{FileTypeExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    process::Command,
};
use usb_disk_probe::stream::UsbDiskProbe;

/// ECLIPSE OS FORK: the directory `usb-disk-probe` reads, which that crate
/// does not export (its `DISK_DIR` is private).
const BY_PATH_DIR: &str = "/dev/disk/by-path/";

#[derive(Debug, Error)]
#[rustfmt::skip]
pub enum ImageError {
    #[error("image could not be opened: {}", why)]
    Open { why: io::Error },
    #[error("unable to get image metadata: {}", why)]
    Metadata { why: io::Error },
    #[error("image was not a file")]
    NotAFile,
    #[error("unable to read image: {}", why)]
    ReadError { why: io::Error },
    #[error("reached EOF prematurely")]
    Eof,
}

#[derive(Debug, Error)]
#[rustfmt::skip]
pub enum DiskError {
    #[error("failed to fetch devices from USB device stream: {}", _0)]
    DeviceStream(anyhow::Error),
    #[error("unable to open directory at '{}': {}", dir, why)]
    Directory { dir: &'static str, why: io::Error },
    #[error("writing to the device was killed")]
    Killed,
    #[error("unable to read directory entry at '{}': invalid UTF-8", dir.display())]
    UTF8 { dir: Box<Path> },
    #[error("unable to find disk '{}': {}", disk.display(), why)]
    NoDisk { disk: Box<Path>, why: io::Error },
    #[error("failed to unmount {}: {}", path.display(), why)]
    UnmountCommand { path: Box<Path>, why: io::Error },
    #[error("error using disk '{}': {} already mounted at {}", arg.display(), source_.display(), dest.display())]
    AlreadyMounted { arg: Box<Path>, source_: Box<Path>, dest: Box<Path> },
    #[error("'{}' is not a block device", arg.display())]
    NotABlock { arg: Box<Path> },
    #[error("unable to get metadata of disk '{}': {}", arg.display(), why)]
    Metadata { arg: Box<Path>, why: io::Error },
    #[error("unable to open disk '{}': {}", disk.display(), why)]
    Open { disk: Box<Path>, why: io::Error },
    #[error("error writing disk '{}': {}", disk.display(), why)]
    Write { disk: Box<Path>, why: io::Error },
    #[error("error writing disk '{}': reached EOF", disk.display())]
    WriteEOF { disk: Box<Path> },
    #[error("unable to flush disk '{}': {}", disk.display(), why)]
    Flush { disk: Box<Path>, why: io::Error },
    #[error("error seeking disk '{}': seeked to {} instead of 0", disk.display(), invalid)]
    SeekInvalid { disk: Box<Path>, invalid: u64 },
    #[error("error seeking disk '{}': {}", disk.display(), why)]
    Seek { disk: Box<Path>, why: io::Error },
    #[error("error verifying disk '{}': {}", disk.display(), why)]
    Verify { disk: Box<Path>, why: io::Error },
    #[error("error verifying disk '{}': reached EOF", disk.display())]
    VerifyEOF { disk: Box<Path> },
    #[error("error verifying disk '{}': mismatch at {}:{}", disk.display(), x, y)]
    VerifyMismatch { disk: Box<Path>, x: usize, y: usize },
}

pub async fn usb_disk_devices(disks: &mut Vec<Box<Path>>) -> anyhow::Result<()> {
    let mut stream = UsbDiskProbe::new().await.context("failed to create USB disk probe")?;

    while let Some(device_result) = stream.next().await {
        match device_result {
            Ok(disk) => disks.push(PathBuf::from(&*disk).into_boxed_path()),
            Err(why) => {
                eprintln!("failed to reach device path: {}", why);
            }
        }
    }

    Ok(())
}

/// Stores all discovered USB disk paths into the supplied `disks` vector.
///
/// ECLIPSE OS FORK: this used to be [`usb_disk_devices`] under
/// `block_on`, and `--all` PANICKED with it on every system:
/// `UsbDiskProbe` reads the directory through `tokio::fs`, whose blocking
/// pool asks for a tokio runtime (`requires the `rt` Tokio feature flag`),
/// and this binary has none -- `futures::executor` is not one. The async
/// probe stays for the UI, which does run on tokio; the command line walks
/// the same directory with `std::fs` and the same filter.
pub fn get_disk_args(disks: &mut Vec<Box<Path>>) -> Result<(), DiskError> {
    usb_disk_devices_blocking(disks).map_err(DiskError::DeviceStream)
}

/// ECLIPSE OS FORK: [`usb_disk_devices`] without an async runtime.
///
/// `/dev/disk/by-path` is made by udev. A system with no udev -- Eclipse OS,
/// whose kernel makes the nodes in `/dev` itself -- has no such directory,
/// and an installer image is often up with none of it running yet, so the
/// directory can also be there and name no stick. Either way the disks are
/// asked for by [`removable_disks_from_sysfs`] instead.
pub fn usb_disk_devices_blocking(disks: &mut Vec<Box<Path>>) -> anyhow::Result<()> {
    let by_path = Path::new(BY_PATH_DIR);
    if by_path.is_dir() {
        let entries = by_path
            .read_dir()
            .with_context(|| format!("unable to read {}", by_path.display()))?;
        let mut found = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(why) => {
                    eprintln!("failed to reach device path: {}", why);
                    continue;
                }
            };
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            // The filter of `usb_disk_probe::stream::is_usb`: a USB disk's
            // whole-disk link, not a partition of it (`-part1`).
            if name.starts_with("pci-") && name.contains("-usb-") && name.ends_with("-0:0:0:0") {
                found.push(entry.path().into_boxed_path());
            }
        }
        found.sort();
        if !found.is_empty() {
            disks.extend(found);
            return Ok(());
        }
    }

    removable_disks_from_sysfs(disks)
}

/// ECLIPSE OS FORK: the disks of `/sys/block` whose `removable` is 1, which
/// is how a USB stick tells itself from a fixed disk when there are no
/// `by-path` links to filter (`lsblk -o RM` reads the same file).
///
/// A disk with no size is left out: that is an empty card reader, which
/// `by-path` lists too and which has nothing to flash.
///
/// Beside the links and not in place of them: where udev runs they are the
/// better answer, because they name the bus, so a removable disk that is
/// not USB (an eSATA dock, an optical drive) is not taken for a stick.
pub fn removable_disks_from_sysfs(disks: &mut Vec<Box<Path>>) -> anyhow::Result<()> {
    let dir = Path::new("/sys/block");
    let entries = dir
        .read_dir()
        .with_context(|| format!("unable to read {}", dir.display()))?;
    let mut found = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(why) => {
                eprintln!("failed to reach a disk of /sys/block: {}", why);
                continue;
            }
        };
        let at = entry.path();
        let removable = std::fs::read_to_string(at.join("removable"))
            .map(|s| s.trim() == "1")
            .unwrap_or(false);
        if !removable {
            continue;
        }
        let sectors = std::fs::read_to_string(at.join("size"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        if sectors == 0 {
            continue;
        }
        let node = Path::new("/dev").join(entry.file_name());
        if node.exists() {
            found.push(node.into_boxed_path());
        }
    }
    found.sort();
    disks.extend(found);

    Ok(())
}

pub fn disks_from_args<D: Iterator<Item = Box<Path>>>(
    disk_args: D,
    mounts: &[MountEntry],
    unmount: bool,
) -> Result<Vec<(Box<Path>, File)>, DiskError> {
    let mut disks = Vec::new();

    for disk_arg in disk_args {
        let canonical_path = canonicalize(&disk_arg)
            .map_err(|why| DiskError::NoDisk { disk: disk_arg.clone(), why })?;

        for mount in mounts {
            if mount.spec.as_bytes().starts_with(canonical_path.as_os_str().as_bytes()) {
                if unmount {
                    eprintln!(
                        "unmounting '{}': {:?} is mounted at {:?}",
                        disk_arg.display(),
                        mount.spec,
                        mount.file
                    );

                    Command::new("umount").arg(&mount.spec).status().map_result().map_err(
                        |why| DiskError::UnmountCommand {
                            path: PathBuf::from(&mount.spec).into_boxed_path(),
                            why,
                        },
                    )?;
                } else {
                    return Err(DiskError::AlreadyMounted {
                        arg: disk_arg,
                        source_: PathBuf::from(&mount.spec).into_boxed_path(),
                        dest: mount.file.clone().into_boxed_path(),
                    });
                }
            }
        }

        let metadata = canonical_path
            .metadata()
            .map_err(|why| DiskError::Metadata { arg: disk_arg.clone(), why })?;

        if !metadata.file_type().is_block_device() {
            return Err(DiskError::NotABlock { arg: disk_arg });
        }

        let disk = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_DIRECT)
            .open(&canonical_path)
            .map_err(|why| DiskError::Open { disk: disk_arg, why })?;

        disks.push((canonical_path.into_boxed_path(), disk));
    }

    Ok(disks)
}
