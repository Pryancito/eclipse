//! An `EXEC` that fails at run time releases its signals as errored
//! (`nvidia::exec_fail`), so a waiter with `WAIT_FOR_SUBMIT` and no
//! deadline -- NVK's every wait -- wakes instead of waiting forever. The
//! Steam client hung behind its splash screen in exactly that wait: its
//! own timeline at 3, the thread waiting for 5, nothing in flight.

use super::*;

#[test]
fn a_refused_exec_releases_its_timeline_points_and_a_malformed_one_does_not() {
    let _g = LOCK.lock();
    let _live = LiveBytes::hold();
    let gpu = gpu_rm();
    let ch = client_with_pushbuf(&gpu, A);
    let tl = syncobj::create(false);
    assert_eq!(
        exec(&gpu, A, ch, &[push(PUSH_VA, 16)], &[], &[sync_tl(tl, 3)]),
        Ok(0)
    );
    assert_eq!(syncobj::query(tl), Some(3));
    // Malformed (a push no GPFIFO entry can name): refused before it was
    // accepted, as Linux refuses it, and nothing is signaled.
    assert_eq!(
        exec(
            &gpu,
            A,
            ch,
            &[push(PUSH_VA, nv::EXEC_PUSH_MAX_LENGTH + 4)],
            &[],
            &[sync_tl(tl, 4)]
        ),
        Err(nv::EINVAL)
    );
    assert_eq!(syncobj::query(tl), Some(3));
    // The ring refuses the submit: EIO, and point 4 is released.
    FAKE_RM.lock().ring_full = true;
    assert_eq!(
        exec(&gpu, A, ch, &[push(PUSH_VA, 16)], &[], &[sync_tl(tl, 4)]),
        Err(nv::EIO)
    );
    FAKE_RM.lock().ring_full = false;
    assert_eq!(syncobj::query(tl), Some(4), "released as errored");
    assert!(nv::format_last_exec().contains(&alloc::format!(
        "pid={} channel={} errno={} pushes=1 sigs=1 released as errored (first handle={:#x} point=4)",
        A,
        ch,
        nv::EIO,
        tl
    )));
    assert!(syncobj::destroy(tl));
    gpu.nouveau_release_process(A);
    assert_eq!(FAKE_RM.lock().bad, 0);
}
