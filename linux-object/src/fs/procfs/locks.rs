//! `/proc/locks`: every file lock held, one line each, as Linux's
//! `fs/locks.c` (`locks_show` / `lock_get_status`) prints them. It was not
//! there: `lslocks`, and xfstests generic/504 ("flock locks the fd then
//! exits, we should see the lock info even though the owner is dead"),
//! found nothing to read.

use super::*;
use crate::fs::{flock, record_lock};

/// `MAJOR()` and `MINOR()` of a `dev_t` in the encoding `stat` gives.
fn major_minor(dev: usize) -> (usize, usize) {
    let dev = dev as u64;
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    (major as usize, minor as usize)
}

/// What kind of lock a line is for.
#[derive(Clone, Copy)]
enum Kind {
    Flock,
    Posix,
    Ofd,
}

/// One line. `range` is `[start, end)` with `end == u64::MAX` to EOF; a
/// flock has none and prints `0 EOF`.
fn line(
    id: usize,
    kind: Kind,
    exclusive: bool,
    pid: i64,
    key: (usize, usize),
    range: (u64, u64),
) -> String {
    let head = match kind {
        Kind::Flock => "FLOCK  ADVISORY  ",
        Kind::Posix => "POSIX  ADVISORY  ",
        Kind::Ofd => "OFDLCK ADVISORY  ",
    };
    let rw = if exclusive { "WRITE " } else { "READ  " };
    let (major, minor) = major_minor(key.0);
    let tail = match (kind, range) {
        (Kind::Flock, _) => String::from("0 EOF"),
        (_, (start, u64::MAX)) => alloc::format!("{} EOF", start),
        // Linux's `fl_end` is the last byte, not one past it.
        (_, (start, end)) => alloc::format!("{} {}", start, end - 1),
    };
    alloc::format!(
        "{}: {}{}{} {:02x}:{:02x}:{} {}\n",
        id,
        head,
        rw,
        pid,
        major,
        minor,
        key.1,
        tail
    )
}

/// The file's contents now.
pub(super) fn content() -> String {
    let mut out = String::new();
    let mut id = 0;
    for l in record_lock::listing() {
        id += 1;
        let (kind, pid) = if l.ofd {
            (Kind::Ofd, -1)
        } else {
            (Kind::Posix, l.owner as i64)
        };
        out += &line(id, kind, l.exclusive, pid, l.key, (l.start, l.end));
    }
    for (key, exclusive, pid) in flock::listing() {
        id += 1;
        out += &line(id, Kind::Flock, exclusive, pid as i64, key, (0, u64::MAX));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_of_lock_reads_as_linux_prints_it() {
        // `ls -l /proc/locks` on Linux 6.18 with `flock`, `fcntl(F_SETLK)`
        // and `fcntl(F_OFD_SETLK)` held on files of a tmpfs at 00:2e.
        let key = ((0x00 << 8) | 0x2e, 108918);
        assert_eq!(
            line(1, Kind::Flock, true, 2210, key, (0, u64::MAX)),
            "1: FLOCK  ADVISORY  WRITE 2210 00:2e:108918 0 EOF\n"
        );
        assert_eq!(
            line(2, Kind::Posix, false, 77, key, (0, 10)),
            "2: POSIX  ADVISORY  READ  77 00:2e:108918 0 9\n"
        );
        assert_eq!(
            line(3, Kind::Ofd, true, -1, key, (4096, u64::MAX)),
            "3: OFDLCK ADVISORY  WRITE -1 00:2e:108918 4096 EOF\n"
        );
        assert_eq!(major_minor((8 << 8) | 1), (8, 1));
        // `makedev(259, 300)`: the minor's high bits sit above the major.
        assert_eq!(major_minor((259 << 8) | 44 | (256 << 12)), (259, 300));
    }

    #[test]
    fn a_flock_held_is_listed_with_its_file_and_taker() {
        let key = (0x2e, 999_501);
        flock::try_lock_by(key, 0x5150_0001, true, 4242).unwrap();
        let text = content();
        flock::unlock(key, 0x5150_0001);
        assert!(
            text.lines()
                .any(|l| l.contains("FLOCK  ADVISORY  WRITE 4242 00:2e:999501 0 EOF")),
            "{}",
            text
        );
        assert!(!content().contains(":999501 "));
    }
}
