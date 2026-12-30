//! Landlock: unprivileged sandboxing, the way Linux's `security/landlock`
//! does it (ABI 12).
//!
//! A process builds a *ruleset* ([`Ruleset`], behind a descriptor of
//! `landlock_create_ruleset(2)`), adds rules to it (`landlock_add_rule(2)`)
//! and then puts it on itself (`landlock_restrict_self(2)`). That last call
//! stacks a new [`Layer`] on the thread's [`Domain`]: from then on every
//! access a layer *handles* is refused unless a rule of THAT layer allows it.
//! Every layer must allow, so a domain only ever gets tighter, and it is
//! inherited by every thread and process the sandboxed one creates and kept
//! across `execve`.
//!
//! What a layer can handle:
//!
//! * file system accesses ([`fs`]): rules are tied to inodes, and a rule on a
//!   directory covers everything beneath it, found by walking the path of the
//!   accessed file up to the root;
//! * network accesses: TCP/UDP bind and connect/send, by port;
//! * scopes: signals, and abstract unix sockets, to processes outside the
//!   layer;
//! * permissions: which namespaces may be created or entered, and which
//!   capabilities used.
//!
//! This file is the machine: the masks, rulesets, layers and domains, and the
//! checks that decide. The system calls are in `linux-syscall`'s
//! `task/landlock.rs`, and every hook asks [`current`] first, which costs a
//! load of one atomic for a thread that is not sandboxed.

use crate::error::{LxError, LxResult};
use crate::fs::{FileLike, OpenFlags, PollEvents, PollStatus};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use async_trait::async_trait;
use core::sync::atomic::{AtomicU64, Ordering};
use lock::Mutex;
use rcore_fs::vfs::INode;
use zircon_object::object::*;

pub mod fs;
pub mod log;
pub mod net;

/// The ABI this kernel has: `landlock_create_ruleset(NULL, 0,
/// LANDLOCK_CREATE_RULESET_VERSION)`.
pub const ABI_VERSION: usize = 12;
/// The errata fixed here (`LANDLOCK_CREATE_RULESET_ERRATA`): all five
/// Linux has (TCP-only checks of a socket, the signal scope of a thread's
/// own process, disconnected directories, whiteouts made under
/// `MAKE_REG`, `REFER` denials in layered domains).
pub const ERRATA: usize = 0b1_1111;

/// `LANDLOCK_CREATE_RULESET_VERSION`.
pub const CREATE_RULESET_VERSION: u32 = 1 << 0;
/// `LANDLOCK_CREATE_RULESET_ERRATA`.
pub const CREATE_RULESET_ERRATA: u32 = 1 << 1;
/// `LANDLOCK_ADD_RULE_QUIET`.
pub const ADD_RULE_QUIET: u32 = 1 << 0;
/// `LANDLOCK_RESTRICT_SELF_LOG_SAME_EXEC_OFF`.
pub const RESTRICT_SELF_LOG_SAME_EXEC_OFF: u32 = 1 << 0;
/// `LANDLOCK_RESTRICT_SELF_LOG_NEW_EXEC_ON`.
pub const RESTRICT_SELF_LOG_NEW_EXEC_ON: u32 = 1 << 1;
/// `LANDLOCK_RESTRICT_SELF_LOG_SUBDOMAINS_OFF`.
pub const RESTRICT_SELF_LOG_SUBDOMAINS_OFF: u32 = 1 << 2;
/// `LANDLOCK_RESTRICT_SELF_TSYNC`.
pub const RESTRICT_SELF_TSYNC: u32 = 1 << 3;
/// `LANDLOCK_RESTRICT_SELF_NO_NEW_PRIVS`.
pub const RESTRICT_SELF_NO_NEW_PRIVS: u32 = 1 << 4;
/// Every `landlock_restrict_self` flag.
pub const MASK_RESTRICT_SELF: u32 = (RESTRICT_SELF_NO_NEW_PRIVS << 1) - 1;

