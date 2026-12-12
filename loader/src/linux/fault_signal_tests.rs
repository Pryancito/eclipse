//! What a process is told, or its parent, when the CPU faults it.

use super::*;
use core::convert::TryInto;
use linux_object::process::wait_status_exited;

#[test]
fn a_fault_nobody_handles_is_a_death_by_that_signal_not_an_exit_with_139() {
    let status = wait_status_exited(undeliverable_fault_exit_code(Signal::SIGSEGV));
    // WIFSIGNALED: the low seven bits are the signal, and not 0.
    assert_eq!(status & 0x7f, Signal::SIGSEGV as i32);
    assert_eq!(status & 0xff00, 0, "no exit code on a kill");
}

#[test]
fn a_page_fault_says_whether_the_address_was_mapped_and_where_it_was() {
    let info = page_fault_info(0x1234_5000, ZxError::NOT_FOUND);
    assert_eq!(info.code, SignalCode::SEGV_MAPERR);
    let addr = usize::from_ne_bytes(info.as_bytes()[16..24].try_into().unwrap());
    assert_eq!(addr, 0x1234_5000);
    assert_eq!(
        page_fault_info(0x1234_5000, ZxError::ACCESS_DENIED).code,
        SignalCode::SEGV_ACCERR
    );
}

/// A page past the end of the object its mapping covers -- a file
/// truncated under a shared mapping -- is Linux's `SIGBUS`, not `SIGSEGV`:
/// a handler waiting for one does not see the other.
#[test]
fn a_fault_past_the_end_of_the_object_is_sigbus() {
    let info = page_fault_info(0x1234_5000, ZxError::OUT_OF_RANGE);
    assert_eq!(info.signo, Signal::SIGBUS as i32);
    assert_eq!(info.code, SignalCode::BUS_ADRERR);
    assert_eq!(page_fault_signal(ZxError::OUT_OF_RANGE), Signal::SIGBUS);
    assert_eq!(page_fault_signal(ZxError::NOT_FOUND), Signal::SIGSEGV);
    assert_eq!(
        page_fault_info(0x1234_5000, ZxError::NOT_FOUND).signo,
        Signal::SIGSEGV as i32
    );
}

/// Where a SIGSEGV handler is installed: any address but the two
/// dispositions.
const HANDLER: usize = 0x40_1000;

#[test]
fn a_fault_after_leaving_a_handler_with_siglongjmp_reaches_its_handler() {
    // The SIGALRM handler jumped out instead of returning, so nothing ever
    // cleared the in-handler mark, and SIGALRM is unblocked again because
    // `siglongjmp` put the mask back. The probe that faults next is owed
    // its SIGSEGV handler, not a death.
    let mut t = LinuxThread::initial();
    t.handling_signal = Some(Signal::SIGALRM as u32);
    assert!(!fault_signal_kills(&t, Signal::SIGSEGV, HANDLER));
}

#[test]
fn a_fault_the_process_cannot_take_kills_it() {
    let t = LinuxThread::initial();
    assert!(fault_signal_kills(&t, Signal::SIGSEGV, SIG_DFL));
    assert!(fault_signal_kills(&t, Signal::SIGSEGV, SIG_IGN));

    let mut blocked = LinuxThread::initial();
    let mut segv = Sigset::empty();
    segv.insert(Signal::SIGSEGV);
    blocked.block_signals(&segv);
    assert!(
        fault_signal_kills(&blocked, Signal::SIGSEGV, HANDLER),
        "a fault inside the SIGSEGV handler itself, which blocks its own signal"
    );
    assert!(
        !fault_signal_kills(&blocked, Signal::SIGBUS, HANDLER),
        "another signal's mask decides nothing for this one"
    );

    let mut pending = LinuxThread::initial();
    pending.queue_signal(Signal::SIGSEGV, None);
    assert!(fault_signal_kills(&pending, Signal::SIGSEGV, HANDLER));
}

#[test]
fn the_sigreturn_stack_pointer_is_past_the_return_address_on_x86_64() {
    // The handler starts with the restorer's address at its stack
    // pointer, and its `ret` pops it on the way into `sigreturn`.
    let handler_sp = 0x7fff_f000 - 8;
    let expected = if cfg!(target_arch = "x86_64") {
        0x7fff_f000
    } else {
        handler_sp
    };
    assert_eq!(sigreturn_sp(handler_sp), expected);
}
