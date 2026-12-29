use super::regs::*;
use super::*;

#[test]
fn stop_statuses_are_the_words_wait_sees_on_linux() {
    // WIFSTOPPED with WSTOPSIG the signal.
    assert_eq!(stop_status(StopKind::Signal(19), 0), 0x137f);
    // Syscall stops: SIGTRAP, or SIGTRAP|0x80 with TRACESYSGOOD.
    assert_eq!(stop_status(StopKind::SyscallEntry, 0), 0x057f);
    assert_eq!(
        stop_status(StopKind::SyscallExit, opt::TRACESYSGOOD),
        0x857f
    );
    // Events: status >> 8 == SIGTRAP | event << 8.
    assert_eq!(
        stop_status(StopKind::Event(event::EXEC), 0) >> 8,
        5 | (4 << 8)
    );
    assert_eq!(stop_status(StopKind::Event(event::FORK), 0) >> 16, 1);
    // PTRACE_EVENT_STOP of a group stop carries the stopping signal.
    assert_eq!(
        stop_status(StopKind::Group(19), 0) >> 8,
        19 | ((event::STOP as i32) << 8)
    );
}

#[test]
fn resume_modes_say_what_stops_next() {
    assert!(Resume::Syscall.stops_at_syscall() && !Resume::Syscall.emulates_syscall());
    assert!(Resume::Sysemu.stops_at_syscall() && Resume::Sysemu.emulates_syscall());
    assert!(Resume::SysemuSingleStep.steps() && Resume::SingleStep.steps());
    assert!(!Resume::Cont.stops_at_syscall() && !Resume::Cont.steps());
}

#[test]
fn the_options_mask_is_linuxs() {
    assert_eq!(opt::MASK, 0x3000ff);
}

fn frame() -> Frame {
    Frame {
        rax: 1,
        rbx: 2,
        rcx: 3,
        rdx: 4,
        rsi: 5,
        rdi: 6,
        rbp: 7,
        rsp: 8,
        r8: 9,
        r9: 10,
        r10: 11,
        r11: 12,
        r12: 13,
        r13: 14,
        r14: 15,
        r15: 16,
        rip: 0x40_1000,
        rflags: 0x246,
        fsbase: 0x7000,
        gsbase: 0,
    }
}

#[test]
fn user_regs_are_in_user_regs_struct_order() {
    let u = to_user(&frame(), 60);
    assert_eq!(u.0[idx::R15], 16);
    assert_eq!(u.0[idx::RAX], 1);
    assert_eq!(u.0[idx::ORIG_RAX], 60);
    assert_eq!(u.0[idx::RIP], 0x40_1000);
    assert_eq!(u.0[idx::CS], USER_CS);
    assert_eq!(u.0[idx::SS], USER_DS);
    assert_eq!(u.0[idx::FS_BASE], 0x7000);
    assert_eq!(UserRegs::from_bytes(&u.as_bytes()), Some(u));
    assert_eq!(REGS_SIZE, 216);
}

#[test]
fn set_regs_round_trips_and_keeps_if() {
    let mut f = frame();
    let mut u = to_user(&f, -1);
    u.0[idx::RAX] = 99;
    u.0[idx::ORIG_RAX] = (-1i64) as u64;
    // TF and CF may change; IF (0x200) may not be cleared.
    u.0[idx::EFLAGS] = 0x101;
    assert_eq!(from_user(&mut f, &u), Some(-1));
    assert_eq!(f.rax, 99);
    assert_eq!(f.rflags, 0x303, "bit 1 is always set");
}

#[test]
fn set_regs_refuses_what_linux_refuses() {
    let base = to_user(&frame(), -1);
    let mut f = frame();
    let mut u = base;
    u.0[idx::CS] = 0x10;
    assert_eq!(from_user(&mut f, &u), None, "kernel CS");
    let mut u = base;
    u.0[idx::FS_BASE] = 1 << 63;
    assert_eq!(from_user(&mut f, &u), None, "kernel fs_base");
    let mut u = base;
    u.0[idx::DS] = 0x18;
    assert_eq!(from_user(&mut f, &u), None, "foreign DS");
    assert_eq!(f, frame(), "nothing changed on a refusal");
}

#[test]
fn peekuser_offsets_are_struct_user_words() {
    assert_eq!(user_slot(0), Some(UserSlot::Reg(idx::R15)));
    assert_eq!(user_slot(15 * 8), Some(UserSlot::Reg(idx::ORIG_RAX)));
    assert_eq!(user_slot(848), Some(UserSlot::DebugReg(0)));
    assert_eq!(user_slot(848 + 7 * 8), Some(UserSlot::DebugReg(7)));
    assert_eq!(user_slot(400), Some(UserSlot::Other));
    assert_eq!(user_slot(3), None, "unaligned");
    assert_eq!(user_slot(912), None, "past struct user");
}

