#![cfg(feature = "std")]
//! Preallocated extents (`fallocate`): they read as zeros, stay holes to
//! `SEEK_DATA`, are unwritten to `FIEMAP`, a write turns only the sectors
//! it touches into data in place (no new space), and `btrfs check` passes
//! after each scenario, with and without `no-holes`.
//!
//! Skipped when btrfs-progs is not installed.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use btrfs::device::{BlockDevice, FileDevice};
use btrfs::{Btrfs, Error, FileKind};

fn have_progs() -> bool {
    Command::new("mkfs.btrfs")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

struct Img(PathBuf);
impl Drop for Img {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn mkfs(name: &str, size: u64, args: &[&str]) -> Img {
    let p = std::env::temp_dir().join(format!(
        "btrfs-prealloc-{}-{}.img",
        std::process::id(),
        name
    ));
    let f = fs::File::create(&p).unwrap();
    f.set_len(size).unwrap();
    drop(f);
    let out = Command::new("mkfs.btrfs")
        .arg("-q")
        .args(args)
        .arg(&p)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "mkfs.btrfs: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Img(p)
}

fn mount(img: &Path) -> Btrfs {
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(img)
        .unwrap();
    let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open(f).unwrap());
    Btrfs::mount(dev, false).unwrap()
}

fn check(img: &Path) {
    check_mode(img, "--mode=original");
    check_mode(img, "--mode=lowmem");
}

fn check_mode(img: &Path, mode: &str) {
    let out = Command::new("btrfs")
        .args(["check", "--force", "--readonly", mode])
        .arg(img)
        .output()
        .unwrap();
    if !out.status.success() {
        let low = Command::new("btrfs")
            .args(["check", "--force", "--readonly", "--mode=lowmem"])
            .arg(img)
            .output()
            .unwrap();
        eprintln!(
            "lowmem:\n{}\n{}",
            String::from_utf8_lossy(&low.stdout),
            String::from_utf8_lossy(&low.stderr)
        );
        if std::env::var_os("KEEP").is_some() {
            let _ = fs::copy(img, "/tmp/kept.img");
        }
    }
    assert!(
        out.status.success(),
        "btrfs check failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Both layouts: `no-holes` (mkfs's default) and explicit hole items.
const LAYOUTS: [&[&str]; 2] = [&[], &["-O", "^no-holes"]];

fn pattern(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i / 7) as u8) ^ (i as u8))
        .collect()
}

fn whole(fs: &mut Btrfs, ino: u64) -> Vec<u8> {
    let size = fs.stat(ino).unwrap().size as usize;
    let mut buf = vec![0u8; size];
    let n = fs.read(ino, 0, &mut buf).unwrap();
    assert_eq!(n, size);
    buf
}

fn used(fs: &Btrfs) -> u64 {
    fs.fsinfo().bytes_used
}

fn each_layout(name: &str, f: impl Fn(&mut Btrfs, &Path)) {
    if !have_progs() {
        eprintln!("btrfs-progs not available; skipping");
        return;
    }
    for (i, args) in LAYOUTS.iter().enumerate() {
        let img = mkfs(&format!("{name}-{i}"), 256 << 20, args);
        {
            let mut fs = mount(&img.0);
            f(&mut fs, &img.0);
            fs.sync().unwrap();
        }
        check(&img.0);
        // What was written is still there, and still passes, after a mount.
        {
            let mut fs = mount(&img.0);
            fs.sync().unwrap();
        }
        check(&img.0);
    }
}

fn kinds(fs: &mut Btrfs, ino: u64) -> Vec<(u64, u64, bool)> {
    fs.file_extents(ino, 0, u64::MAX)
        .unwrap()
        .iter()
        .map(|e| (e.logical, e.length, e.unwritten))
        .collect()
}