/// `LANDLOCK_RULE_PATH_BENEATH`.
pub const RULE_PATH_BENEATH: u32 = 1;
/// `LANDLOCK_RULE_NET_PORT`.
pub const RULE_NET_PORT: u32 = 2;
/// `LANDLOCK_RULE_NAMESPACE`.
pub const RULE_NAMESPACE: u32 = 3;
/// `LANDLOCK_RULE_CAPABILITY`.
pub const RULE_CAPABILITY: u32 = 4;

/// File system access rights (`LANDLOCK_ACCESS_FS_*`).
pub mod access_fs {
    pub const EXECUTE: u32 = 1 << 0;
    pub const WRITE_FILE: u32 = 1 << 1;
    pub const READ_FILE: u32 = 1 << 2;
    pub const READ_DIR: u32 = 1 << 3;
    pub const REMOVE_DIR: u32 = 1 << 4;
    pub const REMOVE_FILE: u32 = 1 << 5;
    pub const MAKE_CHAR: u32 = 1 << 6;
    pub const MAKE_DIR: u32 = 1 << 7;
    pub const MAKE_REG: u32 = 1 << 8;
    pub const MAKE_SOCK: u32 = 1 << 9;
    pub const MAKE_FIFO: u32 = 1 << 10;
    pub const MAKE_BLOCK: u32 = 1 << 11;
    pub const MAKE_SYM: u32 = 1 << 12;
    pub const REFER: u32 = 1 << 13;
    pub const TRUNCATE: u32 = 1 << 14;
    pub const IOCTL_DEV: u32 = 1 << 15;
    pub const RESOLVE_UNIX: u32 = 1 << 16;
    /// Every one of them.
    pub const MASK: u32 = (RESOLVE_UNIX << 1) - 1;
    /// What a rule on a file that is not a directory may allow.
    pub const FILE: u32 = EXECUTE | WRITE_FILE | READ_FILE | TRUNCATE | IOCTL_DEV | RESOLVE_UNIX;
    /// Denied as soon as a layer handles any file system access, handled
    /// or not (`_LANDLOCK_ACCESS_FS_INITIALLY_DENIED`).
    pub const INITIALLY_DENIED: u32 = REFER;
    /// Decided at `open` and remembered by the open file
    /// (`_LANDLOCK_ACCESS_FS_OPTIONAL`).
    pub const OPTIONAL: u32 = TRUNCATE | IOCTL_DEV;
}

/// Network access rights (`LANDLOCK_ACCESS_NET_*`).
pub mod access_net {
    pub const BIND_TCP: u32 = 1 << 0;
    pub const CONNECT_TCP: u32 = 1 << 1;
    pub const BIND_UDP: u32 = 1 << 2;
    pub const CONNECT_SEND_UDP: u32 = 1 << 3;
    pub const MASK: u32 = (CONNECT_SEND_UDP << 1) - 1;
}

/// Scopes (`LANDLOCK_SCOPE_*`).
pub mod scope {
    pub const ABSTRACT_UNIX_SOCKET: u32 = 1 << 0;
    pub const SIGNAL: u32 = 1 << 1;
    pub const MASK: u32 = (SIGNAL << 1) - 1;
}

/// Permissions (`LANDLOCK_PERMISSION_*`).
pub mod permission {
    pub const NAMESPACE_USE: u32 = 1 << 0;
    pub const CAPABILITY_USE: u32 = 1 << 1;
    pub const MASK: u32 = (CAPABILITY_USE << 1) - 1;
}

/// The most layers a domain stacks (`LANDLOCK_MAX_NUM_LAYERS`).
pub const MAX_LAYERS: usize = 16;

/// The `CLONE_NEW*` bits a namespace rule may name (`CLONE_NS_ALL`).
pub const CLONE_NS_ALL: u64 = 0x0000_0080 // CLONE_NEWTIME
    | 0x0002_0000 // CLONE_NEWNS
    | 0x0200_0000 // CLONE_NEWCGROUP
    | 0x0400_0000 // CLONE_NEWUTS
    | 0x0800_0000 // CLONE_NEWIPC
    | 0x1000_0000 // CLONE_NEWUSER
    | 0x2000_0000 // CLONE_NEWPID
    | 0x4000_0000; // CLONE_NEWNET
