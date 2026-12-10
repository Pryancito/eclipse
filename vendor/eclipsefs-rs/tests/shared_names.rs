#![cfg(feature = "std")]
//! Shared name lookups (`lookup_shared`, `readdir_shared`, `parent_shared`):
//! through `&self`, so that path walks and listings of many threads run side
//! by side. Each answers exactly what the exclusive call would, or `None` to
//! send the caller to it.

mod common;

use std::sync::atomic::{AtomicU64, Ordering};

use common::*;
use eclipsefs::{EclipseFS, EncryptionPolicy, Error, FileKind};

/// Names that are not there, or not names at all.
const PROBES: [&[u8]; 7] = [b"", b"nope", b".", b"..", b"a/b", b"nul\0", &[b'l'; 256]];

/// Every answer of the shared calls about `dir` (and, through it, the
/// whole tree below it) is the exclusive one; `None` is refused, so only
/// call this where every directory can be served shared.
fn same_tree(fs: &mut EclipseFS, dir: u64) {
    let want = fs.readdir(dir).unwrap();
    let got = fs.readdir_shared(dir).unwrap().expect("readdir shared");
    assert_eq!(format!("{got:?}"), format!("{want:?}"), "readdir {dir}");
    for e in &want {
        assert_eq!(
            fs.lookup_shared(dir, &e.name_bytes),
            Ok(Some(fs.lookup(dir, &e.name_bytes).unwrap())),
            "lookup {:?} in {dir}",
            e.name
        );
        if e.kind == FileKind::Dir {
            if let Some(p) = fs.parent_shared(e.ino).unwrap() {
                assert_eq!(p, fs.parent(e.ino).unwrap(), "parent of {}", e.ino);
            }
            same_tree(fs, e.ino);
        } else {
            assert_eq!(fs.readdir_shared(e.ino).err(), Some(Error::NotDir));
            assert_eq!(fs.readdir(e.ino).err(), Some(Error::NotDir));
            assert_eq!(fs.lookup_shared(e.ino, "x"), Err(Error::NotDir));
            assert_eq!(fs.lookup(e.ino, "x"), Err(Error::NotDir));
        }
    }
    for name in PROBES {
        let want = fs.lookup(dir, name);
        assert_eq!(
            fs.lookup_shared(dir, name),
            want.map(Some),
            "probe {name:x?}"
        );
    }
}

fn tree(fs: &mut EclipseFS) -> u64 {
    let root = fs.root_ino();
    let a = fs.create(root, "a", FileKind::Dir, 0o755, 0).unwrap();
    let b = fs.create(a, "b", FileKind::Dir, 0o755, 0).unwrap();
    for i in 0..300 {
        let d = [root, a, b][i % 3];
        fs.create(d, &format!("f{i}"), FileKind::Regular, 0o644, 0)
            .unwrap();
    }
    fs.create(b, &b"caf\xe9"[..], FileKind::Regular, 0o644, 0)
        .unwrap();
    fs.symlink(a, "s", b"b/f2").unwrap();
    let f0 = fs.lookup(root, "f0").unwrap();
    fs.link(b, "hard", f0).unwrap();
    fs.create(root, "dev", FileKind::CharDevice, 0o600, 0x0501)
        .unwrap();
    root
}

#[test]
fn shared_names_match_exclusive_ones() {
    let (disk, mut fs) = fresh(64 * MIB);
    let root = tree(&mut fs);
    // Before any commit reaches the disk, and after a remount.
    same_tree(&mut fs, root);
    let mut fs = remount(&disk, fs);
    same_tree(&mut fs, root);
    assert_eq!(fs.parent_shared(root), Ok(None), "a subvolume's root");
    assert_eq!(fs.parent(root), Ok(root));
}

