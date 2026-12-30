//! Control groups, version 2 (`Documentation/admin-guide/cgroup-v2.rst`).
//!
//! One hierarchy for the whole machine, as Linux's default one: a tree of
//! [`Cgroup`]s whose root every process starts in. A process is in exactly
//! one cgroup ([`Link`], kept in its `LinuxProcess`); a fork puts the child
//! where its parent is, or where `clone3(CLONE_INTO_CGROUP)` says. What a
//! cgroup holds and what the files of `cgroupfs` show of it is here; the
//! files themselves are [`crate::fs::cgroupfs`].
//!
//! The controllers offered are `cpuset`, `cpu`, `memory` and `pids`. `pids`
//! is enforced at `fork`; the freezer (`cgroup.freeze`) parks the member
//! threads on their way back to user mode ([`freezer`]); `cgroup.kill` sends
//! `SIGKILL` to the subtree. `memory.*` and `cpu.*` keep what is written and
//! report usage (`memory.current` is the resident memory of the members,
//! `cpu.stat` their CPU time); their limits are not enforced.
//!
//! Cost when nobody uses it: every process is in the root, the root keeps no
//! list of its members, and a fork into the root takes no lock here.

pub mod control;
pub mod freezer;
pub mod ns;

use crate::error::{LxError, LxResult};
use crate::process::ProcessExt;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use lock::Mutex;
use zircon_object::object::{KernelObject, KoID};
use zircon_object::task::Process;

bitflags::bitflags! {
    /// The controllers, as `cgroup.controllers` and `cgroup.subtree_control`
    /// name them.
    #[derive(Default)]
    pub struct Controllers: u8 {
        const CPUSET = 1 << 0;
        const CPU = 1 << 1;
        const MEMORY = 1 << 2;
        const PIDS = 1 << 3;
    }
}

/// Every controller with its name, in the order Linux lists them.
pub const CONTROLLER_NAMES: [(Controllers, &str); 4] = [
    (Controllers::CPUSET, "cpuset"),
    (Controllers::CPU, "cpu"),
    (Controllers::MEMORY, "memory"),
    (Controllers::PIDS, "pids"),
];

impl Controllers {
    /// The names, space separated, as the two files show them.
    pub fn names(self) -> String {
        let mut out = String::new();
        for (c, name) in CONTROLLER_NAMES {
            if self.contains(c) {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(name);
            }
        }
        out
    }

    /// The controller called `name`.
    pub fn by_name(name: &str) -> Option<Self> {
        CONTROLLER_NAMES
            .iter()
            .find(|(_, n)| *n == name)
            .map(|(c, _)| *c)
    }
}

/// The page size memory limits are rounded down to.
pub const PAGE: usize = kernel_hal::PAGE_SIZE;

/// `PID_MAX_LIMIT`: the most `pids.max` takes.
pub const PIDS_MAX_LIMIT: u64 = 4 * 1024 * 1024;

/// Files that tell their readers of a change (`cgroup_file_notify`): a
/// counter each, which a poller compares against what it last read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Notifying {
    Events = 0,
    PidsEvents = 1,
    PidsEventsLocal = 2,
    MemoryEvents = 3,
}

/// How many [`Notifying`] files there are.
pub const NOTIFYING: usize = 4;

/// The `pids` controller's state of one cgroup.
#[derive(Default, Clone)]
pub struct Pids {
    /// `pids.max`, `None` for `max`.
    pub max: Option<u64>,
    /// `pids.peak`.
    pub peak: u64,
    /// `pids.events`: forks refused here or below.
    pub events: u64,
    /// `pids.events.local`: forks refused for this cgroup's own limit.
    pub events_local: u64,
}

/// What the `memory` controller keeps of one cgroup.
#[derive(Clone, Default)]
pub struct Memory {
    pub max: Option<u64>,
    pub high: Option<u64>,
    pub low: u64,
    pub min: u64,
    pub swap_max: Option<u64>,
    pub oom_group: bool,
    pub peak: u64,
}

/// What the `cpu` controller keeps of one cgroup.
#[derive(Clone)]
pub struct Cpu {
    pub weight: u64,
    /// `cpu.max`: the quota (`None` for `max`) and the period, in µs.
    pub max: (Option<u64>, u64),
    pub burst: u64,
    pub idle: bool,
}

