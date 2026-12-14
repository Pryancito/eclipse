//! The i386 `statfs` structures against Linux's `fs/statfs.c` and
//! `arch/x86/include/asm/compat.h`.

use super::*;

fn sample() -> StatFs {
    let mut s = StatFs {
        f_type: 0,
        f_bsize: 0,
        f_blocks: 0,
        f_bfree: 0,
        f_bavail: 0,
        f_files: 0,
        f_ffree: 0,
        f_fsid: (0, 0),
        f_namelen: 0,
        f_frsize: 0,
        f_flags: 0,
        f_spare: [0; 4],
    };
    s.f_type = 0xEF53;
    s.f_bsize = 4096;
    s.f_blocks = 0x1_0000_0002;
    s.f_bfree = 0x3_0000_0004;
    s.f_bavail = 5;
    s.f_files = u64::MAX;
    s.f_ffree = 7;
    s.f_fsid = (8, 9);
    s.f_namelen = 255;
    s.f_frsize = 4096;
    s.f_flags = 0x20;
    s
}

#[test]
fn statfs64_is_84_bytes_with_each_count_split_low_half_first() {
    let w = statfs64_words(&sample()).unwrap();
    assert_eq!(w.len() * 4, STATFS64_SIZE);
    assert_eq!(&w[..2], &[0xEF53, 4096]);
    // f_blocks at offset 8, f_bfree at 16: low half first.
    assert_eq!(&w[2..6], &[2, 1, 4, 3]);
    assert_eq!(&w[8..10], &[u32::MAX, u32::MAX], "f_files at offset 32");
    assert_eq!(
        &w[12..17],
        &[8, 9, 255, 4096, 0x20],
        "fsid, namelen, frsize, flags at 48.."
    );
}

#[test]
fn statfs_overflows_on_a_count_above_32_bits_and_keeps_unknown() {
    assert_eq!(statfs32_words(&sample()), Err(LxError::EOVERFLOW));
    let mut s = sample();
    s.f_blocks = 2;
    s.f_bfree = 4;
    let w = statfs32_words(&s).unwrap();
    assert_eq!(w.len() * 4, 64);
    assert_eq!(&w[..7], &[0xEF53, 4096, 2, 4, 5, u32::MAX, 7]);
    s.f_ffree = 1 << 32;
    assert_eq!(statfs32_words(&s), Err(LxError::EOVERFLOW));
}
