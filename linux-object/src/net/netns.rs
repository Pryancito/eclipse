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
use core::any::Any;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;
use lazy_static::lazy_static;
use lock::Mutex;
use zircon_object::object::KernelObject;
use zircon_object::task::Process;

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
    /// The stack process the kernel started for it, and how often it had
    /// to start one again.
    stack: Mutex<Stack>,
}

/// The stack process of a namespace. Held weakly, and asked whether it
/// still runs: a pid alone outlives its process and may be another's by
/// the time it is looked at again (a reaped stack's pid given out anew
/// was taken for the stack, and killed with the namespace).
///
/// Kept as `dyn Any`: a `Process` holds its namespaces, and a namespace
/// that held a `Process` by its type would make `Send` of either a
/// question without end for the compiler.
struct Stack {
    proc: Weak<dyn Any + Send + Sync>,
    /// When it was started (`timer_now`).
    started: Duration,
    /// Starts in a row of stacks that died within [`STACK_STEADY`].
    restarts: u32,
    /// A start is under way: whoever else finds no stack leaves it to it.
    starting: bool,
}

impl Default for Stack {
    fn default() -> Stack {
        Stack {
            proc: Weak::<()>::new(),
            started: Duration::ZERO,
            restarts: 0,
            starting: false,
        }
    }
}

impl Stack {
    fn set(&mut self, proc: &Arc<Process>) {
        let any: Arc<dyn Any + Send + Sync> = proc.clone();
        self.proc = Arc::downgrade(&any);
        self.started = kernel_hal::timer::timer_now();
    }

    fn process(&self) -> Option<Arc<Process>> {
        self.proc.upgrade()?.downcast::<Process>().ok()
    }
}

/// A stack that ran this long before it died was well: the next one is
/// started after the least wait.
const STACK_STEADY: Duration = Duration::from_secs(60);
/// The wait before a stack that died is started again, doubled for each
/// one that died soon after its start, up to [`RESTART_WAIT_MAX`].
const RESTART_WAIT: Duration = Duration::from_secs(1);
const RESTART_WAIT_MAX: Duration = Duration::from_secs(60);

lazy_static! {
    static ref INITIAL: Arc<NetNamespace> = Arc::new(NetNamespace {
        link: None,
        inum: INIT_INUM,
        user_ns: UserNamespace::initial(),
        lo_up: AtomicBool::new(true),
        lo_mtu: AtomicUsize::new(LO_MTU),
        stack: Mutex::new(Stack::default()),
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
/// forks it from init. It answers the new process.
pub type StackStarter = fn(inum: u64) -> Option<Arc<Process>>;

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

/// The namespace the stack process `pid` was started for, if it was and
/// it is still that namespace's stack (its pid is not another's now).
pub fn served_by(pid: usize) -> Option<Arc<NetNamespace>> {
    let ns = SERVES.lock().get(&pid).and_then(Weak::upgrade)?;
    let live = ns.live_stack().is_some_and(|p| p.id() as usize == pid);
    live.then_some(ns)
}

/// The stack process that served `link` is gone (its channel closed): the
/// namespace `link` is the sockets of starts another, as init starts the
/// machine's again. After a wait, longer for a stack that keeps dying.
pub fn stack_gone(link: &StackLink) {
    let ns = ALL
        .lock()
        .values()
        .filter_map(Weak::upgrade)
        .find(|ns| ns.link.as_deref().is_some_and(|l| core::ptr::eq(l, link)));
    if let Some(ns) = ns {
        restart_later(&ns);
    }
}

/// Start `ns`'s stack after [`NetNamespace::restart_wait`]; a start that
/// fails (no memory, no init) is tried again after the next, longer wait.
fn restart_later(ns: &Arc<NetNamespace>) {
    let wait = ns.restart_wait();
    let ns = Arc::downgrade(ns);
    kernel_hal::thread::spawn(async move {
        kernel_hal::thread::sleep_until(kernel_hal::timer::timer_now() + wait).await;
        if let Some(ns) = ns.upgrade() {
            if !ns.start_again() {
                restart_later(&ns);
            }
        }
    });
}

/// The stack process `proc` serves `ns` (it was started for it): said
/// before it runs, so that its first call is taken as the namespace's.
pub fn note_server(proc: &Arc<Process>, ns: &Arc<NetNamespace>) {
    let mut serves = SERVES.lock();
    serves.retain(|_, ns| ns.strong_count() > 0);
    serves.insert(proc.id() as usize, Arc::downgrade(ns));
    drop(serves);
    ns.stack.lock().set(proc);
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
            stack: Mutex::new(Stack::default()),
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
        if self.live_stack().is_some() {
            // Still starting: it borrows what is up when it starts.
            return;
        }
        self.start_stack();
    }

    /// The stack process started for it, while it runs (not exited, so
    /// its pid is its own).
    fn live_stack(&self) -> Option<Arc<Process>> {
        self.stack.lock().process().filter(|p| !p.has_exited())
    }

    /// Start its stack, unless one runs or is being started: whether one
    /// does now. The check and the start are one step for every caller (a
    /// card that comes up, a restart), so that two never make two stacks.
    fn start_stack(&self) -> bool {
        {
            let mut stack = self.stack.lock();
            let live = stack.process().is_some_and(|p| !p.has_exited());
            if live || stack.starting {
                return true;
            }
            stack.starting = true;
        }
        let starter = *STARTER.lock();
        // Not under the lock: the starter says the process with
        // `note_server`, which takes it.
        let started = match starter {
            // The starter said it with `note_server` before it ran.
            Some(starter) => match starter(self.inum) {
                Some(proc) => {
                    info!("netns: process {} is the stack of {:?}", proc.id(), self);
                    true
                }
                None => {
                    warn!("netns: the stack of {:?} could not be started", self);
                    false
                }
            },
            None => {
                warn!("netns: {:?} has a card and no way to start its stack", self);
                false
            }
        };
        self.stack.lock().starting = false;
        started
    }

    /// How long to wait before the stack that just died is started again:
    /// [`RESTART_WAIT`], doubled for each stack before it that died within
    /// [`STACK_STEADY`] of its start.
    fn restart_wait(&self) -> Duration {
        let mut stack = self.stack.lock();
        let ran = kernel_hal::timer::timer_now().saturating_sub(stack.started);
        if ran >= STACK_STEADY {
            stack.restarts = 0;
        }
        let wait = RESTART_WAIT * (1u32 << stack.restarts.min(6));
        stack.restarts = stack.restarts.saturating_add(1);
        wait.min(RESTART_WAIT_MAX)
    }

    #[cfg(test)]
    pub(crate) fn restart_wait_for_test(&self) -> Duration {
        self.restart_wait()
    }

    #[cfg(test)]
    pub(crate) fn start_again_for_test(&self) -> bool {
        self.start_again()
    }

    /// Start the stack that died again, if none runs: the sockets it left
    /// are still here (a listener goes on listening), and it borrows the
    /// namespace's cards that are up.
    /// Whether a stack runs after it (`false`: to be tried again).
    fn start_again(&self) -> bool {
        if self.live_stack().is_some() || self.link().serves_now() {
            return true;
        }
        warn!("netns: the stack of {:?} died: starting it again", self);
        self.start_stack()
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
        let stack = core::mem::take(&mut *self.stack.lock());
        if let Some(proc) = stack.process() {
            let pid = proc.id() as usize;
            SERVES.lock().remove(&pid);
            // Only while it runs: an exited stack's pid may be another's.
            if !proc.has_exited() {
                let _ = crate::process::send_signal_to_process(pid, crate::signal::Signal::SIGKILL);
            }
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
