//! EclipseFS against ext4, operation by operation, through the same
//! `INode` calls the kernel makes, on a RAM disk: the CPU cost of each
//! operation, which is what is left to win once the disk is fast.
//! `scripts/ext4-ops-bench.c` runs the same workload through Linux's
//! syscalls, for ext4 on a loop device in `/dev/shm`.
//!
//! ```text
//! cargo test --release -p linux-object --lib ext4_bench -- --ignored --nocapture --test-threads=1
//! ```

extern crate std;
use super::testdisk::*;
use super::*;
use std::time::Instant;

fn rep(name: &str, n: usize, t: Instant) {
    std::println!(
        "{:<28} {:>10.2} us/op",
        name,
        t.elapsed().as_secs_f64() * 1e6 / n as f64
    );
}

#[test]
#[ignore]
fn bench_vs_ext4() {
    let disk = formatted(1024 * 1024 * 1024);
    let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
    let root = fs.root_inode();
    let n = 10000;
    let buf = std::vec![7u8; 1 << 20];
    let d = root.create("d", FileType::Dir, 0o755).unwrap();
    let t = Instant::now();
    for i in 0..n {
        let _ = root
            .find("d")
            .unwrap()
            .create(&std::format!("f{:06}", i), FileType::File, 0o644)
            .unwrap();
    }
    rep("create", n, t);
    let t = Instant::now();
    for i in 0..n {
        let _ = root
            .find("d")
            .unwrap()
            .find(&std::format!("f{:06}", i))
            .unwrap()
            .metadata()
            .unwrap();
    }
    rep("stat", n, t);
    let t = Instant::now();
    for _ in 0..10 {
        let mut k = 0;
        while d.get_entry(k).is_ok() {
            k += 1;
        }
    }
    rep("readdir (per entry)", 10 * n, t);
    let t = Instant::now();
    for i in 0..n {
        let dd = root.find("d").unwrap();
        dd.move_(&std::format!("f{:06}", i), &dd, &std::format!("g{:06}", i))
            .unwrap();
    }
    rep("rename", n, t);
    let t = Instant::now();
    for i in 0..n {
        root.find("d")
            .unwrap()
            .unlink(&std::format!("g{:06}", i))
            .unwrap();
    }
    rep("unlink", n, t);
    let t = Instant::now();
    for i in 0..2000 {
        let f = root
            .find("d")
            .unwrap()
            .create(&std::format!("s{:06}", i), FileType::File, 0o644)
            .unwrap();
        f.write_at(0, &buf[..4000]).unwrap();
    }
    rep("create+write 4000B", 2000, t);
    let t = Instant::now();
    for i in 0..2000 {
        root.find("d")
            .unwrap()
            .create(&std::format!("m{:06}", i), FileType::Dir, 0o755)
            .unwrap();
    }
    rep("mkdir", 2000, t);
    let a = root.create("a", FileType::Dir, 0o755).unwrap();
    let b = a.create("b", FileType::Dir, 0o755).unwrap();
    let c = b.create("c", FileType::Dir, 0o755).unwrap();
    let dd = c.create("d", FileType::Dir, 0o755).unwrap();
    dd.create("x", FileType::File, 0o644).unwrap();
    let t = Instant::now();
    for _ in 0..100000 {
        root.find("a")
            .unwrap()
            .find("b")
            .unwrap()
            .find("c")
            .unwrap()
            .find("d")
            .unwrap()
            .find("x")
            .unwrap()
            .metadata()
            .unwrap();
    }
    rep("stat 5-deep path", 100000, t);
    let f = root.create("big", FileType::File, 0o644).unwrap();
    let t = Instant::now();
    for i in 0..256 {
        f.write_at(i << 20, &buf).unwrap();
    }
    std::println!(
        "{:<28} {:>10.1} MiB/s",
        "seq write 1MiB",
        256.0 / t.elapsed().as_secs_f64()
    );
    let mut rb = std::vec![0u8; 1 << 20];
    let t = Instant::now();
    for i in 0..256 {
        f.read_at(i << 20, &mut rb).unwrap();
    }
    std::println!(
        "{:<28} {:>10.1} MiB/s",
        "seq read warm 1MiB",
        256.0 / t.elapsed().as_secs_f64()
    );
    let mut x: u64 = 1;
    let mut rnd = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x % 16384) as usize * 4096
    };
    let t = Instant::now();
    for _ in 0..20000 {
        f.write_at(rnd(), &buf[..4096]).unwrap();
    }
    rep("rand write 4K", 20000, t);
    let t = Instant::now();
    for _ in 0..100000 {
        f.read_at(rnd(), &mut rb[..4096]).unwrap();
    }
    rep("rand read 4K warm", 100000, t);
    let t = Instant::now();
    f.sync_all().unwrap();
    rep("fsync (ms)", 1000, t);
    let t = Instant::now();
    fs.sync().unwrap();
    rep("sync (ms)", 1000, t);
}

