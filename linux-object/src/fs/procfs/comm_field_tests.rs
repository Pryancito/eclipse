//! `prctl(PR_SET_NAME, "mal\nnombre")` is one call from any program, and
//! it split `/proc/<pid>/stat` into two lines and stopped `Name:` in
//! `/proc/<pid>/status` halfway through the name. `ps`, `top` and `htop`
//! read those files whole and split the stat line after the last `)`, so
//! the tail of that name became another process's fields -- and `ps` walks
//! every pid, so ONE process named that way spoiled the listing of all the
//! others.
//!
//! `/proc/<pid>/threads`, whose whole job is to say which syscall a thread
//! is stuck in, had the name unquoted in the middle of a positional line:
//! every space in it shifted the syscall one column, and Firefox names its
//! threads "Web Content" and "IPC I/O Child".

use super::*;
use crate::process::LinuxProcess;
use crate::thread::{ThreadExt, TASK_COMM_LEN};
use rcore_fs_ramfs::RamFS;

fn a_process(pid: u64, name: &str) -> Arc<Process> {
    Process::create_with_fixed_id_ext(&Job::root(), pid, name, LinuxProcess::new(RamFS::new(), 0))
        .unwrap()
}

/// What `ps` reads as the comm of a stat line: what sits between the first
/// `(` and the LAST `)`. The name may hold spaces, so the tail is found
/// from the right.
fn comm_of(line: &str) -> &str {
    let open = line.find('(').expect("la linea no tiene parentesis");
    let close = line.rfind(')').expect("la linea no cierra el parentesis");
    &line[open + 1..close]
}

/// Everything after the comm, which is where every numbered field from 3
/// on lives.
fn tail_of(line: &str) -> &str {
    &line[line.rfind(')').unwrap() + 2..]
}

#[test]
fn field_two_of_stat_is_the_name_as_it_is() {
    // `do_task_stat` writes the name with `proc_task_name(.., false)`:
    // unescaped, newline and all; only `status` escapes it.
    let proc = a_process(9201, "mal\nnombre");
    let line = proc_pid_stat(&proc);
    assert_eq!(comm_of(&line), "mal\nnombre", "{:?}", line);
    // And the fields after it still parse: field 3 is the state letter and
    // field 4 the ppid.
    let mut tail = tail_of(&line).split(' ');
    assert_eq!(tail.next(), Some("S"), "{:?}", line);
    assert_eq!(tail.next(), Some("0"), "{:?}", line);
}

#[test]
fn a_newline_in_a_name_cannot_split_the_status_file_either() {
    let proc = a_process(9202, "mal\nnombre");
    let status = proc_pid_status(&proc);
    for l in status.lines() {
        assert!(
            l.contains(':'),
            "cada linea de status es «Clave:\tvalor», y esta no: {:?} de {:?}",
            l,
            status
        );
    }
    assert!(
        status.starts_with("Name:\tmal\\nnombre\n"),
        "el nombre entero va en la linea Name: {:?}",
        status
    );
}

#[test]
fn a_backslash_is_doubled_so_the_escape_can_be_undone() {
    // Two different names must not come out as the same text: without the
    // backslash escaped, a process literally called `mal\nnombre` and one
    // called "mal<newline>nombre" read identically.
    assert_eq!(escaped_comm("mal\\nnombre"), "mal\\\\nnombre");
    assert_eq!(escaped_comm("mal\nnombre"), "mal\\nnombre");
    assert_ne!(escaped_comm("mal\\nnombre"), escaped_comm("mal\nnombre"));
}

#[test]
fn the_name_of_proc_pid_comm_is_not_escaped() {
    // `/proc/<pid>/comm` is a whole file for one name: it has no line to
    // break, so Linux escapes nothing in it and neither does this. Read
    // through the inode, which is the path userspace takes.
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        9203,
        "mal\nnombre",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    assert_eq!(proc_comm(&proc), "mal\nnombre");
    let inode = ProcPidFileINode {
        pid: proc.id(),
        kind: ProcPidFileKind::Comm,
    };
    let mut buf = [0u8; 64];
    let read = inode.read_at(0, &mut buf).unwrap();
    assert_eq!(&buf[..read], b"mal\nnombre\n");
}

#[test]
fn the_stat_line_has_the_fifty_two_fields_proc_5_numbers() {
    // `ps` reads fields by position all the way out to 52, so an added or
    // dropped one moves every field after it.
    let proc = a_process(9204, "normal");
    let line = proc_pid_stat(&proc);
    let fields = 2 + tail_of(&line).trim_end().split(' ').count();
    assert_eq!(fields, 52, "{:?}", line);
}

