//! `PIDFD_GET_INFO`, the one ioctl a pidfd answers: the pid/tgid/ppid it
//! names and the target's credentials, into a `struct pidfd_info`.
//!
//! What Linux 6.18 does, measured with glibc and musl (`info-probe`): the
//! `mask` the caller passes in is ignored — the kernel fills every field it
//! can and sets the output `mask` to what it provided — so a `mask` of 0 in
//! still comes back filled. A reply names `PIDFD_INFO_PID | PIDFD_INFO_CREDS`
//! here (`0x3`); Linux also sets `PIDFD_INFO_CGROUPID`, which Eclipse cannot
//! (it has no cgroups), and neither sets `PIDFD_INFO_EXIT` for a task that
//! has not been reaped. A pid that is gone — a non-leader thread that has
//! exited, a process that has been reaped — is `ESRCH`. Any struct size from
//! the first version's 64 bytes up is answered; a smaller one, or a call on
//! an fd that is not a pidfd, is `ENOTTY`.
//!
//! The call goes through `sys_ioctl`, so these also check that a pidfd is
//! not caught by any of the special ioctl paths before its own handler.
//!
//! Fixed pids live in 49_57x-49_59x here (49_36x and 49_37x are the pipe
//! and short-write tests').

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::sync::Arc;
use core::convert::TryInto;
use linux_object::thread::ThreadExt;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Process, ROOT_JOB};

/// `_IOWR(0xff, 11, struct pidfd_info)`, the 72-byte struct making the size
/// field `0x48`.
const PIDFD_GET_INFO: usize = 0xc048_ff0b;
/// The same command as a musl caller passes it: bit 31 is set, and musl types
/// `ioctl`'s request `int`, so it sign-extends to 64 bits. The ioctl matches
/// the low 32 bits, so this reaches the handler exactly as the clean value
/// does.
const PIDFD_GET_INFO_MUSL: usize = 0xffff_ffff_c048_ff0b;
/// The same command with a 24-byte struct (`0x18`): smaller than the first
/// version of the struct (`PIDFD_INFO_SIZE_VER0`, 64), so
/// `extensible_ioctl_valid` refuses it and the answer is `ENOTTY`.
const PIDFD_GET_INFO_SHORT: usize = 0xc018_ff0b;
/// The command as the 6.13 and 6.14 headers spell it, with the 64-byte first
/// version of the struct (`PIDFD_INFO_SIZE_VER0`): systemd built against them
/// sends this one.
const PIDFD_GET_INFO_VER0: usize = 0xc040_ff0b;
/// A struct larger than the kernel's (80 bytes), as headers newer than it
/// would declare it.
const PIDFD_GET_INFO_LARGER: usize = 0xc050_ff0b;
/// `PIDFD_INFO_PID | PIDFD_INFO_CREDS`, and neither `CGROUPID` (`1 << 2`) nor
/// `EXIT` (`1 << 3`).
const MASK_PID_CREDS: u64 = 0b11;

fn a_process(pid: KoID) -> Arc<Process> {
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "info", LinuxProcess::new(RamFS::new(), 0))
        .unwrap()
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_ne_bytes(b[at..at + 8].try_into().unwrap())
}
fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes(b[at..at + 4].try_into().unwrap())
}
fn i32_at(b: &[u8], at: usize) -> i32 {
    i32::from_ne_bytes(b[at..at + 4].try_into().unwrap())
}

