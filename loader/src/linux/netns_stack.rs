//! The network stack of a network namespace that has a card of its own
//! (`linux_object::net::netns`): `eclipse-netstack` for the namespace,
//! started by the kernel when the first card there comes up.
//!
//! It is started as a `call_usermodehelper` is (`coredump::umh`): a child
//! of init, forked from init and exec'd at once, with init's credentials,
//! root and namespaces, and init's standard output and error for what it
//! says. It is in the machine's network namespace and serves the other one
//! all the same: the kernel notes which it was started for
//! ([`linux_object::net::netns::note_server`]), and its
//! [`ECLIPSE_NETSTACK_SERVE`](super::ECLIPSE_NETSTACK_SERVE) and
//! [`ECLIPSE_NET_BORROW`](super::ECLIPSE_NET_BORROW) are of that
//! namespace's sockets and cards. Being no member of the namespace, it does
//! not keep it alive.

use alloc::{boxed::Box, collections::BTreeMap, format, string::String, sync::Arc, vec::Vec};
use core::{future::Future, pin::Pin};
use linux_object::fs::FileDesc;
use linux_object::process::{find_process, ProcessExt, INIT_PID};
use linux_object::thread::{LinuxThread, TaskReservation, ThreadExt};
use zircon_object::{
    object::{KernelObject, KoID},
    task::{CurrentThread, Process, Thread},
};

/// The program, and how it is told to take the namespace's first card
/// with no address of its own (`ip addr` gives the card its addresses).
const STACK: &str = "/bin/eclipse-netstack";

/// The `argv` and `envp` each stack thread is to exec, until it runs.
#[allow(clippy::type_complexity)]
static PENDING: lock::Mutex<BTreeMap<KoID, (Vec<String>, Vec<String>)>> =
    lock::Mutex::new(BTreeMap::new());

/// [`linux_object::net::netns::StackStarter`]: start the stack of the
/// namespace `inum`. Its process id, or `None` when it could not be made.
pub fn start(inum: u64) -> Option<usize> {
    let ns = linux_object::net::netns::by_card_id(inum)?;
    let init = find_process(INIT_PID)?;
    let mut reserved = TaskReservation::none();
    let child = Process::fork_reserved(&init, false, None, &mut reserved).ok()?;
    let lp = child.linux();
    // Init's standard output and error stay, for what the stack says.
    lp.close_range(3.into(), FileDesc::from(i32::MAX));
    lp.set_exit_signal(linux_object::signal::Signal::SIGCHLD as u8);
    let argv: Vec<String> = [STACK, "0", "none", "card=kernel"]
        .iter()
        .map(|s| String::from(*s))
        .collect();
    let envs: Vec<String> = [
        String::from("HOME=/"),
        String::from("PATH=/sbin:/bin:/usr/sbin:/usr/bin"),
        format!("ECLIPSE_NETNS={inum}"),
    ]
    .into();
    let pid = child.id() as usize;
    linux_object::net::netns::note_server(pid, &ns);
    let thread = match Thread::create_linux_reserved(&child, LinuxThread::initial(), &mut reserved)
    {
        Ok(thread) => thread,
        Err(_) => {
            child.exit(127);
            return None;
        }
    };
    PENDING.lock().insert(thread.id(), (argv, envs));
    if thread.start(stack_fn).is_err() {
        PENDING.lock().remove(&thread.id());
        child.exit(127);
        return None;
    }
    Some(pid)
}

fn stack_fn(thread: CurrentThread) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
    Box::pin(async move {
        let (argv, envs) = PENDING.lock().remove(&thread.id()).unwrap_or_default();
        let path = argv.first().cloned().unwrap_or_default();
        let execd = {
            let mut syscall = linux_syscall::Syscall {
                thread: &thread,
                thread_fn: super::thread_fn,
                syscall_entry: kernel_hal::context::syscall_entry as *const () as usize,
            };
            let arrays = linux_syscall::ExecArrays::Kernel(argv, envs);
            syscall.exec_path(FileDesc::CWD, &path, arrays, 0).await
        };
        if let Err(e) = execd {
            warn!("netns: the stack {:?} did not start: {:?}", path, e);
            thread.proc().exit(127);
            return;
        }
        super::run_user(thread).await
    })
}

/// The first card of the stack of a network namespace that is not the
/// machine's: one that is in it, a virtual one, which shows itself and is
/// given the stack's word of its addresses (by the caller, once the link
/// has it as its first). It is not put among the machine's interfaces:
/// those are not the namespace's.
pub(super) fn card(
    address: [u8; 4],
    args: &[usize; 6],
    link: &Arc<linux_object::net::user_stack::StackLink>,
) -> Option<Arc<kernel_hal::drivers::net::stack_card::StackCard>> {
    use kernel_hal::drivers::net::stack_card::StackCard;
    let mac = (args[5] as u64).to_be_bytes();
    let mac = [mac[2], mac[3], mac[4], mac[5], mac[6], mac[7]];
    let called = linux_object::net::user_stack::cards::name_for(mac)
        .unwrap_or_else(kernel_hal::drivers::net::next_eth_ifname);
    let said = StackCard::said(called, address, args[3], args[4], args[5])?;
    let card = Arc::new(
        said.counting(link.carried())
            .with_sixes(link.sixes())
            .with_more(link.more())
            .through(link.wire()),
    );
    Some(card)
}
