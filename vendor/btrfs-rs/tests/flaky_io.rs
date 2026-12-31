#![cfg(feature = "std")]
//! Fault-injection bench for the "apk fix: failed to extract libLLVM.so: I/O
//! error" bug.
//!
//! The other suites (`large_files.rs`) prove the btrfs *logic* is correct on a
//! perfect device: a 200+ MiB file writes back byte-for-byte and passes
//! `btrfs check`. The EIO seen only on real hardware came from the device: a
//! failed command or a failed FLUSH CACHE under `fsync`.
//!
//! What this file pins is the filesystem's half: a device error, on a data
//! write or on the flush, reaches the caller as `Error::Io` and is never
//! swallowed. Whether an error is worth retrying is the device layer's call,
//! and it is tested there, against the real code:
//!
//! - `linux-object/src/fs/btrfs_mount.rs` `dev_adapter_tests`: a failed
//!   transfer is retried in place and shrunk; a failed flush is `Io` at once
//!   and not retried.
//! - `drivers/src/ata/ahci/engine_tests.rs`: a FLUSH CACHE the link lost is
//!   retried; one the drive failed (TFES) is EIO, as Linux's
//!   `ata_eh_maybe_retry_flush` reports it, because the drive may already
//!   have dropped the cached sector.
//!
//! An earlier version had two more tests here, `device_retry_survives_*`,
//! which put a retry wrapper written in this file under btrfs and found it
//! worked. No production code was in them, so they passed whatever the
//! kernel did; and the flush one blessed "retry a failed flush, then report
//! success", which is how a lost write becomes an `fsync` that returned 0.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use btrfs::device::BlockDevice;
use btrfs::{mkfs, Btrfs, Error, FileKind, Result};

// ---------------------------------------------------------------------------
// In-memory backing store (a perfect, fast device).
// ---------------------------------------------------------------------------
struct MemDev {
    data: Mutex<Vec<u8>>,
    size: u64,
}

impl MemDev {
    fn new(size: u64) -> Arc<Self> {
        Arc::new(Self {
            data: Mutex::new(vec![0u8; size as usize]),
            size,
        })
    }
}

impl BlockDevice for MemDev {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let end = offset as usize + buf.len();
        let d = self.data.lock().unwrap();
        if end > d.len() {
            return Err(Error::Io);
        }
        buf.copy_from_slice(&d[offset as usize..end]);
        Ok(())
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        let end = offset as usize + buf.len();
        let mut d = self.data.lock().unwrap();
        if end > d.len() {
            return Err(Error::Io);
        }
        d[offset as usize..end].copy_from_slice(buf);
        Ok(())
    }
    fn sync(&self) -> Result<()> {
        Ok(())
    }
    fn size(&self) -> u64 {
        self.size
    }
}

// ---------------------------------------------------------------------------
// Fault injector. Wraps a backing device and fails the Nth `sync` (and/or the
// Nth `write`) exactly *once* — a transient hiccup, like a real SATA controller
// raising an error. The data still reaches the backing store and only the
// completion is reported as failed: what is measured is that the error is not
// swallowed, not what the device kept (after a failed FLUSH a real drive may
// have kept nothing, which is why nobody above it may call it a success).
// ---------------------------------------------------------------------------
struct Flaky {
    inner: Arc<dyn BlockDevice>,
    sync_calls: AtomicU64,
    write_calls: AtomicU64,
    fail_sync_on: u64,  // 0 = never
    fail_write_on: u64, // 0 = never
    injected: AtomicU64,
}

impl Flaky {
    fn new(inner: Arc<dyn BlockDevice>, fail_sync_on: u64, fail_write_on: u64) -> Arc<Self> {
        Arc::new(Self {
            inner,
            sync_calls: AtomicU64::new(0),
            write_calls: AtomicU64::new(0),
            fail_sync_on,
            fail_write_on,
            injected: AtomicU64::new(0),
        })
    }
    fn injected(&self) -> u64 {
        self.injected.load(Ordering::Relaxed)
    }
}

