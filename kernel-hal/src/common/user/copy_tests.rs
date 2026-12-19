//! MK-04: every `UserPtr` access is a copy through `uaccess`, never a Rust
//! reference into user memory.
//!
//! The race the audit names -- the range checked, then unmapped or
//! write-protected by a sibling thread, then touched -- cannot be staged on
//! the host: a `libos` guest page is host memory and has no fault fixup. What
//! these tests do instead is the next best thing the `uaccess` fault injection
//! allows: the check passes (the test handler says the range is there) and
//! the copy behind it faults, exactly as it does on bare metal when the page
//! went away in between. Before MK-04 the accesses were plain dereferences
//! that the injection did not reach, so every one of these `Err`s was an
//! `Ok` read from (or written into) the page that was "gone": on the machine,
//! a kernel page fault the user's address space refuses to resolve.
//!
//! The concurrent version (a thread in `read`/`write`/`open` against one in
//! `munmap`/`mprotect`) runs on the real kernel: see the PR for the QEMU rig.

use super::*;
use crate::uaccess::testing::inject;
use crate::utils::test_frames::{allow_user_access, install, refuse_user_access};

/// A host buffer of `pages` pages starting on a page boundary, filled with
/// `fill`. Leaked, as the module's other tests do.
fn pages(pages: usize, fill: u8) -> usize {
    let buf = alloc::vec![fill; (pages + 1) * PAGE_SIZE].leak();
    (buf.as_ptr() as usize + PAGE_SIZE - 1) & !(PAGE_SIZE - 1)
}

fn bytes_at(addr: usize, len: usize) -> &'static [u8] {
    unsafe { core::slice::from_raw_parts(addr as *const u8, len) }
}

fn put(addr: usize, bytes: &[u8]) {
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), addr as *mut u8, bytes.len()) };
}

/// Run `f` with the next resolving `uaccess` copy of this thread faulting,
/// and check that it consumed the fault (so the access went through the
/// copy at all), then disarm.
fn with_one_fault<R>(f: impl FnOnce() -> R) -> R {
    inject(0, 1);
    let r = f();
    let consumed = !crate::uaccess::testing::take(false);
    inject(0, 0);
    assert!(consumed, "the access did not go through the uaccess copy");
    r
}

#[test]
fn a_read_whose_page_goes_away_after_the_check_is_efault() {
    install();
    let at = pages(1, 0x11);
    let p = UserInPtr::<u64>::from(at);
    assert_eq!(with_one_fault(|| p.read()), Err(Error::InvalidPointer));
    assert_eq!(
        with_one_fault(|| p.read_unaligned()),
        Err(Error::InvalidPointer)
    );
    assert_eq!(
        with_one_fault(|| p.read_if_not_null()),
        Err(Error::InvalidPointer)
    );
    assert_eq!(
        with_one_fault(|| p.read_array(4)).map(|v| v.len()),
        Err(Error::InvalidPointer)
    );
    let mut dst = [0u64; 3];
    assert_eq!(
        with_one_fault(|| p.read_into(&mut dst)),
        Err(Error::InvalidPointer)
    );
    // And with nothing injected the very same reads work.
    assert_eq!(p.read(), Ok(0x1111_1111_1111_1111));
    assert_eq!(p.read_array(2), Ok(alloc::vec![0x1111_1111_1111_1111; 2]));
}

#[test]
fn a_write_whose_page_goes_away_after_the_check_is_efault() {
    install();
    let at = pages(1, 0x22);
    let mut p = UserOutPtr::<u32>::from(at);
    assert_eq!(with_one_fault(|| p.write(7)), Err(Error::InvalidPointer));
    assert_eq!(
        with_one_fault(|| p.write_unaligned(7)),
        Err(Error::InvalidPointer)
    );
    assert_eq!(
        with_one_fault(|| p.write_if_not_null(7)),
        Err(Error::InvalidPointer)
    );
    assert_eq!(
        with_one_fault(|| p.write_array(&[1, 2, 3])),
        Err(Error::InvalidPointer)
    );
    let mut s = UserOutPtr::<u8>::from(at);
    assert_eq!(
        with_one_fault(|| s.write_cstring("abc")),
        Err(Error::InvalidPointer)
    );
    // The injected fault stores nothing.
    assert!(bytes_at(at, 16).iter().all(|&b| b == 0x22));
    p.write(7).unwrap();
    assert_eq!(UserInPtr::<u32>::from(at).read(), Ok(7));
}

#[test]
fn strings_and_string_arrays_are_copied_and_fault_like_any_access() {
    install();
    let at = pages(1, 0);
    put(at, b"hello\0");
    let s = UserInPtr::<u8>::from(at);
    assert_eq!(
        with_one_fault(|| s.as_c_bytes()),
        Err(Error::InvalidPointer)
    );
    assert_eq!(with_one_fault(|| s.as_c_str()), Err(Error::InvalidPointer));
    assert_eq!(with_one_fault(|| s.as_c_path()), Err(Error::InvalidPointer));
    assert_eq!(
        with_one_fault(|| s.read_string(5)),
        Err(Error::InvalidPointer)
    );
    // argv = { "hello", NULL } after the string.
    let argv = at + 64;
    put(argv, &at.to_ne_bytes());
    put(argv + 8, &0usize.to_ne_bytes());
    let a = UserInPtr::<UserInPtr<u8>>::from(argv);
    assert_eq!(
        with_one_fault(|| a.read_cstring_array()),
        Err(Error::InvalidPointer)
    );
    assert_eq!(
        a.read_cstring_array(),
        Ok(alloc::vec![String::from("hello")])
    );

    // What comes back is the kernel's: the user rewriting the bytes after
    // the call changes none of it (a `'static` slice of them did).
    let name = s.as_c_str().unwrap();
    let bytes = s.as_c_bytes().unwrap();
    let path = s.as_c_path().unwrap();
    put(at, b"HELLO\0");
    assert_eq!(name, "hello");
    assert_eq!(bytes, b"hello");
    assert_eq!(&*path, "hello");
    assert!(matches!(path, Cow::Owned(_)));
}