/// A leader pidfd reports the process's pid as both pid and tgid, its
/// parent's pid as ppid, and every one of the eight credential ids in its
/// own field. The `mask` is `PID | CREDS`, and the cgroup-id and exit fields
/// are zero.
#[test]
fn get_info_fills_pid_tgid_ppid_and_every_credential() {
    let parent = a_process(49_570);
    let target = a_process(49_571);
    target.linux().set_parent(&parent);
    // Eight distinct ids, so a field written from the wrong one is caught.
    // `euid` stays root (`-1` is "leave it") so the two `setfs*id` calls below
    // still hold `CAP_SET{U,G}ID` and take an arbitrary id; a `set*uid` that
    // left root would drop those caps and recouple fsuid to euid. 0 is the
    // value of `euid` alone, so no two fields share a value.
    const LEAVE: u32 = u32::MAX;
    target.linux().set_resgid(21, 22, 23).unwrap();
    target.linux().set_resuid(11, LEAVE, 13).unwrap();
    target.linux().set_fsuid(14);
    target.linux().set_fsgid(24);
    let (tpid, ppid) = (target.id(), parent.id());
    let t = target.clone();
    on_a_thread(&a_process(49_572), move |sys| {
        Box::pin(async move {
            let fd = sys
                .linux_process()
                .add_file(PidFd::new(t, OpenFlags::empty()))
                .unwrap();
            let mut buf = [0u8; 72];
            let rc = sys
                .sys_ioctl(fd, PIDFD_GET_INFO, buf.as_mut_ptr() as usize, 0, 0)
                .await;
            assert_eq!(rc, Ok(0));
            assert_eq!(u64_at(&buf, 0), MASK_PID_CREDS, "mask");
            assert_eq!(u64_at(&buf, 8), 0, "cgroupid");
            assert_eq!(u32_at(&buf, 16) as u64, tpid, "pid");
            assert_eq!(u32_at(&buf, 20) as u64, tpid, "tgid");
            assert_eq!(u32_at(&buf, 24) as u64, ppid, "ppid");
            assert_eq!(u32_at(&buf, 28), 11, "ruid");
            assert_eq!(u32_at(&buf, 32), 21, "rgid");
            assert_eq!(u32_at(&buf, 36), 0, "euid");
            assert_eq!(u32_at(&buf, 40), 22, "egid");
            assert_eq!(u32_at(&buf, 44), 13, "suid");
            assert_eq!(u32_at(&buf, 48), 23, "sgid");
            assert_eq!(u32_at(&buf, 52), 14, "fsuid");
            assert_eq!(u32_at(&buf, 56), 24, "fsgid");
            assert_eq!(i32_at(&buf, 60), 0, "exit_code");
            assert_eq!(u32_at(&buf, 64), 0, "coredump_mask");
            assert_eq!(u32_at(&buf, 68), 0, "spare1");
        })
    });
}

/// With no parent, `ppid` is 0, as `getppid` answers it.
#[test]
fn get_info_ppid_is_zero_with_no_parent() {
    let target = a_process(49_573);
    let tpid = target.id();
    let t = target.clone();
    on_a_thread(&a_process(49_574), move |sys| {
        Box::pin(async move {
            let fd = sys
                .linux_process()
                .add_file(PidFd::new(t, OpenFlags::empty()))
                .unwrap();
            let mut buf = [0u8; 72];
            assert_eq!(
                sys.sys_ioctl(fd, PIDFD_GET_INFO, buf.as_mut_ptr() as usize, 0, 0)
                    .await,
                Ok(0)
            );
            assert_eq!(u32_at(&buf, 16) as u64, tpid, "pid");
            assert_eq!(u32_at(&buf, 24), 0, "ppid with no parent");
        })
    });
}

/// A thread pidfd names the thread: its tid as pid, and the process as tgid.
#[test]
fn a_thread_pidfd_reports_the_thread_as_pid_and_the_process_as_tgid() {
    let target = a_process(49_575);
    // The first thread is the leader, whose tid is the pid; the second is a
    // plain thread, whose tid is its own.
    let _leader = Thread::create_linux(&target).unwrap();
    let thread = Thread::create_linux(&target).unwrap();
    let (tid, tgid) = (thread.id(), target.id());
    let (t, th) = (target.clone(), thread.clone());
    on_a_thread(&a_process(49_576), move |sys| {
        Box::pin(async move {
            let fd = sys
                .linux_process()
                .add_file(PidFd::of_thread(t, th, OpenFlags::empty()))
                .unwrap();
            let mut buf = [0u8; 72];
            assert_eq!(
                sys.sys_ioctl(fd, PIDFD_GET_INFO, buf.as_mut_ptr() as usize, 0, 0)
                    .await,
                Ok(0)
            );
            assert_eq!(u64_at(&buf, 0), MASK_PID_CREDS, "mask");
            assert_eq!(u32_at(&buf, 16) as u64, tid, "pid is the thread's tid");
            assert_eq!(u32_at(&buf, 20) as u64, tgid, "tgid is the process's");
            assert_ne!(tid, tgid, "the fixture needs a non-leader thread");
        })
    });
}

