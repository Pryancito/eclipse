//! The freestanding primitives the RM gets from this layer instead of libc
//! and the Linux kernel: strings, memory, the busy-wait locks, PCI config
//! space and I/O ports. Each case pins down what os-interface.c answers for
//! the same call, since the RM was written against that.

use super::*;
extern crate std;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::vec::Vec;

fn c(s: &[u8]) -> *const c_char {
    assert_eq!(s.last(), Some(&0), "test strings carry their NUL");
    s.as_ptr() as *const c_char
}

// ---------------------------------------------------------------------
// Strings.
// ---------------------------------------------------------------------

#[test]
fn a_copied_string_carries_its_terminator_and_returns_the_destination() {
    let mut dst = [0x55u8; 8];
    let ret = os_string_copy(dst.as_mut_ptr() as *mut c_char, c(b"gsp\0"));
    assert_eq!(ret as *const u8, dst.as_ptr());
    assert_eq!(&dst[..4], b"gsp\0");
    assert_eq!(dst[4], 0x55, "nothing past the NUL is touched");

    let mut empty = [0x55u8; 2];
    os_string_copy(empty.as_mut_ptr() as *mut c_char, c(b"\0"));
    assert_eq!(empty, [0, 0x55]);
}

#[test]
fn a_string_length_stops_at_the_first_nul() {
    assert_eq!(os_string_length(c(b"\0")), 0);
    assert_eq!(os_string_length(c(b"nvidia\0")), 6);
    assert_eq!(os_string_length(c(b"ab\0cd\0")), 2);
}

#[test]
fn compare_is_zero_only_for_equal_strings_and_signs_the_first_difference() {
    assert_eq!(os_string_compare(c(b"RmMsg\0"), c(b"RmMsg\0")), 0);
    assert_eq!(os_string_compare(c(b"\0"), c(b"\0")), 0);
    assert!(os_string_compare(c(b"abc\0"), c(b"abd\0")) < 0);
    assert!(os_string_compare(c(b"abd\0"), c(b"abc\0")) > 0);
    // A prefix is smaller: its NUL meets a real character.
    assert!(os_string_compare(c(b"ab\0"), c(b"abc\0")) < 0);
    assert!(os_string_compare(c(b"abc\0"), c(b"ab\0")) > 0);
    // Bytes compare unsigned, as strcmp does: 0xff is past 'a'.
    assert!(os_string_compare(c(b"\xff\0"), c(b"a\0")) > 0);
}

/// `strtoul` for the registry strings (`NVreg_*`), with `endp` where the
/// digits stopped.
fn strtoul(s: &[u8], base: NvU32) -> (NvU32, usize) {
    let mut end: *mut c_char = core::ptr::null_mut();
    let v = os_strtoul(c(s), &mut end, base);
    (v, end as usize - s.as_ptr() as usize)
}

#[test]
fn strtoul_reads_decimal_by_default_and_stops_at_the_first_non_digit() {
    assert_eq!(strtoul(b"123abc\0", 0), (123, 3));
    assert_eq!(strtoul(b"0\0", 0), (0, 1));
    assert_eq!(strtoul(b"\0", 10), (0, 0), "no digits, endp stays put");
    assert_eq!(strtoul(b"x1\0", 10), (0, 0));
}

#[test]
fn strtoul_takes_a_0x_prefix_in_base_0_and_base_16_only() {
    assert_eq!(strtoul(b"0x1F\0", 0), (0x1f, 4));
    assert_eq!(strtoul(b"0X10\0", 0), (0x10, 4));
    assert_eq!(strtoul(b"0xff\0", 16), (0xff, 4));
    assert_eq!(strtoul(b"ff\0", 16), (0xff, 2));
    assert_eq!(strtoul(b"DeadBeef\0", 16), (0xdead_beef, 8));
    // In base 10 the "0x" is a zero followed by a stop.
    assert_eq!(strtoul(b"0x10\0", 10), (0, 1));
}