/// The capabilities a capability rule may name (`CAP_VALID_MASK`, up to
/// `CAP_CHECKPOINT_RESTORE`).
pub const CAP_VALID_MASK: u64 = (1 << 41) - 1;

/// What one layer handles, and what a ruleset makes quiet.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Masks {
    pub fs: u32,
    pub net: u32,
    pub scope: u32,
    pub perm: u32,
}

impl Masks {
    /// Whether `self` and `other` have a bit in common.
    pub fn meets(&self, other: &Masks) -> bool {
        self.fs & other.fs != 0
            || self.net & other.net != 0
            || self.scope & other.scope != 0
            || self.perm & other.perm != 0
    }

    /// A request for file system accesses.
    pub const fn fs(fs: u32) -> Self {
        Masks {
            fs,
            net: 0,
            scope: 0,
            perm: 0,
        }
    }

    /// A request for network accesses.
    pub const fn net(net: u32) -> Self {
        Masks {
            fs: 0,
            net,
            scope: 0,
            perm: 0,
        }
    }

    /// A request for scopes.
    pub const fn scope(scope: u32) -> Self {
        Masks {
            fs: 0,
            net: 0,
            scope,
            perm: 0,
        }
    }

    /// A request for permissions.
    pub const fn perm(perm: u32) -> Self {
        Masks {
            fs: 0,
            net: 0,
            scope: 0,
            perm,
        }
    }
}

/// Every file system access, as a request: "handles any of them".
pub const ANY_FS: Masks = Masks::fs(u32::MAX);

/// What a rule grants in one layer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Grant {
    /// The accesses it allows.
    pub access: u32,
    /// Whether denials it is on the way of are not to be logged.
    pub quiet: bool,
}

/// What a file system rule is tied to: the node, whatever mount or name it
/// is reached by (see [`INode::node_identity`]).
pub type NodeKey = (usize, usize);

/// The key of `inode`, `None` for a node that cannot be named.
pub fn node_key(inode: &dyn INode) -> Option<NodeKey> {
    inode.node_identity()
}

/// What a ruleset holds before it is put on a thread.
#[derive(Default)]
struct RulesetInner {
    fs: BTreeMap<NodeKey, Grant>,
    net: BTreeMap<u16, Grant>,
    /// The nodes the fs rules are tied to, kept alive so that their keys
    /// cannot be given to another node while a rule names them.
    held: BTreeMap<NodeKey, Arc<dyn INode>>,
    ns_allowed: u64,
    ns_quiet: u64,
    caps_allowed: u64,
    caps_quiet: u64,
}

/// A ruleset, behind the descriptor `landlock_create_ruleset(2)` returns.
pub struct Ruleset {
    base: KObjectBase,
    handled: Masks,
    quiet: Masks,
    inner: Mutex<RulesetInner>,
    flags: Mutex<OpenFlags>,
}

impl_kobject!(Ruleset);

impl Ruleset {
    /// A ruleset handling `handled`, keeping quiet about `quiet` (already
    /// checked to be within `handled`).
    pub fn new(handled: Masks, quiet: Masks) -> LxResult<Arc<Self>> {
        if handled == Masks::default() {
            return Err(LxError::ENOMSG);
        }
        Ok(Arc::new(Ruleset {
            base: KObjectBase::new(),
            handled,
            quiet,
            inner: Mutex::new(RulesetInner::default()),
            flags: Mutex::new(OpenFlags::RDWR | OpenFlags::CLOEXEC),
        }))
    }

    /// What it handles.
    pub fn handled(&self) -> Masks {
        self.handled
    }

    /// What it keeps quiet about.
    pub fn quiet(&self) -> Masks {
        self.quiet
    }

    /// `landlock_append_fs_rule`: allow `access` beneath `inode` (a
    /// directory, or the file itself).
    pub fn add_fs_rule(
        &self,
        inode: Arc<dyn INode>,
        is_dir: bool,
        access: u32,
        quiet: bool,
    ) -> LxResult {
        if !is_dir && access & !access_fs::FILE != 0 {
            return Err(LxError::EINVAL);
        }
        // Relative to absolute: what the ruleset does not handle is allowed.
        let access = access | (access_fs::MASK & !(self.handled.fs | access_fs::INITIALLY_DENIED));
        let key = node_key(&*inode).ok_or(LxError::EBADFD)?;
        let mut inner = self.inner.lock();
        let grant = inner.fs.entry(key).or_default();
        grant.access |= access;
        grant.quiet |= quiet;
        inner.held.entry(key).or_insert(inode);
        Ok(())
    }

