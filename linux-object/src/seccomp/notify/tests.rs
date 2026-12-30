//! The notification machine, driven by hand: what a waiting thread and a
//! supervisor see at every stage, the way seccomp_bpf's `user_notification_*`
//! cases walk it.

extern crate std;

use super::*;
use crate::fs::EventFd;
use crate::kmem::Charge;
use crate::seccomp::{
    op, Filter, Insn, Seccomp, Verdict, ARCH_NATIVE, RET_ALLOW, RET_ERRNO, RET_USER_NOTIF,
};
use alloc::vec;
use async_std::task::block_on;

fn call(nr: u32) -> Data {
    Data {
        nr,
        arch: ARCH_NATIVE,
        ip: 0x1000,
        args: [1, 2, 3, 4, 5, 6],
    }
}

fn plain() -> Arc<Notifier> {
    Notifier::new(false, false)
}

fn no_install(_: &AddFd) -> LxResult<usize> {
    panic!("nothing was queued")
}

fn a_file() -> Arc<dyn FileLike> {
    EventFd::new(0, OpenFlags::empty())
}

#[test]
fn a_call_is_posted_read_and_answered() {
    let n = plain();
    let t = n.post(7, call(110)).unwrap();
    let p = n.poll();
    assert!(p.read && !p.write && !p.hangup, "unread: POLLIN only");
    assert_eq!(t.step(&mut no_install), Step::Wait { killable: false });

    let got = n.try_recv().unwrap().unwrap();
    assert_eq!((got.id, got.tid, got.data), (t.id(), 7, call(110)));
    let p = n.poll();
    assert!(!p.read && p.write, "read, unanswered: POLLOUT only");
    assert!(n.try_recv().unwrap().is_none(), "nothing else to read");
    assert_eq!(n.id_valid(got.id), Ok(()));

    n.send(got.id, i32::MAX as i64, 0, 0).unwrap();
    assert!(t.wait_ready());
    assert_eq!(
        t.step(&mut no_install),
        Step::Done(Answer::Return(i32::MAX as isize))
    );
    drop(t);
    assert_eq!(n.len(), 0, "the thread took its notification back");
    assert_eq!(n.id_valid(got.id), Err(LxError::ENOENT));
}

impl Ticket {
    /// Whether the bell has been rung for the waiting thread.
    fn wait_ready(&self) -> bool {
        self.bell.is_rung()
    }
}

#[test]
fn an_error_answer_wins_over_the_value_and_continue_makes_the_call() {
    let n = plain();
    let t = n.post(1, call(1)).unwrap();
    let id = n.try_recv().unwrap().unwrap().id;
    n.send(id, 5, -1, 0).unwrap();
    assert_eq!(t.step(&mut no_install), Step::Done(Answer::Return(-1)));

    // `-ERESTARTSYS` given by the supervisor goes back raw, as Linux does
    // (user_notification_signal reads errno 512).
    let t = n.post(1, call(1)).unwrap();
    let id = n.try_recv().unwrap().unwrap().id;
    n.send(id, 0, -512, 0).unwrap();
    assert_eq!(t.step(&mut no_install), Step::Done(Answer::Return(-512)));

    let t = n.post(1, call(1)).unwrap();
    let id = n.try_recv().unwrap().unwrap().id;
    n.send(id, 0, 0, FLAG_CONTINUE).unwrap();
    assert_eq!(t.step(&mut no_install), Step::Done(Answer::Continue));
}

#[test]
fn send_refuses_what_linux_refuses() {
    let n = plain();
    let _t = n.post(1, call(1)).unwrap();
    let id = n.state.lock().slots[0].id;
    assert_eq!(
        n.send(id, 0, 0, 0),
        Err(LxError::EINPROGRESS),
        "not read yet"
    );
    n.try_recv().unwrap().unwrap();
    assert_eq!(n.send(id, 0, 0, 2), Err(LxError::EINVAL), "unknown flag");
    assert_eq!(
        n.send(id, 1, 0, FLAG_CONTINUE),
        Err(LxError::EINVAL),
        "continue with a value"
    );
    assert_eq!(
        n.send(id, 0, 1, FLAG_CONTINUE),
        Err(LxError::EINVAL),
        "continue with an error"
    );
    assert_eq!(n.send(id + 1, 0, 0, 0), Err(LxError::ENOENT));
    n.send(id, 0, 0, 0).unwrap();
    assert_eq!(
        n.send(id, 0, 0, 0),
        Err(LxError::EINPROGRESS),
        "one answer only"
    );
}

