//! Which number a new file descriptor gets, and the two range sweeps
//! `close_range(2)` is made of.
//!
//! A module of its own because `process.rs` is at its size ceiling
//! (`xtask tamano`), and because these four methods are one subject: they are
//! the only code that reads or writes `FdTable::next_fd`, the lower
//! bound on the lowest free descriptor that the field's own documentation
//! states the invariant for. Everything else in the crate goes through
//! `add_file`, `close_file` and their neighbours.
//!
//! Tested in `process/fd_alloc_tests.rs` and measured in
//! `benches/process.rs`.
//!
//! ## `next_fd`, the lower bound on the lowest free descriptor
//!
//! Linux keeps the same thing (`files_struct::next_fd`) for the same reason:
//! `alloc_fd` must return the lowest free number, and finding it by probing
//! upwards from zero costs one lookup per descriptor the process already
//! holds. That is paid on every `open`, `dup`, `pipe`, `socket` and `accept`,
//! so filling a table is quadratic in its size -- 10.9 ns on an empty table
//! and 26.7 **micro**seconds at eight thousand open descriptors, one `accept`
//! of a server's steady state (`fd_alloc_of_*`).
//!
//! **The invariant is one-sided and that is deliberate**: the bound is only
//! ever allowed to be at or BELOW the lowest free descriptor. Too low merely
//! costs the probes it saved; too high would hand out a number that is not
//! the lowest free one, which is a visible ABI difference -- a shell writes
//! `exec 3<file` and then talks about fd 3. So every removal lowers it
//! ([`FdTable::note_fd_freed`]) and nothing raises it except
//! walking over descriptors found to be occupied.
//!
//! ## `epoll_fds`, which descriptors are an epoll
//!
//! `epoll_forget_plan` runs on every `close(2)` and used to find the epolls
//! by cloning and downcasting EVERY entry of the table -- an atomic increment
//! and a vtable check per open descriptor, on a path a program takes once per
//! file it reads. That is 114 microseconds for one close at eight thousand
//! open descriptors (`close_and_reopen_of_8192`), and the great majority of
//! processes have no epoll at all to find.
//!
//! This invariant is **exact and not one-sided**: these are EXACTLY the
//! descriptors whose file is an epoll. One missing is an epoll a close fails
//! to tell; one left over is a plan built for an epoll that is not there.
//!
//! ## `holders`, how many descriptors hold each description
//!
//! It answers the one question a close has to ask before it tells an epoll
//! anything: is the description I just closed still held by some surviving
//! descriptor of mine? Linux drops an epoll entry from `__fput`, when the
//! LAST reference goes, so a `dup` of a watched descriptor keeps its entry
//! alive through the close of the original. Asking it by walking `files` and
//! comparing pointers made a close linear in the table all over again once
//! any epoll was open: 65.7 microseconds at eight thousand open descriptors
//! (`close_and_reopen_watched_of_8192`), and a `close_range` of k descriptors
//! over a table of n was k*n comparisons.
//!
//! The address is kept as a **number** and not as a pointer: it is an
//! identity and never dereferenced, and a raw pointer in the struct would
//! make the whole process object not `Send`. And it is a safe key **because
//! the table holds a strong reference to everything it counts**: nothing
//! counted here can be freed, so no address in the map can be reused by a
//! different description while it is in it. The count reaching zero and the
//! entry leaving are the same event, which is what lets
//! [`FdTable::holds_description`] be a plain `contains_key`.
//!
//! ## `fork_shared`, which descriptions another table holds too
//!
//! `holders` sees one table, and Linux drops an epoll entry only when the
//! last reference ANYWHERE goes (`__fput` -> `eventpoll_release`; epoll(7),
//! Q6). After a `fork` the other references are in the child's table, and
//! the child's epoll descriptors name the parent's epolls. So a close asks
//! [`ForkShared::held_elsewhere`] too: a global count of the tables that
//! hold each description some fork has shared, which only those tables
//! touch (a table's 1 -> 0 of a description it never shared costs nothing
//! more than it did). It does not see a description passed with
//! `SCM_RIGHTS` or `pidfd_getfd`; those close as before.
//!
//! All four are kept in step by the same two hooks,
//! [`FdTable::note_fd_inserted`] and
//! [`FdTable::note_fd_freed`]: the two places a descriptor appears
//! in or leaves `files`.