#[test]
fn a_name_is_never_wider_than_the_fifteen_bytes_linux_stores() {
    // `TASK_COMM_LEN - 1` BYTES, which is what `set_task_comm` copies and
    // what every reader's column is sized for.
    let ñ = set_comm(&"ñ".repeat(20));
    assert!(ñ.len() <= TASK_COMM_LEN - 1, "{} bytes en {:?}", ñ.len(), ñ);
    // Cut on a character boundary, so what is left is still the name.
    assert_eq!(ñ, "ñññññññ");
    // ASCII still gets its fifteen.
    assert_eq!(set_comm(&"a".repeat(20)), "a".repeat(15));
    // At exec the cut counts the basename, not the path that led to it.
    assert_eq!(exec_comm("/usr/local/bin/servidor"), "servidor");
    // A name that is set is not a path, and keeps its slashes.
    assert_eq!(set_comm("IPC I/O Child"), "IPC I/O Child");
}

/// A name a thread gives itself is a name, not a path: Linux's
/// `__set_task_comm` stores the bytes as given (`strscpy_pad`, fifteen
/// of them) and takes `kbasename()` only of `bprm->filename`, in
/// `begin_new_exec`. Firefox calls a thread "IPC I/O Child", and the
/// basename cut that belongs to exec made every `/proc` file say "O
/// Child" while `PR_GET_NAME` said the whole name.
#[test]
fn a_name_set_by_the_thread_reads_back_as_given_slash_and_all() {
    let proc = a_process(9241, "firefox");
    let thread = Thread::create_linux(&proc).unwrap();
    thread.lock_linux().comm = String::from("IPC I/O Child");
    assert_eq!(thread_comm(&proc, &thread), "IPC I/O Child");
    assert_eq!(proc_comm(&proc), "IPC I/O Child");
    assert_eq!(comm_of(&proc_pid_stat(&proc)), "IPC I/O Child");
    let threads = proc_pid_threads(&proc);
    assert_eq!(comm_of(threads.lines().nth(1).unwrap()), "IPC I/O Child");
    // A name that is only a slash is still that name, not "process".
    thread.lock_linux().comm = String::from("/");
    assert_eq!(thread_comm(&proc, &thread), "/");
}

#[test]
fn a_path_with_no_basename_still_answers_with_a_name() {
    assert_eq!(exec_comm(""), "process");
    assert_eq!(exec_comm("/usr/bin/"), "process");
    // The parentheses that frame field 2 never appear inside it (this
    // kernel's own rule, see `set_comm`).
    assert_eq!(exec_comm("ba(sh)"), "ba_sh_");
    assert_eq!(set_comm("ba(sh)"), "ba_sh_");
}

#[test]
fn the_threads_file_puts_the_name_in_parentheses_so_a_space_cannot_move_the_syscall() {
    let proc = a_process(9205, "firefox");
    let thread = Thread::create_linux(&proc).unwrap();
    thread.lock_linux().comm = String::from("Web Content");
    // 202 is `futex` on x86_64, which is where a hung thread usually is.
    thread.set_current_syscall(Some(202));
    let out = proc_pid_threads(&proc);
    let line = out.lines().nth(1).expect("ninguna linea de hilo");
    assert_eq!(comm_of(line), "Web Content", "{:?}", out);
    assert_eq!(
        line[line.rfind(')').unwrap() + 1..].trim(),
        "202",
        "el syscall es la ultima columna, la lleve espacios el nombre o no: {:?}",
        out
    );
}

#[test]
fn a_newline_in_a_thread_name_does_not_add_a_line_to_the_threads_file() {
    let proc = a_process(9206, "firefox");
    let thread = Thread::create_linux(&proc).unwrap();
    thread.lock_linux().comm = String::from("mal\nnombre");
    let out = proc_pid_threads(&proc);
    assert_eq!(
        out.lines().count(),
        2,
        "la cabecera y un hilo, nada mas: {:?}",
        out
    );
    let line = out.lines().nth(1).unwrap();
    assert_eq!(comm_of(line), "mal\\nnombre", "{:?}", out);
    // In user code, not in a syscall.
    assert_eq!(
        line[line.rfind(')').unwrap() + 1..].trim(),
        "-",
        "{:?}",
        out
    );
    assert!(out.starts_with("# tid state (name) syscall\n"), "{:?}", out);
}

#[test]
fn every_thread_state_gets_the_letter_ps_expects() {
    // The mapping `/proc/<pid>/stat` and `/proc/<pid>/threads` both use:
    // two files about the same threads that must not disagree.
    for (state, letter) in [
        (ThreadState::New, 'R'),
        (ThreadState::Running, 'R'),
        (ThreadState::Suspended, 'T'),
        (ThreadState::Dying, 'Z'),
        (ThreadState::Dead, 'Z'),
        (ThreadState::Blocked, 'S'),
        (ThreadState::BlockedException, 'S'),
        (ThreadState::BlockedSleeping, 'S'),
        (ThreadState::BlockedFutex, 'S'),
        (ThreadState::BlockedPort, 'S'),
        (ThreadState::BlockedChannel, 'S'),
        (ThreadState::BlockedWaitOne, 'S'),
        (ThreadState::BlockedWaitMany, 'S'),
        (ThreadState::BlockedInterrupt, 'S'),
        (ThreadState::BlockedPager, 'S'),
    ] {
        assert_eq!(
            thread_state_char(state),
            letter,
            "el estado {:?} no es «{}»",
            state,
            letter
        );
    }
}

