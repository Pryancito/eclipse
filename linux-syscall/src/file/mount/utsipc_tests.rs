//! UTS and IPC namespaces, as bubblewrap uses them with `--unshare-uts
//! --hostname` and `--unshare-ipc`: a host name and System V and POSIX IPC
//! objects that the machine's processes do not share.

use super::path_tests::a_process;
use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::string::String;
use linux_object::thread::ThreadExt;
use zircon_object::task::Thread;

const CLONE_NEWUTS: usize = 1 << 26;
const CLONE_NEWIPC: usize = 1 << 27;
const IPC_CREAT: usize = 0o1000;

fn nodename(sys: &Syscall<'_>) -> String {
    let mut buf = [0u8; linux_object::uname::UTSNAME_LEN];
    sys.sys_uname(UserOutPtr::from(buf.as_mut_ptr() as usize))
        .unwrap();
    let field = &buf[65..130];
    let n = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..n]).into_owned()
}

#[test]
fn a_sandbox_names_itself_and_keeps_its_ipc_to_itself() {
    let outside = a_process(47_911, "utsipc_out");
    let inside = a_process(47_912, "utsipc_in");
    let key = 0x5eed_0001;
    let (machine_name, out_sem, _stays) = on_a_thread(&outside, move |sys| {
        Box::pin(async move {
            let id = sys.sys_semget(key, 1, IPC_CREAT | 0o600).unwrap();
            let stays = Thread::create_linux(sys.zircon_process()).unwrap();
            (nodename(sys), id, stays)
        })
    });
    let (before, after, seen, own, again, inums) = on_a_thread(&inside, move |sys| {
        Box::pin(async move {
            let before = sys.sys_semget(key, 0, 0);
            sys.sys_unshare(CLONE_NEWUTS | CLONE_NEWIPC).unwrap();
            linux_object::uname::set_hostname("sandbox");
            let after = nodename(sys);
            let seen = sys.sys_semget(key, 0, 0);
            let own = sys.sys_semget(key, 1, IPC_CREAT | 0o600);
            let again = sys.sys_semget(key, 0, 0);
            let ns = sys.linux_process().nsproxy();
            (
                before,
                after,
                seen,
                own,
                again,
                (ns.uts.inum(), ns.ipc.inum()),
            )
        })
    });
    assert_eq!(before, Ok(out_sem), "the machine's set, before the unshare");
    assert_eq!(after, "sandbox");
    assert_eq!(seen, Err(LxError::ENOENT), "the machine's set is not there");
    let own = own.unwrap();
    assert_eq!(again, Ok(own), "its own set, under the same key");
    assert_ne!(inums, (0xEFFF_FFFE, 0xEFFF_FFFF), "both namespaces are new");
    let (still, name) = on_a_thread(&outside, move |sys| {
        Box::pin(async move { (sys.sys_semget(key, 0, 0), nodename(sys)) })
    });
    assert_eq!(still, Ok(out_sem), "the machine's set is still its own");
    assert_eq!(name, machine_name, "and so is its name");
    outside.exit(0);
}
