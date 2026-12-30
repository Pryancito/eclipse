//! `/proc/sys/vm/nr_hugepages`, `nr_hugepages_mempolicy` (the same pool:
//! there is one memory node) and `nr_overcommit_hugepages`
//! ([`crate::hugetlb`]). A value that is not a number is `EINVAL` and changes
//! nothing. And the hugetlb lines of `/proc/meminfo`.

use super::*;
use crate::hugetlb as h;

/// The first of the inode numbers the files take, one each.
const FIRST_INODE: usize = 440;

fn count(text: &str) -> Result<usize> {
    text.trim().parse().map_err(|_| FsError::InvalidParam)
}

/// A file's name, how it reads and how a write is taken.
type Knob = (&'static str, fn() -> String, fn(&str) -> Result<()>);

const FILES: [Knob; 3] = [
    (
        "nr_hugepages",
        || format!("{}\n", h::nr_hugepages()),
        |t| {
            h::set_nr_hugepages(count(t)?);
            Ok(())
        },
    ),
    (
        "nr_hugepages_mempolicy",
        || format!("{}\n", h::nr_hugepages()),
        |t| {
            h::set_nr_hugepages(count(t)?);
            Ok(())
        },
    ),
    (
        "nr_overcommit_hugepages",
        || format!("{}\n", h::nr_overcommit_hugepages()),
        |t| {
            h::set_nr_overcommit_hugepages(count(t)?);
            Ok(())
        },
    ),
];

/// The `i`-th name.
pub(super) fn entry(i: usize) -> Result<String> {
    FILES
        .get(i)
        .map(|f| f.0.into())
        .ok_or(FsError::EntryNotFound)
}

/// The file called `name`, if it is one of these.
pub(super) fn find(name: &str) -> Result<Arc<dyn INode>> {
    let i = FILES
        .iter()
        .position(|f| f.0 == name)
        .ok_or(FsError::EntryNotFound)?;
    Ok(Arc::new(ProcSysWritableINode {
        inode: FIRST_INODE + i,
        generate: FILES[i].1,
        store: FILES[i].2,
    }))
}

/// The hugetlb lines of `/proc/meminfo`, in Linux's layout
/// (`hugetlb_report_meminfo`). liburing reads `Hugepagesize:` to size the
/// rings it places in huge pages itself.
pub(super) fn meminfo_text(c: crate::hugetlb::Counters) -> String {
    let kb = crate::hugetlb::HPAGE_SIZE / 1024;
    format!(
        "HugePages_Total: {:>5}\nHugePages_Free:  {:>5}\nHugePages_Rsvd:  {:>5}\nHugePages_Surp:  {:>5}\nHugepagesize:   {:>8} kB\nHugetlb:        {:>8} kB\n",
        c.total,
        c.free,
        c.rsvd,
        c.surp,
        kb,
        c.total * kb
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_listed_name_is_found() {
        let mut i = 0;
        while let Ok(n) = entry(i) {
            assert!(find(&n).is_ok(), "{}", n);
            i += 1;
        }
        assert_eq!(i, 3);
        assert!(find("nr_hugepages_nope").is_err());
    }

    #[test]
    fn a_word_is_refused() {
        let f = find("nr_overcommit_hugepages").unwrap();
        assert!(f.write_at(0, b"lots\n").is_err());
        assert!(f.write_at(0, b"-1\n").is_err());
    }

    /// Reads only: the pool is the machine's, and `hugetlb`'s own test
    /// sets it.
    #[test]
    fn values_read_as_numbers() {
        for name in ["nr_hugepages", "nr_overcommit_hugepages"] {
            let f = find(name).unwrap();
            let mut buf = [0u8; 32];
            let n = f.read_at(0, &mut buf).unwrap();
            let text = core::str::from_utf8(&buf[..n]).unwrap();
            assert!(text.ends_with('\n'));
            assert!(text.trim().parse::<usize>().is_ok(), "{}", text);
        }
    }
}