impl Default for Cpu {
    fn default() -> Self {
        Cpu {
            weight: 100,
            max: (None, 100_000),
            burst: 0,
            idle: false,
        }
    }
}

/// The mode and owner a file or directory of the cgroup was given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attr {
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
}

/// What can change about a cgroup, under its lock.
pub struct State {
    pub children: BTreeMap<String, Arc<Cgroup>>,
    /// `cgroup.subtree_control`.
    pub subtree_control: Controllers,
    /// The member processes, by pid. The root keeps none ([`Cgroup::procs`]).
    pub procs: BTreeMap<KoID, Weak<Process>>,
    /// Live member processes in this cgroup and every one below it: what
    /// `populated` and `pids.current` say.
    pub nr_procs: u64,
    /// `cgroup.freeze` as written here.
    pub freeze: bool,
    /// The freeze in effect here: this one's or an ancestor's.
    pub effective_freeze: bool,
    /// What `cgroup.events` said last time it changed.
    pub shown: (bool, bool),
    pub max_descendants: Option<u64>,
    pub max_depth: Option<u64>,
    pub pids: Pids,
    pub memory: Memory,
    pub cpu: Cpu,
    /// `cpuset.cpus` and `cpuset.mems` as written (`None`: not set).
    pub cpuset: (Option<String>, Option<String>),
    /// CPU time of processes that left this cgroup, nanoseconds (user,
    /// system), counted here and not below.
    pub cpu_base: (u64, u64),
    /// The directory's own mode and owner.
    pub dir: Attr,
    /// Who owns its files as they were made (`cgroup_kn_set_ugid`): the
    /// interface files at `[0]`, each controller's (by its place in
    /// [`CONTROLLER_NAMES`]) after it; and what `chmod`/`chown` changed of
    /// each file since.
    pub owners: [(u32, u32); 5],
    pub file_attrs: BTreeMap<&'static str, Attr>,
    pub xattrs: BTreeMap<String, Vec<u8>>,
}

/// One control group.
pub struct Cgroup {
    /// Its number: the directory's inode is derived from it.
    pub id: u64,
    pub name: String,
    pub parent: Option<Arc<Cgroup>>,
    pub depth: u32,
    removed: AtomicBool,
    seq: [AtomicU64; NOTIFYING],
    pub st: Mutex<State>,
}

/// Taken by every change that looks at more than one cgroup: the tree's
/// shape, membership, the counts up a chain. Before any `st`.
static TREE: Mutex<()> = Mutex::new(());

static NEXT_ID: AtomicU64 = AtomicU64::new(2);

lazy_static::lazy_static! {
    static ref ROOT: Arc<Cgroup> = Cgroup::new_node(1, String::new(), None, Attr {
        mode: 0o755,
        uid: 0,
        gid: 0,
    });
}

/// The root of the hierarchy.
pub fn root() -> Arc<Cgroup> {
    ROOT.clone()
}

/// Whether nsdelegate is in effect (`CGRP_ROOT_NS_DELEGATE`).
static NS_DELEGATE: AtomicBool = AtomicBool::new(false);

/// See [`NS_DELEGATE`].
pub fn nsdelegate() -> bool {
    NS_DELEGATE.load(Ordering::Relaxed)
}

/// A mount from the initial cgroup namespace sets the hierarchy's flags
/// (`apply_cgroup_root_flags`).
pub fn set_nsdelegate(on: bool) {
    NS_DELEGATE.store(on, Ordering::Relaxed)
}

impl Cgroup {
    fn new_node(id: u64, name: String, parent: Option<Arc<Cgroup>>, dir: Attr) -> Arc<Cgroup> {
        let depth = parent.as_ref().map_or(0, |p| p.depth + 1);
        Arc::new(Cgroup {
            id,
            name,
            parent,
            depth,
            removed: AtomicBool::new(false),
            seq: Default::default(),
            st: Mutex::new(State {
                children: BTreeMap::new(),
                subtree_control: Controllers::empty(),
                procs: BTreeMap::new(),
                nr_procs: 0,
                freeze: false,
                effective_freeze: false,
                shown: (false, false),
                max_descendants: None,
                max_depth: None,
                pids: Pids::default(),
                memory: Memory::default(),
                cpu: Cpu::default(),
                cpuset: (None, None),
                cpu_base: (0, 0),
                dir,
                owners: [(dir.uid, dir.gid); 5],
                file_attrs: BTreeMap::new(),
                xattrs: BTreeMap::new(),
            }),
        })
    }

