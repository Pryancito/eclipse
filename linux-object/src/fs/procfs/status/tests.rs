//! `/proc/<pid>/status`: its lines, in Linux's order, with the process's own
//! numbers.
//!
//! Fixed pids live in 45_37x and 45_38x here; they are a global table, so every file
//! that pins one has its own range.

use super::*;
use crate::process::{Credentials, RLimit};
use crate::signal::{SignalAction, SignalActionFlags};
use rcore_fs_ramfs::RamFS;

fn creds() -> Credentials {
    Credentials {
        ruid: 1000,
        euid: 1001,
        suid: 1002,
        rgid: 2000,
        egid: 2001,
        sgid: 2002,
        fsuid: 1003,
        fsgid: 2003,
        groups: alloc::vec![1000, 4, 24].into(),
        umask: 0o022,
        caps: crate::process::Capabilities::for_uids(1000, 1001, 1002),
        user_ns: crate::process::UserNamespace::initial(),
    }
}

/// A process with one thread, in a job of its own under the root, so the
/// census that `SigQ:` takes can see it.
fn a_process(pid: u64) -> (Arc<Job>, Arc<Process>, Arc<Thread>) {
    let job = ROOT_JOB.create_child().unwrap();
    let proc =
        Process::create_with_fixed_id_ext(&job, pid, "status", LinuxProcess::new(RamFS::new(), 0))
            .unwrap();
    let thread = Thread::create_linux(&proc).unwrap();
    (job, proc, thread)
}

/// The value of line `key`, or `None` when the file has no such line.
fn line<'a>(status: &'a str, key: &str) -> Option<&'a str> {
    status
        .lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(":\t"))
}

fn handler(handler: usize) -> SignalAction {
    SignalAction {
        handler,
        flags: SignalActionFlags::empty(),
        restorer: 0,
        mask: Sigset::default(),
    }
}

/// `/proc/<pid>/status` said `Uid:\t0\t0\t0\t0` and `Gid:\t0\t0\t0\t0` for
/// every process on the machine, whoever it belonged to. That line is what
/// `polkit`, `pkexec`, `sudo` and `ps -u` read to learn who is asking, so
/// every unprivileged process looked like root to them.
#[test]
fn the_uid_and_gid_lines_are_the_process_s_own_ids_in_proc_5_order() {
    // Real, effective, saved, filesystem: the order proc(5) gives, and the
    // one `ps` and `polkit` parse by position. `FDSize:` goes between `Gid:`
    // and `Groups:`, as `task_state()` writes it.
    let mut lines = String::new();
    id_lines(&mut lines, &creds(), 256);
    assert_eq!(
        lines,
        "Uid:\t1000\t1001\t1002\t1003\nGid:\t2000\t2001\t2002\t2003\nFDSize:\t256\nGroups:\t1000 4 24 \n"
    );
    // With no groups the space is still there: `task_state()` writes it
    // after the list whatever the list holds.
    let mut lines = String::new();
    let no_groups = Credentials {
        groups: alloc::vec![].into(),
        ..creds()
    };
    id_lines(&mut lines, &no_groups, 64);
    assert!(lines.ends_with("FDSize:\t64\nGroups:\t \n"), "{:?}", lines);
}

