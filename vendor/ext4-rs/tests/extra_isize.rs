#![cfg(feature = "std")]
//! An inode with less room for the newer fields than the volume now
//! wants grows when it is next written, its attributes moved out to its
//! block as needed, or to the least the volume accepts, or not at all
//! (xfstests ext4/022). Skipped without e2fsprogs.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use ext4::device::{BlockDevice, FileDevice};
use ext4::{Ext4, FileKind};

fn clock() -> (u64, u32) {
    (1_767_000_000, 0)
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

fn debugfs(img: &Path, cmd: &str, write: bool) -> String {
    let mut c = Command::new("debugfs");
    if write {
        c.arg("-w");
    }
    let out = c.args(["-R", cmd]).arg(img).output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn extra_isize(img: &Path, name: &str) -> u32 {
    let st = debugfs(img, &format!("stat {name}"), false);
    let line = st
        .lines()
        .find(|l| l.starts_with("Size of extra inode fields:"))
        .unwrap_or_else(|| panic!("{st}"));
    line.rsplit(' ').next().unwrap().trim().parse().unwrap()
}

#[test]
fn inodes_grow_to_the_extra_size_the_volume_wants() {
    if Command::new("debugfs").arg("-V").output().is_err() {
        return;
    }
    let p = std::env::temp_dir().join(format!("ext4-isize-{}.img", std::process::id()));
    fs::File::create(&p).unwrap().set_len(64 << 20).unwrap();
    let ok = Command::new("mkfs.ext4")
        .args(["-q", "-F", "-r", "1", "-I", "1024", "-b", "4096"])
        .arg(&p)
        .status()
        .unwrap()
        .success();
    assert!(ok);
    // 256 bytes for attributes in the inode, as the test leaves.
    let (want, block_space) = (1024 - 128 - 256, 4096 - 36);
    debugfs(&p, &format!("ssv want_extra_isize {want}"), true);
    debugfs(&p, &format!("ssv min_extra_isize {want}"), true);
    // name, attributes: in the inode only, almost full, and with the
    // block almost full and full.
    let files = [
        ("couple", 4usize),
        ("almost_full", 10),
        ("block_almost_full", 10 + (block_space - 16) / 24),
        ("block_full", 10 + block_space / 24),
    ];
    {
        let mut fs = mount(&p);
        let root = fs.root_ino();
        for (name, n) in files {
            let f = fs
                .create_as(root, name, FileKind::Regular, 0o644, 0, 0, 0)
                .unwrap();
            for i in 0..n {
                fs.xattr_set(f, 1, format!("{i}").as_bytes(), Some(b"aa"), 0)
                    .unwrap_or_else(|e| panic!("{name} {i}: {e:?}"));
            }
        }
        fs.sync().unwrap();
    }
    debugfs(&p, &format!("ssv want_extra_isize {}", want + 80), true);
    debugfs(&p, &format!("ssv min_extra_isize {}", want + 16), true);
    {
        let mut fs = mount(&p);
        let root = fs.root_ino();
        for (name, n) in files {
            let f = fs.lookup(root, name).unwrap();
            fs.write(f, 0, b"aaaa\n").unwrap();
            fs.sync().unwrap();
            let names = fs.xattr_list(f).unwrap();
            assert_eq!(names.len(), n, "{name}: attributes kept");
        }
    }
    let got: Vec<u32> = files.iter().map(|(n, _)| extra_isize(&p, n)).collect();
    let (w, m) = (want as u32 + 80, want as u32 + 16);
    assert_eq!(got, [w, w, m, want as u32]);
    let out = Command::new("e2fsck").arg("-fn").arg(&p).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let _ = fs::remove_file(&p);
}