    pub fn is_root(&self) -> bool {
        self.parent.is_none()
    }

    /// `rmdir` took it away.
    pub fn is_removed(&self) -> bool {
        self.removed.load(Ordering::Acquire)
    }

    /// The controllers its files are for: the ones its parent hands down.
    pub fn controllers(&self) -> Controllers {
        match &self.parent {
            Some(p) => p.st.lock().subtree_control,
            None => Controllers::all(),
        }
    }

    /// Whether `ancestor` is it or above it.
    pub fn is_descendant_of(self: &Arc<Self>, ancestor: &Arc<Cgroup>) -> bool {
        let mut at = Some(self.clone());
        while let Some(cg) = at {
            if Arc::ptr_eq(&cg, ancestor) {
                return true;
            }
            at = cg.parent.clone();
        }
        false
    }

    /// Its path from the root of the hierarchy: `/`, `/a/b`.
    pub fn path(self: &Arc<Self>) -> String {
        let mut names = Vec::new();
        let mut at = Some(self.clone());
        while let Some(cg) = at {
            if !cg.is_root() {
                names.push(cg.name.clone());
            }
            at = cg.parent.clone();
        }
        if names.is_empty() {
            return String::from("/");
        }
        let mut out = String::new();
        for n in names.iter().rev() {
            out.push('/');
            out.push_str(n);
        }
        out
    }

    /// Its path as seen from `from` (`kernfs_path_from_node`): down from
    /// it, or up with `..` to the nearest common ancestor and down again.
    pub fn path_from(self: &Arc<Self>, from: &Arc<Cgroup>) -> String {
        let chain = |cg: &Arc<Cgroup>| {
            let mut v = Vec::new();
            let mut at = Some(cg.clone());
            while let Some(c) = at {
                at = c.parent.clone();
                v.push(c);
            }
            v.reverse();
            v
        };
        let to = chain(self);
        let fr = chain(from);
        let mut common = 0;
        while common < to.len() && common < fr.len() && Arc::ptr_eq(&to[common], &fr[common]) {
            common += 1;
        }
        let mut out = String::new();
        for _ in common..fr.len() {
            out.push_str("/..");
        }
        for cg in &to[common..] {
            out.push('/');
            out.push_str(&cg.name);
        }
        if out.is_empty() {
            out.push('/');
        }
        out
    }

    /// The change counter of `file`.
    pub fn seq(&self, file: Notifying) -> u64 {
        self.seq[file as usize].load(Ordering::Acquire)
    }

    /// Tell the readers of `file` that it changed: a poller sees `POLLPRI`
    /// and an inotify watch `IN_MODIFY`. Never under a cgroup lock.
    pub fn notify(&self, file: Notifying) {
        self.seq[file as usize].fetch_add(1, Ordering::AcqRel);
        crate::fs::cgroupfs::notified(self, file);
    }

    /// Its live member processes, the root's too (found by asking every
    /// process where it is).
    pub fn procs(self: &Arc<Self>) -> Vec<Arc<Process>> {
        if self.is_root() {
            return crate::process::live_processes()
                .into_iter()
                .filter(|p| {
                    p.try_linux()
                        .is_some_and(|lp| lp.cgroup_link().is_member_of(self))
                })
                .collect();
        }
        self.st
            .lock()
            .procs
            .values()
            .filter_map(|w| w.upgrade())
            .collect()
    }

    /// The live member processes of it and every cgroup below.
    pub fn subtree_procs(self: &Arc<Self>) -> Vec<Arc<Process>> {
        let mut out = Vec::new();
        for cg in self.subtree() {
            out.extend(cg.procs());
        }
        out
    }

    /// It and every cgroup below, parents first.
    pub fn subtree(self: &Arc<Self>) -> Vec<Arc<Cgroup>> {
        let mut out = alloc::vec![self.clone()];
        let mut i = 0;
        while i < out.len() {
            let kids: Vec<Arc<Cgroup>> = out[i].st.lock().children.values().cloned().collect();
            out.extend(kids);
            i += 1;
        }
        out
    }

