//! The legacy x86_64 vsyscall page (`0xffffffffff600000`): where it is and
//! what its three entries are. The loader answers calls into it
//! (`emulate_vsyscall`); `/proc/<pid>/maps` lists it as `[vsyscall]`, as
//! Linux does for every 64-bit process in its default `xonly` mode.

/// The page.
pub const VSYSCALL_PAGE: usize = 0xffff_ffff_ff60_0000;

/// The syscall number the entry at `addr` makes: `gettimeofday` at
/// `+0x000`, `time` at `+0x400`, `getcpu` at `+0x800`. Any other address
/// in the page is no entry (Linux: "misaligned vsyscall", `SIGSEGV`).
pub fn entry_syscall(addr: usize) -> Option<usize> {
    const GETTIMEOFDAY: usize = 96;
    const TIME: usize = 201;
    const GETCPU: usize = 309;
    match addr.checked_sub(VSYSCALL_PAGE)? {
        0x000 => Some(GETTIMEOFDAY),
        0x400 => Some(TIME),
        0x800 => Some(GETCPU),
        _ => None,
    }
}

/// Its `/proc/<pid>/maps` row, as Linux writes it.
pub fn maps_row() -> &'static str {
    "ffffffffff600000-ffffffffff601000 --xp 00000000 00:00 0                  [vsyscall]\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_three_entries_and_nothing_else() {
        assert_eq!(entry_syscall(VSYSCALL_PAGE), Some(96));
        assert_eq!(entry_syscall(VSYSCALL_PAGE + 0x400), Some(201));
        assert_eq!(entry_syscall(VSYSCALL_PAGE + 0x800), Some(309));
        for off in [1, 0x3ff, 0x401, 0x7ff, 0xc00, 0xfff] {
            assert_eq!(entry_syscall(VSYSCALL_PAGE + off), None, "{:#x}", off);
        }
        assert_eq!(entry_syscall(VSYSCALL_PAGE - 0x400), None);
        assert_eq!(entry_syscall(0x400), None);
    }

    #[test]
    fn the_maps_row_is_one_execute_only_page_named_vsyscall() {
        let row = maps_row();
        let mut cols = row.split_whitespace();
        assert_eq!(cols.next(), Some("ffffffffff600000-ffffffffff601000"));
        assert_eq!(cols.next(), Some("--xp"));
        assert_eq!(row.trim_end().rsplit(' ').next(), Some("[vsyscall]"));
        assert!(row.ends_with('\n'));
    }
}
