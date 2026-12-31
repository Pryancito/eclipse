#![cfg(feature = "std")]
//! Disk quota kept as Linux keeps it: what `e2fsck` counts on a volume with
//! hidden quota files (`-O quota`) must be what the files say after every
//! kind of change, and the limits stop what they must, where they must.
//!
//! Skipped when e2fsprogs is not installed.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use ext4::device::{BlockDevice, FileDevice};
use ext4::quota::*;
use ext4::{Error, Ext4, FileKind};

fn have_progs() -> bool {
    Command::new("mkfs.ext4").arg("-V").output().is_ok()
        && Command::new("e2fsck").arg("-V").output().is_ok()
}

struct Img(PathBuf);
impl Drop for Img {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn mkfs(name: &str, mib: u64, args: &[&str]) -> Img {
    let p = std::env::temp_dir().join(format!("ext4-quota-{}-{}.img", std::process::id(), name));
    let f = fs::File::create(&p).unwrap();
    f.set_len(mib << 20).unwrap();
    drop(f);
    let out = Command::new("mkfs.ext4")
        .arg("-q")
        .arg("-F")
        .args(args)
        .arg(&p)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "mkfs.ext4: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Img(p)
}

fn clock() -> (u64, u32) {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    (d.as_secs(), d.subsec_nanos())
}

fn root_may() -> bool {
    true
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

/// `e2fsck -fn`, which recounts every id's usage and compares it with the
/// quota files ("Update quota info for quota type N?").
fn check(img: &Path) {
    let out = Command::new("e2fsck").arg("-fn").arg(img).output().unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "e2fsck -fn:\n{text}");
}

fn new_file(fs: &mut Ext4, dir: u64, name: &str, uid: u32, gid: u32) -> u64 {
    fs.create_as(dir, name, FileKind::Regular, 0o644, 0, uid, gid)
        .unwrap()
}

#[test]
fn hidden_quota_counts_what_e2fsck_counts() {
    if !have_progs() {
        return;
    }
    let img = mkfs(
        "count",
        64,
        &[
            "-O",
            "quota,project",
            "-I",
            "256",
            "-E",
            "quotatype=usrquota:grpquota:prjquota",
        ],
    );
    {
        let mut fs = mount(&img.0);
        assert!(fs
            .quota_state(USRQUOTA)
            .is_some_and(|s| s.sysfile && !s.limits));
        assert!(fs.quota_state(PRJQUOTA).is_some());
        let root = fs.root_ino();
        let d = fs
            .create_as(root, "d", FileKind::Dir, 0o755, 0, 1000, 100)
            .unwrap();
        for k in 0..300u32 {
            // Many ids: entries in several data blocks, tree blocks made.
            let f = new_file(&mut fs, d, &format!("f{k}"), 2000 + k * 7, 3000 + k);
            fs.write(f, 0, &vec![7u8; (k as usize % 5) * 4096 + 1])
                .unwrap();
        }
        let a = new_file(&mut fs, root, "a", 1000, 100);
        fs.write(a, 0, &vec![1u8; 1 << 20]).unwrap();
        fs.fallocate(a, 4 << 20, 1 << 20, false).unwrap();
        fs.punch_hole(a, 0, 64 << 10).unwrap();
        fs.xattr_set(a, 1, b"big", Some(&vec![9u8; 3000]), 0)
            .unwrap();
        fs.set_attr(a, None, Some(1001), Some(101), None, None)
            .unwrap();
        fs.set_projid(a, 42).unwrap();
        let b = new_file(&mut fs, root, "b", 1001, 101);
        fs.write(b, 0, &vec![2u8; 70_000]).unwrap();
        fs.truncate(b, 5000).unwrap();
        fs.symlink(root, "s", &[b'x'; 200]).unwrap();
        for k in (0..300u32).step_by(2) {
            fs.unlink(d, &format!("f{k}")).unwrap();
        }
        fs.sync().unwrap();
        let u = fs.quota_get(USRQUOTA, 1001).unwrap();
        assert_eq!(u.curinodes, 2);
        assert!(u.curspace >= (1 << 20) - (64 << 10));
        let mut ids = Vec::new();
        let mut at = 0;
        while let Some(id) = fs.quota_next_id(USRQUOTA, at).unwrap() {
            ids.push(id);
            at = id + 1;
        }
        assert!(ids.windows(2).all(|w| w[0] < w[1]));
        assert!(ids.contains(&0) && ids.contains(&1001) && ids.contains(&(2000 + 7)));
        assert!(
            !ids.contains(&2000),
            "an id with nothing left leaves the file"
        );
    }
    check(&img.0);
    // Mounted again, the counts go on from what the files say.
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        fs.unlink(root, "a").unwrap();
        fs.sync().unwrap();
        assert_eq!(fs.quota_get(USRQUOTA, 1001).unwrap().curinodes, 1);
        assert_eq!(fs.quota_get(PRJQUOTA, 42).unwrap(), Dqblk::default());
    }
    check(&img.0);
}

