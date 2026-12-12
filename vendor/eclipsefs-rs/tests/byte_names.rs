#![cfg(feature = "std")]
//! Names that are bytes and not UTF-8.
//!
//! On Linux a file name is bytes: only `/` and NUL are not allowed in it. A
//! Latin-1 name from an old tarball, made on this disk by Linux or by Eclipse,
//! has to be listed, looked up, renamed and removed as the bytes it is, and
//! fsck and repair must take it for the ordinary name it is. It was
//! `Corrupt("entry name")` (EIO for the whole directory) when listed, and the
//! `&str` API could not even ask for it.

mod common;

use common::*;
use eclipsefs::{Error, FileKind};

#[test]
fn a_name_that_is_not_utf8_is_made_listed_renamed_and_removed() {
    let (disk, mut fs) = fresh(8 * MIB);
    let root = fs.root_ino();
    let f = fs
        .create(root, &b"caf\xe9"[..], FileKind::Regular, 0o644, 0)
        .unwrap();
    write_all(&mut fs, f, 0, b"hola");
    let d = fs
        .create(root, &b"d\xff"[..], FileKind::Dir, 0o755, 0)
        .unwrap();
    // Another spelling is another name.
    assert_eq!(fs.lookup(root, "café").err(), Some(Error::NotFound));
    assert_eq!(fs.lookup(root, &b"caf\xe9"[..]).unwrap(), f);

    let mut fs = remount(&disk, fs);
    let mut names: Vec<Vec<u8>> = fs
        .readdir(root)
        .unwrap()
        .into_iter()
        .map(|e| e.name_bytes)
        .collect();
    names.sort();
    assert_eq!(names, [b"caf\xe9".to_vec(), b"d\xff".to_vec()]);
    fs.check().unwrap();

    fs.rename(root, &b"caf\xe9"[..], d, &b"\xfe"[..]).unwrap();
    assert_eq!(
        fs.lookup(root, &b"caf\xe9"[..]).err(),
        Some(Error::NotFound)
    );
    let moved = fs.lookup(d, &b"\xfe"[..]).unwrap();
    assert_eq!(read_all(&mut fs, moved), b"hola");
    fs.link(root, &b"l\x80"[..], moved).unwrap();
    fs.symlink(root, &b"s\x81"[..], b"d\xff/\xfe").unwrap();
    fs.check().unwrap();

    // Repair keeps them: they are names, not damage.
    let report = fs.repair().unwrap();
    assert_eq!(report.entries_removed, 0, "{report:?}");
    assert_eq!(fs.lookup(d, &b"\xfe"[..]).unwrap(), moved);

    fs.unlink(d, &b"\xfe"[..]).unwrap();
    fs.unlink(root, &b"l\x80"[..]).unwrap();
    fs.unlink(root, &b"s\x81"[..]).unwrap();
    fs.unlink(root, &b"d\xff"[..]).unwrap();
    assert!(fs.readdir(root).unwrap().is_empty());
    fs.check().unwrap();
}

#[test]
fn a_name_that_is_utf8_lists_as_before() {
    let (_disk, mut fs) = fresh(8 * MIB);
    let root = fs.root_ino();
    fs.create(root, "año", FileKind::Regular, 0o644, 0).unwrap();
    let e = fs.readdir(root).unwrap().pop().unwrap();
    assert_eq!(e.name, "año");
    assert_eq!(e.name_bytes, "año".as_bytes());
}

/// A snapshot holding such a name, and itself named so, goes through
/// send and receive: the stream carries names as bytes.
#[test]
fn send_and_receive_carry_names_that_are_not_utf8() {
    let (_disk, mut fs) = fresh(16 * MIB);
    let root = fs.root_ino();
    let sv = fs.create_subvolume(root, "sv").unwrap();
    let f = fs
        .create(sv, &b"caf\xe9"[..], FileKind::Regular, 0o644, 0)
        .unwrap();
    write_all(&mut fs, f, 0, b"hola");
    let snap = fs.snapshot(sv, root, &b"snap\xff"[..], true).unwrap();
    let mut stream = Vec::new();
    fs.send(snap, None, &mut |b| {
        stream.extend_from_slice(b);
        Ok(())
    })
    .unwrap();

    let (_disk2, mut to) = fresh(16 * MIB);
    let top = to.root_ino();
    let mut pos = 0;
    let got = to
        .receive(top, &mut |buf| {
            buf.copy_from_slice(&stream[pos..pos + buf.len()]);
            pos += buf.len();
            Ok(())
        })
        .unwrap();
    let f = to.lookup(got, &b"caf\xe9"[..]).unwrap();
    assert_eq!(read_all(&mut to, f), b"hola");
    assert_eq!(to.lookup(top, &b"snap\xff"[..]).unwrap(), got);
    to.check().unwrap();
}
