//! The magic `/proc/<pid>/exe` links, and the real path they must not
//! overwrite.
//!
//! `/proc/self/exe` is how a program re-executes itself, and busybox does
//! it for every applet. The path recorded for a process is what
//! `/proc/<pid>/exe`, `/proc/<pid>/stat` and an `execve` trace report, so
//! letting a re-exec store the literal `/proc/self/exe` leaves a process
//! whose recorded image is a pointer back at itself. Nothing measured any
//! of it: the whole predicate -- the literal, the numeric form, the digits
//! and the "is that number MY pid" question -- could be answered any way
//! at all with the suite in green.

use super::*;
use crate::thread::ThreadExt;
use rcore_fs_ramfs::RamFS;

fn a_process(pid: KoID) -> Arc<Process> {
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "exe", LinuxProcess::new(RamFS::new(), 0))
        .unwrap()
}

/// The literal form, which is the one busybox uses.
#[test]
fn a_re_exec_through_proc_self_exe_keeps_the_real_path() {
    let proc = a_process(93_921);
    let lp = proc.linux();
    lp.set_execute_path("/bin/busybox");
    lp.set_execute_path("/proc/self/exe");
    assert_eq!(
        lp.execute_path(),
        "/bin/busybox",
        "the magic link does not replace the image it points at"
    );
}

/// The numeric form is magic too: with no current thread (loader spawn)
/// any `/proc/<digits>/exe` counts, which is what keeps an early re-exec
/// from clobbering the path.
#[test]
fn a_numeric_proc_exe_link_is_magic_as_well() {
    let proc = a_process(93_922);
    let lp = proc.linux();
    lp.set_execute_path("/bin/sh");
    lp.set_execute_path("/proc/17/exe");
    assert_eq!(lp.execute_path(), "/bin/sh");
}

/// `/exe` is a SUFFIX. Reading it off the front leaves the digits empty,
/// and then every `/proc/...` path under the sun is "magic" -- or none is.
#[test]
fn the_exe_part_is_the_end_of_the_link_and_not_its_start() {
    let proc = a_process(93_923);
    let lp = proc.linux();
    lp.set_execute_path("/bin/dash");
    lp.set_execute_path("/proc/exe/17");
    assert_eq!(
        lp.execute_path(),
        "/proc/exe/17",
        "a path that merely begins /proc/exe is an ordinary path"
    );
}

/// Between the two slashes there must be DIGITS, and at least one: a
/// `/proc/net/exe` or a bare `/proc//exe` is a file, not a self-link.
#[test]
fn a_proc_link_that_names_no_number_is_an_ordinary_path() {
    let named_proc = a_process(93_924);
    let named = named_proc.linux();
    named.set_execute_path("/usr/bin/env");
    named.set_execute_path("/proc/net/exe");
    assert_eq!(named.execute_path(), "/proc/net/exe");

    let empty_proc = a_process(93_925);
    let empty = empty_proc.linux();
    empty.set_execute_path("/usr/bin/env");
    empty.set_execute_path("/proc//exe");
    assert_eq!(
        empty.execute_path(),
        "/proc//exe",
        "no digits at all is no pid"
    );
}

/// A path that is not under `/proc` at all is stored, which is the whole
/// point: an `execve` of a real program replaces the recorded image.
#[test]
fn an_ordinary_execve_replaces_the_recorded_image() {
    let proc = a_process(93_926);
    let lp = proc.linux();
    lp.set_execute_path("/bin/busybox");
    lp.set_execute_path("/usr/bin/firefox");
    assert_eq!(lp.execute_path(), "/usr/bin/firefox");
}

/// The guard is "a path is already recorded AND the new one is magic". A
/// process whose path has never been set takes the magic link, because the
/// alternative is a process with no recorded image at all.
#[test]
fn a_process_with_no_path_yet_takes_even_the_magic_link() {
    let proc = a_process(93_927);
    let lp = proc.linux();
    assert_eq!(lp.execute_path(), "", "nothing recorded yet");
    lp.set_execute_path("/proc/self/exe");
    assert_eq!(
        lp.execute_path(),
        "/proc/self/exe",
        "better a pointer than nothing"
    );
}

/// With a current thread, the numeric form is magic only for the caller's
/// OWN pid: `/proc/<somebody else>/exe` is a path to another process's
/// image, and a program that execs it has really changed image.
///
/// On a host thread of its own, inside a task: `set_current_thread` is a
/// task-local, so there is no "current thread" to set in a plain test
/// (the same reason `kill_wakes_tests` runs its waits that way).
#[test]
fn a_numeric_link_is_magic_only_for_the_callers_own_pid() {
    extern crate std;
    let proc = a_process(93_928);
    let thread = Thread::create_linux(&proc).unwrap();
    let lp = proc.linux();
    lp.set_execute_path("/bin/busybox");
    let (mine, theirs) = {
        let proc = proc.clone();
        std::thread::spawn(move || {
            async_std::task::block_on(async move {
                kernel_hal::thread::set_current_thread(Some(thread));
                let lp = proc.linux();
                lp.set_execute_path("/proc/93928/exe");
                let mine = lp.execute_path();
                lp.set_execute_path("/proc/93929/exe");
                (mine, lp.execute_path())
            })
        })
        .join()
        .unwrap()
    };
    assert_eq!(mine, "/bin/busybox", "its own pid is the magic link");
    assert_eq!(
        theirs, "/proc/93929/exe",
        "another process's exe link is an ordinary path"
    );
    proc.exit(0);
}