#[test]
fn ids_go_up_one_by_one_and_are_read_oldest_first() {
    let n = plain();
    let a = n.post(1, call(1)).unwrap();
    let b = n.post(2, call(2)).unwrap();
    let c = n.post(3, call(3)).unwrap();
    assert_eq!((b.id(), c.id()), (a.id() + 1, a.id() + 2));
    for (t, tid) in [(&a, 1), (&b, 2), (&c, 3)] {
        let r = n.try_recv().unwrap().unwrap();
        assert_eq!((r.id, r.tid), (t.id(), tid));
    }
}

#[test]
fn a_closed_listener_answers_enosys_now_and_for_ever() {
    let n = plain();
    let unread = n.post(1, call(1)).unwrap();
    let read = n.post(2, call(2)).unwrap();
    n.try_recv().unwrap().unwrap();
    let l = Listener::new(n.clone());
    drop(l);
    let enosys = Step::Done(Answer::Return(-(LxError::ENOSYS as isize)));
    assert_eq!(unread.step(&mut no_install), enosys);
    assert_eq!(read.step(&mut no_install), enosys);
    assert!(n.post(3, call(3)).is_none(), "nobody to ask: ENOSYS");
}

#[test]
fn a_filter_nobody_has_hangs_the_listener_up() {
    let n = plain();
    let f = Filter::with_notifier(
        vec![ret(RET_USER_NOTIF)],
        None,
        Charge::none(),
        Some(n.clone()),
    )
    .unwrap();
    let child = Filter::new(vec![ret(RET_ALLOW)], Some(f.clone()), Charge::none()).unwrap();
    drop(f);
    assert!(!n.poll().hangup, "the newer filter still holds it");
    assert_eq!(n.try_recv(), Ok(None));
    drop(child);
    assert!(n.poll().hangup);
    assert_eq!(n.try_recv(), Err(LxError::ENOENT));
    assert_eq!(
        block_on(n.recv()),
        Err(LxError::ENOENT),
        "a reader is not left waiting"
    );
}

#[test]
fn a_chain_has_one_listener() {
    let f =
        Filter::with_notifier(vec![ret(RET_ALLOW)], None, Charge::none(), Some(plain())).unwrap();
    let plain_on_top = Filter::new(vec![ret(RET_ALLOW)], Some(f), Charge::none()).unwrap();
    assert!(plain_on_top.has_listener());
    assert_eq!(
        Filter::with_notifier(
            vec![ret(RET_ALLOW)],
            Some(plain_on_top),
            Charge::none(),
            Some(plain())
        )
        .err(),
        Some(LxError::EBUSY)
    );
}

const fn ret(k: u32) -> Insn {
    Insn {
        code: op::RET_K,
        jt: 0,
        jf: 0,
        k,
    }
}

#[test]
fn the_listener_asked_is_the_one_of_the_filter_that_answered() {
    let n = plain();
    let notif = Filter::with_notifier(
        vec![ret(RET_USER_NOTIF)],
        None,
        Charge::none(),
        Some(n.clone()),
    )
    .unwrap();
    let mode = Seccomp::Filter(notif.clone());
    assert_eq!(mode.verdict(&call(1)), Verdict::UserNotif);
    assert!(Arc::ptr_eq(&mode.listener_for(&call(1)).unwrap(), &n));

    // An allow on top changes nothing; an errno on top is stricter.
    let allow = Filter::new(vec![ret(RET_ALLOW)], Some(notif.clone()), Charge::none()).unwrap();
    assert!(Seccomp::Filter(allow).listener_for(&call(1)).is_some());
    let errno = Filter::new(vec![ret(RET_ERRNO | 1)], Some(notif), Charge::none()).unwrap();
    let mode = Seccomp::Filter(errno);
    assert_eq!(mode.verdict(&call(1)), Verdict::Errno(1));
    assert!(mode.listener_for(&call(1)).is_none());

    // A filter that answers USER_NOTIF without a listener: nobody, ENOSYS.
    let bare = Filter::new(vec![ret(RET_USER_NOTIF)], None, Charge::none()).unwrap();
    assert!(Seccomp::Filter(bare).listener_for(&call(1)).is_none());
}

#[test]
fn a_signal_before_the_read_restarts_as_the_filter_says() {
    let n = plain();
    let t = n.post(1, call(1)).unwrap();
    assert_eq!(
        t.interrupted(false),
        Some(Answer::Interrupted { always: false })
    );
    let n = Notifier::new(false, true);
    let t = n.post(1, call(1)).unwrap();
    assert_eq!(
        t.interrupted(false),
        Some(Answer::Interrupted { always: true })
    );
    // Once read, the supervisor has seen it: SA_RESTART decides.
    let t = n.post(1, call(1)).unwrap();
    n.try_recv().unwrap().unwrap();
    assert_eq!(
        t.interrupted(false),
        Some(Answer::Interrupted { always: false })
    );
}

