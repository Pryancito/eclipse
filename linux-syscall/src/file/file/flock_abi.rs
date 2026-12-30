//! `struct flock`, as `fcntl(2)`'s record locks carry it.

/// `struct flock` from `<fcntl.h>` (x86-64/generic 64-bit layout: the i16
/// pair, 4 bytes padding, two i64s, an i32 and tail padding — 32 bytes).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct Flock {
    /// F_RDLCK / F_WRLCK / F_UNLCK.
    pub l_type: i16,
    /// SEEK_SET / SEEK_CUR / SEEK_END base for `l_start`.
    pub l_whence: i16,
    /// The alignment hole before `l_start`, spelt out so `F_GETLK` copies
    /// zeros out and not kernel stack bytes. Always zeros.
    pub _pad: [u8; 4],
    /// Offset relative to `l_whence`.
    pub l_start: i64,
    /// Byte count; 0 = to EOF and beyond, negative = the range before start.
    pub l_len: i64,
    /// Owner pid, filled in by F_GETLK.
    pub l_pid: i32,
    /// Tail padding, zeroed like `_pad`.
    pub _tail: [u8; 4],
}
