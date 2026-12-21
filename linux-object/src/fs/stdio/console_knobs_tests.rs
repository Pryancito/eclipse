//! The console's own figures, and the waker list a terminal wait parks on.
//!
//! Every test of the line discipline is written in TERMS of these -- it asks
//! for `c_cc[VEOL2]` by its name, sets `NOFLSH` by its name -- so not one of
//! them measures the value, and a wrong one is a terminal that reads the
//! wrong cell of a struct the C library filled in.

use super::vt_test_sync::vt_test_lock;
use super::*;
use core::task::{RawWaker, RawWakerVTable, Waker};

/// The `c_cc` indices this file reads, as `termios.h` numbers them.
///
/// They are offsets into a struct the C library fills in, so a wrong one does
/// not fail: it reads a neighbouring character. `VEOL2` at 17 reads past the
/// last one of the nineteen (`VWERASE`..) and a terminal takes some other
/// key for its second line delimiter.
#[test]
fn the_control_character_indices_are_the_ones_termios_h_numbers() {
    assert_eq!(VINTR, 0);
    assert_eq!(VQUIT, 1);
    assert_eq!(VERASE, 2);
    assert_eq!(VKILL, 3);
    assert_eq!(VEOF, 4);
    assert_eq!(VSWTC, 7);
    assert_eq!(VSTART, 8);
    assert_eq!(VSTOP, 9);
    assert_eq!(VSUSP, 10);
    assert_eq!(VEOL, 11);
    assert_eq!(VREPRINT, 12);
    assert_eq!(VDISCARD, 13);
    assert_eq!(VWERASE, 14);
    assert_eq!(VLNEXT, 15);
    assert_eq!(VEOL2, 16);
    // `VTIME` and `VMIN` live in `ioctl.rs`; they are 5 and 6, which is how
    // the two blocks above and below them are a contiguous nineteen.
    assert_eq!(VTIME_CC, 5);
    assert_eq!(VMIN_CC, 6);
    assert!(VEOL2 < Termios::default_tty().c_cc.len());
}

/// The `c_lflag` bits, as `termios.h` numbers them.
///
/// `NOFLSH` reading as `ECHONL` is the one that costs something: a `stty
/// noflsh` terminal would then throw the typed-ahead line away on a Ctrl-C,
/// and a terminal with `ECHONL` set would keep it.
#[test]
fn the_local_flags_are_the_bits_termios_h_numbers() {
    assert_eq!(ISIG, 0x0001);
    assert_eq!(ICANON, 0x0002);
    assert_eq!(XCASE, 0x0004);
    assert_eq!(ECHO, 0x0008);
    assert_eq!(ECHOE, 0x0010);
    assert_eq!(ECHONL, 0x0040);
    assert_eq!(NOFLSH, 0x0080);
    assert_eq!(TOSTOP, 0x0100);
    assert_eq!(ECHOCTL, 0x0200);
    assert_eq!(ECHOPRT, 0x0400);
    assert_eq!(FLUSHO, 0x1000);
    assert_eq!(PENDIN, 0x4000);
    // No two of them are the same bit, which is the whole point of a mask.
    let all = [
        ISIG, ICANON, XCASE, ECHO, ECHOE, ECHONL, NOFLSH, TOSTOP, ECHOCTL, ECHOPRT, FLUSHO, PENDIN,
    ];
    let mut seen = 0u32;
    for bit in all {
        assert_eq!(bit.count_ones(), 1, "{:#x} is not one bit", bit);
        assert_eq!(seen & bit, 0, "{:#x} twice", bit);
        seen |= bit;
    }
}

/// The `c_iflag` bits, as `termios.h` numbers them.
#[test]
fn the_input_flags_are_the_bits_termios_h_numbers() {
    assert_eq!(IGNBRK, 0x0001);
    assert_eq!(BRKINT, 0x0002);
    assert_eq!(IGNPAR, 0x0004);
    assert_eq!(PARMRK, 0x0008);
    assert_eq!(INPCK, 0x0010);
    assert_eq!(IXON, 0x0400);
    assert_eq!(IXANY, 0x0800);
    assert_eq!(IXOFF, 0x1000);
    assert_eq!(IMAXBEL, 0x2000);
    assert_eq!(IUTF8, 0x4000);
}

/// `MAX_NR_CONSOLES` is the 63 of `linux/tty.h`.
///
/// It is the largest VT number a `VT_ACTIVATE` may NAME, which is not the
/// number of VTs this kernel has: a `chvt 63` on a machine with seven is
/// answered `Ok` and dropped, and `chvt 64` is `ENXIO`. The tests of the
/// ioctl say which side of the line a number falls on in terms of the
/// constant, so the line itself was never placed.
#[test]
fn the_largest_vt_a_switch_may_name_is_linuxs_sixty_three() {
    assert_eq!(MAX_NR_CONSOLES, 63);
    // And it is a ceiling over the VTs this kernel has, not the count of
    // them: a number between the two is accepted and dropped.
    assert_eq!(
        MAX_NR_CONSOLES.min(kernel_hal::console::NUM_VTS),
        kernel_hal::console::NUM_VTS
    );
}

