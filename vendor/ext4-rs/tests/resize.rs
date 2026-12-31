#![cfg(feature = "std")]
//! A mounted volume grown as `resize2fs` asks it (`EXT4_IOC_RESIZE_FS`,
//! xfstests ext4/306): e2fsck finds it clean, the old files are as they
//! were and the new room takes writes. Skipped without e2fsprogs.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use ext4::device::{BlockDevice, FileDevice};
use ext4::{Ext4, FileKind};

fn have_progs() -> bool {
    ["mkfs.ext4", "e2fsck"]
        .iter()
        .all(|p| Command::new(p).arg("-V").output().is_ok())
}

struct Img(PathBuf);
impl Drop for Img {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn clock() -> (u64, u32) {
    (1_767_000_000, 0)
}

fn check(img: &Path) {
    let out = Command::new("e2fsck").arg("-fn").arg(img).output().unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "e2fsck -fn:\n{text}");
}

fn mount(img: &Path) -> Ext4 {
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(img)
        .unwrap();
    let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open(f).unwrap());
    let mut fs = Ext4::mount(dev, false).unwrap();
    fs.set_clock(clock);
    fs
}

/// Make a volume of `blocks` blocks of `bs` in an image of `room` bytes,
/// fill it, grow it to `to` blocks and fill the new room.
fn grow(name: &str, args: &[&str], bs: u64, blocks: u64, to: u64) {
    if !have_progs() {
        return;
    }
    let p = std::env::temp_dir().join(format!("ext4-grow-{}-{name}.img", std::process::id()));
    let img = Img(p);
    fs::File::create(&img.0).unwrap().set_len(to * bs).unwrap();
    let out = Command::new("mkfs.ext4")
        .args(["-q", "-F", "-r", "1", "-b", &bs.to_string()])
        .args(args)
        .arg(&img.0)
        .arg(blocks.to_string())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let chunk = vec![5u8; 1 << 20];
    let fill = |fs: &mut Ext4, file: u64, mut at: u64| -> u64 {
        loop {
            match fs.write(file, at, &chunk) {
                Ok(n) => at += n as u64,
                Err(_) => return at,
            }
        }
    };
    let (before, after);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        let a = fs
            .create_as(root, "a", FileKind::Regular, 0o644, 0, 0, 0)
            .unwrap();
        before = fill(&mut fs, a, 0);
        let st = fs.fsinfo();
        fs.grow(to).unwrap();
        let grown = fs.fsinfo();
        assert!(grown.blocks > st.blocks, "{st:?} -> {grown:?}");
        assert!(grown.free_blocks > st.free_blocks);
        // Files go into the new groups too.
        let b = fs
            .create_as(root, "b", FileKind::Regular, 0o644, 0, 0, 0)
            .unwrap();
        for k in 0..20 {
            let d = fs
                .create_as(root, &format!("d{k}"), FileKind::Dir, 0o755, 0, 0, 0)
                .unwrap();
            if let Err(e) = fs.create_as(d, "f", FileKind::Regular, 0o644, 0, 0, 0) {
                panic!("{k}: {e:?} {:?}", fs.fsinfo());
            }
        }
        after = fill(&mut fs, b, 0);
        assert!(
            after > (to - blocks) * bs / 2,
            "only {after} bytes in the new room"
        );
        fs.sync().unwrap();
    }
    check(&img.0);
    let mut fs = mount(&img.0);
    let root = fs.root_ino();
    for (name, size) in [("a", before), ("b", after)] {
        let f = fs.lookup(root, name).unwrap();
        assert_eq!(fs.stat(f).unwrap().size, size);
        let mut got = vec![0u8; 4096];
        fs.read(f, size - 4096, &mut got).unwrap();
        assert!(got.iter().all(|&v| v == 5));
    }
}

#[test]
fn a_full_ext4_volume_doubles() {
    grow("ext4", &[], 4096, 131072, 262144);
}

#[test]
fn the_last_group_is_filled_out_then_groups_follow() {
    grow("partial", &[], 4096, 100000, 200000);
}

#[test]
fn a_volume_without_extents_or_64bit_grows() {
    grow("ind", &["-O", "^extents,^64bit"], 4096, 131072, 262144);
}

#[test]
fn small_blocks_grow_within_the_descriptor_block() {
    grow("1k", &["-O", "^64bit"], 1024, 32768, 65536);
}
