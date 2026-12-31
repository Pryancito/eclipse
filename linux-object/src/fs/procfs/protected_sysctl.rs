//! `/proc/sys/fs/protected_{symlinks,hardlinks,fifos,regular}`: the
//! switches of `crate::fs::protected` (generic/597, generic/598).

use super::*;
use crate::fs::protected::{FIFOS, HARDLINKS, REGULAR, SYMLINKS};
use core::sync::atomic::{AtomicU8, Ordering};

/// The first of the inode numbers the files take, one each.
const FIRST_INODE: usize = 370;

/// `proc_dointvec_minmax` with `0..=max`: anything else is `EINVAL`.
fn store(v: &AtomicU8, max: u8, text: &str) -> Result<()> {
    let n: i64 = text.trim().parse().map_err(|_| FsError::InvalidParam)?;
    if !(0..=max as i64).contains(&n) {
        return Err(FsError::InvalidParam);
    }
    v.store(n as u8, Ordering::Relaxed);
    Ok(())
}

/// A file's name, how it reads and how a write is taken.
type Knob = (&'static str, fn() -> String, fn(&str) -> Result<()>);

/// The files, in the order Linux lists them.
const FILES: [Knob; 4] = [
    (
        "protected_fifos",
        || format!("{}\n", FIFOS.load(Ordering::Relaxed)),
        |t| store(&FIFOS, 2, t),
    ),
    (
        "protected_hardlinks",
        || format!("{}\n", HARDLINKS.load(Ordering::Relaxed)),
        |t| store(&HARDLINKS, 1, t),
    ),
    (
        "protected_regular",
        || format!("{}\n", REGULAR.load(Ordering::Relaxed)),
        |t| store(&REGULAR, 2, t),
    ),
    (
        "protected_symlinks",
        || format!("{}\n", SYMLINKS.load(Ordering::Relaxed)),
        |t| store(&SYMLINKS, 1, t),
    ),
];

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

    #[test]
    fn a_switch_takes_only_its_levels() {
        let f = find("protected_fifos").unwrap();
        let mut buf = [0u8; 8];
        let n = f.read_at(0, &mut buf).unwrap();
        let old = String::from(core::str::from_utf8(&buf[..n]).unwrap());
        assert!(f.write_at(0, b"3\n").is_err());
        assert!(f.write_at(0, b"x\n").is_err());
        f.write_at(0, old.as_bytes()).unwrap();
        assert!(find("protected_symlinks")
            .unwrap()
            .write_at(0, b"2\n")
            .is_err());
        assert_eq!(name(4), None);
    }
}