/// A pid that is gone is `ESRCH`, and nothing is written.
#[test]
fn a_gone_pid_is_esrch_and_writes_nothing() {
    let target = a_process(49_577);
    // A non-leader thread (the second), so terminating it does not exit the
    // process: its pidfd is gone once the thread is dead.
    let _leader = Thread::create_linux(&target).unwrap();
    let thread = Thread::create_linux(&target).unwrap();
    let (t, th) = (target.clone(), thread.clone());
    on_a_thread(&a_process(49_578), move |sys| {
        Box::pin(async move {
            let fd = sys
                .linux_process()
                .add_file(PidFd::of_thread(t, th.clone(), OpenFlags::empty()))
                .unwrap();
            th.terminate_abandoned();
            let mut buf = [0u8; 72];
            assert_eq!(
                sys.sys_ioctl(fd, PIDFD_GET_INFO, buf.as_mut_ptr() as usize, 0, 0)
                    .await,
                Err(LxError::ESRCH)
            );
            assert_eq!(buf, [0u8; 72], "a refused call writes nothing");
        })
    });
}

/// Another request, or `PIDFD_GET_INFO` with a struct smaller than its first
/// version, is `ENOTTY` — the command a pidfd does not answer — and writes
/// nothing. Linux 6.18's `extensible_ioctl_valid` refuses a size below
/// `PIDFD_INFO_SIZE_VER0` before `pidfd_info` runs (6.13 to 6.16 said
/// `EINVAL` for it from inside `pidfd_info`).
#[test]
fn an_unknown_request_is_enotty() {
    let target = a_process(49_579);
    let t = target.clone();
    on_a_thread(&a_process(49_580), move |sys| {
        Box::pin(async move {
            let fd = sys
                .linux_process()
                .add_file(PidFd::new(t, OpenFlags::empty()))
                .unwrap();
            assert_eq!(
                sys.sys_ioctl(fd, 0x1234, 0, 0, 0).await,
                Err(LxError::ENOTTY),
                "a command a pidfd does not know"
            );
            let mut buf = [0u8; 72];
            assert_eq!(
                sys.sys_ioctl(fd, PIDFD_GET_INFO_SHORT, buf.as_mut_ptr() as usize, 0, 0)
                    .await,
                Err(LxError::ENOTTY),
                "a struct smaller than the first version"
            );
            assert_eq!(buf, [0u8; 72], "and writes nothing");
        })
    });
}

/// `PIDFD_GET_INFO` is an EXTENSIBLE ioctl: Linux matches the direction,
/// type and number (`extensible_ioctl_valid(cmd, PIDFD_GET_INFO,
/// PIDFD_INFO_SIZE_VER0)`) and answers any size of at least 64 with
/// `copy_struct_to_user`, which writes what both sides know and zeroes the
/// rest of a larger struct. Only the 72-byte number used to be accepted, so a
/// caller built against the 6.13 headers (the 64-byte struct the ioctl
/// shipped with) got `ENOTTY` and fell back to parsing `/proc`.
#[test]
fn any_struct_size_from_the_first_version_up_is_answered() {
    let target = a_process(49_591);
    let tpid = target.id();
    let t = target.clone();
    on_a_thread(&a_process(49_592), move |sys| {
        Box::pin(async move {
            let fd = sys
                .linux_process()
                .add_file(PidFd::new(t, OpenFlags::empty()))
                .unwrap();
            // The 64-byte struct: filled, and nothing past it touched.
            let mut buf = [0xaau8; 80];
            assert_eq!(
                sys.sys_ioctl(fd, PIDFD_GET_INFO_VER0, buf.as_mut_ptr() as usize, 0, 0)
                    .await,
                Ok(0)
            );
            assert_eq!(u64_at(&buf, 0), MASK_PID_CREDS, "mask");
            assert_eq!(u32_at(&buf, 16) as u64, tpid, "pid");
            assert_eq!(i32_at(&buf, 60), 0, "exit_code");
            assert_eq!(buf[64..], [0xaau8; 16], "past the caller's struct");
            // An 80-byte struct: the 72 the kernel knows, then zeroes.
            let mut buf = [0xaau8; 88];
            assert_eq!(
                sys.sys_ioctl(fd, PIDFD_GET_INFO_LARGER, buf.as_mut_ptr() as usize, 0, 0)
                    .await,
                Ok(0)
            );
            assert_eq!(u32_at(&buf, 16) as u64, tpid, "pid");
            assert_eq!(buf[64..80], [0u8; 16], "the kernel's tail and the zeroes");
            assert_eq!(buf[80..], [0xaau8; 8], "past the caller's struct");
            // Number 11 of another type, or another direction, is not this
            // ioctl.
            assert_eq!(
                sys.sys_ioctl(fd, 0xc048_fe0b, buf.as_mut_ptr() as usize, 0, 0)
                    .await,
                Err(LxError::ENOTTY)
            );
            assert_eq!(
                sys.sys_ioctl(fd, 0x8048_ff0b, buf.as_mut_ptr() as usize, 0, 0)
                    .await,
                Err(LxError::ENOTTY)
            );
        })
    });
}

