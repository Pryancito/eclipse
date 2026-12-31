#![cfg(feature = "std")]
//! Directories that outgrow one block become indexed (`dir_index`), as
//! Linux makes them, and stay indexed as names come and go: e2fsck checks
//! every hash range of the tree (xfstests ext4/023 wants such a directory
//! from the populate helpers). Skipped without e2fsprogs.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use ext4::device::{BlockDevice, FileDevice};
use ext4::htree::{dir_hash, HASH_HALF_MD4, HASH_LEGACY, HASH_TEA};
use ext4::{Ext4, FileKind};

fn have_progs() -> bool {
    ["mkfs.ext4", "e2fsck", "debugfs"]
        .iter()
        .all(|p| Command::new(p).arg("-V").output().is_ok())
}

struct Img(PathBuf);
impl Drop for Img {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn mkfs(name: &str, args: &[&str]) -> Img {
    let p = std::env::temp_dir().join(format!("ext4-htree-{}-{}.img", std::process::id(), name));
    fs::File::create(&p).unwrap().set_len(128 << 20).unwrap();
    let out = Command::new("mkfs.ext4")
        .args(["-q", "-F", "-r", "1"])
        .args(args)
        .arg(&p)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Img(p)
}

fn mount(img: &Path) -> Ext4 {
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(img)
        .unwrap();
    let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open(f).unwrap());
    let mut fs = Ext4::mount(dev, false).unwrap();
    fs.set_clock(|| (1_767_000_000, 0));
    fs
}

fn check(img: &Path) {
    let out = Command::new("e2fsck").arg("-fn").arg(img).output().unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "e2fsck -fn:\n{text}");
}

fn debugfs(img: &Path, cmd: &str) -> String {
    let out = Command::new("debugfs")
        .args(["-R", cmd])
        .arg(img)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// `debugfs dx_hash` of a name: hash and minor hash.
fn progs_hash(alg: &str, seed: Option<&str>, name: &[u8]) -> (u32, u32) {
    let mut c = Command::new("debugfs");
    let mut cmd = format!("dx_hash -h {alg} ").into_bytes();
    if let Some(s) = seed {
        cmd.extend_from_slice(format!("-s {s} ").as_bytes());
    }
    cmd.extend_from_slice(name);
    c.arg("-R").arg(OsStr::from_bytes(&cmd)).arg("/dev/null");
    let out = String::from_utf8_lossy(&c.output().unwrap().stdout).into_owned();
    let hex = |after: &str| {
        let t = &out[out.find(after).unwrap_or_else(|| panic!("{out}")) + after.len()..];
        let t = t.trim_start_matches("0x");
        u32::from_str_radix(&t[..t.find(|c: char| !c.is_ascii_hexdigit()).unwrap()], 16).unwrap()
    };
    (hex(" is "), hex("(minor "))
}

#[test]
fn name_hashes_are_the_ones_e2fsprogs_computes() {
    if !have_progs() {
        return;
    }
    let seed_text = "01234567-89ab-cdef-0123-456789abcdef";
    let seed_bytes = [
        0x01u8, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd,
        0xef,
    ];
    let mut seed = [0u32; 4];
    for (i, w) in seed.iter_mut().enumerate() {
        *w = u32::from_le_bytes(seed_bytes[i * 4..i * 4 + 4].try_into().unwrap());
    }
    let long = vec![b'q'; 255];
    let names: [&[u8]; 6] = [
        b"a",
        b"abc",
        b"file-0042",
        b"name\xe9\xff\x80high",
        b"exactly-thirty-two-bytes-long-xx",
        &long,
    ];
    for name in names {
        for (alg, v) in [
            ("legacy", HASH_LEGACY),
            ("half_md4", HASH_HALF_MD4),
            ("tea", HASH_TEA),
        ] {
            for signed in [true, false] {
                // debugfs knows the unsigned kinds by number only.
                let a = if signed {
                    alg.to_string()
                } else {
                    (v + 3).to_string()
                };
                for s in [None, Some(seed_text)] {
                    let want = progs_hash(&a, s, name);
                    let ours = dir_hash(v, signed, s.map_or([0; 4], |_| seed), name).unwrap();
                    // debugfs prints the hash with its low bit, ext4 keeps it clear.
                    assert_eq!(
                        (ours.0, ours.1),
                        (want.0 & !1, want.1),
                        "{a} {s:?} {:?}",
                        String::from_utf8_lossy(name)
                    );
                }
            }
        }
    }
}

fn dir_flags(img: &Path, path: &str) -> u32 {
    let out = debugfs(img, &format!("stat {path}"));
    let line = out.lines().find(|l| l.contains("Flags:")).unwrap();
    let hex = line.split("Flags: 0x").nth(1).unwrap();
    u32::from_str_radix(hex.split_whitespace().next().unwrap(), 16).unwrap()
}

fn levels(img: &Path, path: &str) -> u32 {
    let out = debugfs(img, &format!("htree_dump {path}"));
    let line = out
        .lines()
        .find(|l| l.contains("Indirect levels:"))
        .unwrap_or_else(|| panic!("{out}"));
    line.split("Indirect levels:")
        .nth(1)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn name(k: usize, long: bool) -> String {
    if long {
        format!("{k:06}-{}", "n".repeat(240))
    } else {
        format!("file-{k}")
    }
}

/// Fill a directory with `count` names, check it is indexed `want_levels`
/// deep and clean, take every third name out, put some back, check again.
fn run(tag: &str, args: &[&str], count: usize, long: bool, want_levels: u32) {
    if !have_progs() {
        return;
    }
    let img = mkfs(tag, args);
    let mut model = BTreeSet::new();
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        let d = fs.create(root, "d", FileKind::Dir, 0o755, 0).unwrap();
        for k in 0..count {
            fs.create(d, &name(k, long), FileKind::Regular, 0o644, 0)
                .unwrap();
            model.insert(name(k, long));
        }
        fs.sync().unwrap();
    }
    check(&img.0);
    assert_ne!(dir_flags(&img.0, "/d") & 0x1000, 0, "indexed");
    assert_eq!(levels(&img.0, "/d"), want_levels);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        let d = fs.lookup(root, "d").unwrap();
        for k in (0..count).step_by(3) {
            fs.unlink(d, &name(k, long)).unwrap();
            model.remove(&name(k, long));
        }
        for k in (0..count).step_by(6) {
            let n = format!("back-{}", name(k, long));
            let n = &n[..n.len().min(255)];
            fs.create(d, n, FileKind::Regular, 0o644, 0).unwrap();
            model.insert(n.to_string());
        }
        let x = fs.lookup(d, &name(1, long)).unwrap();
        fs.rename(d, &name(1, long), d, "renamed").unwrap();
        model.remove(&name(1, long));
        model.insert("renamed".into());
        assert_eq!(fs.lookup(d, "renamed").unwrap(), x);
        fs.sync().unwrap();
    }
    check(&img.0);
    let mut fs = mount(&img.0);
    let root = fs.root_ino();
    let d = fs.lookup(root, "d").unwrap();
    let got: BTreeSet<String> = fs
        .readdir(d)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .filter(|n| n != "." && n != "..")
        .collect();
    assert_eq!(got, model);
    for n in model.iter().take(50) {
        fs.lookup(d, n.as_str()).unwrap();
    }
}