#[test]
fn limits_stop_writes_and_creates_where_linux_does() {
    if !have_progs() {
        return;
    }
    let img = mkfs("limits", 64, &["-O", "quota", "-b", "4096"]);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        fs.quota_enforce(USRQUOTA, true).unwrap();
        assert_eq!(fs.quota_enforce(USRQUOTA, true), Err(Error::Exists));
        let lim = Dqblk {
            bhardlimit: 100 << 10,
            ihardlimit: 3,
            ..Default::default()
        };
        fs.quota_set(USRQUOTA, 500, QC_SPC_HARD | QC_INO_HARD, &lim)
            .unwrap();
        let f = new_file(&mut fs, root, "f", 500, 500);
        // 25 blocks of 4 KiB fit in 100 KiB: a short write, then EDQUOT.
        assert_eq!(fs.write(f, 0, &vec![1u8; 200 << 10]).unwrap(), 100 << 10);
        assert_eq!(fs.write(f, 100 << 10, b"more"), Err(Error::QuotaExceeded));
        // Over blocks it has, a write takes nothing more.
        assert_eq!(fs.write(f, 0, b"rewrite").unwrap(), 7);
        assert_eq!(
            fs.fallocate(f, 1 << 20, 4096, false),
            Err(Error::QuotaExceeded)
        );
        // A symlink whose target needs a block it may not have fails whole,
        // as the kernel makes it (the inode, then the target, then the
        // unlink on failure): nothing of it is left for e2fsck.
        let s = fs
            .create_as(root, "s", FileKind::Symlink, 0o777, 0, 500, 500)
            .unwrap();
        assert_eq!(
            fs.write_symlink(s, 0, &[b'z'; 300]),
            Err(Error::QuotaExceeded)
        );
        fs.unlink(root, "s").unwrap();
        assert_eq!(fs.quota_get(USRQUOTA, 500).unwrap().curinodes, 1);
        new_file(&mut fs, root, "g", 500, 500);
        new_file(&mut fs, root, "h", 500, 500);
        assert_eq!(
            fs.create_as(root, "i", FileKind::Regular, 0o644, 0, 500, 500),
            Err(Error::QuotaExceeded)
        );
        // chown into a full quota is refused; root's are not counted.
        let r = new_file(&mut fs, root, "r", 0, 0);
        fs.write(r, 0, &[0u8; 8192]).unwrap();
        assert_eq!(
            fs.set_attr(r, None, Some(500), None, None, None),
            Err(Error::QuotaExceeded)
        );
        // Who may pass limits (CAP_SYS_RESOURCE) passes them.
        fs.set_quota_ignore(root_may);
        assert_eq!(fs.write(f, 100 << 10, b"more").unwrap(), 4);
        fs.set_attr(r, None, Some(500), None, None, None).unwrap();
        let u = fs.quota_get(USRQUOTA, 500).unwrap();
        assert_eq!(u.curinodes, 4);
        assert_eq!(u.curspace, (100 << 10) + 4096 + 8192);
        fs.sync().unwrap();
    }
    check(&img.0);
}

#[test]
fn soft_limits_start_the_grace_time() {
    if !have_progs() {
        return;
    }
    let img = mkfs("soft", 32, &["-O", "quota", "-b", "1024"]);
    let mut fs = mount(&img.0);
    let root = fs.root_ino();
    fs.quota_enforce(GRPQUOTA, true).unwrap();
    fs.quota_set_grace(GRPQUOTA, Some(3600), None).unwrap();
    let lim = Dqblk {
        bsoftlimit: 10 << 10,
        ..Default::default()
    };
    fs.quota_set(GRPQUOTA, 7, QC_SPC_SOFT, &lim).unwrap();
    let f = new_file(&mut fs, root, "f", 0, 7);
    fs.write(f, 0, &vec![1u8; 9 << 10]).unwrap();
    assert_eq!(fs.quota_get(GRPQUOTA, 7).unwrap().btime, 0);
    fs.write(f, 9 << 10, &vec![1u8; 4 << 10]).unwrap();
    let g = fs.quota_get(GRPQUOTA, 7).unwrap();
    assert!(
        g.btime > clock().0 as i64 + 3500,
        "grace started: {}",
        g.btime
    );
    // Past the grace time, the soft limit is a hard one.
    let gone = Dqblk {
        btime: 1,
        ..Default::default()
    };
    fs.quota_set(GRPQUOTA, 7, QC_SPC_TIMER, &gone).unwrap();
    assert_eq!(fs.write(f, 20 << 10, b"x"), Err(Error::QuotaExceeded));
    fs.truncate(f, 1024).unwrap();
    assert_eq!(fs.quota_get(GRPQUOTA, 7).unwrap().btime, 0);
    fs.write(f, 20 << 10, b"x").unwrap();
    fs.sync().unwrap();
    drop(fs);
    check(&img.0);
}

