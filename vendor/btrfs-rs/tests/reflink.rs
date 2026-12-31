#![cfg(feature = "std")]
//! Shared extents (`FICLONE`, `FICLONERANGE`, `FIDEDUPERANGE`): every file
//! reads back what a plain copy would hold, a write to one sharer never
//! shows in another, the last sharer to go frees the space, and the volume
//! passes `btrfs check` (reference counts and backrefs of every extent,
//! `nbytes` of every inode) after each scenario, with and without the
//! `no-holes` feature.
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
    let p = std::env::temp_dir().join(format!("btrfs-reflink-{}-{}.img", std::process::id(), name));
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

#[test]
fn a_whole_file_clone_reads_back_and_a_write_to_it_stays_its_own() {
    each_layout("whole", |fs, img| {
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        let data = pattern(1, 300_000);
        fs.write(a, 0, &data).unwrap();
        fs.sync().unwrap();
        let before = used(fs);
        let b = fs.create(root, "b", FileKind::Regular, 0o644, 0).unwrap();
        assert_eq!(fs.clone_range(a, 0, b, 0, 0).unwrap(), 300_000);
        assert_eq!(whole(fs, b), data);
        fs.sync().unwrap();
        // The clone took no data space (only metadata).
        assert!(used(fs) < before + (64 << 10), "{} -> {}", before, used(fs));
        check(img);
        // An unaligned write in the middle of the shared extent.
        fs.write(b, 70_001, b"hello, world").unwrap();
        let mut want = data.clone();
        want[70_001..70_013].copy_from_slice(b"hello, world");
        assert_eq!(whole(fs, b), want);
        assert_eq!(whole(fs, a), data, "the source saw the clone's write");
        // And one to the source, which is still shared outside that sector.
        fs.write(a, 5, b"xyz").unwrap();
        assert_eq!(&whole(fs, b)[5..8], &want[5..8]);
        fs.sync().unwrap();
        check(img);
        // Removing the source leaves the clone whole; removing it too
        // frees all of it.
        fs.unlink(root, "a").unwrap();
        assert_eq!(whole(fs, b), want);
        fs.sync().unwrap();
        check(img);
        fs.unlink(root, "b").unwrap();
        fs.sync().unwrap();
        assert!(
            used(fs) <= before - 290_000,
            "space not given back: {} vs {}",
            used(fs),
            before
        );
    });
}