#[test]
fn preallocated_space_reads_zero_and_a_write_converts_only_its_sectors() {
    each_layout("convert", |fs, _| {
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        let before = used(fs);
        fs.fallocate(a, 0, 1 << 20, false).unwrap();
        assert_eq!(fs.stat(a).unwrap().size, 1 << 20);
        assert_eq!(used(fs) - before, 1 << 20);
        assert_eq!(whole(fs, a), vec![0u8; 1 << 20]);
        assert_eq!(kinds(fs, a), vec![(0, 1 << 20, true)]);
        assert_eq!(fs.seek_data_hole(a, true, 0).unwrap(), None);
        let after_falloc = used(fs);
        let data = pattern(3, 50);
        fs.write(a, 8192 + 100, &data).unwrap();
        // In place: no more space.
        assert_eq!(used(fs), after_falloc);
        let mut want = vec![0u8; 1 << 20];
        want[8292..8342].copy_from_slice(&data);
        assert_eq!(whole(fs, a), want);
        assert_eq!(
            kinds(fs, a),
            vec![
                (0, 8192, true),
                (8192, 4096, false),
                (12288, (1 << 20) - 12288, true)
            ]
        );
        assert_eq!(fs.seek_data_hole(a, true, 0).unwrap(), Some(8192));
        assert_eq!(fs.seek_data_hole(a, false, 8192).unwrap(), Some(12288));
        // The rest, sequentially, fills it in place too.
        for i in 0..256u64 {
            fs.write(a, i * 4096, &pattern(i as u8, 4096)).unwrap();
        }
        // (Tree blocks for the items it cut, not a copy of the data.)
        assert!(
            used(fs) - after_falloc < 256 << 10,
            "{}",
            used(fs) - after_falloc
        );
        assert!(kinds(fs, a).iter().all(|k| !k.2));
    });
}

#[test]
fn fallocate_keeps_data_and_keep_size_reaches_past_the_end() {
    each_layout("keep", |fs, img| {
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        let data = pattern(9, 10000);
        fs.write(a, 0, &data).unwrap();
        fs.fallocate(a, 0, 64 << 10, true).unwrap();
        assert_eq!(fs.stat(a).unwrap().size, 10000);
        assert_eq!(whole(fs, a), data);
        // The sector past EOF and the room after it are unwritten.
        fs.fallocate(a, 200 << 10, 8192, true).unwrap();
        assert_eq!(fs.stat(a).unwrap().size, 10000);
        fs.write(a, 201 << 10, b"xyz").unwrap();
        let mut want = data.clone();
        want.resize((201 << 10) + 3, 0);
        want[201 << 10..].copy_from_slice(b"xyz");
        assert_eq!(whole(fs, a), want);
        fs.truncate(a, 5000).unwrap();
        assert_eq!(whole(fs, a), data[..5000]);
        let _ = img;
    });
}

#[test]
fn fallocate_that_does_not_fit_changes_nothing() {
    each_layout("enospc", |fs, _| {
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        let before = used(fs);
        assert_eq!(fs.fallocate(a, 0, 4 << 30, false), Err(Error::NoSpace));
        assert_eq!(fs.stat(a).unwrap().size, 0);
        assert_eq!(used(fs), before);
        assert_eq!(fs.fallocate(a, 0, 0, false), Err(Error::Invalid));
    });
}

#[test]
fn a_shared_preallocated_extent_is_copied_on_write() {
    each_layout("shared", |fs, _| {
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        let b = fs.create(root, "b", FileKind::Regular, 0o644, 0).unwrap();
        fs.fallocate(a, 0, 64 << 10, false).unwrap();
        fs.clone_range(a, 0, b, 0, 0).unwrap();
        fs.write(a, 4096, b"aaaa").unwrap();
        fs.write(b, 4096, b"bbbb").unwrap();
        let mut wa = vec![0u8; 64 << 10];
        let mut wb = wa.clone();
        wa[4096..4100].copy_from_slice(b"aaaa");
        wb[4096..4100].copy_from_slice(b"bbbb");
        assert_eq!(whole(fs, a), wa);
        assert_eq!(whole(fs, b), wb);
        fs.unlink(root, "a").unwrap();
        assert_eq!(whole(fs, b), wb);
    });
}

#[test]
fn an_inline_file_keeps_its_bytes_through_fallocate() {
    each_layout("inline", |fs, _| {
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(a, 0, b"small").unwrap();
        fs.fallocate(a, 0, 1 << 16, false).unwrap();
        let mut want = vec![0u8; 1 << 16];
        want[..5].copy_from_slice(b"small");
        assert_eq!(whole(fs, a), want);
    });
}