    /// `landlock_append_net_rule`.
    pub fn add_net_rule(&self, port: u16, access: u32, quiet: bool) -> LxResult {
        let access = access | (access_net::MASK & !self.handled.net);
        let mut inner = self.inner.lock();
        let grant = inner.net.entry(port).or_default();
        grant.access |= access;
        grant.quiet |= quiet;
        Ok(())
    }

    /// A namespace rule: `allowed`/`quiet` are `CLONE_NEW*` bits.
    pub fn add_ns_rule(&self, allowed: u64, quiet: u64) {
        let mut inner = self.inner.lock();
        inner.ns_allowed |= allowed & CLONE_NS_ALL;
        inner.ns_quiet |= quiet & CLONE_NS_ALL;
    }

    /// A capability rule: `allowed`/`quiet` are `1 << CAP_*` bits.
    pub fn add_cap_rule(&self, allowed: u64, quiet: u64) {
        let mut inner = self.inner.lock();
        inner.caps_allowed |= allowed & CAP_VALID_MASK;
        inner.caps_quiet |= quiet & CAP_VALID_MASK;
    }

    /// The layer this ruleset becomes on a thread: a copy, so that rules
    /// added later change nothing that was enforced.
    fn to_layer(&self, log: LogConfig) -> Layer {
        let inner = self.inner.lock();
        let mut handled = self.handled;
        if handled.fs != 0 {
            handled.fs |= access_fs::INITIALLY_DENIED;
        }
        Layer {
            id: next_domain_id(),
            handled,
            quiet: self.quiet,
            fs: inner.fs.clone(),
            net: inner.net.clone(),
            _held: inner.held.values().cloned().collect(),
            ns_allowed: inner.ns_allowed,
            ns_quiet: inner.ns_quiet,
            caps_allowed: inner.caps_allowed,
            caps_quiet: inner.caps_quiet,
            log,
            denials: AtomicU64::new(0),
            details: log::Details::of_current(),
            recorded: core::sync::atomic::AtomicBool::new(false),
        }
    }
}

#[async_trait]
impl FileLike for Ruleset {
    fn flags(&self) -> OpenFlags {
        *self.flags.lock()
    }

    fn link_name(&self) -> String {
        String::from("anon_inode:[landlock-ruleset]")
    }

    fn set_flags(&self, f: OpenFlags) -> LxResult {
        self.flags.lock().take_settable(f);
        Ok(())
    }

    async fn read(&self, _buf: &mut [u8]) -> LxResult<usize> {
        Err(LxError::EINVAL)
    }

    fn write(&self, _buf: &[u8]) -> LxResult<usize> {
        Err(LxError::EINVAL)
    }

    async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
        Err(LxError::EINVAL)
    }

    fn write_at(&self, _offset: u64, _buf: &[u8]) -> LxResult<usize> {
        Err(LxError::EINVAL)
    }

    fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: true,
            error: false,
            hangup: false,
        })
    }

    async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
        self.poll(events)
    }
}

/// What a layer was told about logging its denials.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LogConfig {
    /// Denials by the program that put the layer on: on unless
    /// `LOG_SAME_EXEC_OFF`.
    pub same_exec: bool,
    /// Denials after an `execve`: off unless `LOG_NEW_EXEC_ON`.
    pub new_exec: bool,
    /// Logging of this layer is off altogether (an ancestor asked for
    /// `LOG_SUBDOMAINS_OFF`, or both of the above are off).
    pub disabled: bool,
}