#[test]
fn a_range_lands_at_another_offset_past_the_end_of_its_destination() {
    each_layout("range", |fs, img| {
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        let data = pattern(2, 1 << 20);
        fs.write(a, 0, &data).unwrap();
        let b = fs.create(root, "b", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(b, 0, &pattern(9, 10_000)).unwrap();
        // 64 KiB from the middle of a, to 1 MiB in b: a hole in between.
        let n = fs.clone_range(a, 0x40000, b, 0x100000, 0x10000).unwrap();
        assert_eq!(n, 0x10000);
        let got = whole(fs, b);
        assert_eq!(got.len(), 0x110000);
        assert_eq!(&got[..10_000], &pattern(9, 10_000)[..]);
        assert!(got[10_000..0x100000].iter().all(|&x| x == 0));
        assert_eq!(&got[0x100000..], &data[0x40000..0x50000]);
        fs.sync().unwrap();
        check(img);
        // Writing into that hole, and over both edges of the clone.
        fs.write(b, 0x80000, &[7u8; 5000]).unwrap();
        fs.write(b, 0xff000, &[8u8; 0x2000]).unwrap();
        fs.write(b, 0x10f000, &[9u8; 0x3000]).unwrap();
        let mut want = got.clone();
        want[0x80000..0x80000 + 5000].fill(7);
        want[0xff000..0x101000].fill(8);
        want.resize(0x112000, 0);
        want[0x10f000..0x112000].fill(9);
        assert_eq!(whole(fs, b), want);
        assert_eq!(whole(fs, a), data);
        fs.sync().unwrap();
        check(img);
        // Cutting the clone and the source.
        fs.truncate(b, 0x104321).unwrap();
        fs.truncate(a, 0x45000).unwrap();
        want.truncate(0x104321);
        assert_eq!(whole(fs, b), want);
        assert_eq!(whole(fs, a), &data[..0x45000]);
    });
}

#[test]
fn many_clones_of_one_extent_use_keyed_backrefs() {
    each_layout("many", |fs, img| {
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        let data = pattern(3, 64 << 10);
        fs.write(a, 0, &data).unwrap();
        fs.sync().unwrap();
        let before = used(fs);
        let b = fs.create(root, "b", FileKind::Regular, 0o644, 0).unwrap();
        // The same 4 KiB 300 times in one file (count on one backref), and
        // the whole extent into 50 more files (a backref each).
        for i in 0..300u64 {
            fs.clone_range(a, 0x3000, b, i * 4096, 4096).unwrap();
        }
        for i in 0..50 {
            let c = fs
                .create(root, &format!("c{i}"), FileKind::Regular, 0o644, 0)
                .unwrap();
            fs.clone_range(a, 0, c, 0, 0).unwrap();
        }
        let got = whole(fs, b);
        for i in 0..300 {
            assert_eq!(&got[i * 4096..(i + 1) * 4096], &data[0x3000..0x4000]);
        }
        fs.sync().unwrap();
        check(img);
        for i in (0..50).step_by(2) {
            fs.unlink(root, &format!("c{i}")).unwrap();
        }
        fs.truncate(b, 4096 * 150).unwrap();
        fs.sync().unwrap();
        check(img);
        for i in (1..50).step_by(2) {
            fs.unlink(root, &format!("c{i}")).unwrap();
        }
        fs.unlink(root, "b").unwrap();
        fs.unlink(root, "a").unwrap();
        fs.sync().unwrap();
        assert!(used(fs) <= before - (60 << 10));
    });
}

#[test]
fn a_clone_inside_one_file_must_not_overlap() {
    each_layout("self", |fs, _| {
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        let data = pattern(4, 0x20000);
        fs.write(a, 0, &data).unwrap();
        assert_eq!(
            fs.clone_range(a, 0, a, 0x8000, 0x10000),
            Err(Error::Invalid)
        );
        assert_eq!(fs.clone_range(a, 0, a, 0x10000, 0x10000).unwrap(), 0x10000);
        let mut want = data.clone();
        want.copy_within(0..0x10000, 0x10000);
        assert_eq!(whole(fs, a), want);
        // Past its own end.
        assert_eq!(
            fs.clone_range(a, 0x4000, a, 0x40000, 0x4000).unwrap(),
            0x4000
        );
        want.resize(0x44000, 0);
        want.copy_within(0x4000..0x8000, 0x40000);
        assert_eq!(whole(fs, a), want);
    });
}

#[test]
fn the_alignment_and_range_rules_are_linuxs() {
    each_layout("rules", |fs, _| {
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(a, 0, &pattern(5, 10_000)).unwrap();
        let b = fs.create(root, "b", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(b, 0, &pattern(6, 20_000)).unwrap();
        // Unaligned offsets, an unaligned length short of the end, a range
        // past the end of the source.
        assert_eq!(fs.clone_range(a, 1, b, 0, 4096), Err(Error::Invalid));
        assert_eq!(fs.clone_range(a, 0, b, 100, 4096), Err(Error::Invalid));
        assert_eq!(fs.clone_range(a, 0, b, 0, 5000), Err(Error::Invalid));
        assert_eq!(fs.clone_range(a, 12288, b, 0, 4096), Err(Error::Invalid));
        assert_eq!(fs.clone_range(a, 0, b, 0, 20_000), Err(Error::Invalid));
        // The unaligned end of the source into the middle of b: no.
        assert_eq!(fs.clone_range(a, 8192, b, 0, 0), Err(Error::Invalid));
        // To or past b's end: yes, and b's size is the clone's end.
        assert_eq!(fs.clone_range(a, 8192, b, 20480, 0).unwrap(), 10_000 - 8192);
        assert_eq!(fs.stat(b).unwrap().size, 20480 + 10_000 - 8192);
        let got = whole(fs, b);
        assert_eq!(&got[20480..], &pattern(5, 10_000)[8192..]);
        assert_eq!(&got[..20000], &pattern(6, 20_000)[..]);
        assert!(got[20000..20480].iter().all(|&x| x == 0));
        // From the very end: nothing.
        assert_eq!(fs.clone_range(a, 10_000, b, 0, 0).unwrap(), 0);
        let d = fs.create(root, "d", FileKind::Dir, 0o755, 0).unwrap();
        assert_eq!(fs.clone_range(a, 0, d, 0, 0), Err(Error::IsDir));
    });
}

#[test]
fn dedupe_shares_only_what_is_the_same() {
    each_layout("dedupe", |fs, img| {
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        let b = fs.create(root, "b", FileKind::Regular, 0o644, 0).unwrap();
        let data = pattern(7, 200_000);
        fs.write(a, 0, &data).unwrap();
        fs.write(b, 0, &data).unwrap();
        fs.sync().unwrap();
        let before = used(fs);
        assert_eq!(fs.dedupe_range(a, 0, b, 0, 200_000).unwrap(), Some(200_000));
        fs.write(b, 100, b"!").unwrap();
        assert_eq!(fs.dedupe_range(a, 0, b, 0, 4096).unwrap(), None);
        assert_eq!(fs.dedupe_range(a, 0, b, 0, 0).unwrap(), Some(0));
        // Past the end of either: EINVAL; an unaligned length is cut.
        assert_eq!(fs.dedupe_range(a, 0, b, 0, 300_000), Err(Error::Invalid));
        assert_eq!(fs.dedupe_range(a, 8192, b, 8192, 5000).unwrap(), Some(4096));
        let mut want = data.clone();
        want[100] = b'!';
        assert_eq!(whole(fs, b), want);
        assert_eq!(whole(fs, a), data);
        fs.unlink(root, "a").unwrap();
        fs.sync().unwrap();
        assert!(
            used(fs) < before,
            "dedupe freed nothing: {} vs {}",
            used(fs),
            before
        );
        check(img);
    });
}

#[test]
fn a_shared_extent_stays_shared_across_a_mount() {
    if !have_progs() {
        return;
    }
    let img = mkfs("remount", 256 << 20, &[]);
    let data = pattern(8, 100_000);
    let (a, b);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(a, 0, &data).unwrap();
        b = fs.create(root, "b", FileKind::Regular, 0o644, 0).unwrap();
        fs.clone_range(a, 0, b, 0, 0).unwrap();
        fs.sync().unwrap();
    }
    {
        let mut fs = mount(&img.0);
        fs.write(b, 0, &[0u8; 8192]).unwrap();
        assert_eq!(whole(&mut fs, a), data, "a write after mount went in place");
        fs.sync().unwrap();
    }
    check(&img.0);
}

/// Random writes, clones, dedupes, truncates and removals over a handful of
/// files, against a model of their bytes; `btrfs check` at the end.
#[test]
fn random_sharing_matches_a_model() {
    if !have_progs() {
        return;
    }
    for (layout, args) in LAYOUTS.iter().enumerate() {
        for seed in 1..=std::env::var("SEEDS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(3u64)
        {
            if std::env::var("ONLY").map_or(false, |o| o != format!("{layout}-{seed}")) {
                continue;
            }
            eprintln!("model layout {layout} seed {seed}");
            let img = mkfs(&format!("model-{layout}-{seed}"), 512 << 20, args);
            let mut rng = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let mut next = |n: u64| {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                rng % n
            };
            const FILES: usize = 5;
            let mut model: Vec<Option<Vec<u8>>> = vec![None; FILES];
            let mut inos = [0u64; FILES];
            let mut fs = mount(&img.0);
            let root = fs.root_ino();
            for step in 0..std::env::var("STEPS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(600)
            {
                let f = next(FILES as u64) as usize;
                if model[f].is_none() {
                    inos[f] = fs
                        .create(root, &format!("f{f}"), FileKind::Regular, 0o644, 0)
                        .unwrap();
                    model[f] = Some(Vec::new());
                }
                match next(11) {
                    0..=2 => {
                        let size = model[f].as_ref().unwrap().len() as u64;
                        let off = next(size + 0x20000);
                        let len = 1 + next(0x12000) as usize;
                        let bytes = pattern(step as u8, len);
                        if std::env::var_os("TRACE").is_some() {
                            eprintln!("write f{f} {off:#x}+{len:#x} size {size:#x}");
                        }
                        fs.write(inos[f], off, &bytes).unwrap();
                        let m = model[f].as_mut().unwrap();
                        if m.len() < off as usize + len {
                            m.resize(off as usize + len, 0);
                        }
                        m[off as usize..off as usize + len].copy_from_slice(&bytes);
                    }
                    3..=5 => {
                        let g = next(FILES as u64) as usize;
                        if model[g].is_none() {
                            continue;
                        }
                        let gsize = model[g].as_ref().unwrap().len() as u64;
                        if gsize == 0 {
                            continue;
                        }
                        let src_off = next(gsize.div_ceil(4096)) * 4096;
                        let len = if next(3) == 0 {
                            0
                        } else {
                            (1 + next(16)) * 4096
                        };
                        let fsize = model[f].as_ref().unwrap().len() as u64;
                        let dst_off = next(fsize.div_ceil(4096) + 8) * 4096;
                        if std::env::var_os("TRACE").is_some() {
                            eprintln!("clone f{g} {src_off:#x} -> f{f} {dst_off:#x} len {len:#x} sizes {gsize:#x} {fsize:#x}");
                        }
                        let r = fs.clone_range(inos[g], src_off, inos[f], dst_off, len);
                        let src = model[g].as_ref().unwrap().clone();
                        let want_len = if len == 0 { gsize - src_off } else { len };
                        let ok_len = src_off + want_len <= gsize;
                        let tail = src_off + want_len == gsize && gsize % 4096 != 0;
                        let blen = if tail {
                            want_len.div_ceil(4096) * 4096
                        } else {
                            want_len
                        };
                        let overlap =
                            f == g && dst_off < src_off + blen && src_off < dst_off + blen;
                        let into_middle = tail && dst_off + want_len < fsize;
                        if !ok_len || overlap || into_middle {
                            assert_eq!(r, Err(Error::Invalid), "step {step}");
                            continue;
                        }
                        assert_eq!(r.unwrap(), want_len, "step {step}");
                        let piece = src[src_off as usize..(src_off + want_len) as usize].to_vec();
                        let m = model[f].as_mut().unwrap();
                        let end = (dst_off + want_len) as usize;
                        if m.len() < end {
                            m.resize(end, 0);
                        }
                        m[dst_off as usize..end].copy_from_slice(&piece);
                    }
                    6 => {
                        let g = next(FILES as u64) as usize;
                        if g == f || model[g].is_none() {
                            continue;
                        }
                        let (fl, gl) = (
                            model[f].as_ref().unwrap().len(),
                            model[g].as_ref().unwrap().len(),
                        );
                        let n = fl.min(gl) as u64 / 4096 * 4096;
                        if n == 0 {
                            continue;
                        }
                        let same = model[f].as_ref().unwrap()[..n as usize]
                            == model[g].as_ref().unwrap()[..n as usize];
                        let r = fs.dedupe_range(inos[g], 0, inos[f], 0, n).unwrap();
                        assert_eq!(r, same.then_some(n), "step {step}");
                    }
                    7 if next(2) == 0 => {
                        let size = model[f].as_ref().unwrap().len() as u64;
                        let off = next(size + 1);
                        let len = 1 + next(0x20000);
                        if std::env::var_os("TRACE").is_some() {
                            eprintln!("punch f{f} {off:#x}+{len:#x} size {size:#x}");
                        }
                        fs.punch_hole(inos[f], off, len).unwrap();
                        let m = model[f].as_mut().unwrap();
                        let e = ((off + len) as usize).min(m.len());
                        if (off as usize) < e {
                            m[off as usize..e].fill(0);
                        }
                    }
                    8 if next(2) == 0 => {
                        let size = model[f].as_ref().unwrap().len() as u64;
                        let off = next(size + 0x20000);
                        let len = 1 + next(0x30000);
                        let keep = next(2) == 0;
                        if std::env::var_os("TRACE").is_some() {
                            eprintln!(
                                "fallocate f{f} {off:#x}+{len:#x} keep {keep} size {size:#x}"
                            );
                        }
                        fs.fallocate(inos[f], off, len, keep).unwrap();
                        let m = model[f].as_mut().unwrap();
                        if !keep && m.len() < (off + len) as usize {
                            m.resize((off + len) as usize, 0);
                        }
                    }
                    7 | 8 => {
                        let size = model[f].as_ref().unwrap().len() as u64;
                        let to = next(size + 0x10000);
                        if std::env::var_os("TRACE").is_some() {
                            eprintln!("truncate f{f} {size:#x} -> {to:#x}");
                        }
                        fs.truncate(inos[f], to).unwrap();
                        model[f].as_mut().unwrap().resize(to as usize, 0);
                    }
                    10 => {
                        // Collapse or insert a range, as XFS does them.
                        let size = model[f].as_ref().unwrap().len() as u64;
                        let off = next(size.div_ceil(4096) + 1) * 4096;
                        let len = (1 + next(8)) * 4096;
                        if next(3) == 0 {
                            // Punch or zero a range instead.
                            let off = next(size + 4096);
                            let len = 1 + next(5 * 4096);
                            let punch = next(2) == 0;
                            if std::env::var_os("TRACE").is_some() {
                                eprintln!(
                                    "zero f{f} {off:#x}+{len:#x} punch {punch} size {size:#x}"
                                );
                            }
                            if punch {
                                fs.punch_hole(inos[f], off, len).unwrap()
                            } else {
                                fs.zero_range(inos[f], off, len).unwrap()
                            }
                            let m = model[f].as_mut().unwrap();
                            let hi = ((off + len) as usize).min(m.len());
                            if (off as usize) < hi {
                                m[off as usize..hi].fill(0);
                            }
                            continue;
                        }
                        let collapse = next(2) == 0;
                        if std::env::var_os("TRACE").is_some() {
                            eprintln!(
                                "{} f{f} {off:#x}+{len:#x} size {size:#x}",
                                if collapse { "collapse" } else { "insert" }
                            );
                        }
                        let m = model[f].as_mut().unwrap();
                        if collapse {
                            let r = fs.collapse_range(inos[f], off, len);
                            if off + len >= size {
                                assert_eq!(r, Err(Error::Invalid), "step {step}");
                                continue;
                            }
                            r.unwrap();
                            m.drain(off as usize..(off + len) as usize);
                        } else {
                            let r = fs.insert_range(inos[f], off, len);
                            if off >= size {
                                assert_eq!(r, Err(Error::Invalid), "step {step}");
                                continue;
                            }
                            r.unwrap();
                            let at = off as usize;
                            m.splice(at..at, std::iter::repeat(0u8).take(len as usize));
                        }
                    }
                    _ => {
                        fs.unlink(root, &format!("f{f}")).unwrap();
                        model[f] = None;
                    }
                }
                if step % 50 == 49 {
                    for g in 0..FILES {
                        if let Some(m) = &model[g] {
                            assert_eq!(&whole(&mut fs, inos[g]), m, "file {g} at step {step}");
                        }
                    }
                }
                if std::env::var_os("TRACE").is_some() {
                    eprintln!("seed {seed} layout {layout} step {step} file {f}");
                    fs.sync().unwrap();
                    drop(fs);
                    check(&img.0);
                    fs = mount(&img.0);
                }
                if step % 200 == 199 {
                    fs.sync().unwrap();
                    drop(fs);
                    check(&img.0);
                    fs = mount(&img.0);
                }
            }
            fs.sync().unwrap();
            drop(fs);
            check(&img.0);
        }
    }
}

static STOP_AFTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(usize::MAX);

fn stop_soon() -> bool {
    use std::sync::atomic::Ordering;
    STOP_AFTER.fetch_sub(1, Ordering::SeqCst) == 0
}

#[test]
fn an_interrupted_clone_keeps_what_it_did_and_the_volume_checks() {
    each_layout("intr", |fs, _| {
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        let b = fs.create(root, "b", FileKind::Regular, 0o644, 0).unwrap();
        // 200 extents: every other sector cut by a punch.
        fs.write(a, 0, &pattern(1, 400 * 4096)).unwrap();
        for i in 0..200u64 {
            fs.punch_hole(a, (2 * i + 1) * 4096, 4096).unwrap();
        }
        STOP_AFTER.store(3, std::sync::atomic::Ordering::SeqCst);
        fs.set_interrupt(stop_soon);
        assert_eq!(fs.clone_range(a, 0, b, 0, 0), Err(Error::Interrupted));
        STOP_AFTER.store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
        // What came over matches the source; the rest reads zeros.
        let (wa, wb) = (whole(fs, a), whole(fs, b));
        assert!(!wb.is_empty() && wb.len() < wa.len());
        for (i, (x, y)) in wa.iter().zip(&wb).enumerate() {
            assert!(x == y || *y == 0, "byte {i}");
        }
        assert_eq!(fs.clone_range(a, 0, b, 0, 0), Ok(400 * 4096));
        assert_eq!(whole(fs, b), wa);
    });
}

#[test]
fn a_store_to_a_shared_range_on_a_full_volume_has_no_room() {
    if !have_progs() {
        return;
    }
    let img = mkfs("canstore", 128 << 20, &[]);
    let mut fs = mount(&img.0);
    let root = fs.root_ino();
    let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
    let b = fs.create(root, "b", FileKind::Regular, 0o644, 0).unwrap();
    fs.write(a, 0, &vec![1u8; 1 << 20]).unwrap();
    fs.clone_range(a, 0, b, 0, 0).unwrap();
    let c = fs.create(root, "c", FileKind::Regular, 0o644, 0).unwrap();
    assert!(fs.can_store(a, 0, 4096).unwrap());
    // Fill the volume.
    let mut sz = 64u64 << 20;
    let mut at = 0;
    while sz >= 4096 {
        match fs.fallocate(c, at, sz, false) {
            Ok(()) => at += sz,
            Err(_) => sz /= 2,
        }
    }
    assert!(!fs.can_store(a, 0, 4096).unwrap(), "shared, volume full");
    // Unshared data is written in place: room enough.
    fs.unlink(root, "b").unwrap();
    assert!(fs.can_store(a, 0, 4096).unwrap());
    // Preallocated room is the file's own too.
    assert!(fs.can_store(c, 4096, 4096).unwrap());
}

#[test]
fn a_clone_past_the_end_zeroes_the_old_last_sector() {
    // xfstests generic/363: the bytes after the old end of file, up to the
    // end of its sector, read back as zeros once a clone grows the file.
    each_layout("eoftail", |fs, _| {
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(a, 0, &pattern(3, 0x40000)).unwrap();
        fs.truncate(a, 0x6b74).unwrap();
        let _ = fs.dedupe_range(a, 0x4000, a, 0, 0x1000).unwrap();
        let w = pattern(9, 0x2de6c - 0x269e9);
        fs.write(a, 0x269e9, &w).unwrap();
        fs.sync().unwrap();
        assert_eq!(
            fs.clone_range(a, 0x5000, a, 0x31000, 0x9000).unwrap(),
            0x9000
        );
        let mut buf = vec![0xffu8; 0x31000 - 0x2de6c];
        assert_eq!(fs.read(a, 0x2de6c, &mut buf).unwrap(), buf.len());
        assert!(buf.iter().all(|&b| b == 0), "stale bytes past the old end");
    });
}

#[test]
fn a_dedupe_to_the_source_end_into_the_middle_answers_its_whole_length() {
    // generic/517: the source's unaligned end deduplicated into the middle
    // of another file is answered whole, and changes no byte.
    each_layout("dedupe-eof", |fs, _| {
        let root = fs.root_ino();
        let foo = fs.create(root, "foo", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(foo, 0, &vec![0x6b; 524_388]).unwrap();
        fs.write(foo, 524_388, &vec![0xae; 256 << 10]).unwrap();
        let bar = fs.create(root, "bar", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(bar, 0, &vec![0x6b; 131_172]).unwrap();
        let before = whole(fs, foo);
        assert_eq!(
            fs.dedupe_range(bar, 0, foo, 64 << 10, 131_172).unwrap(),
            Some(131_172)
        );
        assert_eq!(whole(fs, foo), before);
        let baz = fs.create(root, "baz", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(baz, 0, &[0xae; 100]).unwrap();
        assert_eq!(
            fs.dedupe_range(baz, 0, foo, 640 << 10, 100).unwrap(),
            Some(100)
        );
        assert_eq!(whole(fs, foo), before);
    });
}

#[test]
fn a_clone_in_pieces_is_the_whole_clone() {
    // The kernel clones a long range 1 MiB at a time (generic/733).
    each_layout("pieces", |fs, _| {
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        let data = pattern(5, (3 << 20) + 777);
        fs.write(a, 0, &data).unwrap();
        for i in (0..data.len() as u64 / 4096).step_by(2) {
            fs.punch_hole(a, i * 4096, 4096).unwrap();
        }
        let want = whole(fs, a);
        let b = fs.create(root, "b", FileKind::Regular, 0o644, 0).unwrap();
        let total = fs.clone_len(a, 0, b, 0, 0).unwrap();
        assert_eq!(total, data.len() as u64);
        let mut done = 0;
        while done < total {
            let piece = (1u64 << 20).min(total - done);
            done += fs.clone_range(a, done, b, done, piece).unwrap();
        }
        assert_eq!(whole(fs, b), want);
        assert_eq!(fs.clone_len(a, 0, b, 0, 1 << 30), Err(Error::Invalid));
    });
}

#[test]
fn random_overwrites_of_a_clone_stay_few_extents() {
    // generic/302: 8 MiB + 1 cloned, then 8 passes of random 4 KiB writes
    // over the clone; at most one extent per block.
    let seeds: u64 = std::env::var("SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3);
    each_layout("cow302", |fs, _| {
        let root = fs.root_ino();
        let size = (8u64 << 20) + 1;
        let mut worst = 0;
        for seed in 0..seeds {
            let a = fs
                .create(root, &format!("a{seed}"), FileKind::Regular, 0o644, 0)
                .unwrap();
            for off in (0..size).step_by(1 << 20) {
                let n = (1u64 << 20).min(size - off) as usize;
                fs.write(a, off, &vec![0x61; n]).unwrap();
            }
            if seed % 2 == 1 {
                fs.sync().unwrap();
            }
            let b = fs
                .create(root, &format!("b{seed}"), FileKind::Regular, 0o644, 0)
                .unwrap();
            fs.clone_range(a, 0, b, 0, 0).unwrap();
            let mut rng = seed.wrapping_mul(0x9e3779b97f4a7c15) | 1;
            // xfs_io never picks the last whole block; the other seeds do.
            let blocks = 2048 - seed / 2 % 2;
            for _ in 0..8 * 2048 {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                fs.write(b, (rng % blocks) * 4096, &[0x63; 4096]).unwrap();
            }
            let n = fs.file_extents(b, 0, u64::MAX).unwrap().len();
            eprintln!("COW302 seed {seed}: {n} extents");
            worst = worst.max(n);
            fs.unlink(root, &format!("a{seed}")).unwrap();
            fs.unlink(root, &format!("b{seed}")).unwrap();
        }
        assert!(worst <= 2048, "{worst} extents");
    });
}
