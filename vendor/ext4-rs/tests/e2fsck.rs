#![cfg(feature = "std")]
//! Volumes `mkfs.ext4` made, changed by this code, must pass `e2fsck -fn`
//! (xfstests runs it after every test), and what was written must read
//! back through `debugfs`, which is e2fsprogs' own reading of the volume.
//!
//! Skipped when e2fsprogs is not installed.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use ext4::device::{BlockDevice, FileDevice};
use ext4::{Ext4, FileKind};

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
    let p = std::env::temp_dir().join(format!("ext4-check-{}-{}.img", std::process::id(), name));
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

fn check(img: &Path) {
    let out = Command::new("e2fsck").arg("-fn").arg(img).output().unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "e2fsck -fn:\n{text}");
}

fn debugfs(img: &Path, cmd: &str) -> Vec<u8> {
    let out = Command::new("debugfs")
        .arg("-R")
        .arg(cmd)
        .arg(img)
        .output()
        .unwrap();
    out.stdout
}

fn pattern(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

fn workload(fs: &mut Ext4) {
    let root = fs.root_ino();
    // Files of several sizes.
    for (i, size) in [0usize, 1, 4095, 4096, 4097, 100_000, 1 << 20]
        .iter()
        .enumerate()
    {
        let ino = fs
            .create(root, &format!("f{i}"), FileKind::Regular, 0o644, 0)
            .unwrap();
        let data = pattern(*size, i as u8);
        assert_eq!(fs.write(ino, 0, &data).unwrap(), *size);
    }
    // A sparse file, and one written in many pieces (a deep extent tree).
    let sp = fs
        .create(root, "sparse", FileKind::Regular, 0o600, 0)
        .unwrap();
    fs.write(sp, 10 << 20, b"end").unwrap();
    let frag = fs
        .create(root, "frag", FileKind::Regular, 0o600, 0)
        .unwrap();
    for k in 0..1500u64 {
        fs.write(frag, k * 8192, &pattern(100, k as u8)).unwrap();
    }
    // Directories, nested, many entries.
    let d = fs.create(root, "dir", FileKind::Dir, 0o755, 0).unwrap();
    let sub = fs.create(d, "sub", FileKind::Dir, 0o755, 0).unwrap();
    for k in 0..400 {
        fs.create(
            sub,
            &format!("entry-with-a-longish-name-{k}"),
            FileKind::Regular,
            0o644,
            0,
        )
        .unwrap();
    }
    for k in (0..400).step_by(3) {
        fs.unlink(sub, &format!("entry-with-a-longish-name-{k}"))
            .unwrap();
    }
    // Links, symlinks, special files.
    let f1 = fs.lookup(root, "f1").unwrap();
    fs.link(d, "hard", f1).unwrap();
    fs.symlink(root, "fast", b"f1").unwrap();
    let long = vec![b'x'; 300];
    fs.symlink(root, "slow", &long).unwrap();
    fs.create(root, "fifo", FileKind::Fifo, 0o644, 0).unwrap();
    fs.create(
        root,
        "chr",
        FileKind::CharDevice,
        0o644,
        ext4::linux_makedev(1, 3),
    )
    .unwrap();
    fs.create(
        root,
        "blk",
        FileKind::BlockDevice,
        0o644,
        ext4::linux_makedev(259, 70000),
    )
    .unwrap();
    // Renames: in a directory, across, over a file, a directory moved.
    fs.rename(root, "f2", root, "f2-renamed").unwrap();
    fs.rename(root, "f3", d, "f3-moved").unwrap();
    fs.rename(root, "f4", d, "hard").unwrap();
    let e = fs.create(root, "empty", FileKind::Dir, 0o755, 0).unwrap();
    let _ = e;
    fs.rename(root, "empty", sub, "moved-dir").unwrap();
    // Truncations.
    let f6 = fs.lookup(root, "f6").unwrap();
    fs.truncate(f6, 5000).unwrap();
    let f5 = fs.lookup(root, "f5").unwrap();
    fs.truncate(f5, 300_000).unwrap();
    // Extended attributes: small ones in the inode, big in a block.
    fs.xattr_set(f6, ext4::xattr::INDEX_USER, b"small", Some(b"value"), 0)
        .unwrap();
    fs.xattr_set(f6, ext4::xattr::INDEX_USER, b"big", Some(&[7u8; 600]), 0)
        .unwrap();
    fs.xattr_set(f5, ext4::xattr::INDEX_TRUSTED, b"t", Some(b"1"), 0)
        .unwrap();
    fs.xattr_set(f5, ext4::xattr::INDEX_TRUSTED, b"t", None, 0)
        .unwrap();
    // Preallocation, holes punched, zeroed ranges.
    let pre = fs
        .create(root, "prealloc", FileKind::Regular, 0o644, 0)
        .unwrap();
    fs.fallocate(pre, 0, 1 << 20, false).unwrap();
    fs.write(pre, 5000, b"inside").unwrap();
    fs.fallocate(pre, 1 << 20, 1 << 20, true).unwrap();
    let f7 = fs.create(root, "f7", FileKind::Regular, 0o644, 0).unwrap();
    fs.write(f7, 0, &pattern(1 << 20, 7)).unwrap();
    fs.punch_hole(f7, 100_000, 200_000).unwrap();
    fs.zero_range(f7, 500_000, 100_001, true).unwrap();
    assert_eq!(
        fs.seek_data_hole(f7, false, 0).unwrap(),
        Some(100_000u64.div_ceil(fs.block_size() as u64) * fs.block_size() as u64)
    );
    // Removals.
    fs.unlink(root, "f0").unwrap();
    let rm = fs.create(root, "rmdir", FileKind::Dir, 0o755, 0).unwrap();
    fs.create(rm, "x", FileKind::Regular, 0o644, 0).unwrap();
    assert_eq!(fs.unlink(root, "rmdir"), Err(ext4::Error::NotEmpty));
    fs.unlink(rm, "x").unwrap();
    fs.unlink(root, "rmdir").unwrap();
}

fn verify(fs: &mut Ext4, img: &Path) {
    let root = fs.root_ino();
    let f6 = fs.lookup(root, "f6").unwrap();
    let mut buf = vec![0u8; 5000];
    assert_eq!(fs.read(f6, 0, &mut buf).unwrap(), 5000);
    assert_eq!(buf, pattern(5000, 6));
    assert_eq!(debugfs(img, "cat /f6"), pattern(5000, 6));
    let mut want = pattern(100_000, 5);
    want.resize(300_000, 0);
    assert_eq!(debugfs(img, "cat /f5"), want);
    assert_eq!(debugfs(img, "cat /dir/hard"), pattern(4097, 4));
    let frag = debugfs(img, "cat /frag");
    assert_eq!(frag.len(), 1499 * 8192 + 100);
    for k in [0usize, 1, 700, 1499] {
        assert_eq!(&frag[k * 8192..k * 8192 + 100], &pattern(100, k as u8)[..]);
    }
    let mut want7 = pattern(1 << 20, 7);
    want7[100_000..300_000].fill(0);
    want7[500_000..600_001].fill(0);
    assert_eq!(debugfs(img, "cat /f7"), want7);
    let pre = debugfs(img, "cat /prealloc");
    assert_eq!(pre.len(), 1 << 20);
    assert_eq!(&pre[5000..5006], b"inside");
    assert!(pre[..5000].iter().all(|&b| b == 0));
    let sp = debugfs(img, "cat /sparse");
    assert_eq!(sp.len(), (10 << 20) + 3);
    assert_eq!(&sp[10 << 20..], b"end");
    assert!(sp[..10 << 20].iter().all(|&b| b == 0));
    let slow = fs.lookup(root, "slow").unwrap();
    assert_eq!(fs.read_link(slow).unwrap(), vec![b'x'; 300]);
    let ls = String::from_utf8_lossy(&debugfs(img, "ls -l /dir/sub")).into_owned();
    assert!(ls.contains("moved-dir"), "{ls}");
    assert!(!ls.contains("entry-with-a-longish-name-0 "), "{ls}");
    assert_eq!(
        fs.xattr_get(f6, ext4::xattr::INDEX_USER, b"big").unwrap(),
        vec![7u8; 600]
    );
}

fn run(name: &str, mib: u64, args: &[&str]) {
    if !have_progs() {
        eprintln!("e2fsprogs missing: skipped");
        return;
    }
    let img = mkfs(name, mib, args);
    {
        let mut fs = mount(&img.0);
        workload(&mut fs);
        fs.sync().unwrap();
    }
    check(&img.0);
    let mut fs = mount(&img.0);
    verify(&mut fs, &img.0);
}

#[test]
fn defaults_4k() {
    run("4k", 128, &[]);
}

#[test]
fn blocks_1k() {
    run("1k", 64, &["-b", "1024"]);
}

#[test]
fn no_metadata_csum() {
    run("gdtcsum", 64, &["-O", "^metadata_csum,uninit_bg"]);
}

#[test]
fn ext4_without_64bit_or_flex() {
    run("plain", 64, &["-O", "^64bit,^flex_bg"]);
}

#[test]
fn inode_128() {
    run("i128", 64, &["-I", "128"]);
}

#[test]
fn indexed_directory_made_linear() {
    if !have_progs() {
        return;
    }
    let seed = std::env::temp_dir().join(format!("ext4-seed-{}", std::process::id()));
    let _ = fs::remove_dir_all(&seed);
    fs::create_dir_all(seed.join("big")).unwrap();
    for k in 0..3000 {
        fs::write(seed.join("big").join(format!("name-{k:05}")), b"x").unwrap();
    }
    let img = mkfs("htree", 64, &["-d", seed.to_str().unwrap()]);
    fs::remove_dir_all(&seed).unwrap();
    // `e2fsck -D` indexes the directory as Linux would.
    let out = Command::new("e2fsck")
        .arg("-fyD")
        .arg(&img.0)
        .output()
        .unwrap();
    assert!(
        out.status.code().unwrap_or(8) <= 1,
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    {
        let mut fs = mount(&img.0);
        let big = fs.lookup(fs.root_ino(), "big").unwrap();
        assert!(fs.inode_flags(big).unwrap() & ext4::layout::FL_INDEX != 0);
        assert_eq!(fs.readdir(big).unwrap().len(), 3000);
        fs.lookup(big, "name-02999").unwrap();
        fs.unlink(big, "name-01000").unwrap();
        fs.create(big, "new", FileKind::Regular, 0o644, 0).unwrap();
        fs.sync().unwrap();
    }
    check(&img.0);
    let ls = String::from_utf8_lossy(&debugfs(&img.0, "ls /big")).into_owned();
    assert!(ls.contains("new") && !ls.contains("name-01000"));
}

/// An encrypted directory as fscrypt leaves one: contexts, names and
/// contents encrypted, a symlink's target in `fscrypt_symlink_data`. It
/// must pass `e2fsck` (which checks the contexts and names of encrypted
/// directories), and read back through the same keys after a remount.
#[test]
fn encrypted_directory() {
    use fscrypt::{names, Context, InodeKey, KeyRole, Policy};
    if !have_progs() {
        return;
    }
    let img = mkfs("crypt", 64, &["-O", "encrypt"]);
    let master = [0x5au8; 64];
    let policy = Policy::V2 {
        contents: fscrypt::MODE_AES_256_XTS,
        filenames: fscrypt::MODE_AES_256_CTS,
        flags: 2,
        log2_data_unit_size: 0,
        identifier: fscrypt::key_identifier(&master),
    };
    let ctx = |n: u8| Context {
        policy,
        nonce: [n; 16],
    };
    let uuid = [0u8; 16];
    let key = |c: &Context, role, ino| InodeKey::new(&master, c, role, ino, &uuid, 12).unwrap();
    let crypt_of = |k: &InodeKey| {
        let k = k as *const InodeKey;
        move |enc: bool| {
            move |lblk: u64, b: &mut [u8]| unsafe {
                let units = 12 - (*k).du_bits;
                if enc {
                    (*k).encrypt_units(lblk << units, b)
                } else {
                    (*k).decrypt_units(lblk << units, b)
                }
            }
        }
    };
    let sizes = [1usize, 4096, 10_000, 70_000];
    let (dir, files, link);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        dir = fs.create(root, "d", FileKind::Dir, 0o755, 0).unwrap();
        fs.set_context(dir, &ctx(1).to_bytes()).unwrap();
        let dk = key(&ctx(1), KeyRole::Names, dir);
        let mut v = Vec::new();
        for (n, size) in sizes.iter().enumerate() {
            let name = names::encrypt(&dk, format!("file-{n}").as_bytes(), 16, 255).unwrap();
            let ino = fs.create(dir, &name, FileKind::Regular, 0o644, 0).unwrap();
            let c = ctx(10 + n as u8);
            fs.set_context(ino, &c.to_bytes()).unwrap();
            let k = key(&c, KeyRole::Contents, ino);
            let f = crypt_of(&k);
            let (e, d) = (f(true), f(false));
            let cr = ext4::Crypt { enc: &e, dec: &d };
            fs.write_crypt(ino, 0, &pattern(*size, n as u8), &cr)
                .unwrap();
            if *size > 5000 {
                // A tail cut inside a block, and a hole punched.
                fs.truncate_crypt(ino, *size as u64 - 1000, &cr).unwrap();
                fs.zero_crypt(ino, 100, 4100, &cr).unwrap();
                fs.punch_hole(ino, 100, 4000).unwrap();
            }
            v.push((ino, c));
        }
        let lname = names::encrypt(&dk, b"link", 16, 255).unwrap();
        let lc = ctx(30);
        let lk = key(&lc, KeyRole::Names, 0);
        let target = names::encrypt(&lk, b"file-0", 16, 4094).unwrap();
        link = fs
            .symlink(dir, &lname, &names::symlink_to_disk(&target))
            .unwrap();
        fs.set_context(link, &lc.to_bytes()).unwrap();
        fs.sync().unwrap();
        files = v;
    }
    check(&img.0);
    let mut fs = mount(&img.0);
    let dk = key(&ctx(1), KeyRole::Names, dir);
    let mut seen: Vec<String> = fs
        .readdir(dir)
        .unwrap()
        .iter()
        .filter(|e| e.name != "." && e.name != "..")
        .map(|e| String::from_utf8(names::decrypt(&dk, &e.name_bytes).unwrap()).unwrap())
        .collect();
    seen.sort();
    assert_eq!(seen, ["file-0", "file-1", "file-2", "file-3", "link"]);
    for (n, (ino, c)) in files.iter().enumerate() {
        assert_eq!(
            Context::parse(&fs.get_context(*ino).unwrap().unwrap()),
            Some(*c)
        );
        let k = key(c, KeyRole::Contents, *ino);
        let f = crypt_of(&k);
        let (e, d) = (f(true), f(false));
        let cr = ext4::Crypt { enc: &e, dec: &d };
        let mut want = pattern(sizes[n], n as u8);
        if sizes[n] > 5000 {
            want.truncate(sizes[n] - 1000);
            want[100..4100].fill(0);
        }
        let mut got = vec![0u8; want.len() + 10];
        let len = fs.read_crypt(*ino, 0, &mut got, &cr).unwrap();
        assert!(len == want.len() && got[..len] == want[..], "file {n}");
    }
    let lk = key(&ctx(30), KeyRole::Names, 0);
    let disk = fs.read_link(link).unwrap();
    let ct = names::symlink_from_disk(&disk).unwrap();
    assert_eq!(names::decrypt(&lk, ct).unwrap(), b"file-0");
}

#[test]
fn big_directory_names_kept_in_memory() {
    if !have_progs() {
        return;
    }
    let img = mkfs("bigdir", 64, &[]);
    let name = |i: u32| format!("abcdefghijklmnopqrstuvwxyz012345{i}");
    let d;
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        d = fs.create(root, "d", FileKind::Dir, 0o755, 0).unwrap();
        for i in 0..3000 {
            fs.create(d, &name(i), FileKind::Regular, 0o644, 0).unwrap();
        }
        // Holes in the middle, filled again, and a rename inside.
        for i in (0..3000).step_by(3) {
            fs.unlink(d, &name(i)).unwrap();
        }
        for i in (0..3000).step_by(6) {
            fs.create(d, &name(i), FileKind::Regular, 0o644, 0).unwrap();
        }
        fs.rename(d, &name(1), d, "renamed").unwrap();
        for i in 0..3000 {
            let gone = i % 3 == 0 && i % 6 != 0 || i == 1;
            assert_eq!(fs.lookup(d, &name(i)).is_err(), gone, "{i}");
        }
        assert!(fs.lookup(d, "renamed").is_ok());
        fs.sync().unwrap();
    }
    check(&img.0);
    let mut fs = mount(&img.0);
    assert!(fs.lookup(d, &name(2)).is_ok());
    assert!(fs.lookup(d, &name(3)).is_err());
    assert_eq!(fs.readdir(d).unwrap().len(), 3000 - 500 - 1 + 1);
}