    /// Its cgroups below, not counting itself.
    pub fn nr_descendants(self: &Arc<Self>) -> u64 {
        self.subtree().len() as u64 - 1
    }

    /// The child called `name`.
    pub fn child(&self, name: &str) -> Option<Arc<Cgroup>> {
        self.st.lock().children.get(name).cloned()
    }

    /// `mkdir`: a child called `name`, owned by `owner` with mode `mode`.
    /// `EAGAIN` past a `cgroup.max.descendants` or `cgroup.max.depth` of an
    /// ancestor (`cgroup_check_hierarchy_limits`).
    pub fn mkdir(
        self: &Arc<Self>,
        name: &str,
        mode: u16,
        owner: (u32, u32),
    ) -> LxResult<Arc<Cgroup>> {
        if name.contains('\n') {
            return Err(LxError::EINVAL);
        }
        let _tree = TREE.lock();
        if self.is_removed() {
            return Err(LxError::ENOENT);
        }
        let mut at = Some(self.clone());
        let mut levels = 1u64;
        while let Some(cg) = at {
            let (max_desc, max_depth) = {
                let st = cg.st.lock();
                (st.max_descendants, st.max_depth)
            };
            if max_depth.is_some_and(|m| levels > m) {
                return Err(LxError::EAGAIN);
            }
            if max_desc.is_some_and(|m| cg.nr_descendants() >= m) {
                return Err(LxError::EAGAIN);
            }
            levels += 1;
            at = cg.parent.clone();
        }
        let mut st = self.st.lock();
        if st.children.contains_key(name) {
            return Err(LxError::EEXIST);
        }
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let child = Cgroup::new_node(
            id,
            String::from(name),
            Some(self.clone()),
            Attr {
                mode: mode & 0o7777,
                uid: owner.0,
                gid: owner.1,
            },
        );
        {
            let mut cs = child.st.lock();
            cs.effective_freeze = st.effective_freeze;
            cs.shown = (false, st.effective_freeze);
        }
        st.children.insert(String::from(name), child.clone());
        Ok(child)
    }

    /// `rmdir` of the child `name`: `EBUSY` while it has children or
    /// members (`cgroup_destroy_locked`). What its processes used of the CPU
    /// stays counted in this one.
    pub fn rmdir(self: &Arc<Self>, name: &str) -> LxResult<()> {
        let _tree = TREE.lock();
        let child = self
            .st
            .lock()
            .children
            .get(name)
            .cloned()
            .ok_or(LxError::ENOENT)?;
        {
            let cs = child.st.lock();
            if !cs.children.is_empty() || cs.nr_procs != 0 {
                return Err(LxError::EBUSY);
            }
        }
        let base = child.st.lock().cpu_base;
        child.removed.store(true, Ordering::Release);
        let mut st = self.st.lock();
        st.children.remove(name);
        st.cpu_base.0 += base.0;
        st.cpu_base.1 += base.1;
        Ok(())
    }

    /// CPU time of it and everything below: `usage`, `user`, `system`, in
    /// nanoseconds.
    pub fn cpu_usage(self: &Arc<Self>) -> (u64, u64) {
        let mut total = (0u64, 0u64);
        for cg in self.subtree() {
            let base = cg.st.lock().cpu_base;
            total.0 += base.0;
            total.1 += base.1;
            for p in cg.procs() {
                let (u, s) = p.cpu_time_ns();
                if let Some(lp) = p.try_linux() {
                    let (mu, ms) = lp.cgroup_link().cpu_mark();
                    total.0 += u.saturating_sub(mu);
                    total.1 += s.saturating_sub(ms);
                }
            }
        }
        total
    }