/// A layer: one `landlock_restrict_self(2)`, and the hierarchy node of the
/// domain it made. Two threads are "in the same domain at depth `i`" when
/// their domains hold the same layer (by address) there.
pub struct Layer {
    /// The domain's id, as audit names it.
    pub id: u64,
    pub handled: Masks,
    pub quiet: Masks,
    fs: BTreeMap<NodeKey, Grant>,
    net: BTreeMap<u16, Grant>,
    _held: Vec<Arc<dyn INode>>,
    ns_allowed: u64,
    ns_quiet: u64,
    caps_allowed: u64,
    caps_quiet: u64,
    pub log: LogConfig,
    /// How many denials were logged for it (`landlock_hierarchy::num_denials`).
    pub denials: AtomicU64,
    /// Who made it, for its audit record (`landlock_details`).
    pub details: log::Details,
    /// Its allocation record was written (`LANDLOCK_LOG_RECORDED`): its end
    /// is then written too.
    pub recorded: core::sync::atomic::AtomicBool,
}

impl Drop for Layer {
    /// `landlock_log_free_domain`: a domain that showed in the log says when
    /// it is gone.
    fn drop(&mut self) {
        log::freed(self);
    }
}

impl Layer {
    /// What its rule on `key` grants.
    pub fn fs_grant(&self, key: &NodeKey) -> Option<Grant> {
        self.fs.get(key).copied()
    }

    /// What its rule on `port` grants.
    pub fn net_grant(&self, port: u16) -> Option<Grant> {
        self.net.get(&port).copied()
    }

    /// Whether it lets a namespace of type `clone_bit` be created or
    /// entered.
    pub fn allows_ns(&self, clone_bit: u64) -> bool {
        self.handled.perm & permission::NAMESPACE_USE == 0 || self.ns_allowed & clone_bit != 0
    }

    /// Whether a denial of that namespace type is quiet.
    pub fn quiet_ns(&self, clone_bit: u64) -> bool {
        self.ns_quiet & clone_bit != 0
    }

    /// Whether it lets capability `cap` be used.
    pub fn allows_cap(&self, cap: usize) -> bool {
        self.handled.perm & permission::CAPABILITY_USE == 0
            || (cap < 64 && self.caps_allowed & (1 << cap) != 0)
    }

    /// Whether a denial of that capability is quiet.
    pub fn quiet_cap(&self, cap: usize) -> bool {
        cap < 64 && self.caps_quiet & (1 << cap) != 0
    }
}

/// Domain ids, as Linux hands them out: never 0, never reused.
fn next_domain_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0x1a2b_3c4d_5e00);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// A thread's domain: its layers, oldest first.
pub struct Domain {
    pub layers: Vec<Arc<Layer>>,
}

impl Drop for Domain {
    /// The youngest layer first, as `landlock_put_hierarchy` walks from the
    /// child up: a stack freed at once logs its deallocations innermost
    /// first.
    fn drop(&mut self) {
        while self.layers.pop().is_some() {}
    }
}

/// One unfulfilled access mask per layer, as a walk clears them
/// (`struct layer_masks`). The quiet bit says a quiet rule was on the way.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LayerMasks {
    pub access: [u32; MAX_LAYERS],
    pub quiet: [bool; MAX_LAYERS],
}

impl LayerMasks {
    /// Nothing left unfulfilled.
    pub fn allowed(&self) -> bool {
        self.access.iter().all(|a| *a == 0)
    }

    /// `scope_to_request`: keep only `request`, answering whether nothing
    /// is left.
    pub fn scope_to(&mut self, request: u32) -> bool {
        for a in self.access.iter_mut() {
            *a &= request;
        }
        self.allowed()
    }

    /// The youngest layer that still denies something, if any.
    pub fn youngest_denying(&self) -> Option<usize> {
        (0..MAX_LAYERS).rev().find(|i| self.access[*i] != 0)
    }
}

/// The kind of key a check is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    Fs,
    Net,
}

impl Domain {
    /// `landlock_merge_ruleset`: this domain with `ruleset` on top.
    pub fn with(parent: Option<&Domain>, ruleset: &Ruleset, log: LogConfig) -> LxResult<Domain> {
        let mut layers = parent.map_or_else(Vec::new, |d| d.layers.clone());
        if layers.len() >= MAX_LAYERS {
            return Err(LxError::E2BIG);
        }
        layers.push(Arc::new(ruleset.to_layer(log)));
        Ok(Domain { layers })
    }