#[test]
fn defrag_joins_a_fragmented_run_and_leaves_holes_alone() {
    each_layout("defrag", |fs, _| {
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        let bs = 65536u64;
        // Backwards: each block in its own extent, out of order on disk.
        for i in (0..10u64).rev() {
            fs.write(a, i * bs, &pattern(i as u8, bs as usize)).unwrap();
            fs.sync().unwrap();
        }
        let want = whole(fs, a);
        // (Without no-holes the first write maps the whole range at once.)
        let before = fs.file_extents(a, 0, u64::MAX).unwrap().len();
        assert!(before == 1 || (5..=10).contains(&before), "{before}");
        fs.defrag_range(a, 0, u64::MAX, 0).unwrap();
        assert_eq!(fs.file_extents(a, 0, u64::MAX).unwrap().len(), 1);
        assert_eq!(whole(fs, a), want);
        // Every other block: holes between, nothing to join.
        let b = fs.create(root, "b", FileKind::Regular, 0o644, 0).unwrap();
        for i in (0..32u64).rev().step_by(2) {
            fs.write(b, i * bs, &pattern(i as u8, bs as usize)).unwrap();
        }
        let wb = whole(fs, b);
        let before = fs.file_extents(b, 0, u64::MAX).unwrap().len();
        fs.defrag_range(b, 0, u64::MAX, 0).unwrap();
        if before == 16 {
            assert_eq!(fs.file_extents(b, 0, u64::MAX).unwrap().len(), 16);
        }
        assert_eq!(whole(fs, b), wb);
        // A shared run is rewritten too, and the other file keeps its bytes.
        let c = fs.create(root, "c", FileKind::Regular, 0o644, 0).unwrap();
        fs.clone_range(a, 0, c, 0, 0).unwrap();
        fs.write(a, bs, &pattern(77, 100)).unwrap();
        let wa = whole(fs, a);
        fs.defrag_range(a, 0, u64::MAX, 0).unwrap();
        assert_eq!(whole(fs, a), wa);
        assert_eq!(whole(fs, c), want);
    });
}

