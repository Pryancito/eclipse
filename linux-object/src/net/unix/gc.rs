//! Garbage collection of unix sockets that only queues keep alive: Linux's
//! `net/unix/garbage.c`.
//!
//! A unix socket passed with `SCM_RIGHTS` is held by the queue it waits in
//! until somebody receives it. Send a socket into its own queue (or into
//! its peer's, or a listener into the queue of a connection it has not
//! accepted yet, or an epoll that watches the socket) and close every
//! descriptor of it, and the only reference left is one that only a
//! `recvmsg` on the socket itself could take out. Nobody can do that any
//! more, so the socket, its buffer and their kernel memory charges stayed
//! for as long as the machine did.
//!
//! What this keeps, all off the plain send/recv path:
//!
//! - [`InFlightNodes`]: per `SCM_RIGHTS` batch that carries a unix socket or
//!   an epoll (a *node*: a file that can hold other nodes), a count in
//!   [`IN_FLIGHT`] of each such file in queues. A batch of memfds or dmabufs
//!   (what Wayland passes) has none, and costs one type check per fd.
//! - [`EdgeChange`]: a pair of counters every operation bumps that takes a
//!   node OUT of a place the collector counts as internal (a receive or a
//!   peek of a node batch, an `accept`, an epoll entry going away). A
//!   collection whose scan overlapped one of them throws its answer away.
//!
//! [`collect`] runs when a descriptor is closed while something is in flight
//! ([`after_close`], from the process's close paths, as Linux's
//! `unix_release_sock` runs `unix_gc`), and when a send finds more than
//! [`GC_THRESHOLD`] nodes in flight (`wait_for_unix_gc`).
//!
//! The collection: every node reachable from an in-flight one, the
//! references each holds to the others (queued batches, unaccepted
//! connections, epoll entries), and each one's strong count. A node with
//! more references than the ones counted inside the set is held from
//! outside -- an fd table, a thread in a syscall -- and is live, with all it
//! reaches. What is left is garbage: only other garbage holds it. The queues
//! of the garbage sockets are emptied, which breaks every cycle, and the
//! sockets go with the last reference as any socket does.

use super::UnixSocketState;
use crate::error::{LxError, LxResult};
use crate::fs::{Epoll, FileLike};
use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use lock::Mutex;

/// Each in-flight node, by its address: a `Weak` to find it again (which
/// also keeps the address from being reused while the entry lives) and how
/// many queued batches hold it.
///
/// A leaf lock: nothing else is locked and no file is dropped under it.
#[allow(clippy::type_complexity)]
static IN_FLIGHT: Mutex<BTreeMap<usize, (Weak<dyn FileLike>, usize)>> = Mutex::new(BTreeMap::new());

/// The sum of the counts in [`IN_FLIGHT`]: what a close looks at to know
/// whether there is anything to collect, without the lock.
static TOTAL: AtomicUsize = AtomicUsize::new(0);

/// Linux's `UNIX_INFLIGHT_TRIGGER_GC`: a send that finds more nodes in
/// flight than this collects first.
pub const GC_THRESHOLD: usize = 16_000;

/// [`EdgeChange`]s begun and finished. See [`EdgeChange`].
static STARTED: AtomicUsize = AtomicUsize::new(0);
static FINISHED: AtomicUsize = AtomicUsize::new(0);

/// One collector at a time; a request that finds one running sets
/// [`AGAIN`] and leaves the work to it (which also makes a collection
/// started from a `Drop` inside a collection harmless).
static COLLECTING: AtomicBool = AtomicBool::new(false);
static AGAIN: AtomicBool = AtomicBool::new(false);

/// How many times a collection starts over when a scan overlapped an
/// [`EdgeChange`] before it gives up until the next trigger.
const TRIES: usize = 8;

/// The files that can hold other files the collector follows: a unix
/// socket (its queue, its accept queue) and an epoll (its interest list).
pub(crate) fn is_node(file: &Arc<dyn FileLike>) -> bool {
    file.downcast_ref::<UnixSocketState>().is_some() || file.downcast_ref::<Epoll>().is_some()
}

fn key(file: &Arc<dyn FileLike>) -> usize {
    Arc::as_ptr(file) as *const () as usize
}

/// The in-flight count of the nodes one `SCM_RIGHTS` batch carries, held
/// with the batch while it is queued (`unix_inflight` / `unix_notinflight`).
#[derive(Debug)]
pub(super) struct InFlightNodes(Vec<usize>);

impl InFlightNodes {
    /// Count the nodes among `fds`; `None` when there are none, which is
    /// the batch of plain files a compositor passes.
    pub(super) fn of(fds: &[Arc<dyn FileLike>]) -> LxResult<Option<Self>> {
        let n = fds.iter().filter(|f| is_node(f)).count();
        if n == 0 {
            return Ok(None);
        }
        if TOTAL.load(Ordering::Relaxed) > GC_THRESHOLD {
            collect();
        }
        let mut keys = Vec::new();
        keys.try_reserve_exact(n).map_err(|_| LxError::ENOMEM)?;
        let mut map = IN_FLIGHT.lock();
        for file in fds.iter().filter(|f| is_node(f)) {
            let k = key(file);
            map.entry(k).or_insert_with(|| (Arc::downgrade(file), 0)).1 += 1;
            keys.push(k);
        }
        TOTAL.fetch_add(n, Ordering::Relaxed);
        Ok(Some(Self(keys)))
    }
}

impl Drop for InFlightNodes {
    fn drop(&mut self) {
        let mut map = IN_FLIGHT.lock();
        for k in &self.0 {
            if let Some(entry) = map.get_mut(k) {
                entry.1 -= 1;
                if entry.1 == 0 {
                    // A `Weak`: dropping it frees memory at most, never a file.
                    map.remove(k);
                }
            }
        }
        TOTAL.fetch_sub(self.0.len(), Ordering::Relaxed);
    }
}