use super::*;
use alloc::collections::BTreeMap;
use core::cell::RefCell;

/// How many tables hold each open file description a `fork` has shared,
/// keyed as `holders` keys it. Exactly the number of [`ForkShared`] sets
/// that name the key; a key at zero leaves the map. A table's set holds a
/// key only while the table holds the description, which holds it alive,
/// so no address in here can be reused by another description.
static FORK_TABLES: Mutex<BTreeMap<usize, usize>> = Mutex::new(BTreeMap::new());

/// The descriptions this table holds and shares, or once shared, with
/// another table through a `fork`: its entries in [`FORK_TABLES`].
///
/// A `RefCell` because the fork that adds to the PARENT's set has only a
/// shared borrow of the parent (`forked_child(&self)`, under the parent's
/// table lock, which is what makes the cell's borrows exclusive anyway).
/// Dropped with the table, it gives back what it still holds, so a table
/// thrown away without `take_all_files` cannot leave a count behind.
#[derive(Default)]
pub(super) struct ForkShared(RefCell<HashSet<usize>>);

impl ForkShared {
    /// The child's set: every description of the parent's, each now held by
    /// one more table, and the parent's set grown to name them all.
    pub(super) fn fork(&self, keys: impl Iterator<Item = usize>) -> ForkShared {
        let mut parent = self.0.borrow_mut();
        let mut child = HashSet::new();
        let mut tables = FORK_TABLES.lock();
        for key in keys {
            let n = tables.entry(key).or_insert(0);
            if parent.insert(key) {
                *n += 1;
            }
            *n += 1;
            child.insert(key);
        }
        ForkShared(RefCell::new(child))
    }

    /// This table no longer holds the description at `key`.
    pub(super) fn release(&self, key: usize) {
        if self.0.borrow_mut().remove(&key) {
            Self::give_back(&mut FORK_TABLES.lock(), key);
        }
    }

    /// This table no longer holds anything.
    pub(super) fn release_all(&self) {
        let mut set = self.0.borrow_mut();
        if set.is_empty() {
            return;
        }
        let mut tables = FORK_TABLES.lock();
        for key in set.drain() {
            Self::give_back(&mut tables, key);
        }
    }

    fn give_back(tables: &mut BTreeMap<usize, usize>, key: usize) {
        if let Some(n) = tables.get_mut(&key) {
            *n -= 1;
            if *n == 0 {
                tables.remove(&key);
                if let Some(entry) = DEFERRED.lock().get_mut(&key) {
                    entry.2 = true;
                    DEFERRED_DUE.store(true, Ordering::Release);
                }
            }
        }
    }

    /// Whether some table that took part in a fork holds the description at
    /// `key`. Asked after the closing table gave its own share back.
    pub(super) fn held_elsewhere(key: usize) -> bool {
        FORK_TABLES.lock().contains_key(&key)
    }
}

impl Drop for ForkShared {
    fn drop(&mut self) {
        self.release_all();
    }
}

/// What a close has to tell this process's epolls, decided under the table
/// lock and delivered after it: [`FdTable::epoll_forget_plan`].
pub(crate) struct EpollForgetPlan {
    epolls: Vec<Arc<crate::fs::Epoll>>,
    gone: Vec<(FileDesc, Arc<dyn FileLike>)>,
    /// Closed here, but still held by a table this one forked with or from:
    /// told when that table lets go too ([`DEFERRED`]).
    deferred: Vec<Arc<dyn FileLike>>,
}