    /// Memory charged to it and below, bytes: what each process made
    /// resident while it was here (`mem_cgroup_charge`: a page stays with
    /// the cgroup it was faulted in, and one removed hands its charges to
    /// its parent). Of a process that went elsewhere, what it had made here
    /// is still here, as long as it lives and keeps that much resident.
    pub fn memory_current(self: &Arc<Self>) -> u64 {
        let mut seen: Vec<usize> = Vec::new();
        let mut total = 0u64;
        for p in crate::process::live_processes() {
            let Some(lp) = p.try_linux() else {
                continue;
            };
            let link = lp.cgroup_link();
            let here = link.cgroup().is_descendant_of(self);
            let charges = link.mem_charges.lock().clone();
            if !here && !charges.iter().any(|(c, _)| c.is_descendant_of(self)) {
                continue;
            }
            let vmar = p.vmar();
            let key = Arc::as_ptr(&vmar) as usize;
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            let rss = vmar.resident_bytes() as u64;
            let own = rss.saturating_sub(*link.mem_mark.lock());
            if here {
                total += own;
            }
            // What it keeps resident bounds what it can still be charged
            // for; the newest charges go first.
            let mut left = rss.saturating_sub(own);
            for (c, bytes) in charges.iter().rev() {
                let b = (*bytes).min(left);
                left -= b;
                if c.is_descendant_of(self) {
                    total += b;
                }
            }
        }
        let mut st = self.st.lock();
        st.memory.peak = st.memory.peak.max(total);
        total
    }

    /// `populated` and `frozen` of `cgroup.events` now.
    pub fn events_now(self: &Arc<Self>) -> (bool, bool) {
        let (populated, effective) = {
            let st = self.st.lock();
            (st.nr_procs > 0, st.effective_freeze)
        };
        let frozen = effective && self.subtree_procs().iter().all(freezer::settled);
        (populated, frozen)
    }

    /// Look at `cgroup.events` again, and tell its readers if it changed.
    pub fn refresh_events(self: &Arc<Self>) {
        if self.is_root() {
            return;
        }
        let now = self.events_now();
        let changed = {
            let mut st = self.st.lock();
            let changed = st.shown != now;
            st.shown = now;
            changed
        };
        if changed {
            self.notify(Notifying::Events);
        }
    }

    /// [`Self::refresh_events`] for it and every ancestor.
    pub fn refresh_up(self: &Arc<Self>) {
        let mut at = Some(self.clone());
        while let Some(cg) = at {
            cg.refresh_events();
            at = cg.parent.clone();
        }
    }
}

/// Add `delta` live processes to the counts of `cg` and its ancestors.
/// Under [`TREE`].
fn count_procs(cg: &Arc<Cgroup>, delta: i64) {
    let mut at = Some(cg.clone());
    while let Some(c) = at {
        if !c.is_root() {
            let mut st = c.st.lock();
            st.nr_procs = (st.nr_procs as i64 + delta).max(0) as u64;
            if delta > 0 && c.pids_enabled() {
                st.pids.peak = st.pids.peak.max(st.nr_procs);
            }
        }
        at = c.parent.clone();
    }
}

impl Cgroup {
    /// Whether the `pids` controller is enabled for it (its parent hands it
    /// down; never the root).
    pub fn pids_enabled(&self) -> bool {
        match &self.parent {
            Some(p) => p.st.lock().subtree_control.contains(Controllers::PIDS),
            None => false,
        }
    }
}

/// Where a process is: what `LinuxProcess` keeps.
pub struct Link {
    cg: Mutex<Arc<Cgroup>>,
    /// Counted among `cg`'s members (a non-root one); cleared at its exit.
    member: AtomicBool,
    /// Its threads park on their way to user mode ([`freezer`]).
    frozen: AtomicBool,
    /// A fatal signal came while frozen: let it run to die of it.
    thaw_to_die: AtomicBool,
    /// Its CPU time (user, system) when it came to `cg`.
    mark: Mutex<(u64, u64)>,
    /// Its resident bytes when it came to `cg`.
    mem_mark: Mutex<u64>,
    /// What it made resident in the cgroups it left, oldest first.
    mem_charges: Mutex<Vec<(Arc<Cgroup>, u64)>>,
}

impl Default for Link {
    fn default() -> Self {
        Link::at(root())
    }
}

impl Link {
    fn at(cg: Arc<Cgroup>) -> Self {
        Link {
            cg: Mutex::new(cg),
            member: AtomicBool::new(false),
            frozen: AtomicBool::new(false),
            thaw_to_die: AtomicBool::new(false),
            mark: Mutex::new((0, 0)),
            mem_mark: Mutex::new(0),
            mem_charges: Mutex::new(Vec::new()),
        }
    }

    /// A child's, where its parent is until [`ForkCharge::commit`] says.
    pub fn forked(parent: &Link) -> Self {
        Link::at(parent.cgroup())
    }