#[test]
fn changes_are_seen_at_once() {
    let (_disk, mut fs) = fresh(32 * MIB);
    let root = tree(&mut fs);
    let a = fs.lookup(root, "a").unwrap();
    let b = fs.lookup(a, "b").unwrap();
    fs.unlink(root, "f0").unwrap();
    assert_eq!(fs.lookup_shared(root, "f0"), Err(Error::NotFound));
    fs.rename(a, "b", root, "moved").unwrap();
    assert_eq!(fs.lookup_shared(a, "b"), Err(Error::NotFound));
    assert_eq!(fs.lookup_shared(root, "moved"), Ok(Some(b)));
    assert_eq!(fs.parent_shared(b), Ok(Some(root)));
    let n = fs.create(b, "new", FileKind::Regular, 0o644, 0).unwrap();
    assert_eq!(fs.lookup_shared(b, "new"), Ok(Some(n)));
    same_tree(&mut fs, root);
    // A directory freed with its last name is no directory any more.
    let gone = fs.create(root, "gone", FileKind::Dir, 0o755, 0).unwrap();
    fs.unlink(root, "gone").unwrap();
    assert_eq!(
        fs.readdir_shared(gone).err(),
        fs.readdir(gone).err(),
        "freed directory"
    );
    assert_eq!(fs.lookup_shared(999_999, "x"), Err(Error::NotFound));
    assert_eq!(fs.lookup(999_999, "x"), Err(Error::NotFound));
}

#[test]
fn subvolumes_answer_shared_once_loaded() {
    let (disk, mut fs) = fresh(32 * MIB);
    let root = tree(&mut fs);
    let sv = fs.create_subvolume(root, "sv").unwrap();
    fs.create(sv, "inner", FileKind::Regular, 0o644, 0).unwrap();
    let snap = fs.snapshot(root, root, "snap", true).unwrap();
    same_tree(&mut fs, root);
    same_tree(&mut fs, snap);
    let mut fs = remount(&disk, fs);
    // Whether the remount loaded the subvolume or not, a shared answer is
    // the exclusive one; after an exclusive lookup it is loaded.
    let shared = fs.lookup_shared(sv, "inner").unwrap();
    let inner = fs.lookup(sv, "inner").unwrap();
    assert!(shared.is_none_or(|s| s == inner));
    assert_eq!(fs.lookup_shared(sv, "inner"), Ok(Some(inner)));
    // The entry naming a subvolume is its root's handle in both.
    assert_eq!(fs.lookup_shared(root, "sv"), Ok(Some(sv)));
    assert_eq!(fs.parent_shared(sv), Ok(None));
    assert_eq!(fs.parent(sv), Ok(root));
}

#[test]
fn encrypted_directories_go_to_the_exclusive_path() {
    fn random(buf: &mut [u8]) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        for b in buf {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            *b = (n.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as u8;
        }
    }
    fn check(fs: &mut EclipseFS, root: u64, vault: u64, s: u64) {
        assert_eq!(fs.lookup_shared(vault, "secret"), Ok(None));
        assert_eq!(fs.readdir_shared(vault).unwrap().map(|_| ()), None);
        // The plain directories around it still answer shared, and the
        // name checks come first as in the exclusive lookup.
        assert_eq!(fs.lookup_shared(root, "vault"), Ok(Some(vault)));
        for name in PROBES {
            assert_eq!(
                fs.lookup_shared(root, name),
                fs.lookup(root, name).map(Some)
            );
        }
        assert_eq!(fs.parent_shared(s), Ok(Some(vault)));
        let a = fs.lookup(root, "a").unwrap();
        same_tree(fs, a);
    }
    let (disk, mut fs) = fresh(32 * MIB);
    fs.set_random(random);
    let id = fs.add_encryption_key(&[0x42; 64]).unwrap();
    let root = tree(&mut fs);
    let vault = fs.create(root, "vault", FileKind::Dir, 0o700, 0).unwrap();
    fs.set_encryption_policy(vault, &EncryptionPolicy::new(id))
        .unwrap();
    let s = fs
        .create(vault, "secret", FileKind::Regular, 0o600, 0)
        .unwrap();
    check(&mut fs, root, vault, s);
    // Without the key.
    let mut fs = remount(&disk, fs);
    fs.set_random(random);
    check(&mut fs, root, vault, s);
}
