//! A Linux process's kernel memory quota ([`crate::kmem`]) charged for what
//! it queues in Zircon IPC objects through the Zircon gateway: channel
//! messages, socket bytes and port packets (see
//! `zircon_object::object::QueueAccount`). Without it those were the one way
//! left for a process to park unbounded heap in the kernel, past the quota
//! its unix sockets and pipes obey.

use alloc::sync::Arc;
use zircon_object::object::QueueAccount;
use zircon_object::task::Process;

use crate::kmem::KmemAccount;
use crate::process::ProcessExt as _;

impl QueueAccount for KmemAccount {
    fn try_charge(&self, n: usize) -> bool {
        KmemAccount::try_charge(self, n).is_ok()
    }

    fn uncharge(&self, n: usize) {
        KmemAccount::uncharge(self, n)
    }
}

/// The account a process's queued bytes are charged to: its Linux one, or
/// none for a Zircon process.
fn account_of(proc: &Process) -> Option<Arc<dyn QueueAccount>> {
    let kmem: Arc<dyn QueueAccount> = proc.try_linux()?.kmem().clone();
    Some(kmem)
}

/// Put [`account_of`] in place. Idempotent; called before the first Linux
/// process exists (see `LinuxProcess::with_root`).
pub(crate) fn install() {
    zircon_object::object::set_queue_account_hook(account_of);
}