#[test]
fn an_interrupted_notification_is_gone_before_the_supervisor_can_read_it() {
    let n = plain();
    let t = n.post(1, call(1)).unwrap();
    let id = t.id();
    assert!(t.interrupted(false).is_some());
    // The call is being made again; this one must not be read, or the
    // supervisor would answer it twice.
    assert!(n.try_recv().unwrap().is_none());
    assert!(!n.poll().read);
    assert_eq!(n.id_valid(id), Err(LxError::ENOENT));
}

#[test]
fn a_killable_wait_starts_when_the_supervisor_reads() {
    let n = Notifier::new(true, false);
    let t = n.post(1, call(1)).unwrap();
    assert_eq!(t.step(&mut no_install), Step::Wait { killable: false });
    assert_eq!(
        t.interrupted(false),
        Some(Answer::Interrupted { always: false })
    );
    let t = n.post(1, call(1)).unwrap();
    assert_eq!(t.step(&mut no_install), Step::Wait { killable: false });
    n.try_recv().unwrap().unwrap();
    assert!(t.wait_ready(), "told to look again, and wait killably");
    assert_eq!(t.step(&mut no_install), Step::Wait { killable: true });
    assert_eq!(
        t.interrupted(false),
        None,
        "read while it was interrupted: wait on"
    );
    assert_eq!(
        t.interrupted(true),
        Some(Answer::Interrupted { always: false }),
        "a kill"
    );
}

#[test]
fn a_thread_that_goes_away_takes_its_notification_with_it() {
    let n = plain();
    let t = n.post(1, call(1)).unwrap();
    let id = n.try_recv().unwrap().unwrap().id;
    let req = AddFd::new(a_file(), None, false, false);
    n.queue_addfd(id, &req).unwrap();
    drop(t);
    assert_eq!(n.id_valid(id), Err(LxError::ENOENT));
    assert_eq!(n.send(id, 0, 0, 0), Err(LxError::ENOENT));
    assert_eq!(*req.result.lock(), Some(Err(LxError::ESRCH)));
    assert!(!n.poll().write && !n.poll().read);
}

#[test]
fn descriptors_go_in_before_the_answer() {
    let n = plain();
    let t = n.post(1, call(1)).unwrap();
    let id = t.id();
    let early = AddFd::new(a_file(), None, false, false);
    assert_eq!(
        n.queue_addfd(id, &early),
        Err(LxError::EINPROGRESS),
        "not read yet"
    );
    assert_eq!(n.queue_addfd(id + 9, &early), Err(LxError::ENOENT));
    n.try_recv().unwrap().unwrap();

    let first = AddFd::new(a_file(), Some(42), true, false);
    n.queue_addfd(id, &first).unwrap();
    let mut installed = vec![];
    let mut install = |r: &AddFd| {
        installed.push((r.at, r.cloexec));
        Ok(r.at.unwrap_or(5))
    };
    assert_eq!(t.step(&mut install), Step::Wait { killable: false });
    assert_eq!(*first.result.lock(), Some(Ok(42)));
    assert_eq!(n.id_valid(id), Ok(()), "still to be answered");

    // SEND: the descriptor is the answer, and nothing may be queued after.
    let send = AddFd::new(a_file(), None, false, true);
    n.queue_addfd(id, &send).unwrap();
    assert_eq!(
        n.send(id, 0, 0, 0),
        Err(LxError::EINPROGRESS),
        "answered by the descriptor"
    );
    let late = AddFd::new(a_file(), None, false, false);
    assert_eq!(n.queue_addfd(id, &late), Err(LxError::EINPROGRESS));
    assert_eq!(t.step(&mut install), Step::Done(Answer::Return(5)));
    assert_eq!(installed, vec![(Some(42), true), (None, false)]);
}

#[test]
fn a_send_that_cannot_install_leaves_it_unanswered() {
    let n = plain();
    let t = n.post(1, call(1)).unwrap();
    n.try_recv().unwrap().unwrap();
    let send = AddFd::new(a_file(), None, false, true);
    n.queue_addfd(t.id(), &send).unwrap();
    assert_eq!(
        t.step(&mut |_: &AddFd| Err(LxError::EMFILE)),
        Step::Wait { killable: false }
    );
    assert_eq!(*send.result.lock(), Some(Err(LxError::EMFILE)));
    n.send(t.id(), 3, 0, 0).unwrap();
    assert_eq!(t.step(&mut no_install), Step::Done(Answer::Return(3)));
}