/// An empty quota file as `quotacheck` writes one: header, info, root.
fn empty_quota_file(t: usize, version: u32) -> Vec<u8> {
    let magic = [0xd9c0_1f11u32, 0xd9c0_1927, 0xd9c0_3f14][t];
    let mut f = vec![0u8; 2048];
    f[0..4].copy_from_slice(&magic.to_le_bytes());
    f[4..8].copy_from_slice(&version.to_le_bytes());
    f[8..12].copy_from_slice(&604800u32.to_le_bytes());
    f[12..16].copy_from_slice(&604800u32.to_le_bytes());
    f[20..24].copy_from_slice(&2u32.to_le_bytes());
    f
}

#[test]
fn quota_files_of_the_volume_in_both_formats() {
    if !have_progs() {
        return;
    }
    for (version, fmt) in [(0u32, QFMT_VFS_V0), (1, QFMT_VFS_V1)] {
        let img = mkfs(&format!("file{version}"), 32, &[]);
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        let q = new_file(&mut fs, root, "aquota.user", 0, 0);
        fs.write(q, 0, &empty_quota_file(USRQUOTA, version))
            .unwrap();
        assert_eq!(
            fs.quota_on(USRQUOTA, q, QFMT_VFS_V0 + QFMT_VFS_V1 - fmt),
            Err(Error::Invalid)
        );
        assert_eq!(
            fs.quota_on(GRPQUOTA, q, fmt),
            Err(Error::Invalid),
            "a user file is not a group one"
        );
        fs.quota_on(USRQUOTA, q, fmt).unwrap();
        assert_eq!(fs.quota_on(USRQUOTA, q, fmt), Err(Error::Busy));
        let st = fs.quota_state(USRQUOTA).unwrap();
        assert!(st.limits && !st.sysfile && st.format == fmt && st.ino == q);
        assert_ne!(fs.inode_flags(q).unwrap() & ext4::layout::FL_IMMUTABLE, 0);
        let lim = Dqblk {
            bhardlimit: 8 << 20,
            ihardlimit: 1000,
            ..Default::default()
        };
        for id in [1u32, 65_536, 70_000, 16_777_300] {
            fs.quota_set(USRQUOTA, id, QC_SPC_HARD | QC_INO_HARD, &lim)
                .unwrap();
            let f = new_file(&mut fs, root, &format!("u{id}"), id, 0);
            fs.write(f, 0, &[5u8; 3000]).unwrap();
        }
        if version == 0 {
            let big = Dqblk {
                ihardlimit: 1 << 33,
                ..Default::default()
            };
            assert_eq!(
                fs.quota_set(USRQUOTA, 1, QC_INO_HARD, &big),
                Err(Error::Range)
            );
        }
        // The quota file itself is charged to nobody, though it grew.
        let before = fs.quota_get(USRQUOTA, 0).unwrap();
        assert_eq!(before, Dqblk::default());
        fs.quota_off(USRQUOTA).unwrap();
        assert_eq!(fs.inode_flags(q).unwrap() & ext4::layout::FL_IMMUTABLE, 0);
        assert!(fs.quota_state(USRQUOTA).is_none());
        // On again, what was written is read back from the file.
        fs.quota_on(USRQUOTA, q, fmt).unwrap();
        for id in [1u32, 65_536, 70_000, 16_777_300] {
            let d = fs.quota_get(USRQUOTA, id).unwrap();
            assert_eq!(
                (d.curinodes, d.ihardlimit, d.bhardlimit),
                (1, 1000, 8 << 20),
                "id {id}"
            );
            assert_eq!(d.curspace, fs.block_size() as u64);
        }
        let mut at = 0;
        let mut ids = Vec::new();
        while let Some(id) = fs.quota_next_id(USRQUOTA, at).unwrap() {
            ids.push(id);
            at = id + 1;
        }
        assert_eq!(ids, [1, 65_536, 70_000, 16_777_300]);
        // Limits taken away and nothing used: out of the file.
        for id in [1u32, 65_536, 70_000, 16_777_300] {
            fs.unlink(root, &format!("u{id}")).unwrap();
            fs.quota_set(USRQUOTA, id, QC_SPC_HARD | QC_INO_HARD, &Dqblk::default())
                .unwrap();
        }
        assert_eq!(fs.quota_next_id(USRQUOTA, 0).unwrap(), None);
        fs.quota_off(USRQUOTA).unwrap();
        fs.sync().unwrap();
        drop(fs);
        check(&img.0);
    }
}