#[test]
fn a_process_with_a_thread_reports_that_threads_state_in_both_files() {
    let proc = a_process(9207, "shell");
    let thread = Thread::create_linux(&proc).unwrap();
    let letter = proc_pid_stat(&proc)
        .split(") ")
        .nth(1)
        .and_then(|t| t.chars().next())
        .unwrap();
    assert_eq!(letter, thread_state_char(thread.state()));
    let threads = proc_pid_threads(&proc);
    let line = threads.lines().nth(1).unwrap();
    let per_thread = line.split(' ').nth(1).unwrap();
    assert_eq!(per_thread, alloc::format!("{}", letter), "{:?}", threads);
}

/// A Ctrl-Z'd process and each of its threads are `T` (`TASK_STOPPED`) in
/// every file that has a state, as on Linux. They were `R`: a stopped
/// thread is parked in the run loop, not in a syscall. A thread on its
/// way out stays `Z`, and a continue gives back the threads' own state.
#[test]
fn a_stopped_process_and_its_threads_are_t_in_every_file() {
    let proc = a_process(9231, "stopped");
    let threads = [
        Thread::create_linux(&proc).unwrap(),
        Thread::create_linux(&proc).unwrap(),
    ];
    let letter = |line: String| line.split(") ").nth(1).and_then(|t| t.chars().next());
    let stopped = "State:\tT (stopped)\n";
    proc.linux()
        .job_stop(&proc, crate::signal::Signal::SIGTSTP as u8);
    assert_eq!(letter(proc_pid_stat(&proc)), Some('T'));
    assert!(proc_pid_status(&proc).contains(stopped));
    for t in &threads {
        assert_eq!(letter(proc_task_stat(&proc, Some(t))), Some('T'));
        assert!(proc_task_status(&proc, Some(t)).contains(stopped));
    }
    let listed = proc_pid_threads(&proc);
    let states: Vec<_> = listed
        .lines()
        .skip(1)
        .map(|l| l.split(' ').nth(1))
        .collect();
    assert_eq!(states, [Some("T"), Some("T")], "{:?}", listed);
    zircon_object::task::Task::kill(&*threads[1]);
    assert_eq!(
        letter(proc_task_stat(&proc, Some(&threads[1]))),
        Some('Z'),
        "a dying thread is not stopped"
    );
    proc.linux().job_continue(&proc);
    assert_eq!(
        letter(proc_pid_stat(&proc)),
        Some(thread_state_char(threads[0].state()))
    );
}

#[test]
fn every_name_the_pid_directory_lists_can_be_opened() {
    // The listing and the lookup are two lists of the same names written
    // in two places, and what the listing names must be what the lookup
    // opens: a name `readdir` gives that `find` refuses is a `/proc` entry
    // `ls` shows and `cat` says does not exist. That is what happened to
    // `/proc/net`, which left `.` and `..` out of its listing while
    // answering both from `find`.
    // Under `ROOT_JOB`, where `/proc` looks processes up: `find` answers
    // `EntryNotFound` for a pid the root job tree does not hold, whatever
    // the name asked for.
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        9208,
        "listado",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    let dir = ProcPidDirINode { pid: proc.id() };
    for (id, name) in ProcPidDirINode::entries().iter().enumerate() {
        assert_eq!(&dir.get_entry(id).unwrap(), name);
        assert!(
            dir.find(name).is_ok(),
            "`ls /proc/<pid>` nombra «{}» y `find` no lo encuentra",
            name
        );
    }
    assert!(dir.get_entry(ProcPidDirINode::entries().len()).is_err());
    // And no name twice, which would hide one entry behind another.
    let mut seen = alloc::vec::Vec::from(ProcPidDirINode::entries());
    seen.sort_unstable();
    let listed = seen.len();
    seen.dedup();
    assert_eq!(seen.len(), listed, "un nombre repetido en el listado");
}

#[test]
fn the_devices_left_to_userspace_are_listed_one_to_a_line() {
    assert_eq!(udrivers_lines(&[]), "");
    assert_eq!(
        udrivers_lines(&["virtio-blk@1".into(), "virtio-net@0".into()]),
        "virtio-blk@1\nvirtio-net@0\n"
    );
}

