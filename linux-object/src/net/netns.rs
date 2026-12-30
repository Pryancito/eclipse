//! Network namespaces (`CLONE_NEWNET`).
//!
//! The machine's namespace is the one whose sockets the stack process
//! serves ([`user_stack::machine`]). A new one has a [`StackLink`] of its
//! own that no stack ever serves: its only interface is `lo`, so what its
//! sockets reach is each other, joined in the kernel, and its ports and
//! listeners are its own. A process in it sees none of the machine's cards
//! and none of the machine's sockets, and its `127.0.0.1` is only its.

use super::user_stack::{self, StackLink};
use crate::process::UserNamespace;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use lazy_static::lazy_static;

/// The number of the machine's in `/proc/<pid>/ns/net` (what a Linux boot
/// gives `init_net`).
pub const INIT_INUM: u64 = 0xF000_0000;

/// What `lo` is made with (`gen_lo_setup(dev, 64 * 1024, ...)`).
const LO_MTU: usize = 64 * 1024;

static NEXT_INUM: AtomicU64 = AtomicU64::new(0xF600_0000);

/// One network namespace.
pub struct NetNamespace {
    /// Its sockets; for the machine's, [`user_stack::machine`].
    link: Option<Arc<StackLink>>,
    inum: u64,
    user_ns: Arc<UserNamespace>,
    /// `ip link set dev lo up` was said (`IFF_UP` of its `lo`). The
    /// machine's `lo` is always up.
    lo_up: AtomicBool,
    /// The MTU `SIOCSIFMTU` gave its `lo` (`gen_lo_setup`: 64 KiB).
    lo_mtu: AtomicUsize,
}

lazy_static! {
    static ref INITIAL: Arc<NetNamespace> = Arc::new(NetNamespace {
        link: None,
        inum: INIT_INUM,
        user_ns: UserNamespace::initial(),
        lo_up: AtomicBool::new(true),
        lo_mtu: AtomicUsize::new(LO_MTU),
    });
}

impl NetNamespace {
    /// The machine's.
    pub fn initial() -> Arc<Self> {
        INITIAL.clone()
    }

    /// A new one, belonging to `user_ns` (`copy_net_ns`): only `lo`, down.
    pub fn new(user_ns: Arc<UserNamespace>) -> Arc<Self> {
        let link = StackLink::new();
        link.alone(true);
        Arc::new(NetNamespace {
            link: Some(link),
            inum: NEXT_INUM.fetch_add(1, Ordering::Relaxed),
            user_ns,
            lo_up: AtomicBool::new(false),
            lo_mtu: AtomicUsize::new(LO_MTU),
        })
    }

    /// Whether it is the machine's.
    pub fn is_initial(&self) -> bool {
        self.link.is_none()
    }

    /// Where its sockets are made.
    pub fn link(&self) -> Arc<StackLink> {
        match &self.link {
            Some(link) => link.clone(),
            None => user_stack::machine(),
        }
    }

    /// Its number in `/proc/<pid>/ns/net`.
    pub fn inum(&self) -> u64 {
        self.inum
    }

    /// The user namespace it belongs to.
    pub fn user_ns(&self) -> &Arc<UserNamespace> {
        &self.user_ns
    }

    /// Whether its `lo` is up.
    pub fn lo_up(&self) -> bool {
        self.lo_up.load(Ordering::Acquire)
    }

    /// The MTU of its `lo`.
    pub fn lo_mtu(&self) -> usize {
        self.lo_mtu.load(Ordering::Acquire)
    }

    /// The MTU of its `lo`, as `SIOCSIFMTU` sets it (`lo` has no
    /// `min_mtu` or `max_mtu`). The machine's `lo` keeps 64 KiB.
    pub fn set_lo_mtu(&self, mtu: usize) {
        if !self.is_initial() {
            self.lo_mtu.store(mtu, Ordering::Release);
        }
    }

    /// `IFF_UP` of its `lo`, as `RTM_NEWLINK` or `SIOCSIFFLAGS` set it.
    pub fn set_lo_up(&self, up: bool) {
        if !self.is_initial() {
            self.lo_up.store(up, Ordering::Release);
        }
    }
}

impl core::fmt::Debug for NetNamespace {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "net:[{}]", self.inum)
    }
}

/// The network namespace of the calling thread.
pub fn current() -> Arc<NetNamespace> {
    kernel_hal::thread::get_current_thread()
        .and_then(|t| t.downcast::<zircon_object::task::Thread>().ok())
        .and_then(|t| crate::process::thread_nsproxy(&t))
        .map_or_else(NetNamespace::initial, |p| p.net)
}