impl EpollForgetPlan {
    /// Remove every `gone` entry from every epoll. Called with the table lock
    /// released: an epoll takes its own lock, and the `Arc`s dropped here may
    /// be the description's last, whose teardown re-enters the process (see
    /// [`LinuxProcess::close_file`]).
    pub(crate) fn run(self) {
        for epoll in &self.epolls {
            for (_, file) in &self.gone {
                epoll.forget_closed(file);
            }
        }
        for file in &self.deferred {
            if !defer_forget(file, &self.epolls) {
                // The other table let go between the plan and here.
                for epoll in &self.epolls {
                    epoll.forget_closed(file);
                }
            }
        }
        // The closed files go before anybody counts references to them.
        drop(self);
        forget_released();
    }
}

/// The epoll entries a close left in place because another table still
/// held the description, waiting for that table to let go: description key
/// -> (the description, the epolls the closing table had, whether it is
/// due). [`ForkShared::give_back`] marks an entry due when the last table
/// lets go, and [`forget_released`] then tells the epolls.
///
/// Without it the entry would outlive the description in the one case
/// Linux removes it: a fork-per-connection server whose child closed its
/// copy of the epoll first, then the connection. The child's table has no
/// epoll to tell, and the entry, which holds a strong reference, would keep
/// the socket open for ever: the client never sees the connection end.
///
/// Locked after [`FORK_TABLES`], never before.
#[allow(clippy::type_complexity)]
static DEFERRED: Mutex<BTreeMap<usize, (Weak<dyn FileLike>, Vec<Weak<crate::fs::Epoll>>, bool)>> =
    Mutex::new(BTreeMap::new());

/// Whether [`DEFERRED`] has an entry marked due: what lets every close skip
/// the lock when nothing is waiting.
static DEFERRED_DUE: AtomicBool = AtomicBool::new(false);

/// Leave `file`'s entries in `epolls` for the table that still holds it to
/// end, and say so; `false` when no table holds it any more, so the caller
/// tells the epolls itself.
fn defer_forget(file: &Arc<dyn FileLike>, epolls: &[Arc<crate::fs::Epoll>]) -> bool {
    let key = FdTable::description_key(file);
    let tables = FORK_TABLES.lock();
    if !tables.contains_key(&key) {
        return false;
    }
    let mut deferred = DEFERRED.lock();
    let entry = deferred
        .entry(key)
        .or_insert_with(|| (Arc::downgrade(file), Vec::new(), false));
    for epoll in epolls {
        let known = entry
            .1
            .iter()
            .any(|w| core::ptr::eq(w.as_ptr(), Arc::as_ptr(epoll)));
        if !known {
            entry.1.push(Arc::downgrade(epoll));
        }
    }
    true
}

/// What every close path runs once its files are dropped, with no table
/// lock held: tell the epolls about every deferred description no table
/// holds any more, and, when unix sockets or epolls are in flight in
/// `SCM_RIGHTS` queues, look for ones that only those queues keep alive
/// (`crate::net::unix::gc`, as Linux's `unix_release_sock` runs
/// `unix_gc`). Nothing is in flight in the common case, and that costs one
/// atomic load.
pub(crate) fn forget_released() {
    forget_deferred();
    crate::net::unix::gc::after_close();
}

/// Tell the epolls about every deferred description no table holds any
/// more. Run with no table lock held, after the dropped files are gone: the
/// entries removed here may be a description's last references.
fn forget_deferred() {
    if !DEFERRED_DUE.swap(false, Ordering::AcqRel) {
        return;
    }
    let due: Vec<_> = {
        let mut deferred = DEFERRED.lock();
        let keys: Vec<usize> = deferred
            .iter()
            .filter(|(_, (_, _, due))| *due)
            .map(|(k, _)| *k)
            .collect();
        keys.into_iter()
            .filter_map(|k| deferred.remove(&k))
            .collect()
    };
    for (file, epolls, _) in due {
        let Some(file) = file.upgrade() else {
            // Nothing holds it, so no interest list does either.
            continue;
        };
        for epoll in epolls.iter().filter_map(Weak::upgrade) {
            epoll.forget_closed(&file);
        }
    }
}

