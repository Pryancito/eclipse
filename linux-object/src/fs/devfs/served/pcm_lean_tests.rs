//! `ualsa.lean`'s page ([`super::pcm_lean`]): a `SYNC_PTR` that only reads
//! is answered from it only when it is whole and this open's, and then with
//! the fields where alsa-lib reads them.

use super::pcm_lean::{answer_sync_ptr, read_page};
use super::*;
use core::convert::TryInto;

const MAGIC: u64 = 0x4e41_454c;

fn page(seq: u64, fh: u32) -> [u64; 8] {
    [
        seq,
        MAGIC | (fh as u64) << 32,
        3,             // RUNNING
        12_345,        // hw_ptr
        16_000,        // appl_ptr
        3_000,         // avail_min
        7_250_000_123, // tstamp
        0,
    ]
}

fn write_words(vmo: &VmObject, at: usize, w: &[u64; 8]) {
    let mut b = [0u8; 64];
    for (i, v) in w.iter().enumerate() {
        b[i * 8..i * 8 + 8].copy_from_slice(&v.to_ne_bytes());
    }
    vmo.write(at, &b).unwrap();
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_ne_bytes(b[at..at + 8].try_into().unwrap())
}

fn i32_at(b: &[u8], at: usize) -> i32 {
    i32::from_ne_bytes(b[at..at + 4].try_into().unwrap())
}

#[test]
fn a_whole_page_is_read_and_one_being_written_is_not() {
    let vmo = VmObject::new_paged(1);
    write_words(&vmo, 0, &page(4, 9));
    assert_eq!(read_page(&vmo, 0), Some(page(4, 9)));
    // Odd: the server is between its writes.
    write_words(&vmo, 0, &page(5, 9));
    assert_eq!(read_page(&vmo, 0), None);
}

#[test]
fn the_reply_carries_the_page_where_alsa_lib_reads_it() {
    // flags APPL | AVAIL_MIN, the rest as the program left it.
    let mut sp = vec![0xaau8; 136];
    sp[..4].copy_from_slice(&6u32.to_ne_bytes());
    let back = answer_sync_ptr(&sp, &page(2, 9), 9).unwrap();
    assert_eq!(back.len(), 136);
    assert_eq!(&back[..4], &6u32.to_ne_bytes());
    assert_eq!(i32_at(&back, 8), 3);
    assert_eq!(u64_at(&back, 16), 12_345);
    assert_eq!(u64_at(&back, 24), 7);
    assert_eq!(u64_at(&back, 32), 250_000_123);
    assert_eq!(i32_at(&back, 40), 3);
    assert_eq!(u64_at(&back, 72), 16_000);
    assert_eq!(u64_at(&back, 80), 3_000);
    // What the page does not say is left as it was.
    assert_eq!(back[48], 0xaa);
    assert_eq!(back[100], 0xaa);
}

#[test]
fn another_opens_page_or_none_is_not_used() {
    let sp = vec![0u8; 136];
    assert!(answer_sync_ptr(&sp, &page(2, 9), 8).is_none());
    // No open on the server's side.
    assert!(answer_sync_ptr(&sp, &page(2, 0), 0).is_none());
    // Not a page of the kind.
    let mut other = page(2, 9);
    other[1] = 9u64 << 32;
    assert!(answer_sync_ptr(&sp, &other, 9).is_none());
    // Too short to be a SYNC_PTR.
    assert!(answer_sync_ptr(&sp[..100], &page(2, 9), 9).is_none());
}