mod registry {
    use super::super::*;
    use crate::process::{wait_child_reporting, ProcessExt, WaitInterest, ROOT_JOB};
    use crate::thread::ThreadExt;
    use async_std::task::block_on;
    use rcore_fs_ramfs::RamFS;

    fn parent_and_child() -> (Arc<Process>, Arc<Process>, Arc<Thread>) {
        // A forked tracer: an id of its own, whatever the other tests run.
        let root = Process::create_linux(&ROOT_JOB, RamFS::new(), 0, None, 0).unwrap();
        let parent = Process::fork_from(&root).unwrap();
        let child = Process::fork_from(&parent).unwrap();
        let thread = Thread::create_linux(&child).unwrap();
        (parent, child, thread)
    }

    #[test]
    fn a_thread_is_traced_once_and_detach_lets_it_go() {
        let (parent, child, thread) = parent_and_child();
        let t = attach(&thread, parent.id(), false, 0).unwrap();
        assert!(any_traced());
        assert_eq!(t.tid, child.id(), "the leading thread goes by its pid");
        assert!(matches!(
            attach(&thread, parent.id(), false, 0),
            Err(LxError::EPERM)
        ));
        assert!(has_tracee(parent.id(), Some(child.id())));
        assert!(tracee_by_tid(parent.id(), child.id()).is_some());
        assert_eq!(
            thread_of_tid(child.id()).map(|th| th.id()),
            Some(thread.id())
        );
        detach(&t, 0);
        assert!(tracee_of(&thread).is_none());
        assert!(!has_tracee(parent.id(), None));
    }

    #[test]
    fn the_tracer_s_wait_collects_a_stop_once() {
        let (parent, child, thread) = parent_and_child();
        let t = attach(&thread, parent.id(), false, opt::TRACESYSGOOD).unwrap();
        // What `stop` records, without parking.
        {
            let mut s = t.state();
            s.stop = Some(StopKind::SyscallEntry);
            s.report = Some(stop_status(StopKind::SyscallEntry, s.options));
        }
        // WNOWAIT-like peek leaves it; the reaping wait takes it.
        assert_eq!(
            take_report(parent.id(), Some(child.id()), false),
            Some((child.id(), 0x857f))
        );
        let interest = WaitInterest {
            exited: true,
            stopped: false,
            continued: false,
            children: crate::process::wait_children::WaitChildren::All,
            thread: None,
        };
        let (status, _, _) = block_on(wait_child_reporting(
            &parent,
            child.id(),
            true,
            true,
            interest,
        ))
        .unwrap();
        assert_eq!(
            status, 0x857f,
            "a ptrace stop is reported without WUNTRACED"
        );
        assert_eq!(take_report(parent.id(), None, true), None, "and only once");
        assert!(t.is_stopped());
        detach(&t, 0);
    }

    #[test]
    fn a_stop_ends_when_the_tracer_resumes_it() {
        let (parent, _child, thread) = parent_and_child();
        let t = attach(&thread, parent.id(), false, 0).unwrap();
        let t2 = t.clone();
        let th = thread.clone();
        let waiter =
            async_std::task::spawn(async move { stop(&th, &t2, StopKind::Signal(10)).await });
        // Wait for the stop to be published, then resume with signal 12.
        while !t.is_stopped() {
            async_std::task::block_on(async_std::task::yield_now());
        }
        assert_eq!(t.state().report, Some(0x0a7f));
        t.state().resume = Some((Resume::Syscall, 12));
        wake(&t);
        let got = block_on(waiter);
        assert!(matches!(got, Some((Resume::Syscall, 12))));
        assert!(!t.is_stopped());
        assert!(t.state().mode.stops_at_syscall());
        detach(&t, 0);
    }