impl BlockDevice for Flaky {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.inner.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        // The write reaches the medium first (idempotent re-issue is safe), then
        // we report the transient completion error exactly once.
        self.inner.write_at(offset, buf)?;
        let n = self.write_calls.fetch_add(1, Ordering::Relaxed) + 1;
        if self.fail_write_on != 0 && n == self.fail_write_on {
            self.injected.fetch_add(1, Ordering::Relaxed);
            return Err(Error::Io);
        }
        Ok(())
    }
    fn sync(&self) -> Result<()> {
        self.inner.sync()?;
        let n = self.sync_calls.fetch_add(1, Ordering::Relaxed) + 1;
        if self.fail_sync_on != 0 && n == self.fail_sync_on {
            self.injected.fetch_add(1, Ordering::Relaxed);
            return Err(Error::Io);
        }
        Ok(())
    }
    fn size(&self) -> u64 {
        self.inner.size()
    }
}

fn opts() -> mkfs::MkfsOptions {
    let mut seed = 0x51ed_c0ffee_u64 ^ 0xa5a5_a5a5;
    let mut uuid = || {
        let mut u = [0u8; 16];
        for b in u.iter_mut() {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *b = (seed >> 33) as u8;
        }
        u[6] = (u[6] & 0x0f) | 0x40;
        u[8] = (u[8] & 0x3f) | 0x80;
        u
    };
    mkfs::MkfsOptions {
        label: "eclipse".into(),
        fsid: uuid(),
        chunk_uuid: uuid(),
        dev_uuid: uuid(),
        subvol_uuid: uuid(),
        now: (1_700_000_000, 0),
    }
}

/// Extract a `file_size` "package" in 64 KiB chunks then `fsync`, exactly like
/// apk. Returns the result of the operation that the EIO would surface from.
fn extract_and_sync(fs: &mut Btrfs, file_size: u64) -> Result<()> {
    let root = fs.root_ino();
    let file = fs.create(root, "libLLVM.so", FileKind::Regular, 0o755, 0)?;
    let chunk = 64 * 1024usize;
    let buf = vec![0xABu8; chunk];
    let mut off = 0u64;
    while off < file_size {
        let n = (chunk as u64).min(file_size - off) as usize;
        let w = fs.write(file, off, &buf[..n])?;
        assert_eq!(w, n, "short write at {off}");
        off += n as u64;
    }
    // apk fsync()s the extracted file; this is the FLUSH CACHE that fails on
    // real hardware.
    fs.sync()
}

/// A single FLUSH failure during the final fsync surfaces as `Error::Io`: the
/// fsync must not report success over a flush the device failed (fsync(2):
/// EIO).
#[test]
fn transient_flush_failure_reproduces_eio() {
    let mem = MemDev::new(512 * 1024 * 1024);
    // Format on the perfect device, then mount through the fault injector.
    mkfs::format(&*mem, &opts()).unwrap();
    let flaky = Flaky::new(mem, /*fail_sync_on=*/ 1, /*fail_write_on=*/ 0);
    let dev: Arc<dyn BlockDevice> = flaky.clone();
    let mut fs = Btrfs::mount(dev, false).unwrap();

    let res = extract_and_sync(&mut fs, 48 * 1024 * 1024);
    assert!(
        matches!(res, Err(Error::Io)),
        "expected the transient flush fault to surface as EIO, got {res:?}"
    );
    assert_eq!(flaky.injected(), 1, "exactly one fault should have fired");
}

/// A single *write/metadata* command fault mid-extraction also surfaces as
/// EIO: the filesystem does not retry on its own, that is the device
/// layer's call.
#[test]
fn transient_write_failure_reproduces_eio() {
    let mem = MemDev::new(512 * 1024 * 1024);
    mkfs::format(&*mem, &opts()).unwrap();
    // Fail the 1000th backing write — well into the large file, like a hiccup on
    // one of the ~thousands of commands a big file needs.
    let flaky = Flaky::new(mem, 0, 1000);
    let dev: Arc<dyn BlockDevice> = flaky.clone();
    let mut fs = Btrfs::mount(dev, false).unwrap();

    let res = extract_and_sync(&mut fs, 64 * 1024 * 1024);
    assert!(
        matches!(res, Err(Error::Io)),
        "expected the transient write fault to surface as EIO, got {res:?}"
    );
    assert_eq!(flaky.injected(), 1);
}

