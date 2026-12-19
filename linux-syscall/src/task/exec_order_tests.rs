//! The order of the two halves of `execve`, and what the first half may
//! touch.
//!
//! `sys_execve` is two stages with a line between them. Before it, every
//! failure is an ordinary errno handed back to a caller that is still whole:
//! the path does not resolve, it is not executable, it is on a `noexec`
//! mount, its `#!` line names an interpreter that is not installed. After it,
//! the process has lost every thread but one and its address space has been
//! replaced, so there is nobody left to report an error to.
//!
//! The kill of the sibling threads was on the WRONG SIDE of that line -- it
//! was the first thing the function did, above all four checks -- so
//! `execve("/does/not/exist")` from a threaded program answered `ENOENT` to a
//! program that no longer had its threads. Linux calls `de_thread()` from
//! `begin_new_exec()`, after the `bprm` is built, which is the same line.
//!
//! What holds the order now is a type: [`super::ExecPreflight`] is built by
//! the last check and demanded by the kill, so the two cannot be swapped
//! without the compiler saying so. These tests cover the parts a type cannot:
//! which thread the kill picks, and that the check that builds the token
//! costs the caller nothing when it refuses.
//!
//! Fixed pids live in 43_39x here; they are a global table, so every file
//! that pins one has its own range.

use super::*;
use linux_object::process::LinuxProcess;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{ThreadState, ROOT_JOB};

/// A process with `threads` threads, the first of which stands in for the one
/// that called `execve`.
fn a_process_with(pid: KoID, threads: usize) -> Arc<Process> {
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        pid,
        "threaded",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    for _ in 0..threads {
        Thread::create_linux(&proc).unwrap();
    }
    proc
}

/// `e_machine` of this host, which is the machine the preflight asks for.
#[cfg(target_arch = "x86_64")]
const EM_HOST: u16 = 62;
#[cfg(target_arch = "aarch64")]
const EM_HOST: u16 = 183;
#[cfg(target_arch = "riscv64")]
const EM_HOST: u16 = 243;

/// A file at `/name` in `proc`'s root holding `bytes`.
fn a_file(proc: &Arc<Process>, name: &str, bytes: &[u8]) -> Arc<dyn rcore_fs::vfs::INode> {
    let file = proc
        .linux()
        .root_inode()
        .create(name, rcore_fs::vfs::FileType::File, 0o755)
        .unwrap();
    file.write_at(0, bytes).unwrap();
    file
}

