//! A tmpfs hole costs nothing, and a write that runs out of room part way
//! returns what it wrote (xfstests generic/130 and the sparse-file tests).
//! A file kept a slot for every block of its length, holes included,
//! under the mount's budget, so one byte written 10 GiB into a file was
//! `ENOSPC` on a tmpfs with room.

use super::*;

const MIB: usize = 1024 * 1024;

#[test]
fn a_byte_far_past_the_end_costs_one_block() {
    let _g = super::tests::shared();
    let fs = RamFS::new_limited(MIB);
    let f = fs
        .root_inode()
        .create("sparse", FileType::File, 0o644)
        .unwrap();
    let far = 10usize << 30;
    assert_eq!(f.write_at(far, b"x"), Ok(1));
    let md = f.metadata().unwrap();
    assert_eq!(md.size, far + 1);
    assert!(
        md.blocks * 512 <= 4096,
        "{} bytes allocated for one byte",
        md.blocks * 512
    );
    let mut b = [1u8; 2];
    assert_eq!(f.read_at(far - 1, &mut b), Ok(2));
    assert_eq!(b, [0, b'x'], "the hole reads as zeros");
}

#[test]
fn a_write_that_runs_out_of_room_returns_what_it_wrote() {
    let _g = super::tests::shared();
    let fs = RamFS::new_limited(MIB);
    let f = fs
        .root_inode()
        .create("full", FileType::File, 0o644)
        .unwrap();
    let n = f.write_at(0, &alloc::vec![7u8; 2 * MIB]).unwrap();
    assert!(n > 0 && n <= MIB, "wrote {} of 2 MiB on a 1 MiB tmpfs", n);
    assert_eq!(f.metadata().unwrap().size, n);
    // Nothing more fits.
    assert_eq!(f.write_at(n, b"more"), Err(FsError::NoDeviceSpace));
}
