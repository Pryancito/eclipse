//! `/proc/sys/vm/{dirty_background_bytes,dirty_background_ratio,
//! dirty_bytes,dirty_expire_centisecs,dirty_ratio,dirty_writeback_centisecs,
//! dirtytime_expire_seconds}`: the writeback thresholds and ages of
//! `mm/page-writeback.c`. A ratio and its byte count are one setting, as on
//! Linux: writing one zeroes the other (generic/460 saves both ratios, sets
//! them and puts them back, and failed at the missing files).
//!
//! They are kept, not acted on: the page cache writes back on its own
//! schedule. Tests that set them to make writeback immediate (generic/622
//! writes 0, 1 and 1 and puts the old values back) failed at the `echo`.

use super::*;
use core::sync::atomic::{AtomicU64, Ordering};

static EXPIRE: AtomicU64 = AtomicU64::new(3000);
static WRITEBACK: AtomicU64 = AtomicU64::new(500);
static DIRTYTIME: AtomicU64 = AtomicU64::new(12 * 60 * 60);
static BG_RATIO: AtomicU64 = AtomicU64::new(10);
static BG_BYTES: AtomicU64 = AtomicU64::new(0);
static RATIO: AtomicU64 = AtomicU64::new(20);
static BYTES: AtomicU64 = AtomicU64::new(0);

/// Smallest `dirty_bytes`: two pages (`dirty_bytes_min`).
const DIRTY_BYTES_MIN: u64 = 2 * 4096;

fn number(text: &str) -> Result<u64> {
    let n: i64 = text.trim().parse().map_err(|_| FsError::InvalidParam)?;
    if n < 0 {
        return Err(FsError::InvalidParam);
    }
    Ok(n as u64)
}

/// A percentage, 0 to 100, which takes over from its byte count.
fn store_ratio(ratio: &AtomicU64, bytes: &AtomicU64, text: &str) -> Result<()> {
    let n = number(text)?;
    if n > 100 {
        return Err(FsError::InvalidParam);
    }
    ratio.store(n, Ordering::Relaxed);
    bytes.store(0, Ordering::Relaxed);
    Ok(())
}

/// A byte count at least `min`, which takes over from its ratio.
fn store_bytes(bytes: &AtomicU64, ratio: &AtomicU64, min: u64, text: &str) -> Result<()> {
    let n = number(text)?;
    if n < min {
        return Err(FsError::InvalidParam);
    }
    bytes.store(n, Ordering::Relaxed);
    if n != 0 {
        ratio.store(0, Ordering::Relaxed);
    }
    Ok(())
}

/// The first of the inode numbers the files take, one each.
const FIRST_INODE: usize = 360;

fn store(v: &AtomicU64, text: &str) -> Result<()> {
    let n: i64 = text.trim().parse().map_err(|_| FsError::InvalidParam)?;
    if n < 0 || n > i32::MAX as i64 {
        return Err(FsError::InvalidParam);
    }
    v.store(n as u64, Ordering::Relaxed);
    Ok(())
}

/// A file's name, how it reads and how a write is taken.
type Knob = (&'static str, fn() -> String, fn(&str) -> Result<()>);

/// The files, in the order Linux lists them.
const FILES: [Knob; 7] = [
    (
        "dirty_background_bytes",
        || format!("{}\n", BG_BYTES.load(Ordering::Relaxed)),
        |t| store_bytes(&BG_BYTES, &BG_RATIO, 0, t),
    ),
    (
        "dirty_background_ratio",
        || format!("{}\n", BG_RATIO.load(Ordering::Relaxed)),
        |t| store_ratio(&BG_RATIO, &BG_BYTES, t),
    ),
    (
        "dirty_bytes",
        || format!("{}\n", BYTES.load(Ordering::Relaxed)),
        |t| store_bytes(&BYTES, &RATIO, DIRTY_BYTES_MIN, t),
    ),
    (
        "dirty_expire_centisecs",
        || format!("{}\n", EXPIRE.load(Ordering::Relaxed)),
        |t| store(&EXPIRE, t),
    ),
    (
        "dirty_ratio",
        || format!("{}\n", RATIO.load(Ordering::Relaxed)),
        |t| store_ratio(&RATIO, &BYTES, t),
    ),
    (
        "dirty_writeback_centisecs",
        || format!("{}\n", WRITEBACK.load(Ordering::Relaxed)),
        |t| store(&WRITEBACK, t),
    ),
    (
        "dirtytime_expire_seconds",
        || format!("{}\n", DIRTYTIME.load(Ordering::Relaxed)),
        |t| store(&DIRTYTIME, t),
    ),
];

/// How many files there are.
pub(super) const COUNT: usize = FILES.len();

/// The `i`th name.
pub(super) fn name(i: usize) -> Option<&'static str> {
    FILES.get(i).map(|f| f.0)
}

/// The file called `name`, if it is one of these.
pub(super) fn find(name: &str) -> Option<Arc<dyn INode>> {
    let i = FILES.iter().position(|f| f.0 == name)?;
    Some(Arc::new(ProcSysWritableINode {
        inode: FIRST_INODE + i,
        generate: FILES[i].1,
        store: FILES[i].2,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(name: &str) -> String {
        let f = find(name).unwrap();
        let mut buf = [0u8; 64];
        let n = f.read_at(0, &mut buf).unwrap();
        String::from(core::str::from_utf8(&buf[..n]).unwrap())
    }

    #[test]
    fn a_written_age_reads_back_and_a_bad_one_is_refused() {
        let f = find("dirtytime_expire_seconds").unwrap();
        let old = read("dirtytime_expire_seconds");
        f.write_at(0, b"1\n").unwrap();
        assert_eq!(read("dirtytime_expire_seconds"), "1\n");
        assert!(f.write_at(0, b"-1\n").is_err());
        assert!(f.write_at(0, b"x\n").is_err());
        f.write_at(0, old.as_bytes()).unwrap();
        assert_eq!(name(7), None);
        assert!(find("dirty_expire_centisecs").is_some());
    }

    /// generic/460 reads both ratios, writes them and puts them back.
    #[test]
    fn a_ratio_and_its_byte_count_are_one_setting() {
        let old = (read("dirty_ratio"), read("dirty_background_ratio"));
        assert_eq!(old, (String::from("20\n"), String::from("10\n")));
        let f = find("dirty_bytes").unwrap();
        assert!(f.write_at(0, b"4096\n").is_err(), "under two pages");
        f.write_at(0, b"1048576\n").unwrap();
        assert_eq!(read("dirty_ratio"), "0\n");
        let r = find("dirty_ratio").unwrap();
        assert!(r.write_at(0, b"101\n").is_err());
        r.write_at(0, old.0.as_bytes()).unwrap();
        assert_eq!(read("dirty_bytes"), "0\n");
        assert_eq!(read("dirty_ratio"), "20\n");
        let b = find("dirty_background_ratio").unwrap();
        b.write_at(0, b"5\n").unwrap();
        assert_eq!(read("dirty_background_ratio"), "5\n");
        b.write_at(0, old.1.as_bytes()).unwrap();
        assert_eq!(read("dirty_background_bytes"), "0\n");
    }
}