/// The smallest static program for this machine the preflight accepts: an
/// ELF64 header and one `PT_LOAD` over the whole file.
fn a_static_elf() -> Vec<u8> {
    let mut v = vec![0u8; 64 + 56];
    v[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    v[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    v[18..20].copy_from_slice(&EM_HOST.to_le_bytes());
    v[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
    v[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
    v[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
    v[64..68].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    v[96..104].copy_from_slice(&120u64.to_le_bytes()); // p_filesz
    v
}

/// A token, by the only route there is to one: an image the preflight finds
/// nothing wrong with.
fn a_token(proc: &Arc<Process>) -> ExecPreflight {
    let image = a_file(proc, "static", &a_static_elf());
    execve_preflight(&image, 0, proc)
        .expect("a static program for this machine has nothing to refuse")
}

/// The caller of `execve` is the one thread that comes out the other side.
/// Picking it out of the list is the whole of this function's job, and getting
/// it backwards means `execve` kills the thread that asked for it.
#[test]
fn the_caller_is_the_only_thread_left_running() {
    let proc = a_process_with(43_390, 3);
    let threads = proc.threads();
    let me = threads[0].id();

    let killed = kill_siblings(&proc, me);

    assert_eq!(killed.len(), 2, "the two that are not the caller");
    assert!(
        killed.iter().all(|t| t.id() != me),
        "the caller must not be in its own kill list"
    );
    assert_ne!(
        threads[0].state(),
        ThreadState::Dying,
        "the thread that called execve is the one that goes on to run the new image"
    );
    for sibling in &killed {
        assert_eq!(
            sibling.state(),
            ThreadState::Dying,
            "sibling {}",
            sibling.id()
        );
    }
}

/// By id, not by position. The caller is as likely to be the last thread the
/// process made as the first -- `pthread_create` hands `execve` to whichever
/// thread reaches it -- so a `skip(1)` or a `pop()` in there is a function
/// that works only for the thread that happened to be at the front.
#[test]
fn the_caller_is_picked_by_id_and_not_by_position() {
    let proc = a_process_with(43_391, 3);
    let threads = proc.threads();
    let me = threads[2].id();

    let killed = kill_siblings(&proc, me);

    let mut left: Vec<KoID> = killed.iter().map(|t| t.id()).collect();
    left.sort_unstable();
    let mut expected = vec![threads[0].id(), threads[1].id()];
    expected.sort_unstable();
    assert_eq!(left, expected);
    assert_ne!(threads[2].state(), ThreadState::Dying);
}

/// `de_thread` comes back with the caller alone in the list, which is what
/// lets the leader's tid be handed on without a second thread holding it.
/// The siblings' run loops are stood in for by a host thread that finishes
/// them once they are dying -- and holds open the step `Thread::terminate`
/// takes between signalling `THREAD_TERMINATED` and leaving the list, which
/// on a real CPU is too short to land in on purpose.
#[test]
fn de_thread_comes_back_with_the_caller_alone_in_the_list() {
    extern crate std;
    let proc = a_process_with(43_395, 3);
    let threads = proc.threads();
    let me = threads[1].id();
    let token = a_token(&proc);

    let others: Vec<Arc<Thread>> = threads.iter().filter(|t| t.id() != me).cloned().collect();
    std::thread::spawn(move || {
        while others.iter().any(|t| t.state() != ThreadState::Dying) {
            std::thread::sleep(core::time::Duration::from_millis(5));
        }
        for t in &others {
            t.signal_set(Signal::THREAD_TERMINATED);
        }
        std::thread::sleep(core::time::Duration::from_millis(100));
        for t in &others {
            t.terminate_abandoned();
        }
    });
    let (tx, rx) = std::sync::mpsc::channel();
    let proc2 = proc.clone();
    let caller = threads[1].clone();
    std::thread::spawn(move || {
        let _ = tx.send(async_std::task::block_on(de_thread(
            &caller, &proc2, &token,
        )));
    });
    let got = rx
        .recv_timeout(core::time::Duration::from_secs(5))
        .expect("de_thread never came back");
    assert!(got.is_ok(), "nothing killed the caller: {:?}", got);
    assert_eq!(proc.thread_ids(), [me]);
}

/// Two threads of one process in `execve` at the same time each kill the
/// other, then wait for the other to be gone. The wait has to end for a
/// caller that is itself dying, as Linux's `TASK_KILLABLE` one does, or the
/// two wait for each other for good: both unkillable, and the process with
/// them. Here the caller is killed by the other exec while it waits, and the
/// sibling it waits for never finishes (it is parked in its own `de_thread`).
#[test]
fn an_exec_killed_while_it_waits_for_its_siblings_gives_up() {
    extern crate std;
    let proc = a_process_with(43_396, 2);
    let threads = proc.threads();
    let caller = threads[0].clone();
    let token = a_token(&proc);

    let (tx, rx) = std::sync::mpsc::channel();
    let (proc2, caller2) = (proc.clone(), caller.clone());
    std::thread::spawn(move || {
        let _ = tx.send(async_std::task::block_on(de_thread(
            &caller2, &proc2, &token,
        )));
    });
    // The other exec'ing thread, once the caller has killed it, kills the
    // caller in turn -- and never signals THREAD_TERMINATED, because it is
    // waiting for the caller.
    let other = threads[1].clone();
    while other.state() != ThreadState::Dying {
        std::thread::sleep(core::time::Duration::from_millis(5));
    }
    zircon_object::task::Task::kill(caller.as_ref());

    let got = rx
        .recv_timeout(core::time::Duration::from_secs(5))
        .expect("an exec killed by another exec waited for it forever");
    assert_eq!(got, Err(LxError::EAGAIN));
}

/// The exec that comes second, already killed by the first, kills nobody:
/// it would take down the thread that is about to run the new image.
#[test]
fn an_exec_whose_caller_is_already_dying_kills_nobody() {
    extern crate std;
    let proc = a_process_with(43_397, 2);
    let threads = proc.threads();
    let token = a_token(&proc);
    zircon_object::task::Task::kill(threads[0].as_ref());

    let (tx, rx) = std::sync::mpsc::channel();
    let (proc2, caller) = (proc.clone(), threads[0].clone());
    std::thread::spawn(move || {
        let _ = tx.send(async_std::task::block_on(de_thread(
            &caller, &proc2, &token,
        )));
    });
    let got = rx
        .recv_timeout(core::time::Duration::from_secs(5))
        .expect("a dying exec waited for the thread that killed it");

    assert_eq!(got, Err(LxError::EAGAIN));
    assert_ne!(
        threads[1].state(),
        ThreadState::Dying,
        "the thread that won the race goes on with its exec"
    );
}

/// Two threads of one process in `execve` at once, both past the dying
/// check: only the one that claimed the exec kills. The other must not kill
/// the winner -- each used to kill the other, both gave up, and the process
/// ended with an exit status of 0 nobody asked for -- and it gives up only
/// once the winner's kill has reached it.
#[test]
fn of_two_execs_at_once_only_the_one_that_claimed_it_kills() {
    extern crate std;
    let proc = a_process_with(43_398, 2);
    let threads = proc.threads();
    let token = a_token(&proc);
    // threads[0] is the winner, inside its own `de_thread` with the claim.
    assert!(proc.linux().claim_exec());

    let (tx, rx) = std::sync::mpsc::channel();
    let (proc2, loser) = (proc.clone(), threads[1].clone());
    std::thread::spawn(move || {
        let _ = tx.send(async_std::task::block_on(de_thread(&loser, &proc2, &token)));
    });
    std::thread::sleep(core::time::Duration::from_millis(50));
    assert_ne!(
        threads[0].state(),
        ThreadState::Dying,
        "the exec that came second killed the one that claimed it"
    );
    assert!(
        rx.try_recv().is_err(),
        "the exec that came second went back to its program before it was killed"
    );
    // The winner's kill lands.
    zircon_object::task::Task::kill(threads[1].as_ref());
    let got = rx
        .recv_timeout(core::time::Duration::from_secs(5))
        .expect("the killed loser never gave up");
    assert_eq!(got, Err(LxError::EAGAIN));
    proc.linux().release_exec();
}

/// The claim is given back when `de_thread` ends, so the next `execve` of
/// the same process (the new image's own) can claim it again.
#[test]
fn an_exec_gives_its_claim_back() {
    let proc = a_process_with(43_389, 1);
    let caller = proc.threads()[0].clone();
    let token = a_token(&proc);
    assert_eq!(
        async_std::task::block_on(de_thread(&caller, &proc, &token)),
        Ok(())
    );
    assert!(
        proc.linux().claim_exec(),
        "the claim was kept after the exec"
    );
}

/// The ordinary case: a shell forks and execs, single-threaded, and there is
/// nothing to kill and nothing to wait for. Returning the caller here would
/// make every `execve` in the system wait for the death of the thread doing
/// the waiting.
#[test]
fn a_single_threaded_process_has_no_siblings_to_kill() {
    let proc = a_process_with(43_392, 1);
    let me = proc.threads()[0].id();

    assert!(kill_siblings(&proc, me).is_empty());
}

/// A `#!` line naming an interpreter that is not installed is the common
/// failure of the whole syscall -- a script from a distribution that assumes
/// `/bin/bash` -- and it has to come back as an errno with the process
/// untouched. This is the check that builds the token, so it is the last
/// chance the caller gets.
#[test]
fn a_shebang_naming_a_missing_interpreter_is_refused_and_costs_the_caller_nothing() {
    let proc = a_process_with(43_393, 3);
    let before = proc.thread_count();

    let script = a_file(&proc, "script", b"#!/nonexistent/interpreter\n");
    let got = execve_preflight(&script, 0, &proc);

    assert!(
        got.is_err(),
        "there is no such interpreter to run the script with"
    );
    assert_eq!(
        proc.thread_count(),
        before,
        "a refusal on this side of the line leaves the thread group whole"
    );
    assert!(
        proc.threads()
            .iter()
            .all(|t| t.state() != ThreadState::Dying),
        "and leaves every thread of it alive"
    );
}

/// The other half of the same property: the preflight is reached for every
/// `execve`, so an ordinary binary has to come out of it with a token and
/// without having touched anything. A preflight that refused a plain ELF
/// would turn every exec in the system into an errno.
#[test]
fn an_image_that_is_not_a_script_passes_the_preflight() {
    let proc = a_process_with(43_394, 2);
    let before = proc.thread_count();

    let _token = a_token(&proc);

    assert_eq!(proc.thread_count(), before);
    assert!(proc
        .threads()
        .iter()
        .all(|t| t.state() != ThreadState::Dying));
}

/// What the process was sent and a sibling was holding is still pending once
/// `de_thread` has killed that sibling: Linux's `shared_pending` survives the
/// exec, and the image that comes up takes it.
#[test]
fn a_signal_a_killed_sibling_was_holding_goes_to_the_caller() {
    extern crate std;
    use linux_object::signal::Signal as LinuxSignal;
    let proc = a_process_with(43_399, 2);
    let threads = proc.threads();
    let (sibling, caller) = (threads[0].clone(), threads[1].clone());
    let me = caller.id();
    let rt: LinuxSignal = core::convert::TryFrom::try_from(41u8).unwrap();
    let mut blocked = linux_object::signal::Sigset::empty();
    blocked.insert(rt);
    caller.lock_linux().block_signals(&blocked);
    linux_object::process::send_signal_to_process(proc.id() as usize, rt).unwrap();
    assert!(sibling.lock_linux().signals.contains(rt));
    caller.lock_linux().unblock_signals(&blocked);
    let token = a_token(&proc);

    let other = sibling.clone();
    std::thread::spawn(move || {
        while other.state() != ThreadState::Dying {
            std::thread::sleep(core::time::Duration::from_millis(5));
        }
        other.signal_set(Signal::THREAD_TERMINATED);
        std::thread::sleep(core::time::Duration::from_millis(50));
        other.terminate_abandoned();
    });
    let (tx, rx) = std::sync::mpsc::channel();
    let (proc2, caller2) = (proc.clone(), caller.clone());
    std::thread::spawn(move || {
        let _ = tx.send(async_std::task::block_on(de_thread(
            &caller2, &proc2, &token,
        )));
    });
    let got = rx
        .recv_timeout(core::time::Duration::from_secs(5))
        .expect("de_thread never came back");
    assert!(got.is_ok(), "{:?}", got);
    assert_eq!(proc.thread_ids(), [me]);
    assert!(
        caller.lock_linux().signals.contains(rt),
        "the signal went with the sibling the exec killed"
    );
}