#[test]
fn a_write_that_skips_blocks_leaves_holes_not_speculative_room() {
    each_layout("skip", |fs, _| {
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        let map = b"DDDHDHDHHDHDDHHDDHDHHHDH";
        for (i, c) in map.iter().enumerate() {
            if *c == b'D' {
                fs.write(a, i as u64 * 4096, &pattern(i as u8, 4096))
                    .unwrap();
            }
        }
        let last = map.iter().rposition(|c| *c == b'D').unwrap() + 1;
        let mut want = vec![0u8; last * 4096];
        for (i, c) in map.iter().enumerate() {
            if *c == b'D' {
                want[i * 4096..(i + 1) * 4096].copy_from_slice(&pattern(i as u8, 4096));
            }
        }
        let got = whole(fs, a);
        let bad = got.iter().zip(&want).position(|(x, y)| x != y);
        assert!(
            got.len() == want.len() && bad.is_none(),
            "len {} first bad byte {:?}",
            got.len(),
            bad
        );
        let mut mapped = vec![false; map.len()];
        for e in fs.file_extents(a, 0, u64::MAX).unwrap() {
            for b in e.logical / 4096..(e.logical + e.length).div_ceil(4096) {
                mapped[b as usize] = true;
            }
        }
        let holes_kept = mapped
            .iter()
            .zip(map.iter())
            .all(|(m, c)| *m == (*c == b'D'));
        // Without no-holes a write past the data still maps the gap.
        let no_holes = fs.seek_data_hole(a, false, 0).unwrap() == Some(3 * 4096);
        assert_eq!(holes_kept, no_holes, "{mapped:?}");
        // A grow by truncate leaves a hole too.
        let b = fs.create(root, "b", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(b, 0, &pattern(1, 8192)).unwrap();
        fs.write(b, 8192, &pattern(2, 8192)).unwrap();
        fs.truncate(b, 1 << 20).unwrap();
        if no_holes {
            assert_eq!(fs.seek_data_hole(b, false, 0).unwrap(), Some(16384));
        }
        assert!(whole(fs, b)[16384..].iter().all(|&x| x == 0));
    });
}

#[test]
fn collapse_and_insert_move_shared_and_preallocated_extents() {
    each_layout("shift", |fs, _| {
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        let b = fs.create(root, "b", FileKind::Regular, 0o644, 0).unwrap();
        let data = pattern(7, 64 << 10);
        fs.write(a, 0, &data).unwrap();
        fs.fallocate(a, 64 << 10, 32 << 10, false).unwrap();
        fs.write(a, 96 << 10, &pattern(9, 32 << 10)).unwrap();
        // b shares a's extents.
        fs.clone_range(a, 0, b, 0, 128 << 10).unwrap();
        let mut model = whole(fs, a);
        assert_eq!(model.len(), 128 << 10);
        // Out of the middle of the first extent, then across the prealloc.
        fs.collapse_range(a, 8 << 10, 12 << 10).unwrap();
        model.drain(8 << 10..20 << 10);
        assert!(whole(fs, a) == model, "after collapse");
        fs.collapse_range(a, 48 << 10, 40 << 10).unwrap();
        model.drain(48 << 10..88 << 10);
        assert!(whole(fs, a) == model, "after second collapse");
        // A hole into an extent, and one at the start.
        fs.insert_range(a, 20 << 10, 16 << 10).unwrap();
        model.splice(20 << 10..20 << 10, std::iter::repeat(0u8).take(16 << 10));
        fs.insert_range(a, 0, 4 << 10).unwrap();
        model.splice(0..0, std::iter::repeat(0u8).take(4 << 10));
        assert!(whole(fs, a) == model, "after inserts");
        assert_eq!(fs.stat(a).unwrap().size, model.len() as u64);
        // b never moved; a write to a does not reach it.
        fs.write(a, 0, &[1u8; 4096]).unwrap();
        let mut bwant = data.clone();
        bwant.extend(vec![0u8; 32 << 10]);
        bwant.extend(pattern(9, 32 << 10));
        assert!(whole(fs, b) == bwant, "b changed");
        // The range rules.
        let size = fs.stat(a).unwrap().size;
        assert_eq!(fs.collapse_range(a, 0, size), Err(Error::Invalid));
        assert_eq!(fs.collapse_range(a, 1, 4096), Err(Error::Invalid));
        assert_eq!(fs.insert_range(a, size, 4096), Err(Error::Invalid));
        assert_eq!(fs.insert_range(a, 0, 100), Err(Error::Invalid));
        // An inline file collapses too.
        let c = fs.create(root, "c", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(c, 0, &[5u8; 100]).unwrap();
        fs.insert_range(c, 0, 4096).unwrap();
        let mut want = vec![0u8; 4096];
        want.extend([5u8; 100]);
        assert!(whole(fs, c) == want);
        fs.collapse_range(c, 0, 4096).unwrap();
        assert!(whole(fs, c) == [5u8; 100]);
    });
}

#[test]
fn punch_and_zero_range_leave_holes_and_preallocated_room() {
    each_layout("zero", |fs, _| {
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        let mut model = pattern(3, 80 << 10);
        fs.write(a, 0, &model).unwrap();
        // Punch: whole sectors become a hole, the edges zeros.
        fs.punch_hole(a, 1000, 20 << 10).unwrap();
        model[1000..1000 + (20 << 10)].fill(0);
        assert!(whole(fs, a) == model, "after punch");
        assert_eq!(fs.seek_data_hole(a, false, 0).unwrap(), Some(4096));
        // Zero: preallocated room in the middle of data.
        fs.zero_range(a, 40 << 10, 16 << 10).unwrap();
        model[40 << 10..56 << 10].fill(0);
        assert!(whole(fs, a) == model, "after zero");
        let k = kinds(fs, a);
        assert!(
            k.iter()
                .any(|&(l, n, u)| u && l == 40 << 10 && n == 16 << 10),
            "{k:?}"
        );
        // Zero over room that is preallocated already keeps it whole.
        let b = fs.create(root, "b", FileKind::Regular, 0o644, 0).unwrap();
        fs.fallocate(b, 0, 64 << 10, false).unwrap();
        fs.zero_range(b, 8 << 10, 16 << 10).unwrap();
        assert!(kinds(fs, b).iter().all(|e| e.2), "{:?}", kinds(fs, b));
        // Into a hole.
        let c = fs.create(root, "c", FileKind::Regular, 0o644, 0).unwrap();
        fs.truncate(c, 64 << 10).unwrap();
        fs.zero_range(c, 16 << 10, 16 << 10).unwrap();
        assert_eq!(kinds(fs, c), vec![(16 << 10, 16 << 10, true)]);
        assert!(whole(fs, c) == vec![0u8; 64 << 10]);
        // Past the end, a punch changes nothing.
        let size = fs.stat(a).unwrap().size;
        fs.punch_hole(a, size, 4096).unwrap();
        assert_eq!(fs.stat(a).unwrap().size, size);
        // A small inline file.
        let d = fs.create(root, "d", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(d, 0, &[9u8; 300]).unwrap();
        fs.punch_hole(d, 10, 20).unwrap();
        let mut want = vec![9u8; 300];
        want[10..30].fill(0);
        assert!(whole(fs, d) == want);
    });
}

#[test]
fn a_write_into_a_hole_inside_the_file_maps_only_itself() {
    each_layout("holewrite", |fs, _| {
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        fs.truncate(a, 80 << 10).unwrap();
        fs.write(a, 16 << 10, &pattern(1, 8 << 10)).unwrap();
        fs.sync().unwrap();
        let k = kinds(fs, a);
        assert_eq!(k.iter().map(|e| e.1).sum::<u64>(), 8 << 10, "{k:?}");
    });
}

#[test]
fn a_full_mixed_volume_with_a_huge_insert_still_unlinks_and_checks() {
    if !have_progs() {
        return;
    }
    for (i, args) in LAYOUTS.iter().enumerate() {
        let mut a: Vec<&str> = args.to_vec();
        a.push("--mixed");
        let img = mkfs(&format!("z735-{i}"), 80 << 20, &a);
        {
            let mut fs = mount(&img.0);
            let root = fs.root_ino();
            let tmp = fs.create(root, "tmp", FileKind::Regular, 0o644, 0).unwrap();
            fs.fallocate(tmp, 0, 1 << 20, false).unwrap();
            let f = fs
                .create(root, "file", FileKind::Regular, 0o644, 0)
                .unwrap();
            fs.fallocate(f, 0, 10 << 20, false).unwrap();
            let max_pos = 0xffff_ffffu64 * 4096;
            fs.insert_range(f, 1 << 20, max_pos - (12 << 20)).unwrap();
            let dir = fs.create(root, "fill", FileKind::Dir, 0o755, 0).unwrap();
            let st = fs.fsinfo();
            let mut sz = (st.total_bytes - st.bytes_used) / 4096 * 4096;
            let mut n = 1;
            while sz >= 4096 {
                let name = format!("{n}");
                match fs.create(dir, &name, FileKind::Regular, 0o644, 0) {
                    Ok(x) => {
                        let r = fs.fallocate(x, 0, sz, false);
                        if r.is_err() {
                            sz /= 2;
                        }
                    }
                    Err(e) => {
                        eprintln!("create {e:?}");
                        sz /= 2;
                    }
                }
                n += 1;
            }
            eprintln!("files {n}");
            fs.sync().unwrap();
            let r = fs.unlink(root, "tmp");
            eprintln!("unlink {r:?}");
            let size = fs.stat(f).unwrap().size;
            let r = fs.write(f, size, &[0xffu8; 8192]);
            eprintln!("append {r:?}");
            fs.sync().unwrap();
        }
        check(&img.0);
    }
}

#[test]
fn fallocate_over_speculative_room_makes_it_preallocated() {
    each_layout("specroom", |fs, _| {
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        // fiemap-tester's "DP": a write, then a block preallocated after it.
        for i in 0..4u64 {
            fs.write(a, 2 * i * 4096, &pattern(i as u8, 4096)).unwrap();
            fs.fallocate(a, (2 * i + 1) * 4096, 4096, false).unwrap();
        }
        let k = kinds(fs, a);
        for i in 0..4u64 {
            let at = (2 * i + 1) * 4096;
            assert!(
                k.iter()
                    .any(|&(l, n, u)| u && l <= at && at + 4096 <= l + n),
                "{i}: {k:?}"
            );
            let at = 2 * i * 4096;
            assert!(
                k.iter()
                    .any(|&(l, n, u)| !u && l <= at && at + 4096 <= l + n),
                "{i}: {k:?}"
            );
        }
    });
}

#[test]
fn room_kept_past_the_end_survives_a_write_and_a_remount() {
    // xfstests generic/677: two `falloc -k` past the end, a sync, a write of
    // the first block and an fsync; both stretches are still unwritten room.
    each_layout("keep677", |fs, img| {
        let root = fs.root_ino();
        let a = fs.create(root, "foo", FileKind::Regular, 0o644, 0).unwrap();
        let blk = vec![0xcdu8; 4096];
        for i in 0..(16u64 << 20) / 4096 {
            fs.write(a, i * 4096, &blk).unwrap();
        }
        fs.fallocate(a, 16 << 20, 1 << 20, true).unwrap();
        fs.fallocate(a, 20 << 20, 1 << 20, true).unwrap();
        fs.sync().unwrap();
        fs.write(a, 0, &blk).unwrap();
        fs.sync().unwrap();
        let want = |fs: &mut Btrfs| {
            let k = kinds(fs, a);
            let pre: Vec<_> = k.iter().filter(|e| e.2).map(|e| (e.0, e.1)).collect();
            assert_eq!(
                pre.iter().map(|e| e.1).sum::<u64>(),
                2 << 20,
                "room past the end: {k:x?}"
            );
        };
        want(fs);
        drop(std::mem::replace(fs, mount(img)));
        want(fs);
    });
}

#[test]
fn a_map_past_the_end_shows_nothing_of_the_room_before_it() {
    // generic/225: the room a write lays past the end is cut at the end; a
    // query of a block past the end does not get the stretch before it.
    each_layout("fmpast", |fs, _| {
        let root = fs.root_ino();
        let a = fs.create(root, "f", FileKind::Regular, 0o644, 0).unwrap();
        for i in 0..3u64 {
            fs.write(a, i * 4096, &[7u8; 4096]).unwrap();
        }
        let past = fs.file_extents(a, 3 * 4096, 4 * 4096).unwrap();
        assert!(past.is_empty(), "{past:x?}");
        let last = fs.file_extents(a, 2 * 4096, 3 * 4096).unwrap();
        assert_eq!(last.len(), 1);
    });
}

#[test]
fn nbytes_stays_right_through_writes_and_fallocate() {
    // generic/083 (fsstress -f write -f fallocate): `btrfs check` found
    // "nbytes wrong" on files that mixed writes and preallocation.
    let seeds: u64 = std::env::var("SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(4);
    for seed in 0..seeds {
        each_layout(&format!("nb{seed}"), |fs, img| {
            let root = fs.root_ino();
            let mut rng = seed.wrapping_mul(0x9e3779b97f4a7c15) | 1;
            let mut next = |m: u64| {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                rng % m
            };
            let files: Vec<u64> = (0..3)
                .map(|i| {
                    fs.create(root, &format!("f{i}"), FileKind::Regular, 0o644, 0)
                        .unwrap()
                })
                .collect();
            for step in 0..std::env::var("STEPS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(300usize)
            {
                let f = files[next(3) as usize];
                // fsstress: offsets up to a MiB past the end, writes up to
                // 64 KiB, fallocate up to a MiB.
                let size = fs.stat(f).unwrap().size;
                let off = next(size + (1 << 20));
                let len = 1 + next(if step % 3 == 0 { 1 << 20 } else { 64 << 10 });
                let off = if next(4) == 0 { next(4096) } else { off };
                match next(3) {
                    0 | 1 => {
                        fs.write(f, off, &vec![(step % 251) as u8; len as usize])
                            .unwrap();
                    }
                    _ => {
                        // As the kernel does mode 0: room kept past the
                        // end, then the length grown over it.
                        let grow = next(2) == 0;
                        if fs.fallocate(f, off, len, true).is_ok() && grow {
                            let size = fs.stat(f).unwrap().size;
                            if off + len > size {
                                fs.truncate(f, off + len).unwrap();
                            }
                        }
                    }
                }
            }
            fs.sync().unwrap();
            check(img);
        });
    }
}

#[test]
fn a_fallocate_that_does_not_fit_keeps_nbytes_right() {
    // generic/083: the speculative room a write left past the end is
    // trimmed before the allocation; an ENOSPC then must not leave the
    // inode counting it.
    each_layout("enospc-nb", |fs, _| {
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        for i in 0..8u64 {
            fs.write(a, i * 65536 + 100, &[5u8; 65536]).unwrap();
        }
        assert_eq!(
            fs.fallocate(a, 7 * 65536, 4 << 30, true),
            Err(Error::NoSpace)
        );
        fs.sync().unwrap();
    });
}

#[test]
fn a_truncate_to_the_size_gives_back_the_room_past_it() {
    // generic/092: falloc -k 0 10M, pwrite 0 5M, truncate 5M: nothing is
    // left mapped past 5M.
    each_layout("trunc-eq", |fs, _| {
        let root = fs.root_ino();
        let a = fs.create(root, "f", FileKind::Regular, 0o644, 0).unwrap();
        fs.fallocate(a, 0, 10 << 20, true).unwrap();
        fs.write(a, 0, &vec![1u8; 5 << 20]).unwrap();
        fs.truncate(a, 5 << 20).unwrap();
        let k = kinds(fs, a);
        assert!(k.iter().all(|e| e.0 + e.1 <= 5 << 20), "{k:x?}");
        fs.fallocate(a, 5 << 20, 5 << 20, true).unwrap();
        fs.truncate(a, 7 << 20).unwrap();
        let k = kinds(fs, a);
        assert!(k.iter().any(|e| e.2 && e.0 + e.1 == 10 << 20), "{k:x?}");
    });
}

#[test]
fn a_write_into_preallocated_space_works_once_a_full_disk_frees_some() {
    // generic/735: preallocate, shift the file far out, fill the disk
    // with preallocations, free 1 MiB, append two blocks; after a remount
    // a write still has room.
    if !have_progs() {
        return;
    }
    // `_scratch_mkfs_sized` makes one this small mixed.
    // On a bigger device, as the scratch one is.
    let img = mkfs("full735", 512 << 20, &["--mixed", "-b", "80M"]);
    let mut fs = mount(&img.0);
    let root = fs.root_ino();
    let tmp = fs.create(root, "tmp", FileKind::Regular, 0o644, 0).unwrap();
    fs.fallocate(tmp, 0, 1 << 20, false).unwrap();
    let f = fs
        .create(root, "file", FileKind::Regular, 0o644, 0)
        .unwrap();
    fs.fallocate(f, 0, 10 << 20, false).unwrap();
    let max_pos = 0xffff_ffffu64 * 4096;
    fs.insert_range(f, 1 << 20, max_pos - (12 << 20)).unwrap();
    // `_fill_fs`: preallocate files, halving the size after each that
    // does not fit, down to one block.
    let st = fs.fsinfo();
    let mut size = (st.total_bytes - st.bytes_used) / 4096 * 4096;
    let mut n = 0;
    while size >= 4096 {
        let fits = match fs.create(root, &format!("fill{n}"), FileKind::Regular, 0o644, 0) {
            Ok(g) => fs.fallocate(g, 0, size, false).is_ok(),
            Err(_) => false,
        };
        if !fits {
            size /= 2;
        }
        n += 1;
    }
    fs.sync().unwrap();
    let st = fs.fsinfo();
    eprintln!(
        "735 room {} free {}",
        fs.data_room(),
        st.total_bytes - st.bytes_used
    );
    fs.unlink(root, "tmp").unwrap();
    let st = fs.fsinfo();
    // `open -a`: the write goes at the end, near the last block a file
    // may have.
    let eof = fs.read_inode(f).unwrap().size;
    fs.write(f, eof, &[0xff; 8192]).unwrap();
    fs.sync().unwrap();
    drop(fs);
    let mut fs = mount(&img.0);
    let f = fs.lookup(fs.root_ino(), "file").unwrap();
    fs.write(f, 0, &[0xee; 4096]).unwrap();
    drop(fs);
    check(&img.0);
}
