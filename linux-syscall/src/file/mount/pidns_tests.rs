//! PID namespaces, by what bubblewrap does with `--unshare-pid` as an
//! ordinary user: `unshare(CLONE_NEWUSER | CLONE_NEWNS | CLONE_NEWPID)`,
//! then a child that is pid 1 of the new namespace and mounts its `/proc`.

use super::path_tests::{a_process, at, c, mount};
use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use linux_object::process::{IdKind, ProcessExt};
use linux_object::thread::ThreadExt;
use zircon_object::task::Thread;

const CLONE_NEWNS: usize = 1 << 17;
const CLONE_NEWUSER: usize = 1 << 28;
const CLONE_NEWPID: usize = 1 << 29;

fn map_self_to_root(sys: &Syscall<'_>) {
    let lp = sys.linux_process();
    let ns = lp.user_ns();
    let creds = lp.credentials();
    ns.write_setgroups("deny\n").unwrap();
    for kind in [IdKind::Uid, IdKind::Gid] {
        ns.write_map(
            kind,
            "0 1000 1\n",
            &creds.user_ns,
            (creds.euid, creds.egid),
            false,
            true,
        )
        .unwrap();
    }
}

#[test]
fn the_first_child_after_unshare_is_pid_one_and_mounts_its_own_proc() {
    let top = "pidns_bw";
    let proc = a_process(45_811, top);
    let (me, again, _stays) = on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let lp = sys.linux_process();
            lp.set_resgid(1000, 1000, 1000).unwrap();
            lp.set_resuid(1000, 1000, 1000).unwrap();
            sys.sys_unshare(CLONE_NEWUSER | CLONE_NEWNS | CLONE_NEWPID)
                .unwrap();
            map_self_to_root(sys);
            // Its own namespace never changes: only where its children go.
            let me = sys.sys_getpid().unwrap();
            let again = sys.sys_unshare(CLONE_NEWPID);
            // The process outlives this call: one whose last thread is gone
            // is over.
            let stays = Thread::create_linux(sys.zircon_process()).unwrap();
            (me, again, stays)
        })
    });
    assert_eq!(me, 45_811, "the caller keeps its pid");
    assert_eq!(
        again,
        Err(LxError::EINVAL),
        "one new namespace until it is used"
    );

    let init = Process::fork_from(&proc).unwrap();
    let second = Process::fork_from(&proc).unwrap();
    let _init_stays = Thread::create_linux(&init).unwrap();
    let ns = init.linux().pid_ns().clone();
    assert!(!ns.is_initial());
    assert!(
        Arc::ptr_eq(&ns, second.linux().pid_ns()),
        "both children go there"
    );
    assert_eq!(ns.init(), Some(init.id()));
    assert_eq!(init.linux().pid_vnr(init.id()), 1);
    assert_eq!(init.linux().pid_vnr(second.id()), 2);
    assert_eq!(init.linux().pid_vnr(proc.id()), 0, "its parent is outside");
    assert_eq!(
        proc.linux().pid_vnr(init.id()),
        init.id() as usize,
        "seen from above by its KoID"
    );
    assert_eq!(
        format!("{:#x}", init.linux().pid_ns().inum()),
        format!("{:#x}", ns.inum())
    );

    let base = format!("/{}/run/b", top);
    let (ids, proc_mount, listing, me_there) = on_a_thread(&init, move |sys| {
        Box::pin(async move {
            let ids = (sys.sys_getpid(), sys.sys_getppid());
            let proc_mount = mount(sys, Some("proc"), &base, Some("proc"), 0).await;
            let root = sys
                .linux_process()
                .lookup_inode(&base)
                .expect("the new /proc");
            let mut listing = String::new();
            let mut i = 0;
            while let Ok(name) = root.get_entry(i) {
                if name.parse::<u32>().is_ok() {
                    listing.push_str(&name);
                    listing.push(' ');
                }
                i += 1;
            }
            let mut buf = [0u8; 16];
            let me_there = root
                .find("self")
                .and_then(|l| l.read_at(0, &mut buf))
                .map(|n| String::from_utf8_lossy(&buf[..n]).into_owned());
            (ids, proc_mount, listing, me_there)
        })
    });
    assert_eq!(ids, (Ok(1), Ok(0)), "pid 1, with no parent to see");
    assert_eq!(
        proc_mount,
        Ok(0),
        "its user namespace owns the PID namespace"
    );
    assert_eq!(listing.trim(), "1 2", "only the namespace's processes");
    assert_eq!(me_there.as_deref(), Ok("1"));
    let _ = at(&Some(c("/")));

    // Its init gone, the namespace takes no one and the rest is killed.
    init.exit(0);
    assert!(ns.is_dying());
    assert!(Process::fork_from(&proc).is_err(), "no new process in it");
    second.exit(0);
    proc.exit(0);
}