    /// Its cgroup (the one it died in, for a zombie).
    pub fn cgroup(&self) -> Arc<Cgroup> {
        self.cg.lock().clone()
    }

    /// Whether it is a live member of `cg`.
    pub fn is_member_of(&self, cg: &Arc<Cgroup>) -> bool {
        let at = self.cg.lock();
        Arc::ptr_eq(&at, cg) && (cg.is_root() || self.member.load(Ordering::Acquire))
    }

    pub fn cpu_mark(&self) -> (u64, u64) {
        *self.mark.lock()
    }

    /// Whether its threads must park (the freezer).
    pub fn is_frozen(&self) -> bool {
        self.frozen.load(Ordering::Acquire) && !self.thaw_to_die.load(Ordering::Acquire)
    }

    pub(crate) fn frozen_flag(&self) -> &AtomicBool {
        &self.frozen
    }

    pub(crate) fn thaw_to_die_flag(&self) -> &AtomicBool {
        &self.thaw_to_die
    }
}

/// The cgroup a fork was counted in until the child is there
/// ([`charge_fork`]).
pub struct ForkCharge {
    target: Arc<Cgroup>,
    /// Counted among the target's processes (any but the root).
    charged: bool,
    committed: bool,
}

/// Count a child about to be forked by `parent` into `into` (its own cgroup
/// when `None`): `EAGAIN` past a `pids.max` there or above (`pids_can_fork`),
/// with the refusal counted in `pids.events`.
pub fn charge_fork(parent: &Process, into: Option<Arc<Cgroup>>) -> LxResult<ForkCharge> {
    let target = match into {
        Some(cg) => cg,
        None => match parent.try_linux() {
            Some(lp) => lp.cgroup_link().cgroup(),
            None => root(),
        },
    };
    if target.is_root() {
        return Ok(ForkCharge {
            target,
            charged: false,
            committed: false,
        });
    }
    let mut refused: Option<Arc<Cgroup>> = None;
    {
        let _tree = TREE.lock();
        if target.is_removed() {
            return Err(LxError::ENOENT);
        }
        // `pids_try_charge`: up from the target, each count one more, each
        // limit asked as it comes; the peak of those passed is moved.
        let mut at = Some(target.clone());
        while let Some(cg) = at {
            if cg.is_root() {
                break;
            }
            if cg.pids_enabled() {
                let mut st = cg.st.lock();
                let next = st.nr_procs + 1;
                if st.pids.max.is_some_and(|m| next > m) {
                    drop(st);
                    refused = Some(cg.clone());
                    break;
                }
                st.pids.peak = st.pids.peak.max(next);
            }
            at = cg.parent.clone();
        }
        if refused.is_none() {
            count_procs(&target, 1);
        }
    }
    if let Some(over) = refused {
        pids_refused(&over);
        return Err(LxError::EAGAIN);
    }
    Ok(ForkCharge {
        target,
        charged: true,
        committed: false,
    })
}

/// `pids_event`: a fork refused for `over`'s limit.
fn pids_refused(over: &Arc<Cgroup>) {
    over.st.lock().pids.events_local += 1;
    over.notify(Notifying::PidsEventsLocal);
    let mut at = Some(over.clone());
    while let Some(cg) = at {
        if cg.is_root() {
            break;
        }
        cg.st.lock().pids.events += 1;
        cg.notify(Notifying::PidsEvents);
        at = cg.parent.clone();
    }
}

impl ForkCharge {
    /// The cgroup the child goes to.
    pub fn target(&self) -> &Arc<Cgroup> {
        &self.target
    }

    /// The child is made: it is a member of the cgroup it was counted in.
    pub fn commit(mut self, child: &Arc<Process>) {
        self.committed = true;
        let Some(lp) = child.try_linux() else {
            return;
        };
        let link = lp.cgroup_link();
        let target = self.target.clone();
        {
            let _tree = TREE.lock();
            *link.cg.lock() = target.clone();
            *link.mark.lock() = (0, 0);
            if !self.charged {
                return;
            }
            link.member.store(true, Ordering::Release);
            let mut st = target.st.lock();
            st.procs.insert(child.id(), Arc::downgrade(child));
            link.frozen.store(st.effective_freeze, Ordering::Release);
        }
        target.refresh_up();
    }
}