/// An operation that takes a node out of a place the collector counts as
/// internal, held across the change. Linux holds `unix_gc_lock` for the
/// same reason in `unix_notinflight` and `unix_peek_fds`: a collector that
/// counted the reference in the queue and then the file's count after it
/// moved to an fd table would see one reference twice and none outside,
/// and empty a live socket (the `MSG_PEEK` race of CVE-2021-0920).
///
/// Two counters instead of a lock: a collection reads `FINISHED` before its
/// scan and `STARTED` after it, and only trusts a scan that no change
/// overlapped (equal numbers: every change begun by the end had finished
/// by the start).
pub(crate) struct EdgeChange(());

impl EdgeChange {
    pub(crate) fn begin() -> Self {
        STARTED.fetch_add(1, Ordering::SeqCst);
        EdgeChange(())
    }
}

impl Drop for EdgeChange {
    fn drop(&mut self) {
        FINISHED.fetch_add(1, Ordering::SeqCst);
    }
}

/// How many references to nodes queues hold now.
pub fn in_flight() -> usize {
    TOTAL.load(Ordering::Relaxed)
}

/// A descriptor was closed: collect if anything is in flight. Called with
/// no lock held, after the closed file has been dropped.
pub fn after_close() {
    if in_flight() != 0 {
        collect();
    }
}

/// Run a collection, or leave it to the one already running. Returns how
/// many sockets this call purged.
pub fn collect() -> usize {
    AGAIN.store(true, Ordering::SeqCst);
    let mut purged = 0;
    loop {
        if COLLECTING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return purged;
        }
        while AGAIN.swap(false, Ordering::SeqCst) {
            for _ in 0..TRIES {
                if let Some(n) = collect_once() {
                    purged += n;
                    break;
                }
            }
        }
        COLLECTING.store(false, Ordering::SeqCst);
        // A request that came in after the last look and before the store.
        if !AGAIN.load(Ordering::SeqCst) {
            return purged;
        }
    }
}

/// The nodes reachable from the in-flight ones and who holds whom.
#[derive(Default)]
struct Graph {
    /// One reference of ours to each node: what the counts are corrected by.
    nodes: Vec<Arc<dyn FileLike>>,
    index: BTreeMap<usize, usize>,
    /// The nodes each node holds a reference to, once per reference.
    holds: Vec<Vec<usize>>,
}

impl Graph {
    fn add(&mut self, file: Arc<dyn FileLike>) -> usize {
        let k = key(&file);
        if let Some(&i) = self.index.get(&k) {
            // Not the last reference: `nodes[i]` is another.
            return i;
        }
        self.nodes.push(file);
        self.index.insert(k, self.nodes.len() - 1);
        self.nodes.len() - 1
    }

    fn scan() -> Self {
        let mut g = Graph::default();
        let seeds: Vec<Arc<dyn FileLike>> = IN_FLIGHT
            .lock()
            .values()
            .filter_map(|(w, _)| w.upgrade())
            .collect();
        for seed in seeds {
            g.add(seed);
        }
        let mut i = 0;
        while i < g.nodes.len() {
            let held = held_by(&g.nodes[i]);
            let held: Vec<usize> = held.into_iter().map(|f| g.add(f)).collect();
            g.holds.push(held);
            i += 1;
        }
        g
    }

    /// The nodes nothing outside the graph holds, directly or through
    /// another node: Linux's `unix_gc` without its candidate lists.
    fn garbage(&self, counts: &[usize]) -> Vec<usize> {
        let mut inside = alloc::vec![0usize; self.nodes.len()];
        for held in &self.holds {
            for &j in held {
                inside[j] += 1;
            }
        }
        let mut live = alloc::vec![false; self.nodes.len()];
        // Ours is one of each node's references.
        let mut stack: Vec<usize> = (0..self.nodes.len())
            .filter(|&i| counts[i].saturating_sub(1) > inside[i])
            .collect();
        for &i in &stack {
            live[i] = true;
        }
        while let Some(i) = stack.pop() {
            for &j in &self.holds[i] {
                if !live[j] {
                    live[j] = true;
                    stack.push(j);
                }
            }
        }
        (0..self.nodes.len()).filter(|&i| !live[i]).collect()
    }
}

/// The references `node` holds to other nodes, cloned under its own lock.
fn held_by(node: &Arc<dyn FileLike>) -> Vec<Arc<dyn FileLike>> {
    if let Some(sock) = node.downcast_ref::<UnixSocketState>() {
        sock.held_nodes()
    } else if let Some(ep) = node.downcast_ref::<Epoll>() {
        ep.watched_files_where(is_node)
    } else {
        Vec::new()
    }
}

/// One collection. `None` when the scan overlapped an [`EdgeChange`] and
/// its answer cannot be trusted.
pub(super) fn collect_once() -> Option<usize> {
    let begun = FINISHED.load(Ordering::SeqCst);
    let graph = Graph::scan();
    let counts: Vec<usize> = graph.nodes.iter().map(Arc::strong_count).collect();
    if STARTED.load(Ordering::SeqCst) != begun {
        return None;
    }
    // Garbage stays garbage: nobody holds it, so nobody can take anything
    // out of it. Emptying it later than the scan is as good as at once.
    let mut emptied = Vec::new();
    for i in graph.garbage(&counts) {
        if let Some(sock) = graph.nodes[i].downcast_ref::<UnixSocketState>() {
            emptied.push(sock.purge_for_gc());
        }
    }
    let n = emptied.len();
    // The files go with no lock held, and the sockets with `graph`.
    drop(emptied);
    drop(graph);
    Some(n)
}