#[test]
fn strtoul_stops_at_a_digit_the_base_does_not_have() {
    assert_eq!(strtoul(b"778\0", 8), (0o77, 2));
    assert_eq!(strtoul(b"1012\0", 2), (0b101, 3));
    assert_eq!(strtoul(b"9a\0", 10), (9, 1));
}

#[test]
fn strtoul_wraps_instead_of_trapping_on_overflow() {
    // 2^32 + 5 wraps to 5. A debug build must not panic inside an RM call.
    assert_eq!(strtoul(b"4294967301\0", 10), (5, 10));
}

#[test]
fn strtoul_takes_a_null_endp() {
    let v = os_strtoul(c(b"42\0"), core::ptr::null_mut(), 10);
    assert_eq!(v, 42);
}

// ---------------------------------------------------------------------
// Memory.
// ---------------------------------------------------------------------

#[test]
fn mem_copy_returns_the_destination_and_copies_exactly_length_bytes() {
    let src = [1u8, 2, 3, 4];
    let mut dst = [0u8; 6];
    let ret = os_mem_copy(
        dst.as_mut_ptr() as *mut c_void,
        src.as_ptr() as *const c_void,
        4,
    );
    assert_eq!(ret as *const u8, dst.as_ptr());
    assert_eq!(dst, [1, 2, 3, 4, 0, 0]);
}

/// The RM uses `portMemCopy` for overlapping moves too; this one is a
/// memmove, so an overlapping copy does not smear the first byte forward.
#[test]
fn mem_copy_survives_an_overlapping_range() {
    let mut buf = [1u8, 2, 3, 4, 5, 0, 0];
    let p = buf.as_mut_ptr();
    os_mem_copy(unsafe { p.add(2) } as *mut c_void, p as *const c_void, 5);
    assert_eq!(buf, [1, 2, 1, 2, 3, 4, 5]);
}

#[test]
fn mem_set_fills_length_bytes_and_returns_the_destination() {
    let mut buf = [0u8; 5];
    let ret = os_mem_set(buf.as_mut_ptr() as *mut c_void, 0xab, 3);
    assert_eq!(ret as *const u8, buf.as_ptr());
    assert_eq!(buf, [0xab, 0xab, 0xab, 0, 0]);
    os_mem_set(buf.as_mut_ptr() as *mut c_void, 0xcd, 0);
    assert_eq!(buf[0], 0xab, "a zero length writes nothing");
}

#[test]
fn mem_cmp_signs_the_first_difference_and_ignores_bytes_past_length() {
    let a = [1u8, 2, 3, 9];
    let b = [1u8, 2, 3, 7];
    assert_eq!(os_mem_cmp(a.as_ptr(), b.as_ptr(), 3), 0);
    assert!(os_mem_cmp(a.as_ptr(), b.as_ptr(), 4) > 0);
    assert!(os_mem_cmp(b.as_ptr(), a.as_ptr(), 4) < 0);
    assert_eq!(os_mem_cmp(a.as_ptr(), b.as_ptr(), 0), 0);
    let hi = [0xffu8];
    let lo = [0x01u8];
    assert!(
        os_mem_cmp(hi.as_ptr(), lo.as_ptr(), 1) > 0,
        "unsigned bytes"
    );
}

// ---------------------------------------------------------------------
// Locks. Raw `void *` handles, acquired here and released there.
// ---------------------------------------------------------------------

/// A handle that the RM passes between threads.
#[derive(Clone, Copy)]
struct Handle(*mut c_void);
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

#[test]
fn a_spinlock_needs_somewhere_to_put_its_handle() {
    assert_eq!(
        os_alloc_spinlock(core::ptr::null_mut()),
        NV_ERR_INVALID_ARGUMENT
    );
    assert_eq!(
        os_alloc_mutex(core::ptr::null_mut()),
        NV_ERR_INVALID_ARGUMENT
    );
    // Freeing a null handle is a no-op, as kfree(NULL) is.
    os_free_spinlock(core::ptr::null_mut());
    os_free_mutex(core::ptr::null_mut());
    os_free_semaphore(core::ptr::null_mut());
    os_free_rwlock(core::ptr::null_mut());
}