/// A descriptor table: one process's, or several's after
/// `clone(CLONE_FILES)` ([`SharedFds`]). Everything in it is one subject,
/// kept in step by [`FdTable::note_fd_inserted`] and
/// [`FdTable::note_fd_freed`].
#[derive(Default)]
pub(super) struct FdTable {
    /// Opened files
    pub(super) files: HashMap<FileDesc, Arc<dyn FileLike>>,
    /// How many descriptors of this table hold each open file description,
    /// keyed by the description's address as a NUMBER. See
    /// [`fd_table`][mod@self] for what it is for, why the address
    /// is a safe key, and the invariant.
    pub(super) holders: HashMap<usize, usize>,
    /// The descriptors of this table whose open file description is an
    /// `epoll`. See [`fd_table`][mod@self].
    pub(super) epoll_fds: HashSet<FileDesc>,
    /// The descriptions this table holds and has shared with another table
    /// through a `fork`. See [`fd_table`][mod@self].
    pub(super) fork_shared: ForkShared,
    /// A LOWER BOUND on the lowest free descriptor, which is where
    /// `get_free_fd_from` starts its search instead of zero. The bound is
    /// ONE-SIDED, and that is load-bearing: see
    /// [`fd_table`][mod@self].
    pub(super) next_fd: usize,
    /// Per-descriptor `FD_CLOEXEC` state — the set of fds the next `execve`
    /// must close. POSIX makes this a property of the DESCRIPTOR, not the open
    /// file description: `fork` copies it per-process and plain `dup` clears it
    /// on the new fd. It therefore CANNOT live in the `File` object, which is
    /// shared via `Arc` between parent and child after `fork` — storing it
    /// there let one process's `fcntl(F_SETFD)` retag another process's fd,
    /// and the execve sweep then closed fds that should have survived
    /// (observed: dbus-daemon's `--print-address` pipe dying with EBADF).
    /// Creation-time registration happens in `insert_file`/`replace_file` from
    /// the newly built object's flags; after that, only `set_fd_cloexec`
    /// (fcntl) mutates membership.
    pub(super) cloexec_fds: HashSet<FileDesc>,
}

/// The table as a process holds it: shared by `clone(CLONE_FILES)`, copied
/// by `fork` ([`FdTable::forked`]) and by an `execve` that leaves a shared
/// one (`unshare_files`).
/// The table's own lock is a bare spin lock: it is only ever taken under the
/// process's `inner` lock, which already holds interrupts off, so a second
/// interrupt-saving lock would only double the cost of every descriptor
/// lookup.
pub(super) type SharedFds = Arc<spin::Mutex<FdTable>>;

/// A process's end: its share of `fds` goes, leaving it an empty table.
/// The last share empties the table and hands back what was in it, for the
/// caller to drop with no lock held; a table another process still uses is
/// left to it.
pub(super) fn release(fds: &mut SharedFds) -> Option<HashMap<FileDesc, Arc<dyn FileLike>>> {
    let mine = core::mem::take(fds);
    Arc::into_inner(mine).map(|table| table.into_inner().take_all_files())
}

/// `unshare_files()`: a table another process uses too is swapped for a
/// copy of its own. `EMFILE` when the copy would need more slots than
/// `fs.nr_open` allows (`alloc_fdtable`), which only happens once
/// `nr_open` was lowered under a descriptor already open (LTP unshare03);
/// the table is then left shared.
pub(super) fn unshare(fds: &mut SharedFds) -> LxResult<()> {
    unshare_within(fds, crate::sysctl::nr_open())
}

/// [`unshare`] against a table size of `nr_open`.
pub(super) fn unshare_within(fds: &mut SharedFds, nr_open: u64) -> LxResult<()> {
    if Arc::strong_count(fds) > 1 {
        let copy = {
            let table = fds.lock();
            let max_fd = table.files.keys().map(|fd| usize::from(*fd)).max();
            if !crate::sysctl::fd_table_fits(max_fd, nr_open) {
                return Err(LxError::EMFILE);
            }
            table.forked()
        };
        *fds = Arc::new(spin::Mutex::new(copy));
    }
    Ok(())
}