#[test]
fn a_send_after_queued_descriptors_is_busy() {
    let n = plain();
    let t = n.post(1, call(1)).unwrap();
    n.try_recv().unwrap().unwrap();
    n.queue_addfd(t.id(), &AddFd::new(a_file(), None, false, false))
        .unwrap();
    assert_eq!(
        n.queue_addfd(t.id(), &AddFd::new(a_file(), None, false, true)),
        Err(LxError::EBUSY)
    );
}

#[test]
fn a_withdrawn_send_can_be_tried_again() {
    let n = plain();
    let t = n.post(1, call(1)).unwrap();
    n.try_recv().unwrap().unwrap();
    let send = AddFd::new(a_file(), Some(42), false, true);
    n.queue_addfd(t.id(), &send).unwrap();
    assert!(n.withdraw_addfd(t.id(), &send));
    assert_eq!(n.id_valid(t.id()), Ok(()), "read and unanswered again");
    assert!(!n.withdraw_addfd(t.id(), &send), "only once");
    assert_eq!(t.step(&mut no_install), Step::Wait { killable: false });
    n.queue_addfd(t.id(), &send).unwrap();
    assert_eq!(
        t.step(&mut |r: &AddFd| Ok(r.at.unwrap())),
        Step::Done(Answer::Return(42))
    );
}

#[test]
fn the_supervisor_gets_what_the_thread_installed() {
    let n = plain();
    let t = n.post(1, call(1)).unwrap();
    n.try_recv().unwrap().unwrap();
    let id = t.id();
    let sup = {
        let n = n.clone();
        async_std::task::spawn(async move {
            n.addfd(id, AddFd::new(a_file(), None, false, false)).await
        })
    };
    // The thread: wake, install, wait for the answer. The bell may still
    // ring from the read before the supervisor queues its descriptor, so
    // the thread steps until it has installed one, as the real one does.
    let mut installed = false;
    while !installed {
        block_on(t.wait());
        let step = t.step(&mut |_: &AddFd| {
            installed = true;
            Ok(9)
        });
        assert_eq!(step, Step::Wait { killable: false });
    }
    assert_eq!(block_on(sup), Ok(9));
}

#[test]
fn a_faulted_read_goes_back_to_unread() {
    let n = plain();
    let _t = n.post(1, call(1)).unwrap();
    let id = n.try_recv().unwrap().unwrap().id;
    n.unrecv(id);
    assert!(n.poll().read);
    assert_eq!(n.try_recv().unwrap().unwrap().id, id);
}

#[test]
fn set_flags_knows_one_flag() {
    let n = plain();
    assert_eq!(n.set_flags(0xffff_ffff), Err(LxError::EINVAL));
    assert_eq!(n.set_flags(FD_SYNC_WAKE_UP), Ok(()));
    assert_eq!(n.set_flags(0), Ok(()));
}

#[test]
fn the_notification_has_linux_layout() {
    let d = Data {
        nr: 0x6e,
        arch: 0xc000_003e,
        ip: 0x1122_3344_5566_7788,
        args: [0x10, 0, 0, 0, 0, 0xffff_ffff_ffff_fffe],
    };
    let b = Notif {
        id: 0x0102_0304_0506_0708,
        tid: 99,
        data: d,
    }
    .to_bytes(1234);
    assert_eq!(&b[0..8], &0x0102_0304_0506_0708u64.to_ne_bytes());
    assert_eq!(&b[8..12], &1234u32.to_ne_bytes());
    assert_eq!(&b[12..16], &[0; 4], "flags");
    assert_eq!(&b[16..20], &0x6eu32.to_ne_bytes());
    assert_eq!(&b[20..24], &0xc000_003eu32.to_ne_bytes());
    assert_eq!(&b[24..32], &0x1122_3344_5566_7788u64.to_ne_bytes());
    assert_eq!(&b[32..40], &0x10u64.to_ne_bytes());
    assert_eq!(&b[72..80], &0xffff_ffff_ffff_fffeu64.to_ne_bytes());
}

#[test]
fn a_faulted_read_lets_a_killable_wait_be_interrupted_again() {
    let n = Notifier::new(true, false);
    let t = n.post(1, call(1)).unwrap();
    let id = n.try_recv().unwrap().unwrap().id;
    assert!(t.wait_ready());
    assert_eq!(t.step(&mut no_install), Step::Wait { killable: true });
    n.unrecv(id);
    assert!(t.wait_ready(), "not told to look again: stuck killable");
    assert_eq!(t.step(&mut no_install), Step::Wait { killable: false });
    assert_eq!(
        t.interrupted(false),
        Some(Answer::Interrupted { always: false })
    );
}