    /// `landlock_get_applicable_subject`: the youngest layer handling any of
    /// `masks`.
    pub fn handles(&self, masks: Masks) -> Option<usize> {
        (0..self.layers.len())
            .rev()
            .find(|i| self.layers[*i].handled.meets(&masks))
    }

    /// The union of what all layers handle.
    pub fn union(&self) -> Masks {
        self.layers.iter().fold(Masks::default(), |a, l| Masks {
            fs: a.fs | l.handled.fs,
            net: a.net | l.handled.net,
            scope: a.scope | l.handled.scope,
            perm: a.perm | l.handled.perm,
        })
    }

    /// `landlock_init_layer_masks`: for each layer, the part of `request` it
    /// handles. Answers the union of those.
    pub fn init_masks(&self, request: u32, kind: KeyKind, masks: &mut LayerMasks) -> u32 {
        *masks = LayerMasks::default();
        let mut handled = 0;
        if request == 0 {
            return 0;
        }
        for (i, l) in self.layers.iter().enumerate() {
            let h = match kind {
                KeyKind::Fs => l.handled.fs,
                KeyKind::Net => l.handled.net,
            };
            masks.access[i] = request & h;
            handled |= masks.access[i];
        }
        handled
    }

    /// `landlock_unmask_layers` for the fs rules on `key`: clear what each
    /// layer's rule there grants. Answers whether nothing is left, and
    /// `false` when no layer has a rule there.
    pub fn unmask_fs(&self, key: &NodeKey, masks: &mut LayerMasks) -> bool {
        let mut any = false;
        for (i, l) in self.layers.iter().enumerate() {
            if let Some(g) = l.fs.get(key) {
                any = true;
                masks.access[i] &= !g.access;
                masks.quiet[i] |= g.quiet;
            }
        }
        any && masks.allowed()
    }

    /// The same for the net rules on `port`.
    pub fn unmask_net(&self, port: u16, masks: &mut LayerMasks) -> bool {
        let mut any = false;
        for (i, l) in self.layers.iter().enumerate() {
            if let Some(g) = l.net.get(&port) {
                any = true;
                masks.access[i] &= !g.access;
                masks.quiet[i] |= g.quiet;
            }
        }
        any && masks.allowed()
    }

    /// Whether a layer handles any fs rule key at all (cheap test before a
    /// walk).
    pub fn any_fs_rule(&self) -> bool {
        self.layers.iter().any(|l| !l.fs.is_empty())
    }
}

/// `domain_scope_le`: whether `child` is `parent`'s domain or nested in it
/// (a thread with no domain is the widest one).
pub fn scope_le(parent: Option<&Domain>, child: Option<&Domain>) -> bool {
    let Some(parent) = parent else { return true };
    let Some(child) = child else { return false };
    let n = parent.layers.len();
    child.layers.len() >= n && Arc::ptr_eq(&child.layers[n - 1], &parent.layers[n - 1])
}

/// `domain_is_scoped`: whether `client` may not reach `server` for `scope`,
/// because a layer of `client` that scopes it is not one `server` is in.
pub fn is_scoped(client: &Domain, server: Option<&Domain>, scope: u32) -> bool {
    let server_layers: &[Arc<Layer>] = server.map_or(&[], |s| &s.layers);
    for (i, l) in client.layers.iter().enumerate().rev() {
        if l.handled.scope & scope == 0 {
            continue;
        }
        return match server_layers.get(i) {
            Some(s) => !Arc::ptr_eq(s, l),
            None => true,
        };
    }
    false
}

/// What a thread holds of Landlock: its domain and its logging state
/// (`struct landlock_cred_security`).
#[derive(Clone, Default)]
pub struct Subject {
    pub domain: Option<Arc<Domain>>,
    /// `LOG_SUBDOMAINS_OFF` was asked: new layers are not logged.
    pub log_subdomains_off: bool,
    /// The layers put on by the program now running (one bit each): what
    /// `LOG_SAME_EXEC_OFF` and `LOG_NEW_EXEC_ON` are measured against.
    pub domain_exec: u16,
}