impl FdTable {
    /// A table of its own with what this one holds: `dup_fd()`. The same
    /// descriptors hold the same epolls, and the lower bound on the lowest
    /// free descriptor holds for the copy too.
    pub(super) fn forked(&self) -> FdTable {
        FdTable {
            files: self.files.clone(),
            next_fd: self.next_fd,
            epoll_fds: self.epoll_fds.clone(),
            holders: self.holders.clone(),
            // Every description of this table is now held by two tables.
            fork_shared: self.fork_shared.fork(self.holders.keys().copied()),
            // POSIX fork(2): the child gets its own COPY of each fd's
            // FD_CLOEXEC flag -- later fcntl(F_SETFD) in either process
            // must not affect the other.
            cloexec_fds: self.cloexec_fds.clone(),
        }
    }

    pub(super) fn get_free_fd(&mut self) -> FileDesc {
        self.get_free_fd_from(0)
    }

    pub(super) fn get_free_fd_from(&mut self, start: usize) -> FileDesc {
        // Walk the hint over anything that is occupied. Each step past a
        // descriptor is paid once for as long as that descriptor stays open,
        // which is what makes filling a table linear rather than quadratic.
        // It also makes the hint self-healing: the loop only ever advances
        // over OCCUPIED numbers, so a hint left too low by any path costs
        // probes and cannot cost correctness.
        while self.files.contains_key(&FileDesc::from(self.next_fd)) {
            self.next_fd += 1;
        }
        if start <= self.next_fd {
            // The lowest free descriptor at or above `start` is the lowest
            // free one outright, because `start` is at or below it.
            FileDesc::from(self.next_fd)
        } else {
            // `fcntl(F_DUPFD, start)` above the hint: the hint says nothing
            // about what is free up there, so this half still probes. It is
            // bounded by the descriptors held ABOVE `start`, and the hint is
            // left alone -- lowering it here would be wrong and raising it
            // would discard the hole it is pointing at.
            (start..)
                .map(|i| i.into())
                .find(|fd| !self.files.contains_key(fd))
                .unwrap()
        }
    }

    /// The open descriptors in `[first, last]`, which is what both halves of
    /// `close_range(2)` need before they touch anything.
    ///
    /// Two ways round, chosen by which is smaller. Walking the TABLE is what
    /// the two callers used to do unconditionally, and it costs one step per
    /// descriptor the process holds however narrow the range is: the three
    /// descriptors a child closes before `exec` cost 128 microseconds to find
    /// at eight thousand open descriptors (`benches/process.rs`,
    /// `close_range_three_of_8192`) -- ten times what marking the WHOLE table
    /// close-on-exec costs, for three of them. Walking the RANGE instead is
    /// one lookup per number in it, which is the better way round exactly
    /// when the range is the narrower of the two.
    ///
    /// Either way the answer is the same set, and the order is not promised
    /// by either (`files` is a hash map); nothing downstream depends on one.
    ///
    /// Both halves count in `i32`, which is what a descriptor IS. Counting
    /// the range in `usize` is what made the two halves disagree: a negative
    /// `first` converts to about 2^64 there, so the range walk came out
    /// EMPTY while the table walk -- which compares descriptors -- still
    /// found 0 and 1 in `[-1, 1]`. Which of the two runs is decided by the
    /// size of the table, so that disagreement is an answer that changes
    /// with how many files the process happens to have open.
    pub(super) fn open_fds_in_range(&self, first: FileDesc, last: FileDesc) -> Vec<FileDesc> {
        // The width is read off the i32 the descriptor actually is, not off
        // the `usize` it converts to: a negative number widens to about 2^64
        // there, and a width taken from that would send a range down the
        // wrong branch. An empty range leaves by the arm below rather than
        // by arithmetic that happens to come out unreachable.
        let width = match i64::from(i32::from(last)) - i64::from(i32::from(first)) {
            d if d >= 0 => d as usize + 1,
            // `last` below `first`: nothing is in the range. The syscall
            // refuses this outright (`close_range_action` answers `EINVAL`),
            // so it is here for the in-kernel callers and not for a program.
            _ => return Vec::new(),
        };
        if width <= self.files.len() {
            (i32::from(first)..=i32::from(last))
                .map(FileDesc::from)
                .filter(|fd| self.files.contains_key(fd))
                .collect()
        } else {
            self.files
                .keys()
                .filter(|&&fd| fd >= first && fd <= last)
                .cloned()
                .collect()
        }
    }