impl Drop for ForkCharge {
    fn drop(&mut self) {
        if self.committed || !self.charged {
            return;
        }
        let _tree = TREE.lock();
        count_procs(&self.target, -1);
    }
}

/// A process died: it leaves its cgroup's members (but stays shown in it,
/// as `/proc/<pid>/cgroup` of a zombie does), and what it used of the CPU
/// stays counted there.
pub fn exited(proc: &Process) {
    let Some(lp) = proc.try_linux() else {
        return;
    };
    let link = lp.cgroup_link();
    let cg = {
        let _tree = TREE.lock();
        if !link.member.swap(false, Ordering::AcqRel) {
            return;
        }
        let cg = link.cgroup();
        let (u, s) = proc.cpu_time_ns();
        let (mu, ms) = link.cpu_mark();
        {
            let mut st = cg.st.lock();
            st.procs.remove(&proc.id());
            st.cpu_base.0 += u.saturating_sub(mu);
            st.cpu_base.1 += s.saturating_sub(ms);
        }
        count_procs(&cg, -1);
        cg
    };
    cg.refresh_up();
}

/// Move `proc` to `dst` (a write of its pid to `cgroup.procs`). Nothing for
/// a process that is exiting. `EBUSY` for a `dst` with controllers handed
/// down (no internal processes), which only the root may have.
pub fn migrate(proc: &Arc<Process>, dst: &Arc<Cgroup>) -> LxResult<()> {
    let Some(lp) = proc.try_linux() else {
        return Ok(());
    };
    if lp_exited(proc) {
        return Ok(());
    }
    let link = lp.cgroup_link();
    let src = {
        let _tree = TREE.lock();
        if dst.is_removed() {
            return Err(LxError::ENODEV);
        }
        if !dst.is_root() && !dst.st.lock().subtree_control.is_empty() {
            return Err(LxError::EBUSY);
        }
        let src = link.cgroup();
        let was_member = src.is_root() || link.member.load(Ordering::Acquire);
        if !was_member {
            // Exited since the look above.
            return Ok(());
        }
        if Arc::ptr_eq(&src, dst) {
            return Ok(());
        }
        let (u, s) = proc.cpu_time_ns();
        let (mu, ms) = link.cpu_mark();
        if !src.is_root() {
            let mut st = src.st.lock();
            st.procs.remove(&proc.id());
            st.cpu_base.0 += u.saturating_sub(mu);
            st.cpu_base.1 += s.saturating_sub(ms);
            drop(st);
            count_procs(&src, -1);
        }
        *link.mark.lock() = (u, s);
        let rss = proc.vmar().resident_bytes() as u64;
        let made = rss.saturating_sub(core::mem::replace(&mut *link.mem_mark.lock(), rss));
        if made != 0 && !src.is_root() {
            let mut charges = link.mem_charges.lock();
            if charges.len() >= 8 {
                charges.remove(0);
            }
            charges.push((src.clone(), made));
        }
        *link.cg.lock() = dst.clone();
        let effective = if dst.is_root() {
            link.member.store(false, Ordering::Release);
            false
        } else {
            link.member.store(true, Ordering::Release);
            count_procs(dst, 1);
            let mut st = dst.st.lock();
            st.procs.insert(proc.id(), Arc::downgrade(proc));
            st.effective_freeze
        };
        link.frozen.store(effective, Ordering::Release);
        if !effective {
            link.thaw_to_die.store(false, Ordering::Release);
        }
        src
    };
    freezer::wake(proc);
    src.refresh_up();
    dst.refresh_up();
    Ok(())
}

fn lp_exited(proc: &Process) -> bool {
    proc.has_exited()
}