/// How often a writer parked behind a Ctrl-S looks again.
///
/// Ctrl-Q is a person pressing a key, so the figure is one a person feels:
/// a hundredth of a second is under anything anybody notices, and the wait
/// itself is measured by arming the flag and clearing it by hand, which
/// works whatever the period is worth.
#[test]
fn a_writer_held_by_a_ctrl_s_looks_again_a_hundred_times_a_second() {
    assert_eq!(
        STOPPED_OUTPUT_RECHECK,
        core::time::Duration::from_millis(10)
    );
}

// ---- the TTY interrupt waker list -------------------------------------

fn noop_waker(slot: &'static u8) -> Waker {
    fn raw(ptr: *const ()) -> RawWaker {
        unsafe fn clone(ptr: *const ()) -> RawWaker {
            raw(ptr)
        }
        unsafe fn wake(_: *const ()) {}
        unsafe fn wake_by_ref(_: *const ()) {}
        unsafe fn drop(_: *const ()) {}
        RawWaker::new(ptr, &RawWakerVTable::new(clone, wake, wake_by_ref, drop))
    }
    unsafe { Waker::from_raw(raw(slot as *const u8 as *const ())) }
}

/// Two wakers that are not the same waker: `will_wake` compares the data
/// pointer, so each one needs an address of its own.
static SLOTS: [u8; 80] = [0; 80];

/// A reader registers once, however many times it asks.
///
/// Every terminal wait re-arms itself on each pass, so without this the list
/// grows by one entry per poll for as long as anybody is reading -- and a
/// wake walks the whole list. With the test inverted (`all` for `any`) the
/// first ask on an empty list is "already there" and NOBODY is registered,
/// which is every terminal reader losing its wake and falling back to the
/// 4 ms re-scan.
#[test]
fn a_reader_is_on_the_interrupt_list_once_however_often_it_asks() {
    let _alone = vt_test_lock();
    let saved: Vec<Waker> = core::mem::take(&mut *TTY_INTR_WAKERS.lock());
    let w = noop_waker(&SLOTS[0]);
    register_tty_intr_waker(w.clone());
    assert_eq!(TTY_INTR_WAKERS.lock().len(), 1, "the first ask registers");
    register_tty_intr_waker(w.clone());
    retain_tty_intr_waker(&w);
    assert_eq!(
        TTY_INTR_WAKERS.lock().len(),
        1,
        "the same reader went on the list twice"
    );
    *TTY_INTR_WAKERS.lock() = saved;
}

/// The list stops at its bound, and the bound is 64.
///
/// It is a list a wake walks, so it is also how many parked terminal readers
/// one keystroke costs. Past it the oldest registration goes, and a reader
/// that loses its registration still has the re-scan tick -- which is why
/// the bound can be a bound at all.
#[test]
fn the_interrupt_list_stops_at_sixty_four_readers() {
    let _alone = vt_test_lock();
    let saved: Vec<Waker> = core::mem::take(&mut *TTY_INTR_WAKERS.lock());
    assert_eq!(MAX_TTY_INTR_WAKERS, 64);
    let first = noop_waker(&SLOTS[0]);
    for slot in SLOTS.iter().take(MAX_TTY_INTR_WAKERS) {
        register_tty_intr_waker(noop_waker(slot));
    }
    assert_eq!(TTY_INTR_WAKERS.lock().len(), MAX_TTY_INTR_WAKERS);
    assert!(
        TTY_INTR_WAKERS.lock().iter().any(|w| w.will_wake(&first)),
        "the first reader is still on a full list"
    );
    // One more: the list stays at the bound and the OLDEST one goes.
    register_tty_intr_waker(noop_waker(&SLOTS[MAX_TTY_INTR_WAKERS]));
    assert_eq!(
        TTY_INTR_WAKERS.lock().len(),
        MAX_TTY_INTR_WAKERS,
        "the list grew past its bound"
    );
    assert!(
        !TTY_INTR_WAKERS.lock().iter().any(|w| w.will_wake(&first)),
        "the entry that went was not the oldest"
    );
    *TTY_INTR_WAKERS.lock() = saved;
}

/// A reader that leaves takes ITS OWN registration off, and nobody else's.
///
/// The predicate is the one `retain_net_rx_waker` had inverted, with the
/// same consequence: one reader ending its wait deleted every other
/// reader's registration, so they all lost their wakes at once.
#[test]
fn a_reader_that_leaves_takes_only_its_own_registration() {
    let _alone = vt_test_lock();
    let saved: Vec<Waker> = core::mem::take(&mut *TTY_INTR_WAKERS.lock());
    let mine = noop_waker(&SLOTS[1]);
    let theirs = noop_waker(&SLOTS[2]);
    register_tty_intr_waker(mine.clone());
    register_tty_intr_waker(theirs.clone());
    assert_eq!(TTY_INTR_WAKERS.lock().len(), 2);

    clear_tty_intr_waker(&mine);

    let list = TTY_INTR_WAKERS.lock();
    assert!(
        !list.iter().any(|w| w.will_wake(&mine)),
        "the reader that left is still on the list"
    );
    assert!(
        list.iter().any(|w| w.will_wake(&theirs)),
        "it took somebody else's registration with it"
    );
    drop(list);
    *TTY_INTR_WAKERS.lock() = saved;
}