#[test]
fn a_directory_past_one_block_is_indexed() {
    run("4k", &["-b", "4096"], 400, false, 0);
}

#[test]
fn an_index_grows_a_level_with_checksums() {
    // 1K blocks hold three long names: the root's 123 leaves fill fast.
    run(
        "1k-csum",
        &["-b", "1024", "-O", "metadata_csum"],
        700,
        true,
        1,
    );
}

#[test]
fn an_index_grows_a_level_without_checksums() {
    run(
        "1k-nocsum",
        &["-b", "1024", "-O", "^metadata_csum"],
        700,
        true,
        1,
    );
}

#[test]
fn a_large_dir_index_grows_a_third_level() {
    // 2 levels hold 123 * 126 leaves of 1K at most; past it, `large_dir`
    // adds the third.
    run(
        "1k-large",
        &["-b", "1024", "-O", "metadata_csum,large_dir", "-N", "60000"],
        34000,
        true,
        2,
    );
}

#[test]
fn a_full_two_level_index_says_no_space() {
    if !have_progs() {
        return;
    }
    let img = mkfs("full", &["-b", "1024", "-O", "^large_dir", "-N", "60000"]);
    let mut fs = mount(&img.0);
    let root = fs.root_ino();
    let d = fs.create(root, "d", FileKind::Dir, 0o755, 0).unwrap();
    let mut k = 0;
    let err = loop {
        match fs.create(d, &name(k, true), FileKind::Regular, 0o644, 0) {
            Ok(_) => k += 1,
            Err(e) => break e,
        }
        assert!(k < 60000, "never full");
    };
    assert!(matches!(err, ext4::Error::NoSpace), "{err:?}");
    fs.sync().unwrap();
    drop(fs);
    check(&img.0);
}

#[test]
fn an_index_e2fsprogs_built_is_kept_up() {
    if !have_progs() {
        return;
    }
    let src = std::env::temp_dir().join(format!("ext4-htree-src-{}", std::process::id()));
    let _ = fs::remove_dir_all(&src);
    fs::create_dir_all(src.join("d")).unwrap();
    for k in 0..450 {
        fs::File::create(src.join("d").join(name(k, true))).unwrap();
    }
    let img = mkfs("progs", &["-b", "1024", "-d", src.to_str().unwrap()]);
    fs::remove_dir_all(&src).unwrap();
    // e2fsck -D indexes every directory, as Linux would have.
    let out = Command::new("e2fsck")
        .arg("-fyD")
        .arg(&img.0)
        .output()
        .unwrap();
    assert!(out.status.code().unwrap_or(8) < 4);
    check(&img.0);
    assert_eq!(levels(&img.0, "/d"), 1);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        let d = fs.lookup(root, "d").unwrap();
        for k in 450..600 {
            fs.create(d, &name(k, true), FileKind::Regular, 0o644, 0)
                .unwrap();
        }
        for k in (0..600).step_by(2) {
            fs.unlink(d, &name(k, true)).unwrap();
        }
        fs.sync().unwrap();
    }
    check(&img.0);
    assert_ne!(dir_flags(&img.0, "/d") & 0x1000, 0, "still indexed");
    let mut fs = mount(&img.0);
    let root = fs.root_ino();
    let d = fs.lookup(root, "d").unwrap();
    assert_eq!(fs.readdir(d).unwrap().len(), 300);
}
