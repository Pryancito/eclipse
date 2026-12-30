//! The pid init is born with, and the two bounds on the stack dump.
//!
//! All three used to be written inside a function body, where nothing
//! could name them. `INIT_PID` was the worse of the two cases: the same
//! `= 1` was written out **four times in three crates** --- once in
//! `zircon_object::task` (which creates the process with that koid), once
//! as `linux_object::process::INIT_PID`, and twice more here, in `run`
//! and in `run_init_if_present` --- while the signal path in this very
//! file already read the personality's. Only the `linux-object` copy had
//! a test, so renumbering it left the two local ones reporting the old
//! value with every suite green. The two local copies are gone and the
//! personality now derives from the crate that assigns the koid, so there
//! is one number left.

use super::*;
use core::mem::size_of;

/// The pid is 1, and that is an ABI number rather than a label: `getppid`
/// answering 1 is how a daemon learns it was reparented, `kill(1, sig)`
/// is how a shutdown is asked for, and `/proc/1` is what every process
/// manager reads first. An init born with any other koid is one nothing
/// can address.
#[test]
fn init_is_spawned_with_the_pid_userspace_addresses() {
    assert_eq!(INIT_PID, 1);
}

/// And the number this file spawns with is the number the object layer
/// assigns, not a copy that agrees with it today.
///
/// This is the test that the four copies really did collapse into one: it
/// fails the moment anyone writes the literal back into
/// `linux_object::process`.
#[test]
fn the_pid_spawned_with_is_the_one_the_object_layer_assigns() {
    assert_eq!(INIT_PID, zircon_object::task::INIT_PID);
}

/// The frame cap has to be reachable, or it is not a cap.
///
/// A frame is a word that was looked at, so at most
/// `BACKTRACE_SCAN_WORDS` of them can ever be rendered. Raise the cap
/// above that and the "bounded in lines printed" half of the promise
/// quietly becomes the other half.
#[test]
fn the_frame_cap_is_low_enough_to_ever_bind() {
    assert!(BACKTRACE_MAX_FRAMES >= 1);
    assert!(
        BACKTRACE_MAX_FRAMES <= BACKTRACE_SCAN_WORDS,
        "{} > {}",
        BACKTRACE_MAX_FRAMES,
        BACKTRACE_SCAN_WORDS
    );
}

/// The scan is a whole number of words, so no tail is dropped.
///
/// The loop walks the buffer with `chunks_exact(word)`, which skips the
/// remainder; the deepest frames are the ones at the end of the buffer,
/// so a remainder is the part of the trace that would have been most
/// worth having.
#[test]
fn the_scan_is_a_whole_number_of_words_so_no_tail_is_skipped() {
    assert_eq!(BACKTRACE_SCAN_BYTES % size_of::<usize>(), 0);
    assert_eq!(
        BACKTRACE_SCAN_BYTES / size_of::<usize>(),
        BACKTRACE_SCAN_WORDS
    );
}

/// And the buffer it puts on the kernel stack fits in a page.
///
/// It is a plain array in a function on the fault-report path, so its
/// size is kernel stack spent while a fault is being described. A
/// backtrace helper that overflows the stack turns a diagnosable fault
/// into an undiagnosable one, which is the opposite of the job.
#[test]
fn the_buffer_this_puts_on_the_kernel_stack_fits_in_a_page() {
    assert!(
        BACKTRACE_SCAN_BYTES <= 4096,
        "{} bytes of stack",
        BACKTRACE_SCAN_BYTES
    );
}