#[test]
#[ignore]
fn bench_reads() {
    let disk = formatted(256 * 1024 * 1024);
    let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
    let root = fs.root_inode();
    let buf = std::vec![7u8; 1 << 20];
    let f = root.create("big", FileType::File, 0o644).unwrap();
    for i in 0..64 {
        f.write_at(i << 20, &buf).unwrap();
    }
    fs.sync().unwrap();
    let mut rb = std::vec![0u8; 1 << 20];
    for i in 0..64 {
        f.read_at(i << 20, &mut rb).unwrap();
    }
    measured_reads(&f, &mut rb);
}

#[inline(never)]
fn measured_reads(f: &Arc<dyn INode>, rb: &mut [u8]) {
    let t = Instant::now();
    for _ in 0..4 {
        for i in 0..64 {
            f.read_at(i << 20, rb).unwrap();
        }
    }
    std::println!(
        "{:<28} {:>10.1} MiB/s",
        "seq read warm 1MiB",
        256.0 / t.elapsed().as_secs_f64()
    );
    let mut x: u64 = 1;
    let mut rnd = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x % 16384) as usize * 4096
    };
    let t = Instant::now();
    for _ in 0..20000 {
        f.read_at(rnd(), &mut rb[..4096]).unwrap();
    }
    rep("rand read 4K warm", 20000, t);
}

#[test]
#[ignore]
fn bench_small_writes() {
    let disk = formatted(512 * 1024 * 1024);
    let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
    let root = fs.root_inode();
    let buf = std::vec![7u8; 1 << 20];
    let f = root.create("big", FileType::File, 0o644).unwrap();
    for i in 0..64 {
        f.write_at(i << 20, &buf).unwrap();
    }
    fs.sync().unwrap();
    let d = root.create("d", FileType::Dir, 0o755).unwrap();
    measured_writes(&f, &d, &buf);
}

#[inline(never)]
fn measured_writes(f: &Arc<dyn INode>, d: &Arc<dyn INode>, buf: &[u8]) {
    let mut x: u64 = 1;
    let mut rnd = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x % 16384) as usize * 4096
    };
    let t = Instant::now();
    for _ in 0..20000 {
        f.write_at(rnd(), &buf[..4096]).unwrap();
    }
    rep("rand write 4K", 20000, t);
    let t = Instant::now();
    for i in 0..2000 {
        let g = d
            .create(&std::format!("s{:06}", i), FileType::File, 0o644)
            .unwrap();
        g.write_at(0, &buf[..4000]).unwrap();
    }
    rep("create+write 4000B", 2000, t);
}

#[test]
#[ignore]
fn bench_big_reads() {
    let disk = formatted(768 * 1024 * 1024);
    let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
    let root = fs.root_inode();
    let buf = std::vec![7u8; 1 << 20];
    let f = root.create("big", FileType::File, 0o644).unwrap();
    for i in 0..256 {
        f.write_at(i << 20, &buf).unwrap();
    }
    fs.sync().unwrap();
    let mut rb = std::vec![0u8; 1 << 20];
    for i in 0..256 {
        f.read_at(i << 20, &mut rb).unwrap();
    }
    measured_big_reads(&f, &mut rb);
}

#[inline(never)]
fn measured_big_reads(f: &Arc<dyn INode>, rb: &mut [u8]) {
    let t = Instant::now();
    for i in 0..256 {
        f.read_at(i << 20, rb).unwrap();
    }
    std::println!(
        "{:<28} {:>10.1} MiB/s",
        "seq read 256 MiB (> cache)",
        256.0 / t.elapsed().as_secs_f64()
    );
}
