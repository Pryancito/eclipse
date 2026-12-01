use super::*;
use crate::object::KernelObject;
use crate::signal::Event;

/// The init process is born as PID 1, and nothing else is.
///
/// PID 1 is not a label. `getppid` answering 1 is how a daemon learns it
/// was reparented after its parent died, `kill(1, ...)` is how a shutdown
/// is asked for, and `/proc/1` is what a process manager reads first. The
/// number lived inside `create_init_with_vmar`'s body, where no test
/// could name it, and the Linux personality's loader writes the same
/// number again on its own side.
#[test]
fn the_init_process_is_born_as_pid_one() {
    assert_eq!(INIT_PID, 1);
    let root_job = Job::root();
    let init = Process::create_init_with_ext(&root_job, "init", ())
        .expect("failed to create the init process");
    assert_eq!(
        init.id(),
        INIT_PID,
        "this is the koid getppid, kill(1, ..) and /proc/1 name"
    );
    assert_eq!(init.id(), 1);
}

/// No ordinary object is ever handed the init koid.
///
/// `create_init_*` is the only path that forces a koid; everything else
/// takes the next one from the global counter, which starts above it. A
/// constructor that stopped forcing it would hand init whatever number
/// happened to be next.
///
/// Asked of an `Event` rather than of a second process on purpose: a
/// `Process` holds a root VMAR, which with `aspace-separate` takes one of
/// only 127 hosted address-space windows, and this suite already runs at
/// the edge of that limit at 16 threads. The invariant is about the
/// counter, not about processes, so it can be asked for free.
#[test]
fn no_ordinary_object_is_handed_the_init_koid() {
    let obj = Event::new();
    assert_ne!(obj.id(), INIT_PID);
    assert!(obj.id() > INIT_PID, "the counter starts above PID 1");
}