#[test]
fn iovec_gathers_go_through_the_copy() {
    install();
    let at = pages(1, b'q');
    // Two iovecs of 3 and 5 bytes over the same buffer.
    let list = at + 1024;
    put(list, &at.to_ne_bytes());
    put(list + 8, &3usize.to_ne_bytes());
    put(list + 16, &(at + 100).to_ne_bytes());
    put(list + 24, &5usize.to_ne_bytes());
    let iov = UserInPtr::<IoVecIn>::from(list).read_iovecs(2).unwrap();
    assert_eq!(iov.read_to_vec(), Ok(alloc::vec![b'q'; 8]));
    assert_eq!(
        with_one_fault(|| iov.read_to_vec()),
        Err(Error::InvalidPointer)
    );
    let mut buf = [0u8; 8];
    assert_eq!(
        with_one_fault(|| iov.read_bytes_at(0, &mut buf)),
        Err(Error::InvalidPointer)
    );
    assert_eq!(iov.read_bytes_at(2, &mut buf), Ok(6));

    let mut out = UserInPtr::<IoVecOut>::from(list).read_iovecs(2).unwrap();
    assert_eq!(
        with_one_fault(|| out.write_from_buf(b"abcdefgh")),
        Err(Error::InvalidPointer)
    );
    assert_eq!(out.write_from_buf(b"abcdefgh"), Ok(8));
    assert_eq!(bytes_at(at, 3), b"abc");
    assert_eq!(bytes_at(at + 100, 5), b"defgh");
}

/// The C-string scan copies in pieces that never cross a page, so its
/// answer is the same as the old byte-at-a-time walk's for every start and
/// length around the piece size and the page boundary.
#[test]
fn a_c_string_reads_the_same_wherever_it_starts_and_ends() {
    install();
    let at = pages(2, b'a');
    for start in [
        0,
        1,
        PAGE_SIZE - 300,
        PAGE_SIZE - 129,
        PAGE_SIZE - 128,
        PAGE_SIZE - 127,
        PAGE_SIZE - 1,
        PAGE_SIZE,
    ] {
        for len in [0usize, 1, 127, 128, 129, 255, 256, 257, 400] {
            // Fill, then terminate.
            put(at, &alloc::vec![b'a'; 2 * PAGE_SIZE]);
            if start + len >= 2 * PAGE_SIZE {
                continue;
            }
            unsafe { *((at + start + len) as *mut u8) = 0 };
            let got = UserInPtr::<u8>::from(at + start).as_c_bytes().unwrap();
            assert_eq!(got.len(), len, "start {start} len {len}");
            assert!(got.iter().all(|&b| b == b'a'));
        }
    }
}

/// A name with its NUL on a readable page is read without touching the page
/// after it; one that runs on into a page that may not be read is `EFAULT`
/// -- `strncpy_from_user`'s answer -- and never a read of that page.
#[test]
fn a_c_string_stops_at_the_page_it_may_not_read() {
    install();
    let at = pages(2, b'z');
    let second = at + PAGE_SIZE;
    refuse_user_access(second, PAGE_SIZE, MMUFlags::READ);
    // NUL in the first page, right before the refused one.
    unsafe { *((second - 1) as *mut u8) = 0 };
    let near = UserInPtr::<u8>::from(second - 200);
    assert_eq!(near.as_c_bytes().map(|b| b.len()), Ok(199));
    // No NUL before the refused page.
    unsafe { *((second - 1) as *mut u8) = b'z' };
    assert_eq!(near.as_c_bytes(), Err(Error::InvalidPointer));
    allow_user_access(second, PAGE_SIZE, MMUFlags::READ);
}

#[test]
fn add_is_address_arithmetic_that_may_wrap_and_is_checked_at_use() {
    install();
    let p = UserInPtr::<u64>::from(usize::MAX - 7);
    // `pointer::add` past the end of the address space is undefined
    // behaviour, which a safe `add` must not be able to reach.
    let q = p.add(2);
    assert_eq!(q.as_addr(), 8);
    assert_eq!(p.add(1).as_addr(), 0);
    assert_eq!(p.add(1).read(), Err(Error::InvalidPointer), "null");
    assert_eq!(p.read_array(2), Err(Error::InvalidPointer), "wraps");
}

/// `write` moves the value into user memory, as `pointer::write` did: the
/// kernel's copy is not dropped (it would be a double drop the day a `T`
/// with a destructor came through here).
#[test]
fn a_written_value_is_moved_not_dropped() {
    use core::sync::atomic::{AtomicUsize, Ordering};
    static DROPS: AtomicUsize = AtomicUsize::new(0);
    #[repr(C)]
    struct Loud(u64);
    impl Drop for Loud {
        fn drop(&mut self) {
            DROPS.fetch_add(1, Ordering::SeqCst);
        }
    }
    install();
    let at = pages(1, 0);
    let mut p = UserOutPtr::<Loud>::from(at);
    p.write(Loud(0xfeed)).unwrap();
    p.write_unaligned(Loud(0xbeef)).unwrap();
    assert_eq!(DROPS.load(Ordering::SeqCst), 0);
    assert_eq!(UserInPtr::<u64>::from(at).read(), Ok(0xbeef));
}
