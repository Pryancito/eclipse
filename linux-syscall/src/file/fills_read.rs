//! Which reads `read(2)` fills whole (see [`fills_every_read`]).

/// Whether a `read(2)` of `len` bytes from a file of this kind is filled
/// whole, as Linux fills it, rather than ending after the first
/// [`SYSCALL_IO_MAX`](super::SYSCALL_IO_MAX) slice: a regular file, a block
/// device, and the memory devices that make bytes up -- `/dev/zero`,
/// `/dev/full`, `/dev/random`, `/dev/urandom` (major 1, minors 5, 7, 8, 9).
///
/// Those devices were left out, so a read of 1 MiB from `/dev/zero` came
/// back as 64 KiB. Every `dd if=/dev/zero bs=1M count=N` then wrote a
/// sixteenth of what it was asked (`0+N records in`): the 3097 MiB ESP image
/// `make qemu` builds came out at 194 MiB, and `mcopy` said "Disk full".
/// A pipe, a tty or a socket still returns what it has: nothing here waits
/// for more.
pub(super) fn fills_every_read(type_: linux_object::fs::vfs::FileType, rdev: usize) -> bool {
    use linux_object::fs::vfs::FileType;
    match type_ {
        FileType::File | FileType::BlockDevice => true,
        FileType::CharDevice => {
            let (major, minor) = ((rdev >> 8) & 0xfff, rdev & 0xff);
            major == 1 && matches!(minor, 5 | 7 | 8 | 9)
        }
        _ => false,
    }
}

#[cfg(test)]
mod fills_every_read_tests {
    use super::fills_every_read;
    use linux_object::fs::vfs::{make_rdev, FileType};

    /// `/dev/zero` and its kin are filled whole, like a file; `/dev/null`,
    /// `/dev/kmsg` (one record per read) and a tty are not.
    #[test]
    fn the_memory_devices_fill_a_read_and_the_others_do_not() {
        assert!(fills_every_read(FileType::File, 0));
        assert!(fills_every_read(FileType::BlockDevice, make_rdev(259, 0)));
        for minor in [5, 7, 8, 9] {
            assert!(
                fills_every_read(FileType::CharDevice, make_rdev(1, minor)),
                "1:{}",
                minor
            );
        }
        for (major, minor) in [(1, 3), (1, 11), (4, 1), (5, 0), (136, 0)] {
            assert!(
                !fills_every_read(FileType::CharDevice, make_rdev(major, minor)),
                "{}:{}",
                major,
                minor
            );
        }
        assert!(!fills_every_read(FileType::NamedPipe, 0));
        assert!(!fills_every_read(FileType::Socket, 0));
    }
}