#[test]
#[ignore]
fn time_100k_creates() {
    let img = mkfs("t100k", 512, &["-N", "120000"]);
    let mut fs = mount(&img.0);
    let root = fs.root_ino();
    let d = fs.create(root, "d", FileKind::Dir, 0o755, 0).unwrap();
    let t = std::time::Instant::now();
    for i in 0..100000u32 {
        let n = format!("abcdefghijklmnopqrstuvwxyz012345{i}");
        assert!(fs.lookup(d, &n).is_err());
        fs.create(d, &n, FileKind::Regular, 0o644, 0).unwrap();
        if i % 20000 == 0 {
            eprintln!("{i} {:?}", t.elapsed());
        }
    }
    eprintln!("creates {:?}", t.elapsed());
    fs.sync().unwrap();
    eprintln!("sync {:?}", t.elapsed());
    drop(fs);
    check(&img.0);
}

#[test]
fn verity_metadata_past_the_end() {
    if !have_progs() {
        return;
    }
    let img = mkfs("verity", 64, &["-O", "verity"]);
    let data = pattern(10_000, 3);
    let tree = pattern(8192, 9);
    let desc = pattern(256, 5);
    let f;
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        f = fs.create(root, "v", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(f, 0, &data).unwrap();
        // Room an fallocate kept past the end goes first.
        fs.fallocate(f, 10_000, 200_000, true).unwrap();
        fs.verity_drop(f).unwrap();
        let at = ext4::verity::metadata_pos(10_000);
        assert_eq!(at, 65536);
        fs.verity_write(f, at, &tree, None).unwrap();
        fs.verity_finish(f, tree.len() as u64, &desc, None).unwrap();
        assert!(fs.is_verity(f).unwrap());
        assert_eq!(fs.stat(f).unwrap().size, 10_000);
        fs.sync().unwrap();
    }
    check(&img.0);
    let mut fs = mount(&img.0);
    assert_eq!(fs.verity_descriptor(f, None).unwrap(), desc);
    let mut back = vec![0u8; tree.len()];
    fs.verity_read(f, 65536, &mut back, None).unwrap();
    assert_eq!(back, tree);
    let mut d = vec![0u8; 10_000];
    assert_eq!(fs.read(f, 0, &mut d).unwrap(), 10_000);
    assert_eq!(d, data);
    // As Linux's debugfs reads it: EXTENTS | VERITY, the data's 3 blocks
    // and the metadata's 3 (two of tree, one of descriptor).
    let out = debugfs(&img.0, "stat /v");
    let text = String::from_utf8_lossy(&out);
    assert!(text.contains("Flags: 0x180000"), "{text}");
    assert!(text.contains("Blockcount: 48"), "{text}");
}