#[test]
fn a_mutex_try_lock_says_retry_while_it_is_held_and_ok_once_released() {
    let mut h: *mut c_void = core::ptr::null_mut();
    assert_eq!(os_alloc_mutex(&mut h), NV_OK);
    assert!(!h.is_null());

    assert_eq!(os_cond_acquire_mutex(h), NV_OK);
    assert_eq!(
        os_cond_acquire_mutex(h),
        NV_ERR_TIMEOUT_RETRY,
        "os-interface.c answers TIMEOUT_RETRY when down_trylock fails"
    );
    os_release_mutex(h);
    assert_eq!(os_acquire_mutex(h), NV_OK);
    assert_eq!(os_cond_acquire_mutex(h), NV_ERR_TIMEOUT_RETRY);
    os_release_mutex(h);
    assert_eq!(os_cond_acquire_mutex(h), NV_OK);
    os_release_mutex(h);
    os_free_mutex(h);
}

#[test]
fn a_spinlock_hands_out_no_irql_and_lets_the_next_taker_in_after_release() {
    let mut h: *mut c_void = core::ptr::null_mut();
    assert_eq!(os_alloc_spinlock(&mut h), NV_OK);
    assert_eq!(os_acquire_spinlock(h), 0, "no IRQL to give back");
    os_release_spinlock(h, 0);
    assert_eq!(os_acquire_spinlock(h), 0);
    os_release_spinlock(h, 0);
    os_free_spinlock(h);
}

/// The lock that matters most is the one under contention: four threads
/// bump a plain counter under it, and not one increment may go missing.
/// A spinner here also runs the `lock::pump` cadence (every 512 turns).
#[test]
fn a_contended_spinlock_loses_no_increment() {
    const THREADS: usize = 4;
    const ROUNDS: usize = 20_000;
    let mut h: *mut c_void = core::ptr::null_mut();
    assert_eq!(os_alloc_spinlock(&mut h), NV_OK);
    let h = Handle(h);
    // Deliberately not atomic in its read-modify-write: only the lock keeps
    // the threads apart.
    let counter = Arc::new(AtomicUsize::new(0));
    let workers: Vec<_> = (0..THREADS)
        .map(|_| {
            let counter = counter.clone();
            std::thread::spawn(move || {
                let h = h;
                for _ in 0..ROUNDS {
                    os_acquire_spinlock(h.0);
                    let v = counter.load(Ordering::Relaxed);
                    counter.store(v + 1, Ordering::Relaxed);
                    os_release_spinlock(h.0, 0);
                }
            })
        })
        .collect();
    for w in workers {
        w.join().unwrap();
    }
    assert_eq!(counter.load(Ordering::SeqCst), THREADS * ROUNDS);
    os_free_spinlock(h.0);
}

#[test]
fn a_semaphore_hands_out_exactly_its_count() {
    let h = os_alloc_semaphore(2);
    assert!(!h.is_null());
    assert_eq!(os_cond_acquire_semaphore(h), NV_OK);
    assert_eq!(os_acquire_semaphore(h), NV_OK);
    assert_eq!(
        os_cond_acquire_semaphore(h),
        NV_ERR_TIMEOUT_RETRY,
        "count spent"
    );
    assert_eq!(os_release_semaphore(h), NV_OK);
    assert_eq!(os_cond_acquire_semaphore(h), NV_OK);
    assert_eq!(os_cond_acquire_semaphore(h), NV_ERR_TIMEOUT_RETRY);
    assert_eq!(
        os_semaphore_may_sleep(),
        NV_FALSE,
        "it spins, it never sleeps"
    );
    os_free_semaphore(h);
}