/// The command as a musl caller passes it (sign-extended to 64 bits) reaches
/// the handler just as the clean value does: the ioctl matches the low 32
/// bits, which is what Linux does and what lets a musl program use this at
/// all. Measured: on a musl userspace the full request arrives as
/// `0xffff_ffff_c048_ff0b`.
#[test]
fn a_sign_extended_command_still_fills_the_struct() {
    let target = a_process(49_581);
    let tpid = target.id();
    let t = target.clone();
    on_a_thread(&a_process(49_582), move |sys| {
        Box::pin(async move {
            let fd = sys
                .linux_process()
                .add_file(PidFd::new(t, OpenFlags::empty()))
                .unwrap();
            let mut buf = [0u8; 72];
            assert_eq!(
                sys.sys_ioctl(fd, PIDFD_GET_INFO_MUSL, buf.as_mut_ptr() as usize, 0, 0)
                    .await,
                Ok(0),
                "the sign-extended command is the same command"
            );
            assert_eq!(u64_at(&buf, 0), MASK_PID_CREDS, "mask");
            assert_eq!(u32_at(&buf, 16) as u64, tpid, "pid");
            assert_eq!(u32_at(&buf, 20) as u64, tpid, "tgid");
        })
    });
}

/// No struct at all is a bad argument, `EINVAL`, not a fault (#3518, from
/// what LTP's `ioctl_pidfd05` found): `pidfd_info` refuses a NULL `arg`
/// before it reads anything.
#[test]
fn a_null_struct_is_einval() {
    let target = a_process(63_720);
    let t = target.clone();
    on_a_thread(&a_process(63_721), move |sys| {
        Box::pin(async move {
            let fd = sys
                .linux_process()
                .add_file(PidFd::new(t, OpenFlags::empty()))
                .unwrap();
            assert_eq!(
                sys.sys_ioctl(fd, PIDFD_GET_INFO, 0, 0, 0).await,
                Err(LxError::EINVAL)
            );
        })
    });
}

/// A caller inside a PID namespace of its own (#3518, `ioctl_pidfd06`):
/// a process with no number there is `ESRCH`, and the numbers it is told
/// are the ones it sees (`task_pid_vnr`): it is pid 1, and its parent,
/// outside, is ppid 0.
#[test]
fn numbers_are_the_callers_pid_namespace() {
    let outside = Process::create_linux(&ROOT_JOB, RamFS::new(), 0, None, 63_722).unwrap();
    let container = linux_object::process::PidNamespace::new_child(
        &linux_object::process::PidNamespace::initial(),
        outside.linux().user_ns().clone(),
    )
    .unwrap();
    let inside = Process::fork_into(&outside, false, Some(container)).unwrap();
    assert!(!inside.linux().pid_ns().is_initial(), "the premise");
    let (o, me) = (outside.clone(), inside.clone());
    on_a_thread(&inside, move |sys| {
        Box::pin(async move {
            let lp = sys.linux_process();
            let out_fd = lp.add_file(PidFd::new(o, OpenFlags::empty())).unwrap();
            let mut buf = [0u8; 72];
            assert_eq!(
                sys.sys_ioctl(out_fd, PIDFD_GET_INFO, buf.as_mut_ptr() as usize, 0, 0)
                    .await,
                Err(LxError::ESRCH),
                "a process the caller has no number for"
            );
            assert_eq!(buf, [0u8; 72], "and nothing is written");

            let own_fd = lp.add_file(PidFd::new(me, OpenFlags::empty())).unwrap();
            assert_eq!(
                sys.sys_ioctl(own_fd, PIDFD_GET_INFO, buf.as_mut_ptr() as usize, 0, 0)
                    .await,
                Ok(0)
            );
            assert_eq!(u32_at(&buf, 16), 1, "pid: the caller is its namespace's 1");
            assert_eq!(u32_at(&buf, 20), 1, "tgid");
            assert_eq!(u32_at(&buf, 24), 0, "ppid: the parent is outside");
        })
    });
}
