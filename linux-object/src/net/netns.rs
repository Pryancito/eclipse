//! Network namespaces (`CLONE_NEWNET`).
//!
//! The machine's namespace is the one whose sockets the stack process
//! serves ([`user_stack::machine`]). A new one has a [`StackLink`] of its
//! own: while its only interface is `lo`, what its sockets reach is each
//! other, joined in the kernel, and its ports and listeners are its own. A
//! process in it sees none of the machine's cards and none of the
//! machine's sockets, and its `127.0.0.1` is only its.
//!
//! A card can be moved into it (`ip link set DEV netns NS`, a virtual one:
//! one end of a `veth` pair, a TUN or TAP card). Then the namespace has an
//! IP stack of its own: when such a card first comes up there, the kernel
//! starts an `eclipse-netstack` for the namespace ([`set_stack_starter`]),
//! which serves the namespace's sockets as the machine's stack serves the
//! machine's, and borrows only the cards that are in the namespace. That
//! process is no member of the namespace (it is init's child, in the
//! machine's): the namespace lives as long as what is in it, and when it
//! goes the process is killed and its cards are taken away, as Linux
//! takes away the virtual devices of a namespace that dies.

use super::user_stack::{self, StackLink};
use crate::process::UserNamespace;
use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use lazy_static::lazy_static;
use lock::Mutex;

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
    /// The process of the stack the kernel started for it, while it was
    /// asked for one and it may still run: 0 when none.
    stack_pid: AtomicUsize,
}

lazy_static! {
    static ref INITIAL: Arc<NetNamespace> = Arc::new(NetNamespace {
        link: None,
        inum: INIT_INUM,
        user_ns: UserNamespace::initial(),
        lo_up: AtomicBool::new(true),
        lo_mtu: AtomicUsize::new(LO_MTU),
        stack_pid: AtomicUsize::new(0),
    });
}

/// Every namespace but the machine's, by number, while it lives: what a
/// card's [`netns`](zcore_drivers::scheme::NetScheme::netns) names.
static ALL: Mutex<BTreeMap<u64, Weak<NetNamespace>>> = Mutex::new(BTreeMap::new());

/// The stack processes the kernel started, and the namespace each serves.
static SERVES: Mutex<BTreeMap<usize, Weak<NetNamespace>>> = Mutex::new(BTreeMap::new());

/// Whether a card was ever moved out of the machine's namespace: until
/// then every card is the machine's, and its list needs no filter.
static MOVED: AtomicBool = AtomicBool::new(false);

/// What starts a stack process for a namespace: the loader's, which
/// forks it from init. It answers the new process's id.
pub type StackStarter = fn(inum: u64) -> Option<usize>;

static STARTER: Mutex<Option<StackStarter>> = Mutex::new(None);

/// Say how a stack process is started for a namespace that has a card.
pub fn set_stack_starter(starter: StackStarter) {
    *STARTER.lock() = Some(starter);
}

/// Whether any card was moved out of the machine's namespace yet.
pub fn any_card_moved() -> bool {
    MOVED.load(Ordering::Acquire)
}

/// A card moves out of the machine's namespace from now on.
pub fn card_moved() {
    MOVED.store(true, Ordering::Release);
}

/// The namespace whose [`card_id`](NetNamespace::card_id) is `id`, while
/// it lives.
pub fn by_card_id(id: u64) -> Option<Arc<NetNamespace>> {
    if id == 0 {
        return Some(NetNamespace::initial());
    }
    ALL.lock().get(&id).and_then(Weak::upgrade)
}

/// The namespace the stack process `pid` was started for, if it was.
pub fn served_by(pid: usize) -> Option<Arc<NetNamespace>> {
    SERVES.lock().get(&pid).and_then(Weak::upgrade)
}

/// The stack process `pid` serves `ns` (it was started for it).
pub fn note_server(pid: usize, ns: &Arc<NetNamespace>) {
    let mut serves = SERVES.lock();
    serves.retain(|_, ns| ns.strong_count() > 0);
    serves.insert(pid, Arc::downgrade(ns));
}