#[test]
fn every_name_the_proc_root_lists_can_be_opened() {
    let root = ProcRootINode;
    for (i, name) in PROC_ROOT_STATIC.iter().enumerate() {
        // `.` and `..` come first, so the static names start at 2.
        assert_eq!(&ProcRootINode::entry_name(i + 2).unwrap(), name);
        assert!(
            root.find(name).is_ok(),
            "`ls /proc` nombra «{}» y `find` no lo encuentra",
            name
        );
    }
    assert_eq!(ProcRootINode::entry_name(0).unwrap(), ".");
    assert_eq!(ProcRootINode::entry_name(1).unwrap(), "..");
}

/// A NUL inside a name would cut every C reader short at that byte: `ps`
/// and `top` read the stat line into a buffer and hand the comm to the
/// terminal as a C string. Linux never stores one -- `strncpy_from_user`
/// stops at it and `__set_task_comm` copies a C string -- so the name is
/// what came before it: "na\0me" is "na", not the "na_me" this used to
/// answer.
#[test]
fn a_nul_in_a_name_cannot_cut_a_c_reader_short() {
    // The NUL ends the name, as `strncpy_from_user` and
    // `__set_task_comm` end it in Linux.
    assert_eq!(set_comm("ba\0d"), "ba");
    assert_eq!(set_comm("(x)\0"), "_x_");
    let proc = a_process(9240, "na\0me");
    let line = proc_pid_stat(&proc);
    assert!(!line.contains('\0'), "{:?}", line);
    assert_eq!(comm_of(&line), "na", "{:?}", line);
    let status = proc_pid_status(&proc);
    assert!(!status.contains('\0'), "{:?}", status);
}

/// `/proc/<pid>/maps`, `environ`, `fd/` and `exe` are the files Linux
/// guards with `ptrace_may_access`, and the first rule is that a process
/// may always read its own. Without it a process that dropped privileges
/// cannot read its own address map -- which is what a crash handler does
/// on the way down, exactly when nothing else will.
#[test]
fn a_process_may_always_read_its_own_innards() {
    let mine = a_process(9244, "self");
    mine.linux().set_resuid(1000, 1000, 1000).unwrap();
    let root = a_process(9242, "root");
    // Itself: yes, whoever it is.
    assert!(may_read_innards_between(Some(&mine), &mine));
    // Somebody else's, as an unprivileged user: no.
    assert!(!may_read_innards_between(Some(&mine), &root));
    // And root reads anybody's.
    assert!(may_read_innards_between(Some(&root), &mine));
}

/// With no current thread there is no caller to judge: that is the kernel
/// reading its own procfs, never userspace. Refusing instead makes a
/// kernel-side read of `/proc/self/exe` fail.
#[test]
fn a_read_with_no_caller_behind_it_is_the_kernel_s_own() {
    let target = a_process(9243, "otro");
    assert!(may_read_innards_between(None, &target));
}

/// The cut STOPS at the first character that does not fit; it does not go
/// on looking for a shorter one. A name of fifteen bytes' worth of ASCII
/// followed by a multibyte character and more ASCII would otherwise come
/// back with a hole in the middle -- "serviñdor" read as "servidor" -- and
/// `__set_task_comm` copies a prefix, never a selection.
///
/// A name of all-`ñ` cannot show this: every character it drops is the same
/// width as the one that did not fit.
#[test]
fn the_cut_is_a_prefix_and_not_the_characters_that_happen_to_fit() {
    // Fourteen bytes used, then `ñ` (two) would make sixteen, and `z` after
    // it would fit in the fifteenth.
    let name = alloc::format!("{}ñz", "a".repeat(14));
    assert_eq!(
        set_comm(&name),
        "a".repeat(14),
        "the name came back with the character that did not fit skipped"
    );
    // The same at the very edge: a two-byte character starting at byte 14.
    assert_eq!(set_comm("aaaaaaaaaaaaaañabc"), "a".repeat(14));
}

/// A thread that never named itself has no name to put in the `threads`
/// listing, and the column carries `-`. An empty name would close the
/// parentheses on nothing, so a reader splitting after the `)` would read
/// the syscall column as the name's tail -- on the one file whose job is to
/// say which syscall a thread is stuck in.
#[test]
fn a_thread_with_no_name_of_its_own_shows_a_dash_in_the_listing() {
    let proc = a_process(9221, "sin-nombre");
    let thread = Thread::create_linux(&proc).unwrap();
    assert!(
        thread.lock_linux().comm.is_empty(),
        "the premise: a new thread carries no name"
    );

    let out = proc_pid_threads(&proc);
    let line = out.lines().nth(1).expect("una linea por hilo");
    assert_eq!(comm_of(line), "-", "{:?}", line);
    // And the syscall column is still the last one.
    assert_eq!(
        line.split(')').next_back().map(str::trim),
        Some("-"),
        "{:?}",
        line
    );
}