/// dm-error: every write fails while `broken` is set, and nothing reaches
/// the medium.
struct Broken {
    inner: Arc<dyn BlockDevice>,
    broken: std::sync::atomic::AtomicBool,
}

impl BlockDevice for Broken {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.inner.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        if self.broken.load(Ordering::Relaxed) {
            return Err(Error::Io);
        }
        self.inner.write_at(offset, buf)
    }
    fn sync(&self) -> Result<()> {
        if self.broken.load(Ordering::Relaxed) {
            return Err(Error::Io);
        }
        self.inner.sync()
    }
    fn size(&self) -> u64 {
        self.inner.size()
    }
}

/// xfstests generic/329: a write over a reflinked (shared) range that the
/// device refuses leaves the file as it was, once the device works again
/// and the volume is mounted afresh.
#[test]
fn a_refused_write_over_a_shared_range_leaves_the_file_as_it_was() {
    let mem = MemDev::new(256 * 1024 * 1024);
    mkfs::format(&*mem, &opts()).unwrap();
    let dev = Arc::new(Broken {
        inner: mem.clone(),
        broken: false.into(),
    });
    let len = 4usize << 20;
    let mut want = vec![0x61u8; len];
    {
        let mut fs = Btrfs::mount(dev.clone(), false).unwrap();
        let root = fs.root_ino();
        let a = fs
            .create(root, "file1", FileKind::Regular, 0o644, 0)
            .unwrap();
        fs.write(a, 0, &want).unwrap();
        let b = fs
            .create(root, "file2", FileKind::Regular, 0o644, 0)
            .unwrap();
        fs.clone_range(a, 0, b, 0, 0).unwrap();
        fs.write(b, 1 << 20, &[0x63]).unwrap();
        fs.sync().unwrap();
        dev.broken.store(true, Ordering::Relaxed);
        for off in (0..len).step_by(1 << 20) {
            assert!(fs.write(b, off as u64, &vec![0x62u8; 1 << 20]).is_err());
        }
        dev.broken.store(false, Ordering::Relaxed);
        let _ = fs.sync();
    }
    want[1 << 20] = 0x63;
    let mut fs = Btrfs::mount(dev.clone(), false).unwrap();
    let root = fs.root_ino();
    let b = fs.lookup(root, "file2").unwrap();
    let mut got = vec![0u8; len];
    assert_eq!(fs.read(b, 0, &mut got).unwrap(), len);
    assert!(
        got == want,
        "file2 changed under a write the device refused"
    );
}

/// xfstests generic/250: a write over preallocated room that the device
/// refuses leaves the room preallocated (zeros), once the device works
/// again and the volume is mounted afresh.
#[test]
fn a_refused_write_over_preallocated_room_leaves_it_as_it_was() {
    let mem = MemDev::new(256 * 1024 * 1024);
    // Free space holds old bytes, as a used disk does.
    mem.data.lock().unwrap().fill(0xee);
    mkfs::format(&*mem, &opts()).unwrap();
    let dev = Arc::new(Broken {
        inner: mem.clone(),
        broken: false.into(),
    });
    let len = 1usize << 20;
    let mut want = vec![0u8; len];
    {
        let mut fs = Btrfs::mount(dev.clone(), false).unwrap();
        let root = fs.root_ino();
        let f = fs
            .create(root, "file2", FileKind::Regular, 0o644, 0)
            .unwrap();
        fs.fallocate(f, 0, len as u64, false).unwrap();
        fs.write(f, 4096, &[0x63]).unwrap();
        fs.sync().unwrap();
        dev.broken.store(true, Ordering::Relaxed);
        assert!(fs.write(f, 8192, &vec![0x62u8; len - 8192]).is_err());
        dev.broken.store(false, Ordering::Relaxed);
        let _ = fs.sync();
    }
    want[4096] = 0x63;
    let mut fs = Btrfs::mount(dev.clone(), false).unwrap();
    let root = fs.root_ino();
    let f = fs.lookup(root, "file2").unwrap();
    let mut got = vec![1u8; len];
    assert_eq!(fs.read(f, 0, &mut got).unwrap(), len);
    assert!(
        got == want,
        "file2 changed under a write the device refused"
    );
}