impl Subject {
    /// Whether it is in a domain at all.
    pub fn is_on(&self) -> bool {
        self.domain.is_some()
    }

    /// The domain, if any layer of it handles any of `masks`, and the
    /// youngest such layer.
    pub fn applicable(&self, masks: Masks) -> Option<(&Arc<Domain>, usize)> {
        let d = self.domain.as_ref()?;
        d.handles(masks).map(|l| (d, l))
    }

    /// What `execve` makes of it: the layers belong to no program now.
    pub fn exec(&mut self) {
        self.domain_exec = 0;
    }
}

/// Whether a denial by layer `layer` of `subject` is to be logged, by the
/// rules of `LOG_SAME_EXEC_OFF`, `LOG_NEW_EXEC_ON` and `LOG_SUBDOMAINS_OFF`.
pub fn log_wanted(subject: &Subject, layer: usize) -> bool {
    let Some(d) = subject.domain.as_ref() else {
        return false;
    };
    let Some(l) = d.layers.get(layer) else {
        return false;
    };
    if l.log.disabled {
        return false;
    }
    if subject.domain_exec & (1 << layer) != 0 {
        l.log.same_exec
    } else {
        l.log.new_exec
    }
}

/// The Landlock subject of the calling thread, when it has a domain. Takes
/// no lock for a thread that has none.
pub fn current() -> Option<Subject> {
    let thread = kernel_hal::thread::get_current_thread()?
        .downcast::<zircon_object::task::Thread>()
        .ok()?;
    use crate::thread::ThreadExt;
    thread.linux_ext()?.landlock_subject()
}

/// The koid of the calling process, 0 outside one.
pub fn current_pid() -> u64 {
    kernel_hal::thread::get_current_thread()
        .and_then(|t| t.downcast::<zircon_object::task::Thread>().ok())
        .map_or(0, |t| t.proc().id())
}

/// The domain of `thread`, for the checks that compare two of them.
pub fn domain_of(thread: &zircon_object::task::Thread) -> Option<Arc<Domain>> {
    use crate::thread::ThreadExt;
    thread.linux_ext()?.landlock_subject()?.domain
}

/// The domain of the process `proc`: that of its first live thread, which
/// is what `kill(2)` of a pid reaches.
pub fn domain_of_process(proc: &zircon_object::task::Process) -> Option<Arc<Domain>> {
    proc.threads().iter().find_map(|t| domain_of(t))
}

/// `hook_ptrace_access_check`: whether the calling thread's domain lets it
/// reach `target` (trace it, read its `/proc/<pid>/` innards, its memory),
/// asked by every `ptrace_may_access` of a process not the caller's own.
pub fn may_ptrace_process(target: &zircon_object::task::Process) -> bool {
    let Some(sub) = current() else { return true };
    let tracee = domain_of_process(target);
    if may_ptrace(sub.domain.as_deref(), tracee.as_deref()) {
        return true;
    }
    let (opid, ocomm) = pid_comm(target);
    log::denied_scope(&sub, log::Request::Ptrace { opid, ocomm });
    false
}

/// A process's pid and name, as a record names the other side.
pub fn pid_comm(proc: &zircon_object::task::Process) -> (u64, String) {
    let comm = proc
        .threads()
        .first()
        .map(|t| crate::fs::thread_comm_unlocked(proc, t))
        .unwrap_or_default();
    (proc.id(), comm)
}

/// The Landlock subject of the process `proc` (its first thread in one).
pub fn subject_of_process(proc: &zircon_object::task::Process) -> Option<Subject> {
    use crate::thread::ThreadExt;
    proc.threads()
        .iter()
        .find_map(|t| t.linux_ext().and_then(|e| e.landlock_subject()))
}