#[test]
fn a_process_that_dropped_to_a_user_reports_that_user() {
    // The whole file, on a real process: root that became uid 1000 via
    // setresuid, the way `login` and `su` end up.
    let proc = Process::create_with_fixed_id_ext(
        &Job::root(),
        4242,
        "root",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    let lp = proc.linux();
    lp.set_resgid(100, 100, 100).unwrap();
    lp.set_groups(alloc::vec![100, 27]);
    lp.set_resuid(1000, 1000, 1000).unwrap();
    let status = proc_pid_status(&proc);
    assert!(
        status.contains("PPid:\t0\nTracerPid:\t0\nUid:\t1000\t1000\t1000\t1000\nGid:\t100\t100\t100\t100\nFDSize:\t64\nGroups:\t100 27 \nNStgid:"),
        "{:?}",
        status
    );
}

/// The `State:` line carries the letter and the word, and different readers
/// take different halves: `procps` matches the word, `htop` the letter. The
/// four rows as a table, because reaching `T` through a process needs a
/// leader thread with a context, which no test can give it.
#[test]
fn the_state_line_of_status_carries_the_letter_and_the_word() {
    assert_eq!(status_state_text('R'), "R (running)");
    assert_eq!(status_state_text('T'), "T (stopped)");
    assert_eq!(status_state_text('Z'), "Z (zombie)");
    assert_eq!(status_state_text('S'), "S (sleeping)");
}

/// The file stopped at eleven lines. These are the keys `proc_pid_status()`
/// writes, in its order, but for the memory lines this kernel does not keep
/// numbers for yet.
#[test]
fn the_file_has_linux_s_lines_in_linux_s_order() {
    let (_job, proc, _thread) = a_process(45_371);
    let status = proc_pid_status(&proc);
    let keys: Vec<&str> = status
        .lines()
        .filter_map(|l| l.split(":\t").next())
        .collect();
    assert_eq!(
        keys,
        [
            "Name",
            "Umask",
            "State",
            "Tgid",
            "Ngid",
            "Pid",
            "PPid",
            "TracerPid",
            "Uid",
            "Gid",
            "FDSize",
            "Groups",
            "NStgid",
            "NSpid",
            "NSpgid",
            "NSsid",
            "Kthread",
            "VmPeak",
            "VmSize",
            "VmLck",
            "VmPin",
            "VmHWM",
            "VmRSS",
            "VmData",
            "VmStk",
            "VmExe",
            "VmLib",
            "VmPTE",
            "VmSwap",
            "Threads",
            "SigQ",
            "SigPnd",
            "ShdPnd",
            "SigBlk",
            "SigIgn",
            "SigCgt",
            "CapInh",
            "CapPrm",
            "CapEff",
            "CapBnd",
            "CapAmb",
            "NoNewPrivs",
            "Seccomp",
            "Seccomp_filters",
            "Speculation_Store_Bypass",
            "SpeculationIndirectBranch",
            "Cpus_allowed",
            "Cpus_allowed_list",
            "Mems_allowed",
            "Mems_allowed_list",
            "voluntary_ctxt_switches",
            "nonvoluntary_ctxt_switches",
        ],
        "{:?}",
        status
    );
    assert!(status.ends_with('\n'), "{:?}", status);
}

/// `Umask:` is the process's, written as `%#04o`; `NoNewPrivs:` follows
/// `prctl(PR_SET_NO_NEW_PRIVS)`; the namespace lines are the ids `getpid`,
/// `getpgid` and `getsid` answer.
#[test]
fn the_process_s_own_umask_flag_and_ids() {
    let (_job, proc, _thread) = a_process(45_372);
    let lp = proc.linux();
    lp.set_umask(0o027);
    lp.become_session_leader(45_389);
    lp.set_pgid_raw(45_379);
    let status = proc_pid_status(&proc);
    assert_eq!(line(&status, "Umask"), Some("0027"), "{:?}", status);
    assert_eq!(line(&status, "NoNewPrivs"), Some("0"));
    assert_eq!(line(&status, "NStgid"), Some("45372"));
    assert_eq!(line(&status, "NSpid"), Some("45372"));
    assert_eq!(line(&status, "NSpgid"), Some("45379"));
    assert_eq!(line(&status, "NSsid"), Some("45389"));
    lp.set_umask(0);
    lp.set_no_new_privs();
    let status = proc_pid_status(&proc);
    assert_eq!(line(&status, "Umask"), Some("0000"));
    assert_eq!(line(&status, "NoNewPrivs"), Some("1"));
}

/// A zombie has given up its `fs_struct`, its descriptors and its memory:
/// Linux writes no `Umask:`, an `FDSize:` of 0 and no `Vm` lines.
#[test]
fn a_zombie_has_no_umask_no_descriptor_table_and_no_memory() {
    let (_job, proc, _thread) = a_process(45_373);
    proc.exit(0);
    let status = proc_pid_status(&proc);
    assert_eq!(line(&status, "Umask"), None, "{:?}", status);
    assert_eq!(line(&status, "FDSize"), Some("0"), "{:?}", status);
    assert_eq!(line(&status, "VmSize"), None, "{:?}", status);
    assert_eq!(line(&status, "VmRSS"), None, "{:?}", status);
    assert_eq!(line(&status, "VmData"), None, "{:?}", status);
    assert_eq!(line(&status, "VmSwap"), None, "{:?}", status);
    assert_eq!(line(&status, "Threads"), Some("1"), "{:?}", status);
}

/// `alloc_fdtable()`: 64 slots to start, then a power of two of 128 that
/// holds the descriptor. A shell keeps its terminal on 255 and reads 256.
#[test]
fn the_descriptor_table_grows_as_linux_s_does() {
    let size = |fd: Option<i32>| fd_table_size(fd.map(FileDesc::from));
    assert_eq!(size(None), 64);
    assert_eq!(size(Some(0)), 64);
    assert_eq!(size(Some(63)), 64);
    assert_eq!(size(Some(64)), 128);
    assert_eq!(size(Some(127)), 128);
    assert_eq!(size(Some(128)), 256);
    assert_eq!(size(Some(255)), 256);
    assert_eq!(size(Some(256)), 512);
    assert_eq!(size(Some(1023)), 1024);
}

/// `FDSize:` is measured on the highest descriptor open, not the lowest.
#[test]
fn the_highest_descriptor_sizes_the_table() {
    use crate::fs::OpenFlags;
    use crate::process::dup_fd_tests::{an_open_log, Log};
    let (_job, proc, _thread) = a_process(45_381);
    let lp = proc.linux();
    let log = || an_open_log(Log::new(), OpenFlags::WRONLY);
    lp.add_file_at(FileDesc::from(0), log()).unwrap();
    assert_eq!(line(&proc_pid_status(&proc), "FDSize"), Some("64"));
    lp.add_file_at(FileDesc::from(255), log()).unwrap();
    let status = proc_pid_status(&proc);
    assert_eq!(line(&status, "FDSize"), Some("256"), "{:?}", status);
}

/// `SigIgn:` and `SigCgt:` are the dispositions; `SigBlk:` and `SigPnd:` the
/// task's own mask and signals, `ShdPnd:` the process's. `ps s` and anyone
/// asking why a signal does nothing read these, bit `n - 1` for signal `n`.
#[test]
fn the_signal_masks_are_the_process_s_and_the_task_s() {
    let (_job, proc, thread) = a_process(45_374);
    let lp = proc.linux();
    lp.set_signal_action(Signal::SIGINT, handler(SIG_IGN));
    lp.set_signal_action(Signal::SIGTERM, handler(0x1234));
    lp.queue_shared_signal(Signal::SIGUSR2, None).unwrap();
    {
        let mut lt = thread.lock_linux();
        let mut mask = Sigset::default();
        mask.insert(Signal::SIGUSR1);
        lt.set_signal_mask(mask);
        lt.signals.insert(Signal::SIGUSR1);
    }
    let status = proc_pid_status(&proc);
    assert_eq!(
        line(&status, "SigPnd"),
        Some("0000000000000200"),
        "{:?}",
        status
    );
    assert_eq!(line(&status, "ShdPnd"), Some("0000000000000800"));
    assert_eq!(line(&status, "SigBlk"), Some("0000000000000200"));
    assert_eq!(line(&status, "SigIgn"), Some("0000000000000002"));
    assert_eq!(line(&status, "SigCgt"), Some("0000000000004000"));
}

/// `SigQ:` counts the entries queued for every task of the real user, as
/// Linux counts them while it queues: a standard signal sent twice is one, a
/// real-time one sent twice is two. The limit is the process's
/// `RLIMIT_SIGPENDING`, which starts at half of `max_threads`.
#[test]
fn the_signal_queue_is_the_user_s_entries() {
    let uid = 45_375;
    let (job, proc, thread) = a_process(45_375);
    let (_other_job, other, _) = a_process(45_376);
    for p in [&proc, &other] {
        p.linux().set_resuid(uid, uid, uid).unwrap();
    }
    // Somebody else's, in the same job: not this user's queue.
    let stranger =
        Process::create_with_fixed_id_ext(&job, 45_380, "x", LinuxProcess::new(RamFS::new(), 0))
            .unwrap();
    stranger
        .linux()
        .set_resuid(uid + 1, uid + 1, uid + 1)
        .unwrap();
    stranger
        .linux()
        .queue_shared_signal(Signal::SIGUSR1, None)
        .unwrap();
    let to = proc.linux().signal_receiver();
    {
        let mut lt = thread.lock_linux();
        for signal in [
            Signal::SIGUSR1,
            Signal::SIGUSR1,
            Signal::SIGRT40,
            Signal::SIGRT40,
        ] {
            lt.send_signal(signal, None, Some(to)).unwrap();
        }
    }
    other
        .linux()
        .queue_shared_signal(Signal::SIGUSR2, None)
        .unwrap();
    let limit = crate::process::default_sigpending_limit(kernel_hal::mem::memory_usage().1);
    let status = proc_pid_status(&proc);
    assert_eq!(
        line(&status, "SigQ"),
        Some(alloc::format!("4/{}", limit).as_str()),
        "{:?}",
        status
    );
    let limit = RLimit { cur: 100, max: 200 };
    proc.linux()
        .rlimit(crate::process::RLIMIT_SIGPENDING, Some(limit), false)
        .unwrap();
    let status = proc_pid_status(&proc);
    assert_eq!(line(&status, "SigQ"), Some("4/100"), "{:?}", status);
    // Taken, and given back.
    thread.lock_linux().take_siginfo(Signal::SIGRT40);
    let status = proc_pid_status(&proc);
    assert_eq!(line(&status, "SigQ"), Some("3/100"), "{:?}", status);
}

/// The capability sets are what `capget` publishes and the bounding set
/// is every capability there is.
#[test]
fn the_capability_sets_are_the_ones_capget_publishes() {
    let (_job, proc, _thread) = a_process(45_377);
    let status = proc_pid_status(&proc);
    assert_eq!(line(&status, "CapInh"), Some("0000000000000000"));
    assert_eq!(line(&status, "CapPrm"), Some("000001ffffffffff"), "root");
    assert_eq!(line(&status, "CapEff"), Some("000001ffffffffff"), "root");
    assert_eq!(line(&status, "CapBnd"), Some("000001ffffffffff"));
    assert_eq!(line(&status, "CapAmb"), Some("0000000000000000"));
    proc.linux().set_resuid(1000, 1000, 1000).unwrap();
    let status = proc_pid_status(&proc);
    assert_eq!(line(&status, "CapPrm"), Some("0000000000000000"));
    assert_eq!(line(&status, "CapEff"), Some("0000000000000000"));
    assert_eq!(line(&status, "CapBnd"), Some("000001ffffffffff"));
}

/// `%*pb` and `%*pbl`, over as many bits as there are CPUs.
#[test]
fn a_cpu_mask_is_written_as_linux_writes_a_bitmap() {
    assert_eq!(bitmap_hex(0b11, 2), "3");
    assert_eq!(bitmap_list(0b11, 2), "0-1");
    assert_eq!(bitmap_hex(0xff, 8), "ff");
    assert_eq!(bitmap_hex(0x0f, 8), "0f");
    assert_eq!(bitmap_list(0b1011_0001, 8), "0,4-5,7");
    assert_eq!(bitmap_hex(0xff_ffff_ffff, 40), "ff,ffffffff");
    assert_eq!(bitmap_list(0xff_ffff_ffff, 40), "0-39");
    assert_eq!(bitmap_hex(0x1_0000_0001, 33), "1,00000001");
    assert_eq!(bitmap_list(0x1_0000_0001, 33), "0,32");
    assert_eq!(bitmap_hex(u64::MAX, 64), "ffffffff,ffffffff");
    assert_eq!(bitmap_list(u64::MAX, 64), "0-63");
    assert_eq!(bitmap_list(0, 4), "");
    // Bits past the last CPU are not written.
    assert_eq!(bitmap_hex(0xff, 2), "3");
}

/// `Cpus_allowed:` is the task's affinity, as `sched_getaffinity` answers it:
/// only the CPUs there are.
#[test]
fn the_allowed_cpus_are_the_task_s_affinity() {
    let mut out = String::new();
    cpu_lines(&mut out, u64::MAX, 0b1111);
    assert_eq!(
        out,
        "Cpus_allowed:\tf\nCpus_allowed_list:\t0-3\nMems_allowed:\t1\nMems_allowed_list:\t0\n"
    );
    let mut out = String::new();
    cpu_lines(&mut out, 0b0110, 0b1111);
    assert!(
        out.starts_with("Cpus_allowed:\t6\nCpus_allowed_list:\t1-2\n"),
        "{:?}",
        out
    );
    // A CPU that never came up is not one a task may run on, and the mask
    // is still as wide as the highest one that did.
    let mut out = String::new();
    cpu_lines(&mut out, u64::MAX, 0b1011);
    assert!(
        out.starts_with("Cpus_allowed:\tb\nCpus_allowed_list:\t0-1,3\n"),
        "{:?}",
        out
    );
}

/// `/proc/<pid>/task/<tid>/status` is that thread's: its own id in `Pid:` and
/// `NSpid:`, its own mask, its own CPUs. The process's file is the leader's.
#[test]
fn a_thread_s_file_has_the_thread_s_mask_and_cpus() {
    let (_job, proc, leader) = a_process(45_378);
    let worker = Thread::create_linux(&proc).unwrap();
    let mut mask = Sigset::default();
    mask.insert(Signal::SIGHUP);
    worker.lock_linux().set_signal_mask(mask);
    let online = kernel_hal::cpu_online_mask();
    let first = 1u64 << online.trailing_zeros();
    worker.set_affinity(first).unwrap();

    let status = proc_task_status(&proc, Some(&worker));
    assert_eq!(line(&status, "Threads"), Some("2"), "{:?}", status);
    let tid = alloc::format!("{}", worker.id());
    assert_eq!(line(&status, "Pid"), Some(tid.as_str()), "{:?}", status);
    assert_eq!(line(&status, "NSpid"), Some(tid.as_str()));
    assert_eq!(line(&status, "NStgid"), Some("45378"));
    assert_eq!(line(&status, "SigBlk"), Some("0000000000000001"));
    let cpus = (u64::BITS - online.leading_zeros()).max(1);
    assert_eq!(
        line(&status, "Cpus_allowed_list"),
        Some(bitmap_list(first, cpus).as_str())
    );

    let status = proc_pid_status(&proc);
    assert_eq!(
        line(&status, "SigBlk"),
        Some("0000000000000000"),
        "the leader's"
    );
    assert_eq!(
        line(&status, "Cpus_allowed_list"),
        Some(bitmap_list(leader.affinity() & online, cpus).as_str())
    );
}

/// The context switch counts are the task's own, as Linux keeps them per
/// task: the thread's in its file, the leader's in the process's.
#[test]
fn the_context_switches_are_the_task_s_own() {
    let (_job, proc, leader) = a_process(45_382);
    let worker = Thread::create_linux(&proc).unwrap();
    for _ in 0..3 {
        leader.note_context_switch(false);
    }
    leader.note_context_switch(true);
    worker.note_context_switch(false);
    for _ in 0..5 {
        worker.note_context_switch(true);
    }

    let status = proc_pid_status(&proc);
    assert_eq!(
        line(&status, "voluntary_ctxt_switches"),
        Some("3"),
        "{:?}",
        status
    );
    assert_eq!(line(&status, "nonvoluntary_ctxt_switches"), Some("1"));
    let status = proc_task_status(&proc, Some(&worker));
    assert_eq!(
        line(&status, "voluntary_ctxt_switches"),
        Some("1"),
        "{:?}",
        status
    );
    assert_eq!(line(&status, "nonvoluntary_ctxt_switches"), Some("5"));
}
/// A process with no task to ask about -- between a `fork` and its first
/// thread, or a zombie whose last thread has already gone -- still has a
/// file. `Threads:` is never 0, as Linux's never is, and `Cpus_allowed:`
/// falls back to every online CPU, which is what a task allowed to run
/// anywhere reads anyway.
#[test]
fn a_process_with_no_task_has_one_thread_and_every_online_cpu() {
    let online = kernel_hal::cpu_online_mask();
    let job = ROOT_JOB.create_child().unwrap();
    let bare = Process::create_with_fixed_id_ext(
        &job,
        45_383,
        "status",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    assert!(bare.thread_ids().is_empty(), "the case this test is about");

    let (_job, proc, thread) = a_process(45_384);
    thread.set_affinity(online).unwrap();

    let bare_status = proc_pid_status(&bare);
    let threaded = proc_pid_status(&proc);
    assert_eq!(
        line(&bare_status, "Threads"),
        Some("1"),
        "{:?}",
        bare_status
    );
    assert_eq!(
        line(&bare_status, "Cpus_allowed"),
        line(&threaded, "Cpus_allowed"),
        "a process with no task was told it may run on no CPU at all: {:?}",
        bare_status
    );
    assert_eq!(
        line(&bare_status, "Cpus_allowed_list"),
        line(&threaded, "Cpus_allowed_list")
    );
}

/// `SigIgn:` and `SigCgt:` carry a bit for every signal there is, the last
/// real-time one included: `task_sig()` walks `1..=_NSIG`, and a walk that
/// stops one short hides the disposition of the highest RT signal from
/// `ps s` and from anyone asking why their handler does nothing.
#[test]
fn the_highest_realtime_signal_s_disposition_is_published() {
    let (_job, proc, _thread) = a_process(45_385);
    let top = Signal::try_from(Signal::RTMAX as u8).unwrap();
    proc.linux().set_signal_action(top, handler(0x7f00_1234));

    let status = proc_pid_status(&proc);
    let caught = u64::from_str_radix(line(&status, "SigCgt").unwrap(), 16).unwrap();
    assert_eq!(
        caught,
        1u64 << (Signal::RTMAX as u8 - 1),
        "bit {} is signal {}: {:?}",
        Signal::RTMAX - 1,
        Signal::RTMAX,
        status
    );
}

/// `%*pb` writes the top group as many hex DIGITS wide as the bits it holds,
/// rounded UP: five bits are two digits, so a machine with 37 CPUs reads
/// `01,00000000` and not `1,00000000`. And `cpu_lines` never asks for a
/// zero-bit bitmap, which would leave `Cpus_allowed:` with no digits at all
/// for a reader to parse.
#[test]
fn the_top_group_of_a_bitmap_is_padded_to_whole_hex_digits() {
    assert_eq!(bitmap_hex(1u64 << 32, 37), "01,00000000");
    assert_eq!(bitmap_list(1u64 << 32, 37), "32");

    let mut out = String::new();
    cpu_lines(&mut out, u64::MAX, 0);
    assert!(
        out.starts_with("Cpus_allowed:\t0\n"),
        "no online CPU at all left the mask with no digits: {:?}",
        out
    );
}

/// `VmSize:` is in kB of 1024, as proc(5) says and as every reader divides
/// back (`ps`, `top`, an OOM watcher): one MiB of mapping has to read 1024,
/// not 1048. Asserted as the DELTA, so it pins the divisor and not whatever
/// a fresh address space happens to start with.
#[test]
fn vmsize_is_in_kilobytes_of_1024() {
    use zircon_object::vm::{MMUFlags, VmObject};
    const MIB: usize = 1 << 20;
    let (_job, proc, _thread) = a_process(45_386);
    let kb = |status: &str| -> u64 {
        line(status, "VmSize")
            .and_then(|v| v.trim().strip_suffix("kB"))
            .and_then(|v| v.trim().parse().ok())
            .unwrap()
    };
    let before = kb(&proc_pid_status(&proc));

    // A real `mmap` happens under libos, so the address matters: `None` puts
    // this mapping at guest address zero, which the host refuses with `EPERM`
    // below `vm.mmap_min_addr` unless the caller holds `CAP_SYS_RAWIO`. This
    // container runs as root and does, so it passed here and broke `Unit
    // Test` on the runner. `0x40_0000` is where a non-PIE image loads and
    // what every other mapping test in the tree asks for.
    proc.vmar()
        .map(
            Some(0x40_0000),
            VmObject::new_paged(MIB / 4096),
            0,
            MIB,
            MMUFlags::READ,
        )
        .unwrap();

    assert_eq!(kb(&proc_pid_status(&proc)) - before, 1024);
}

/// `VmHWM:` is the most that has been resident, Linux's `hiwater_rss`: it
/// climbs with every page the process touches and is still there after the
/// memory is given back, where `VmRSS:` falls. It was not written at all, so
/// `grep VmHWM` -- how a test harness or a build tool reads a process's peak
/// memory -- found nothing.
#[test]
fn vmhwm_holds_the_resident_peak_after_the_memory_is_gone() {
    use zircon_object::vm::{MMUFlags, VmObject};
    const PAGES: usize = 64;
    let (_job, proc, _thread) = a_process(45_387);
    let kb = |status: &str, key: &str| -> u64 {
        line(status, key)
            .and_then(|v| v.trim().strip_suffix("kB"))
            .and_then(|v| v.trim().parse().ok())
            .unwrap()
    };
    let vmar = proc.vmar();
    // Touched by hand, so the pages are resident whether or not the build
    // maps eagerly; at an address no other test in the binary uses, because
    // libos keeps every test's pages in the one host address space.
    let rw = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER;
    let addr = vmar
        .map(
            Some(0x3_7000_0000),
            VmObject::new_paged(PAGES),
            0,
            PAGES * 4096,
            rw,
        )
        .unwrap();
    for i in 0..PAGES {
        vmar.handle_page_fault(addr + i * 4096, MMUFlags::WRITE | MMUFlags::USER)
            .unwrap();
    }
    let touched = proc_pid_status(&proc);
    assert_eq!(kb(&touched, "VmRSS"), 256, "{:?}", touched);
    assert_eq!(kb(&touched, "VmHWM"), 256, "{:?}", touched);

    vmar.unmap(addr, PAGES * 4096).unwrap();
    let after = proc_pid_status(&proc);
    assert_eq!(kb(&after, "VmRSS"), 0, "{:?}", after);
    assert_eq!(kb(&after, "VmHWM"), 256, "the peak stays: {:?}", after);
}

/// `VmRSS:` is what this process has MAPPED, not what the objects behind
/// its mappings hold. Linux's is `get_mm_rss(mm)`, the sum of the
/// `MM_FILEPAGES`, `MM_ANONPAGES` and `MM_SHMEMPAGES` counters, and those move
/// only as page-table entries are installed and torn down (`inc_mm_counter`
/// in `set_pte_range` / `do_anonymous_page`): a page in the cache that this
/// process never touched is in nobody's RSS. This test used to map a written
/// VMO without faulting it in and pin `VmRSS:` at the whole 64 kB, the walk
/// of the object's committed pages, so every process mapping a cached file
/// -- a shared library, a font, a memfd another process filled -- read as
/// fully resident. And `VmHWM:` is `max(hiwater_rss, rss)`, so never below.
#[test]
fn vmrss_counts_only_the_pages_this_process_has_mapped() {
    use zircon_object::vm::{MMUFlags, VmObject};
    const PAGES: usize = 16;
    let (_job, proc, _thread) = a_process(45_388);
    let kb = |status: &str, key: &str| -> u64 {
        line(status, key)
            .and_then(|v| v.trim().strip_suffix("kB"))
            .and_then(|v| v.trim().parse().ok())
            .unwrap()
    };
    let vmo = VmObject::new_paged(PAGES);
    vmo.write(0, &alloc::vec![7u8; PAGES * 4096]).unwrap();
    // Mapped the way `mmap` maps (`map_range` false): nothing is faulted in,
    // so the page table holds none of the pages the object has.
    let vmar = proc.vmar();
    let addr = vmar
        .map_ext(
            Some(0x3_7800_0000),
            vmo,
            0,
            PAGES * 4096,
            MMUFlags::RXW | MMUFlags::USER,
            MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER,
            false,
            false,
            false,
        )
        .unwrap();
    // `statm` field 2 and `stat` field 24 are the same `get_mm_rss`, in pages.
    let rss_pages = |proc: &Process| -> (u64, u64) {
        let statm = proc_pid_statm(proc);
        let stat = proc_pid_stat(proc);
        let tail = &stat[stat.rfind(')').unwrap() + 2..];
        (
            statm.split(' ').nth(1).unwrap().parse().unwrap(),
            tail.split(' ').nth(24 - 3).unwrap().parse().unwrap(),
        )
    };
    let status = proc_pid_status(&proc);
    assert_eq!(kb(&status, "VmRSS"), 0, "{:?}", status);
    assert_eq!(kb(&status, "VmHWM"), 0, "{:?}", status);
    assert_eq!(rss_pages(&proc), (0, 0));

    // Write faults, which map the one page each: a read fault would also map
    // the fault-around window (sixteen pages, Linux's `fault_around_bytes`).
    for i in 0..4 {
        vmar.handle_page_fault(addr + i * 4096, MMUFlags::WRITE | MMUFlags::USER)
            .unwrap();
    }
    let status = proc_pid_status(&proc);
    assert_eq!(kb(&status, "VmRSS"), 16, "{:?}", status);
    assert_eq!(rss_pages(&proc), (4, 4));
    assert!(
        kb(&status, "VmHWM") >= kb(&status, "VmRSS"),
        "VmHWM below VmRSS: {:?}",
        status
    );
}

/// Each `Cap*:` line is its own set: capset, a bounding-set drop and an
/// inheritable bit, all different, each read back on its line.
#[test]
fn each_capability_line_is_its_own_set() {
    let (_job, proc, _thread) = a_process(45_378);
    proc.linux()
        .change_capabilities(|caps| {
            caps.effective = 0x1ff_ffff_fffe;
            caps.inheritable = 0x20;
            caps.bounding = 0x1ff_ffbf_ffff;
            Ok(())
        })
        .unwrap();
    let status = proc_pid_status(&proc);
    assert_eq!(line(&status, "CapInh"), Some("0000000000000020"));
    assert_eq!(line(&status, "CapPrm"), Some("000001ffffffffff"));
    assert_eq!(line(&status, "CapEff"), Some("000001fffffffffe"));
    assert_eq!(line(&status, "CapBnd"), Some("000001ffffbfffff"));
    assert_eq!(line(&status, "CapAmb"), Some("0000000000000000"));
}