/// Thousands of changes of every kind, in a random order, among a few
/// owners and groups (fsstress does this under generic/232 and 233): what
/// `e2fsck` counts is still what the quota files say.
#[test]
fn random_changes_keep_the_counts_e2fsck_makes() {
    if !have_progs() {
        return;
    }
    for seed in [1u64, 7, 1234] {
        let img = mkfs(
            &format!("rand{seed}"),
            96,
            &[
                "-O",
                "quota,project",
                "-I",
                "256",
                "-E",
                "quotatype=usrquota:grpquota:prjquota",
            ],
        );
        {
            let mut fs = mount(&img.0);
            let mut r = seed;
            let mut next = move |n: u64| {
                r = r
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (r >> 33) % n
            };
            let root = fs.root_ino();
            let mut dirs = vec![root];
            let mut files: Vec<(u64, u64, String)> = Vec::new();
            for step in 0..3000 {
                let (u, g) = (next(3) as u32 * 1000, next(3) as u32 * 1000);
                match next(13) {
                    0 | 1 => {
                        let d = dirs[next(dirs.len() as u64) as usize];
                        let name = format!("f{step}");
                        if let Ok(f) =
                            fs.create_as(d, name.as_str(), FileKind::Regular, 0o644, 0, u, g)
                        {
                            files.push((d, f, name));
                        }
                    }
                    2 => {
                        let d = dirs[next(dirs.len() as u64) as usize];
                        if let Ok(n) = fs.create_as(
                            d,
                            format!("d{step}").as_str(),
                            FileKind::Dir,
                            0o755,
                            0,
                            u,
                            g,
                        ) {
                            dirs.push(n);
                        }
                    }
                    3 | 4 if !files.is_empty() => {
                        let f = files[next(files.len() as u64) as usize].1;
                        let off = next(64) * 4096 + next(4096);
                        let _ = fs.write(f, off, &vec![3u8; next(40_000) as usize + 1]);
                    }
                    5 if !files.is_empty() => {
                        let f = files[next(files.len() as u64) as usize].1;
                        let _ = fs.truncate(f, next(300_000));
                    }
                    6 if !files.is_empty() => {
                        let f = files[next(files.len() as u64) as usize].1;
                        let _ = fs.punch_hole(f, next(200_000), next(100_000));
                    }
                    7 if !files.is_empty() => {
                        let f = files[next(files.len() as u64) as usize].1;
                        let _ = fs.fallocate(f, next(200_000), next(100_000) + 1, next(2) == 0);
                    }
                    8 if !files.is_empty() => {
                        let f = files[next(files.len() as u64) as usize].1;
                        let (nu, ng) = match next(3) {
                            0 => (Some(u), None),
                            1 => (None, Some(g)),
                            _ => (Some(u), Some(g)),
                        };
                        let _ = fs.set_attr(f, None, nu, ng, None, None);
                    }
                    9 if !files.is_empty() => {
                        let k = next(files.len() as u64) as usize;
                        let (d, _, name) = files.swap_remove(k);
                        let _ = fs.unlink(d, name.as_str());
                    }
                    10 if !files.is_empty() => {
                        let f = files[next(files.len() as u64) as usize].1;
                        let size = next(3) as usize * 1500 + 10;
                        let _ = fs.xattr_set(
                            f,
                            1,
                            format!("x{}", next(4)).as_bytes(),
                            Some(&vec![1u8; size]),
                            0,
                        );
                    }
                    11 if !files.is_empty() => {
                        let (_, f, _) = files[next(files.len() as u64) as usize].clone();
                        let d = dirs[next(dirs.len() as u64) as usize];
                        let name = format!("l{step}");
                        if fs.link(d, name.as_str(), f).is_ok() {
                            files.push((d, f, name));
                        }
                    }
                    12 => {
                        let d = dirs[next(dirs.len() as u64) as usize];
                        let len = next(300) as usize + 1;
                        let _ = fs.symlink(d, format!("s{step}").as_str(), &vec![b'y'; len]);
                    }
                    _ => {}
                }
            }
            fs.sync().unwrap();
        }
        check(&img.0);
    }
}