/// The RM's GPU lock parks a contender on a zero-count semaphore and the
/// holder's release lets it through; that path must wake.
#[test]
fn a_waiter_on_a_spent_semaphore_goes_through_on_the_release() {
    let h = Handle(os_alloc_semaphore(0));
    let through = Arc::new(AtomicBool::new(false));
    let waiter = {
        let through = through.clone();
        std::thread::spawn(move || {
            let h = h;
            assert_eq!(os_acquire_semaphore(h.0), NV_OK);
            through.store(true, Ordering::SeqCst);
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert!(!through.load(Ordering::SeqCst), "nothing to take yet");
    os_release_semaphore(h.0);
    waiter.join().unwrap();
    assert!(through.load(Ordering::SeqCst));
    assert_eq!(
        os_cond_acquire_semaphore(h.0),
        NV_ERR_TIMEOUT_RETRY,
        "the one release was taken by the waiter"
    );
    os_free_semaphore(h.0);
}

#[test]
fn an_rwlock_shares_readers_and_keeps_a_writer_alone() {
    let h = os_alloc_rwlock();
    assert!(!h.is_null());
    assert_eq!(os_acquire_rwlock_read(h), NV_OK);
    assert_eq!(os_cond_acquire_rwlock_read(h), NV_OK, "readers share");
    assert_eq!(
        os_cond_acquire_rwlock_write(h),
        NV_ERR_TIMEOUT_RETRY,
        "no writer while two readers hold it"
    );
    os_release_rwlock_read(h);
    assert_eq!(os_cond_acquire_rwlock_write(h), NV_ERR_TIMEOUT_RETRY);
    os_release_rwlock_read(h);

    assert_eq!(os_cond_acquire_rwlock_write(h), NV_OK);
    assert_eq!(os_cond_acquire_rwlock_read(h), NV_ERR_TIMEOUT_RETRY);
    assert_eq!(os_cond_acquire_rwlock_write(h), NV_ERR_TIMEOUT_RETRY);
    os_release_rwlock_write(h);

    assert_eq!(os_acquire_rwlock_write(h), NV_OK);
    os_release_rwlock_write(h);
    assert_eq!(os_cond_acquire_rwlock_read(h), NV_OK, "free again");
    os_release_rwlock_read(h);
    os_free_rwlock(h);
}

/// A writer that waits on readers goes in once the last one leaves, and
/// only then.
#[test]
fn a_waiting_writer_goes_in_after_the_last_reader() {
    let h = Handle(os_alloc_rwlock());
    assert_eq!(os_acquire_rwlock_read(h.0), NV_OK);
    let inside = Arc::new(AtomicBool::new(false));
    let writer = {
        let inside = inside.clone();
        std::thread::spawn(move || {
            let h = h;
            assert_eq!(os_acquire_rwlock_write(h.0), NV_OK);
            inside.store(true, Ordering::SeqCst);
            os_release_rwlock_write(h.0);
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert!(!inside.load(Ordering::SeqCst), "a reader still holds it");
    os_release_rwlock_read(h.0);
    writer.join().unwrap();
    assert!(inside.load(Ordering::SeqCst));
    os_free_rwlock(h.0);
}

// ---------------------------------------------------------------------
// Thread id and permissions.
// ---------------------------------------------------------------------

#[test]
fn the_current_thread_needs_somewhere_to_write_and_is_the_provider_s_answer() {
    assert_eq!(
        os_get_current_thread(core::ptr::null_mut()),
        NV_ERR_INVALID_ARGUMENT
    );
    let saved = THREAD_ID_PROVIDER.load(Ordering::SeqCst);

    THREAD_ID_PROVIDER.store(0, Ordering::SeqCst);
    let mut id: NvU64 = 0xffff;
    assert_eq!(os_get_current_thread(&mut id), NV_OK);
    assert_eq!(id, 0, "no provider: the one constant id of a serialized RM");

    fn seven() -> u64 {
        7
    }
    set_thread_id_provider(seven);
    assert_eq!(os_get_current_thread(&mut id), NV_OK);
    assert_eq!(id, 7);

    THREAD_ID_PROVIDER.store(saved, Ordering::SeqCst);
}

#[test]
fn the_euid_is_root_and_needs_somewhere_to_go() {
    assert_eq!(os_get_euid(core::ptr::null_mut()), NV_ERR_INVALID_ARGUMENT);
    let mut euid: NvU32 = 1000;
    assert_eq!(os_get_euid(&mut euid), NV_OK);
    assert_eq!(euid, 0);
}

// ---------------------------------------------------------------------
// PCI config space and I/O ports, through the kernel's hooks.
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Call {
    PciRead {
        handle: usize,
        offset: u32,
        len: u32,
    },
    PciWrite {
        handle: usize,
        offset: u32,
        len: u32,
        value: u32,
    },
    IoRead {
        port: u32,
        len: u32,
    },
    IoWrite {
        port: u32,
        len: u32,
        value: u32,
    },
}

static CALLS: StdMutex<Vec<Call>> = StdMutex::new(Vec::new());

fn calls() -> Vec<Call> {
    core::mem::take(&mut *CALLS.lock().unwrap_or_else(|e| e.into_inner()))
}

/// A kernel whose config space answers `0x1f06_10de` (an RTX 2060 SUPER)
/// for the id dword and `0xa0b0_c0d0 | offset` elsewhere, and whose ports
/// answer `0x1234_5678`, writing down every call.
struct Recorder;
impl crate::hooks::KernelHooks for Recorder {
    fn pci_config_read(&self, handle: usize, offset: u32, len: u32) -> u32 {
        CALLS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Call::PciRead {
                handle,
                offset,
                len,
            });
        if offset == 0 {
            0x1f06_10de
        } else {
            0xa0b0_c0d0 | offset
        }
    }
    fn pci_config_write(&self, handle: usize, offset: u32, len: u32, value: u32) {
        CALLS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Call::PciWrite {
                handle,
                offset,
                len,
                value,
            });
    }
    fn map_kernel_space(&self, phys: u64, _size: u64) -> u64 {
        phys | 0xffff_8000_0000_0000
    }
    fn unmap_kernel_space(&self, _virt: u64, _size: u64) {}
    fn io_read(&self, port: u32, len: u32) -> u32 {
        CALLS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Call::IoRead { port, len });
        0x1234_5678
    }
    fn io_write(&self, port: u32, len: u32, value: u32) {
        CALLS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Call::IoWrite { port, len, value });
    }
    fn monotonic_time_ns(&self) -> u64 {
        0
    }
    fn delay_us(&self, _us: u32) {}
}
static RECORDER: Recorder = Recorder;

/// Installs `hooks` for one body and puts the previous ones back, under the
/// same turnstile every other hooks test in this crate takes.
fn with_hooks_installed<R>(
    hooks: Option<&'static dyn crate::hooks::KernelHooks>,
    body: impl FnOnce() -> R,
) -> R {
    let _turn = crate::hooks::test_turnstile();
    struct Restore(Option<&'static dyn crate::hooks::KernelHooks>);
    impl Drop for Restore {
        fn drop(&mut self) {
            crate::hooks::swap_hooks(self.0);
        }
    }
    let _restore = Restore(crate::hooks::swap_hooks(hooks));
    calls();
    body()
}

#[test]
fn a_pci_handle_encodes_bus_slot_and_function_and_reads_the_ids() {
    with_hooks_installed(Some(&RECORDER), || {
        let (mut vendor, mut device) = (0u16, 0u16);
        let h = os_pci_init_handle(0, 0x5b, 0x1f, 0x7, &mut vendor, &mut device);
        assert_eq!(h as usize, 0x8000_0000 | (0x5b << 16) | (0x1f << 8) | 0x7);
        assert_eq!((vendor, device), (0x10de, 0x1f06));
        assert_eq!(
            calls(),
            [Call::PciRead {
                handle: h as usize,
                offset: 0,
                len: 4
            }]
        );
        // Null out-pointers are skipped, not written through.
        let h2 = os_pci_init_handle(0, 0x17, 0, 0, core::ptr::null_mut(), core::ptr::null_mut());
        assert_eq!(h2 as usize, 0x8017_0000);
    });
}

#[test]
fn pci_reads_ask_for_their_width_and_truncate_the_answer_to_it() {
    with_hooks_installed(Some(&RECORDER), || {
        let h = 0x805b_0000usize as *mut c_void;
        let (mut b, mut w, mut d) = (0u8, 0u16, 0u32);
        assert_eq!(os_pci_read_byte(h, 0x3c, &mut b), NV_OK);
        assert_eq!(os_pci_read_word(h, 0x04, &mut w), NV_OK);
        assert_eq!(os_pci_read_dword(h, 0x10, &mut d), NV_OK);
        assert_eq!(b, 0xfc, "low byte of 0xa0b0c0fc");
        assert_eq!(w, 0xc0d4);
        assert_eq!(d, 0xa0b0_c0d0);
        assert_eq!(
            calls(),
            [
                Call::PciRead {
                    handle: 0x805b_0000,
                    offset: 0x3c,
                    len: 1
                },
                Call::PciRead {
                    handle: 0x805b_0000,
                    offset: 0x04,
                    len: 2
                },
                Call::PciRead {
                    handle: 0x805b_0000,
                    offset: 0x10,
                    len: 4
                },
            ]
        );
    });
}

#[test]
fn a_pci_read_with_nowhere_to_put_the_value_is_refused_before_the_hook() {
    with_hooks_installed(Some(&RECORDER), || {
        let h = 0x805b_0000usize as *mut c_void;
        assert_eq!(
            os_pci_read_byte(h, 0, core::ptr::null_mut()),
            NV_ERR_INVALID_ARGUMENT
        );
        assert_eq!(
            os_pci_read_word(h, 0, core::ptr::null_mut()),
            NV_ERR_INVALID_ARGUMENT
        );
        assert_eq!(
            os_pci_read_dword(h, 0, core::ptr::null_mut()),
            NV_ERR_INVALID_ARGUMENT
        );
        assert!(calls().is_empty(), "the config space was never touched");
    });
}

#[test]
fn pci_writes_reach_the_hook_with_their_width_and_value() {
    with_hooks_installed(Some(&RECORDER), || {
        let h = 0x805b_0000usize as *mut c_void;
        assert_eq!(os_pci_write_byte(h, 0x3c, 0x0b), NV_OK);
        assert_eq!(os_pci_write_word(h, 0x04, 0x0406), NV_OK);
        assert_eq!(os_pci_write_dword(h, 0x10, 0xf600_0000), NV_OK);
        let w = |offset, len, value| Call::PciWrite {
            handle: 0x805b_0000,
            offset,
            len,
            value,
        };
        assert_eq!(
            calls(),
            [
                w(0x3c, 1, 0x0b),
                w(0x04, 2, 0x0406),
                w(0x10, 4, 0xf600_0000)
            ]
        );
    });
}

/// With no kernel behind it (a host build, or before `drivers` registers
/// the hooks) config space reads like an empty slot: all ones, which is
/// what the RM takes as "no device here".
#[test]
fn without_a_kernel_config_space_reads_like_an_empty_slot() {
    with_hooks_installed(None, || {
        let (mut vendor, mut device) = (0u16, 0u16);
        let h = os_pci_init_handle(0, 1, 2, 3, &mut vendor, &mut device);
        assert_eq!((vendor, device), (0xffff, 0xffff));
        let (mut b, mut w, mut d) = (0u8, 0u16, 0u32);
        assert_eq!(os_pci_read_byte(h, 8, &mut b), NV_OK);
        assert_eq!(os_pci_read_word(h, 8, &mut w), NV_OK);
        assert_eq!(os_pci_read_dword(h, 8, &mut d), NV_OK);
        assert_eq!((b, w, d), (0xff, 0xffff, 0xffff_ffff));
        assert_eq!(os_pci_write_dword(h, 8, 1), NV_OK, "a write goes nowhere");
        assert!(os_map_kernel_space(0x1000, 0x1000, 0).is_null());
        os_unmap_kernel_space(core::ptr::null_mut(), 0);
    });
}

#[test]
fn pci_features_this_os_lacks_say_so() {
    assert_eq!(os_pci_remove_supported(), NV_FALSE);
    assert_eq!(
        os_enable_pci_req_atomics(core::ptr::null_mut(), 0),
        NV_ERR_NOT_SUPPORTED
    );
    os_pci_remove(core::ptr::null_mut());
    os_pci_trigger_flr(core::ptr::null_mut());
}

#[test]
fn ports_go_through_the_hook_with_their_width_and_truncate_on_read() {
    with_hooks_installed(Some(&RECORDER), || {
        assert_eq!(os_io_read_byte(0x3c0), 0x78);
        assert_eq!(os_io_read_word(0x3c4), 0x5678);
        assert_eq!(os_io_read_dword(0xcf8), 0x1234_5678);
        os_io_write_byte(0x3c0, 0x20);
        os_io_write_word(0x3c4, 0x0100);
        os_io_write_dword(0xcf8, 0x8000_0000);
        assert_eq!(
            calls(),
            [
                Call::IoRead {
                    port: 0x3c0,
                    len: 1
                },
                Call::IoRead {
                    port: 0x3c4,
                    len: 2
                },
                Call::IoRead {
                    port: 0xcf8,
                    len: 4
                },
                Call::IoWrite {
                    port: 0x3c0,
                    len: 1,
                    value: 0x20
                },
                Call::IoWrite {
                    port: 0x3c4,
                    len: 2,
                    value: 0x0100
                },
                Call::IoWrite {
                    port: 0xcf8,
                    len: 4,
                    value: 0x8000_0000
                },
            ]
        );
    });
}

#[test]
fn without_a_kernel_ports_float_high() {
    with_hooks_installed(None, || {
        assert_eq!(os_io_read_byte(0x80), 0xff);
        assert_eq!(os_io_read_word(0x80), 0xffff);
        assert_eq!(os_io_read_dword(0x80), 0xffff_ffff);
        os_io_write_byte(0x80, 0);
        os_io_write_word(0x80, 0);
        os_io_write_dword(0x80, 0);
    });
}

#[test]
fn kernel_space_maps_through_the_hook() {
    with_hooks_installed(Some(&RECORDER), || {
        let va = os_map_kernel_space(0xf600_0000, 0x1000, 0);
        assert_eq!(va as u64, 0xffff_8000_f600_0000);
        os_unmap_kernel_space(va, 0x1000);
    });
}

// ---------------------------------------------------------------------
// What the RM holds of the heap.
// ---------------------------------------------------------------------

/// A block the RM holds counts in `rm_heap_bytes`, header included, and
/// stops counting when it goes back: a heap refused "into its reserve"
/// names the RM by this figure, which nothing else charges. Other tests
/// allocate beside this one, so only what this block guarantees is checked.
#[test]
fn the_rm_heap_figure_counts_what_the_rm_holds_and_lets_go() {
    const SIZE: u64 = 1 << 20;
    let mut p: *mut c_void = core::ptr::null_mut();
    assert_eq!(os_alloc_mem(&mut p, SIZE), NV_OK);
    assert!(rm_heap_bytes() >= SIZE as usize + HEADER_PAD);
    os_free_mem(p);
    // Each round holds 1 MiB at most for a moment: were frees not taken
    // off, the figure would end past 512 MiB.
    for _ in 0..512 {
        assert_eq!(os_alloc_mem(&mut p, SIZE), NV_OK);
        os_free_mem(p);
    }
    assert!(
        rm_heap_bytes() < 256 << 20,
        "{} bytes still counted",
        rm_heap_bytes()
    );
}