    #[test]
    fn a_fork_of_a_tracee_is_traced_when_asked() {
        let (parent, child, thread) = parent_and_child();
        let t = attach(&thread, parent.id(), true, opt::TRACEFORK).unwrap();
        let grandchild = Process::fork_from(&child).unwrap();
        let gthread = Thread::create_linux(&grandchild).unwrap();
        const SIGCHLD: u64 = 17;
        assert_eq!(on_clone(&thread, &gthread, SIGCHLD), Some(event::FORK));
        let g = tracee_of(&gthread).expect("auto-attached");
        assert!(g.state().seized, "as the parent was");
        assert_eq!(
            owed_interrupt(&g),
            Some(StopKind::Group(LinuxSignal::SIGTRAP as u8))
        );
        assert_eq!(t.state().event_msg, grandchild.id() as u64);
        assert_eq!(t.state().pending_event, Some(event::FORK));
        // A plain clone is not followed without TRACECLONE.
        let other = Thread::create_linux(&child).unwrap();
        assert_eq!(on_clone(&thread, &other, 0x100 /* CLONE_VM */), None);
        assert!(tracee_of(&other).is_none());
        detach(&g, 0);
        detach(&t, 0);
    }

    #[test]
    fn a_gone_tracer_lets_its_tracees_go() {
        let (parent, _child, thread) = parent_and_child();
        attach(&thread, parent.id(), false, 0).unwrap();
        tracer_exited(parent.id());
        assert!(tracee_of(&thread).is_none());
    }

    #[test]
    fn poke_writes_a_read_only_private_page_and_peek_reads_it_back() {
        let (_parent, child, _thread) = parent_and_child();
        let vmar = child.vmar();
        let vmo = zircon_object::vm::VmObject::new_paged(1);
        let rw = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER;
        // A fixed address: under libos page 0 is a host MAP_FIXED at 0.
        let addr = vmar.map(Some(0x2340_0000), vmo, 0, PAGE_SIZE, rw).unwrap();
        // Read-only from here on, as a text page is.
        vmar.protect(addr, PAGE_SIZE, MMUFlags::READ | MMUFlags::USER)
            .unwrap();
        assert!(poke(&vmar, addr + 8, &[1, 2, 3, 4]));
        let mut back = [0u8; 4];
        assert!(peek(&vmar, addr + 8, &mut back));
        assert_eq!(back, [1, 2, 3, 4]);
        assert!(
            !vmar
                .find_mapping(addr)
                .unwrap()
                .get_flags(addr)
                .unwrap()
                .contains(MMUFlags::WRITE),
            "the page keeps its protection"
        );
        assert!(!peek(&vmar, 0x10, &mut back), "nothing mapped there");
    }

    #[test]
    fn a_death_is_the_tracer_s_first_when_it_is_not_the_parent() {
        let (parent, child, thread) = parent_and_child();
        // Traced by a process that is not its parent.
        let tracer = Process::fork_from(&parent).unwrap();
        let t = attach(&thread, tracer.id(), false, 0).unwrap();
        assert!(
            !death_held_from(child.id(), parent.id()),
            "alive: nothing held"
        );
        t.state().dead = Some(7 << 8);
        assert!(
            death_held_from(child.id(), parent.id()),
            "held from the parent"
        );
        assert!(
            !death_held_from(child.id(), tracer.id()),
            "never from the tracer"
        );
        t.state().report = Some(7 << 8);
        assert_eq!(
            take_report(tracer.id(), Some(child.id()), true),
            Some((child.id(), 7 << 8))
        );
        assert!(
            !death_held_from(child.id(), parent.id()),
            "collected: the parent's now"
        );
    }

    #[test]
    fn an_interrupt_and_a_group_stop_are_owed_until_made() {
        let (parent, _child, thread) = parent_and_child();
        let t = attach(&thread, parent.id(), true, 0).unwrap();
        assert!(!interrupt_owed(&thread));
        t.state().interrupt = true;
        assert!(interrupt_owed(&thread), "a blocking wait gives way to it");
        assert!(group_stop_owed(thread.id()));
        t.state().left_group_stop = true;
        assert!(
            !group_stop_owed(thread.id()),
            "let go on through the job stop"
        );
        detach(&t, 0);
        assert!(!interrupt_owed(&thread));
    }

    #[test]
    fn an_exec_in_another_thread_takes_the_tracing_to_the_new_leader() {
        let (parent, child, _leader) = parent_and_child();
        let caller = Thread::create_linux(&child).unwrap();
        let c = attach(&caller, parent.id(), false, opt::TRACEEXEC).unwrap();
        let new_leader = Thread::create_linux(&child).unwrap();
        exec_successor(&caller, &new_leader);
        assert!(
            tracee_of(&caller).is_none(),
            "the exec'ing thread goes untraced"
        );
        let n = tracee_of(&new_leader).expect("the new leader is traced");
        assert_eq!(n.state().options, opt::TRACEEXEC);
        assert_eq!(n.state().pending_exec, Some(c.tid as u64));
        detach(&n, 0);
    }
}