    /// Record that `fd` is no longer in `files`, so the next allocation can
    /// hand it back out. The one way the hint ever moves down one descriptor
    /// at a time.
    pub(super) fn note_fd_freed(&mut self, fd: FileDesc, file: &Arc<dyn FileLike>) {
        self.next_fd = self.next_fd.min(usize::from(fd));
        self.epoll_fds.remove(&fd);
        let key = Self::description_key(file);
        match self.holders.get_mut(&key) {
            // The count reaching zero and the entry leaving are one event, so
            // that `holds_description` is a plain `contains_key`.
            Some(1) | None => {
                self.holders.remove(&key);
                self.fork_shared.release(key);
            }
            Some(n) => *n -= 1,
        }
    }

    /// Whether some descriptor of this table still holds `file`'s open file
    /// description. `None` left in the map means nobody does.
    pub(super) fn holds_description(&self, file: &Arc<dyn FileLike>) -> bool {
        self.holders.contains_key(&Self::description_key(file))
    }

    /// The address of the open file description, which is what makes two
    /// descriptors "the same open file". The `dyn` pointer is fat and its
    /// vtable half is not part of the identity, so the cast to a thin pointer
    /// is what the comparison wants, not a detail.
    fn description_key(file: &Arc<dyn FileLike>) -> usize {
        Arc::as_ptr(file) as *const () as usize
    }

    /// Record that `file` is about to go into `files` under `fd`. The other
    /// half of [`Self::note_fd_freed`]: it keeps
    /// `FdTable::epoll_fds` exactly the set of descriptors whose
    /// file is an epoll.
    ///
    /// Call it BEFORE the insert, with the file that is going in. It has to
    /// remove as well as add: an epoll replaced by an ordinary file under the
    /// same number would otherwise leave that number in the set, and every
    /// later close would then build a plan for an epoll that is not there.
    ///
    /// The caller that needs the removal is not `dup2`, which this comment
    /// used to name: `LinuxProcess::replace_file` frees the old entry
    /// (`note_fd_freed`, which takes the number out of the set) before it
    /// inserts the new one. It is `insert_file` over a number that is
    /// ALREADY open -- a `HashMap::insert` that quietly drops whatever was
    /// there -- and this `else` is what keeps `epoll_fds` straight if that
    /// ever happens. What it cannot keep straight is the `holders` count of
    /// the description that was dropped, because no `note_fd_freed` runs for
    /// it: that count stays, so `holds_description` answers "still held"
    /// forever and the close that should have told the epolls never does.
    ///
    /// The one way in was `LinuxProcess::add_file_at`, which handed
    /// `insert_file` a number the caller chose with nothing checking that it
    /// was free. It now goes through `replace_file`, which frees first, so no
    /// path in the crate reaches `insert_file` over a live number today --
    /// and a new one that does would leak a holder, which is why this `else`
    /// stays and says so.
    ///
    /// A mutation run removed this `else` and left the whole crate green,
    /// which is what sent somebody looking for the caller the comment
    /// claimed.
    pub(super) fn note_fd_inserted(&mut self, fd: FileDesc, file: &Arc<dyn FileLike>) {
        if file.clone().downcast_arc::<crate::fs::Epoll>().is_ok() {
            self.epoll_fds.insert(fd);
        } else {
            self.epoll_fds.remove(&fd);
        }
        *self.holders.entry(Self::description_key(file)).or_insert(0) += 1;
    }