/// `hook_ptrace_traceme`: whether `parent` may become the tracer of the
/// calling thread.
pub fn may_be_traced_by(parent: &zircon_object::task::Process) -> bool {
    let Some(tracer) = subject_of_process(parent) else {
        return true;
    };
    if tracer.domain.is_none() {
        return true;
    }
    let me = current().and_then(|s| s.domain);
    if may_ptrace(tracer.domain.as_deref(), me.as_deref()) {
        return true;
    }
    let me_proc = kernel_hal::thread::get_current_thread()
        .and_then(|t| t.downcast::<zircon_object::task::Thread>().ok())
        .map(|t| t.proc().clone());
    if let Some(p) = me_proc {
        let (opid, ocomm) = pid_comm(&p);
        log::denied_scope(&tracer, log::Request::Ptrace { opid, ocomm });
    }
    false
}

/// `hook_task_kill` / `hook_file_send_sigiotask`: whether `subject` may
/// signal `target` (a process not its own), logging the refusal.
pub fn may_signal(subject: &Subject, target: &zircon_object::task::Process) -> bool {
    let Some(d) = subject.domain.as_ref() else {
        return true;
    };
    let other = domain_of_process(target);
    if !is_scoped(d, other.as_deref(), scope::SIGNAL) {
        return true;
    }
    let (opid, ocomm) = pid_comm(target);
    log::denied_scope(subject, log::Request::Signal { opid, ocomm });
    false
}

/// `check_cap`: whether the calling thread's domain lets it use
/// capability `cap` (`LANDLOCK_PERMISSION_CAPABILITY_USE`). Asked only of a
/// capability the credentials already grant, as `security_capable` runs
/// after `cap_capable`.
pub fn cap_allowed(cap: u32) -> bool {
    cap_allowed_as(cap, true)
}

/// [`cap_allowed`] for a check made with `CAP_OPT_NOAUDIT`: refused alike,
/// but never logged (`ns_capable_noaudit`, a probe that only chooses what to
/// show).
pub fn cap_allowed_noaudit(cap: u32) -> bool {
    cap_allowed_as(cap, false)
}

fn cap_allowed_as(cap: u32, audit: bool) -> bool {
    let Some(sub) = current() else { return true };
    let Some(d) = sub.domain.as_ref() else {
        return true;
    };
    for (i, l) in d.layers.iter().enumerate().rev() {
        if !l.allows_cap(cap as usize) {
            if !audit {
                return false;
            }
            log::denied(
                &sub,
                i,
                l.quiet_cap(cap as usize),
                log::Request::Capability(cap),
            );
            return false;
        }
    }
    true
}

/// `check_ns_type`: `EPERM` when the calling thread's domain does not let
/// it create or enter a namespace of the type `clone_bit` (`CLONE_NEW*`).
pub fn check_ns(clone_bit: u64) -> LxResult<()> {
    check_ns_as(clone_bit, None)
}

/// [`check_ns`] for entering a namespace whose id is `ns_id` (`setns`), or
/// creating one (`None`).
pub fn check_ns_as(clone_bit: u64, ns_id: Option<u64>) -> LxResult<()> {
    let Some(sub) = current() else { return Ok(()) };
    let Some(d) = sub.domain.as_ref() else {
        return Ok(());
    };
    for (i, l) in d.layers.iter().enumerate().rev() {
        if !l.allows_ns(clone_bit) {
            let req = match ns_id {
                Some(id) => log::Request::NsEnter {
                    ns_type: clone_bit,
                    ns_id: id,
                },
                None => log::Request::NsCreate {
                    ns_type: clone_bit,
                    ns_id: log::new_ns_id(),
                },
            };
            log::denied(&sub, i, l.quiet_ns(clone_bit), req);
            return Err(LxError::EPERM);
        }
    }
    Ok(())
}

/// [`check_ns`] for every namespace type in `flags` (`CLONE_NEW*` bits).
pub fn check_ns_flags(flags: u64) -> LxResult<()> {
    let mut rest = flags & CLONE_NS_ALL;
    while rest != 0 {
        let bit = rest.isolate_lowest_one();
        check_ns(bit)?;
        rest &= !bit;
    }
    Ok(())
}

/// `domain_ptrace`: whether `tracer` may trace `tracee`.
pub fn may_ptrace(tracer: Option<&Domain>, tracee: Option<&Domain>) -> bool {
    scope_le(tracer, tracee)
}

#[cfg(test)]
mod tests;