/// `cgroup.subtree_control` of `cg` becomes `want` (`cgroup_subtree_control_write`):
/// `ENOENT` for a controller its parent does not hand down, `EBUSY` to take
/// one away from a child that hands it further down, or to give one while
/// processes are in it (the root aside).
pub fn set_subtree_control(
    cg: &Arc<Cgroup>,
    enable: Controllers,
    disable: Controllers,
) -> LxResult<()> {
    let _tree = TREE.lock();
    if cg.is_removed() {
        return Err(LxError::ENODEV);
    }
    let available = cg.controllers();
    if !available.contains(enable) {
        return Err(LxError::ENOENT);
    }
    let (current, children, has_procs) = {
        let st = cg.st.lock();
        (
            st.subtree_control,
            st.children.values().cloned().collect::<Vec<_>>(),
            !st.procs.is_empty(),
        )
    };
    let enabling = enable - current;
    let disabling = disable & current;
    if !cg.is_root() && !enabling.is_empty() && has_procs {
        return Err(LxError::EBUSY);
    }
    for child in &children {
        if child.st.lock().subtree_control.intersects(disabling) {
            return Err(LxError::EBUSY);
        }
    }
    let mut st = cg.st.lock();
    st.subtree_control = (current | enabling) - disabling;
    drop(st);
    // Files of a controller made now belong to whoever made them
    // (`cgroup_add_file`): the writer, for the children's.
    if !enabling.is_empty() {
        let creds = current_fs_ids();
        for child in &children {
            let mut cs = child.st.lock();
            for (i, (c, _)) in CONTROLLER_NAMES.iter().enumerate() {
                if enabling.contains(*c) {
                    cs.owners[i + 1] = creds;
                    cs.file_attrs
                        .retain(|name, _| !name.starts_with(CONTROLLER_NAMES[i].1));
                }
            }
            if enabling.contains(Controllers::PIDS) {
                cs.pids.peak = cs.nr_procs;
            }
        }
    }
    Ok(())
}

/// The filesystem ids of the caller, `(0, 0)` with none.
pub fn current_fs_ids() -> (u32, u32) {
    current_process()
        .and_then(|p| {
            let lp = p.try_linux()?;
            let c = lp.credentials();
            Some((c.fsuid, c.fsgid))
        })
        .unwrap_or((0, 0))
}

/// The process making this call, if one is.
pub fn current_process() -> Option<Arc<Process>> {
    let arc = kernel_hal::thread::get_current_thread()?;
    let thread = arc.downcast::<zircon_object::task::Thread>().ok()?;
    Some(thread.proc().clone())
}

/// `cgroup.kill`: `SIGKILL` to every process in `cg` and below.
pub fn kill(cg: &Arc<Cgroup>) {
    for p in cg.subtree_procs() {
        let _ =
            crate::process::send_signal_to_process(p.id() as usize, crate::signal::Signal::SIGKILL);
    }
}

/// `cgroup.freeze` of `cg` becomes `on`: the effective state of it and
/// everything below is worked out again, and each member told.
pub fn set_freeze(cg: &Arc<Cgroup>, on: bool) {
    let mut touched: Vec<Arc<Process>> = Vec::new();
    let all = {
        let _tree = TREE.lock();
        cg.st.lock().freeze = on;
        let all = cg.subtree();
        for c in &all {
            let parent_effective = c
                .parent
                .as_ref()
                .is_some_and(|p| p.st.lock().effective_freeze);
            let mut st = c.st.lock();
            st.effective_freeze = st.freeze || parent_effective;
            let effective = st.effective_freeze;
            let members: Vec<Arc<Process>> =
                st.procs.values().filter_map(|w| w.upgrade()).collect();
            drop(st);
            for p in members {
                if let Some(lp) = p.try_linux() {
                    let link = lp.cgroup_link();
                    link.frozen.store(effective, Ordering::Release);
                    if !effective {
                        link.thaw_to_die.store(false, Ordering::Release);
                    }
                }
                touched.push(p);
            }
        }
        all
    };
    for p in &touched {
        freezer::wake(p);
    }
    for c in all.iter().rev() {
        c.refresh_events();
    }
    if let Some(p) = &cg.parent {
        p.refresh_up();
    }
}

/// Where `proc` is, for `/proc/<pid>/cgroup`: `0::<path>`, the path as the
/// reader's cgroup namespace sees it.
pub fn proc_cgroup_text(proc: &Process) -> String {
    let cg = proc
        .try_linux()
        .map(|lp| lp.cgroup_link().cgroup())
        .unwrap_or_else(root);
    let from = ns::current_root();
    let mut out = alloc::format!("0::{}", cg.path_from(&from));
    if cg.is_removed() {
        out.push_str(" (deleted)");
    }
    out.push('\n');
    out
}

/// The root of a hierarchy of its own (a named v1 one), outside the tree
/// every process is in.
pub fn detached_root() -> Arc<Cgroup> {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    Cgroup::new_node(
        id,
        String::new(),
        None,
        Attr {
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
    )
}