    /// Empty the descriptor table, returning what was in it so the caller can
    /// drop the files with no lock held. This is what a dying process does.
    ///
    /// The hint goes back to the bottom in the same breath, and that is why
    /// this is a method rather than the `mem::take` it replaced: every OTHER
    /// way a descriptor goes away reports itself through
    /// [`Self::note_fd_freed`], and a bulk removal that forgot to would leave
    /// the bound above the lowest free descriptor -- the one direction it is
    /// not allowed to be.
    pub(super) fn take_all_files(&mut self) -> HashMap<FileDesc, Arc<dyn FileLike>> {
        self.next_fd = 0;
        self.epoll_fds.clear();
        self.holders.clear();
        self.fork_shared.release_all();
        core::mem::take(&mut self.files)
    }

    /// The closed descriptors whose open file description no descriptor of
    /// this table holds any more, with the epolls of this table that may
    /// watch them.
    ///
    /// Linux drops an epoll entry from `__fput`, when the LAST reference to
    /// the description goes: a `dup` of a watched descriptor keeps its entry
    /// alive through the close of the original, and epoll(7) tells the
    /// program to `EPOLL_CTL_DEL` explicitly in that case. The references
    /// this table can see are its own, which is where every dup made by
    /// `dup`, `dup2` and `fcntl(F_DUPFD)` lives. The other one that matters
    /// is a `fork`'s copy of the same description in another table, and
    /// [`ForkShared`] answers for those: the child's epolls ARE the parent's
    /// (one description, one interest list), so a child that closed its
    /// inherited descriptors one by one before `exec` used to unregister the
    /// parent's sockets from the parent's own event loop.
    ///
    /// `closed` must already be out of `files`.
    /// [`Self::epoll_forget_plan`] for one closed descriptor, allocating
    /// nothing in the common case of a table with no epoll in it.
    pub(super) fn epoll_forget_one(
        &self,
        fd: FileDesc,
        file: &Arc<dyn FileLike>,
    ) -> EpollForgetPlan {
        if self.epoll_fds.is_empty() {
            return self.epoll_forget_plan(Vec::new());
        }
        self.epoll_forget_plan(alloc::vec![(fd, file.clone())])
    }

    pub(super) fn epoll_forget_plan(
        &self,
        closed: Vec<(FileDesc, Arc<dyn FileLike>)>,
    ) -> EpollForgetPlan {
        if self.epoll_fds.is_empty() {
            // The common case, and the reason the set exists: nothing to tell,
            // and nothing walked to find that out.
            return EpollForgetPlan {
                epolls: Vec::new(),
                gone: Vec::new(),
                deferred: Vec::new(),
            };
        }
        let epolls: Vec<Arc<crate::fs::Epoll>> = self
            .epoll_fds
            .iter()
            .filter_map(|fd| self.files.get(fd))
            .filter_map(|f| f.clone().downcast_arc::<crate::fs::Epoll>().ok())
            .collect();
        let mut deferred = Vec::new();
        let gone = if epolls.is_empty() {
            Vec::new()
        } else {
            // One lookup per closed descriptor. `closed` is already out of
            // `files`, so its holders were already decremented: a description
            // still in the map is one a surviving descriptor holds. This
            // table's share of a forked description was given back in the
            // same `note_fd_freed`, so one still counted in `FORK_TABLES` is
            // held by some other table, and waits for it.
            closed
                .into_iter()
                .filter(|(_, file)| {
                    if self.holds_description(file) {
                        return false;
                    }
                    if ForkShared::held_elsewhere(Self::description_key(file)) {
                        if !deferred.iter().any(|d| Arc::ptr_eq(d, file)) {
                            deferred.push(file.clone());
                        }
                        return false;
                    }
                    true
                })
                .collect()
        };
        EpollForgetPlan {
            epolls,
            gone,
            deferred,
        }
    }
}
