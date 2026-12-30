//! `/proc/sys/vm/{dirty_expire_centisecs,dirty_writeback_centisecs,
//! dirtytime_expire_seconds}`: the writeback ages of `mm/page-writeback.c`.
//!
//! They are kept, not acted on: the page cache writes back on its own
//! schedule. Tests that set them to make writeback immediate (generic/622
//! writes 0, 1 and 1 and puts the old values back) failed at the `echo`.

use super::*;
use core::sync::atomic::{AtomicU64, Ordering};

static EXPIRE: AtomicU64 = AtomicU64::new(3000);
static WRITEBACK: AtomicU64 = AtomicU64::new(500);
static DIRTYTIME: AtomicU64 = AtomicU64::new(12 * 60 * 60);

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
const FILES: [Knob; 3] = [
    (
        "dirty_expire_centisecs",
        || format!("{}\n", EXPIRE.load(Ordering::Relaxed)),
        |t| store(&EXPIRE, t),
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
        assert_eq!(name(3), None);
        assert!(find("dirty_expire_centisecs").is_some());
    }
}