/// Whether `iface` is one a process in `ns` sees: `lo`, and the cards in it.
pub fn sees(ns: &NetNamespace, iface: &dyn zcore_drivers::scheme::NetScheme) -> bool {
    iface.is_loopback() || iface.netns() == ns.card_id()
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
        let ns = Arc::new(NetNamespace {
            link: Some(link),
            inum: NEXT_INUM.fetch_add(1, Ordering::Relaxed),
            user_ns,
            lo_up: AtomicBool::new(false),
            lo_mtu: AtomicUsize::new(LO_MTU),
            stack_pid: AtomicUsize::new(0),
        });
        let mut all = ALL.lock();
        all.retain(|_, ns| ns.strong_count() > 0);
        all.insert(ns.inum, Arc::downgrade(&ns));
        drop(all);
        ns
    }

    /// What its cards say it is ([`NetScheme::netns`]): 0 for the
    /// machine's, its number otherwise.
    ///
    /// [`NetScheme::netns`]: zcore_drivers::scheme::NetScheme::netns
    pub fn card_id(&self) -> u64 {
        if self.is_initial() {
            0
        } else {
            self.inum
        }
    }

    /// A card in it came up and is there to be borrowed: its stack is
    /// told, and one is started when it has none. The machine's has its
    /// own, which init starts.
    pub fn cards_arrived(&self) {
        let link = self.link();
        if self.is_initial() || link.serves_now() {
            link.cards_arrived();
            return;
        }
        let running = self.stack_pid.load(Ordering::Acquire);
        if running != 0 && crate::process::find_process(running as _).is_some() {
            // Still starting: it borrows what is up when it starts.
            return;
        }
        let Some(starter) = *STARTER.lock() else {
            warn!("netns: {:?} has a card and no way to start its stack", self);
            return;
        };
        match starter(self.inum) {
            Some(pid) => {
                self.stack_pid.store(pid, Ordering::Release);
                info!("netns: process {pid} is the stack of {:?}", self);
            }
            None => warn!("netns: the stack of {:?} could not be started", self),
        }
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

impl Drop for NetNamespace {
    /// Its stack goes with it, and so do its cards (`default_device_exit`:
    /// a virtual one is taken away, with its peer).
    fn drop(&mut self) {
        if self.is_initial() {
            return;
        }
        info!("netns: {:?} is gone", self);
        let pid = self.stack_pid.swap(0, Ordering::AcqRel);
        if pid != 0 {
            SERVES.lock().remove(&pid);
            let _ = crate::process::send_signal_to_process(pid, crate::signal::Signal::SIGKILL);
        }
        let id = self.inum;
        let cards: Vec<_> = kernel_hal::net::get_net_device()
            .into_iter()
            .filter(|card| card.netns() == id)
            .collect();
        for card in cards {
            let _ = card.delete();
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

/// The network namespace the caller's file `fd` names (`IFLA_NET_NS_FD`):
/// an nsfs file of one, `/proc/<pid>/ns/net` or a bind mount of it
/// (`/run/netns/NAME`).
pub fn from_fd(fd: i32) -> Option<Arc<NetNamespace>> {
    use crate::process::ProcessExt;
    let thread = kernel_hal::thread::get_current_thread()?
        .downcast::<zircon_object::task::Thread>()
        .ok()?;
    let file = thread.proc().try_linux()?.get_file_like(fd.into()).ok()?;
    let inode = file.downcast_ref::<crate::fs::File>()?.inode();
    match crate::fs::nsfs_target(&inode)? {
        crate::fs::NsRef::Net(ns) => Some(ns),
        _ => None,
    }
}

/// The network namespace the process `pid` is in (`IFLA_NET_NS_PID`).
pub fn of_pid(pid: u32) -> Option<Arc<NetNamespace>> {
    use crate::process::ProcessExt;
    let proc = crate::process::find_process(pid as _)?;
    Some(proc.try_linux()?.nsproxy().net)
}
