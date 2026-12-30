//! `/proc/sys/kernel/core_*` ([`crate::coredump`]): `core_pattern`,
//! `core_uses_pid`, `core_pipe_limit`, `core_file_note_size_limit`,
//! `core_sort_vma` and the read-only `core_modes`. A value out of range, or a
//! socket pattern no socket could be found by, is `EINVAL` and changes
//! nothing.

use super::*;
use crate::coredump as cd;
use core::convert::TryFrom;

/// The first of the inode numbers the files take, one each.
const FIRST_INODE: usize = 330;

fn int(text: &str) -> Result<i64> {
    text.trim().parse().map_err(|_| FsError::InvalidParam)
}

fn ok(b: bool) -> Result<()> {
    if b {
        Ok(())
    } else {
        Err(FsError::InvalidParam)
    }
}

/// Whether the writer lives in the mount namespace the machine booted with
/// (a socket pattern names a path only that namespace can resolve).
fn writer_in_initial_mnt_ns() -> bool {
    current_process()
        .and_then(|p| p.try_linux().map(|l| l.mnt_ns().is_initial()))
        .unwrap_or(true)
}

/// A file's name, how it reads and how a write is taken.
type Knob = (&'static str, fn() -> String, fn(&str) -> Result<()>);

/// The writable files, in the order Linux lists them.
const FILES: [Knob; 5] = [
    (
        "core_file_note_size_limit",
        || format!("{}\n", cd::core_file_note_size_limit()),
        |t| ok(cd::set_core_file_note_size_limit(int(t)?)),
    ),
    (
        "core_pattern",
        || format!("{}\n", cd::core_pattern()),
        |t| {
            ok(cd::set_core_pattern(
                t.as_bytes(),
                writer_in_initial_mnt_ns(),
            ))
        },
    ),
    (
        "core_pipe_limit",
        || format!("{}\n", cd::core_pipe_limit()),
        |t| ok(cd::set_core_pipe_limit(int(t)?)),
    ),
    (
        "core_sort_vma",
        || format!("{}\n", cd::core_sort_vma()),
        |t| ok(cd::set_core_sort_vma(int(t)?)),
    ),
    (
        "core_uses_pid",
        || format!("{}\n", cd::core_uses_pid()),
        |t| {
            let v = int(t)?;
            ok(i32::try_from(v).map(cd::set_core_uses_pid).is_ok())
        },
    ),
];

/// How many files [`name`] lists.
pub(super) const COUNT: usize = FILES.len() + 1;

/// The names, `core_modes` first.
pub(super) fn name(i: usize) -> Option<&'static str> {
    match i {
        0 => Some("core_modes"),
        _ => FILES.get(i - 1).map(|f| f.0),
    }
}

/// The file called `name`, if it is one of these.
pub(super) fn find(name: &str) -> Option<Arc<dyn INode>> {
    if name == "core_modes" {
        return Some(Arc::new(ProcSysValueINode(ProcSeqINode {
            inode: FIRST_INODE,
            generate: || format!("{}\n", cd::CORE_MODES),
        })));
    }
    let i = FILES.iter().position(|f| f.0 == name)?;
    Some(Arc::new(ProcSysWritableINode {
        inode: FIRST_INODE + 1 + i,
        generate: FILES[i].1,
        store: FILES[i].2,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(name: &str) -> String {
        let f = find(name).unwrap();
        let mut buf = [0u8; 256];
        let n = f.read_at(0, &mut buf).unwrap();
        String::from(core::str::from_utf8(&buf[..n]).unwrap())
    }

    #[test]
    fn every_listed_name_is_found() {
        let mut i = 0;
        while let Some(n) = name(i) {
            assert!(find(n).is_some(), "{}", n);
            i += 1;
        }
        assert_eq!(i, 6);
    }

    #[test]
    fn core_modes_lists_the_three_targets() {
        assert_eq!(read("core_modes"), "file\npipe\nsocket\n");
    }

    #[test]
    fn note_size_limit_refuses_out_of_range() {
        let f = find("core_file_note_size_limit").unwrap();
        assert!(f.write_at(0, b"1\n").is_err());
        assert!(f.write_at(0, b"nope\n").is_err());
    }
}
