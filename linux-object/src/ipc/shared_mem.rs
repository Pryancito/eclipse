//! Linux Shared memory ipc
use super::*;
use crate::error::LxError;
use crate::time::TimeSpec;
use alloc::{collections::BTreeMap, sync::Arc, sync::Weak};
use kernel_hal::sync::Mutex;
use zircon_object::vm::*;

/// `SHMMNI`: how many segments may exist at once, Linux's own default.
pub const SHMMNI: usize = 4096;

/// Register a segment under a **system-wide** id and return it, or return the
/// id it already has.
///
/// `shmget(2)` returns an identifier that means the same thing in every
/// process: that is the whole mechanism by which two unrelated programs share
/// memory without a common ancestor, because the id is passed between them by
/// some other channel.
///
/// Here the id used to be an index into the CALLING process's own little map,
/// starting at 0 and counted per process — so a second program handed that id
/// either found nothing under it (`shmat` -> `EINVAL`) or, worse, found **its
/// own unrelated segment** at the same index and attached to that.
///
/// The X11 shared-memory extension is exactly this pattern, on every frame:
/// the client calls `shmget(IPC_PRIVATE, ...)`, sends the id to the X server
/// over the X socket (`XShmAttach`), and the server calls `shmat` on it. The
/// server has segments of its own, so the low ids were taken: the id the
/// client sent named a different buffer inside the server. Wayland passes a
/// `memfd` over the socket instead and never comes this way, which is the
/// shape of "it works under Wayland and not under X".
pub fn shm_register(guard: &Arc<Mutex<ShmGuard>>) -> Result<ShmId, LxError> {
    let ipc_ns = crate::ipc::ns::current();
    let mut table = ipc_ns.shmid2shm.write();
    // `shmget` on an existing key answers with the id that key already has,
    // as Linux does -- not a second id for the same segment.
    if let Some((&id, _)) = table.iter().find(|(_, g)| Arc::ptr_eq(g, guard)) {
        return Ok(id);
    }
    // A segment outlives the process that made it: that is what shmget(2)
    // promises, and it is why `ipcs -m` can show one with nothing attached.
    // So the table is the only thing holding those alive, and without a bound
    // a loop of `shmget(IPC_PRIVATE, ...)` would pin memory for ever from an
    // ordinary process. Linux bounds it the same way and with the same error.
    if table.len() >= ipc_ns.limits.shmmni() {
        return Err(LxError::ENOSPC);
    }
    let ipc_ns = crate::ipc::ns::current();
    let want = ipc_ns.limits.take_next_id(crate::ipc::ns::IpcKind::Shm);
    let mut next = ipc_ns.next_shmid.lock();
    let id = crate::ipc::ns::pick_id(want, &mut next, |i| table.contains_key(&i))?;
    table.insert(id, guard.clone());
    Ok(id)
}

/// `/proc/sysvipc/shm`: one line per segment in the 64-bit kernel's column
/// layout (`sysvipc_shm_proc_show`, ipc/shm.c), consumed by `ipcs -m`. `rss`
/// is what the segment has committed; there is no swap.
pub fn shm_proc_table() -> alloc::string::String {
    use core::fmt::Write as _;
    let mut out = alloc::string::String::from(
        "       key      shmid perms                  size  cpid  lpid nattch   uid   gid  cuid  cgid      atime      dtime      ctime                   rss                  swap\n",
    );
    for (id, guard) in crate::ipc::ns::current().shmid2shm.read().iter() {
        let guard = guard.lock();
        let ds = *guard.shmid_ds.lock();
        let vmo = &guard.shared_guard;
        let rss = vmo.committed_pages_in_range(0, pages(vmo.len())) * PAGE_SIZE;
        let _ = writeln!(
            out,
            "{:>10} {:>10} {:>5o} {:>21} {:>5} {:>5}  {:>5} {:>5} {:>5} {:>5} {:>5} {:>10} {:>10} {:>10} {:>21} {:>21}",
            ds.perm.key as i32,
            id,
            ds.perm.mode,
            ds.segsz,
            ds.cpid,
            ds.lpid,
            ds.nattch,
            ds.perm.uid,
            ds.perm.gid,
            ds.perm.cuid,
            ds.perm.cgid,
            ds.atime,
            ds.dtime,
            ds.ctime,
            rss,
            0,
        );
    }
    out
}

/// The segment an id names, from any process.
pub fn shm_lookup(id: ShmId) -> Option<Arc<Mutex<ShmGuard>>> {
    crate::ipc::ns::current().shmid2shm.read().get(&id).cloned()
}

/// `ipc_get_maxidx` for the segment table: the highest INDEX in use, or
/// `None` when there is no segment. Linux's index is the slot in its idr and
/// `SHM_STAT` is asked by index; here ids are handed out from 1 and never
/// reused, so slot `i` is id `i + 1`. `SHM_INFO` and `IPC_INFO` return this
/// so that `ipcs -m` knows how far to walk with `SHM_STAT`.
pub fn shm_max_index() -> Option<usize> {
    crate::ipc::ns::current()
        .shmid2shm
        .read()
        .keys()
        .next_back()
        .map(|&id| id - 1)
}

/// `shmctl(idx, SHM_STAT, ..)`: the segment in slot `idx`, with the id the
/// call returns for it. `None` is `EINVAL` (`ipc_lock` fails on an empty
/// slot).
pub fn shm_at_index(idx: usize) -> Option<(ShmId, Arc<Mutex<ShmGuard>>)> {
    let id = idx.checked_add(1)?;
    shm_lookup(id).map(|guard| (id, guard))
}

/// `shm_get_stat`, for `SHM_INFO`: how many segments exist, the pages they
/// add up to (`shm_tot`) and the pages of those that are resident
/// (`shm_rss`). It used to answer zero for all three.
pub fn shm_totals() -> (usize, usize, usize) {
    let ipc_ns = crate::ipc::ns::current();
    let table = ipc_ns.shmid2shm.read();
    let (mut tot, mut rss) = (0, 0);
    for guard in table.values() {
        let vmo = &guard.lock().shared_guard;
        let len = pages(vmo.len());
        tot += len;
        rss += vmo.committed_pages_in_range(0, len);
    }
    (table.len(), tot, rss)
}

/// `shmctl(id, IPC_RMID, ..)` when nothing is attached: drop the id now.
/// Prefer [`shm_unlink`], which matches Linux's deferred destroy under
/// [`SHM_DEST`].
pub fn shm_unregister(id: ShmId) -> bool {
    crate::ipc::ns::current()
        .shmid2shm
        .write()
        .remove(&id)
        .is_some()
}

/// `SHM_DEST` in `shmid_ds.shm_perm.mode`: the segment was `IPC_RMID`'d and
/// will be destroyed on the last detach (`include/uapi/linux/shm.h`). Same
/// numeric value as `IPC_CREAT`, but that flag lives in `shmget`'s argument,
/// not in the stored mode.
pub const SHM_DEST: u32 = 0o1000;
/// `shm_perm.mode` of a segment `SHM_LOCK` has locked into RAM.
pub const SHM_LOCKED: u32 = 0o2000;

/// Take `guard` out of the key table, and only when the key still names
/// **this** segment.
///
/// It used to be `ShmGuard::remove(&self)`, which is the same code with two
/// defects that the `&self` receiver is what made possible:
///
/// * The caller holds the segment's `Mutex` while this takes `KEY2SHM`, and
///   `shmget` ([`ShmIdentifier::new_shared_guard`]) holds `KEY2SHM` while it
///   locks the segment to compare sizes and permissions. The same two locks in
///   opposite orders, and `kernel_hal::sync` locks spin with the interrupts
///   off: the two CPUs never come back. The idiom that reaches it is the one
///   every user of the X11 shared-memory extension runs on every image --
///   `shmget` + `shmat` + `shmctl(IPC_RMID)` -- from as many clients as the
///   session has.
/// * It removed the entry under the segment's key without asking whether the
///   entry was still the segment's. After an `IPC_RMID` the key is free, so
///   somebody else's `shmget(key, IPC_CREAT)` files a NEW segment under it; a
///   second `IPC_RMID` on the old id then deleted that stranger's entry, and
///   the next `shmget(key)` either answered `ENOENT` or created a third
///   segment -- two programs that believed they shared memory quietly on
///   separate pages.
///
/// Lock order, which every path in this module follows: the tables first, then
/// the segment, then its `shmid_ds`.
fn unlink_key(key2shm: &mut BTreeMap<u32, Weak<Mutex<ShmGuard>>>, guard: &Arc<Mutex<ShmGuard>>) {
    // A private segment carries key 0 and was never filed, so there is
    // nothing of its own to take out -- and key 0 may not be touched.
    let key = guard.lock().shmid_ds.lock().perm.key;
    if key == 0 {
        return;
    }
    let ours = key2shm
        .get(&key)
        .and_then(Weak::upgrade)
        .is_some_and(|filed| Arc::ptr_eq(&filed, guard));
    if ours {
        key2shm.remove(&key);
    }
}

/// `shmctl(id, IPC_RMID, ..)` whole: free the key, and either destroy the
/// segment now or mark it [`SHM_DEST`] so it dies on the last detach.
///
/// Linux (`do_shm_rmid`): if anyone is still attached, the id **stays** in the
/// table and further `shmat` calls succeed -- that is the MIT-SHM idiom Mesa
/// and every X11 client use (`shmget` + `shmat` + `IPC_RMID` immediately,
/// then the X server `shmat`s the same id). Removing the id here made
/// Xwayland's attach fail with `EINVAL`, and Mesa logged
/// `Failed to attach to x11 shm` on every software frame under X11.
///
/// `false` means `id` does not name `guard` any more -- a second `IPC_RMID`
/// after the segment was already destroyed -- which shmctl(2) answers with
/// `EINVAL`. A second `IPC_RMID` while still `SHM_DEST` is success (no-op
/// beyond ensuring the key stays private).
pub fn shm_unlink(id: ShmId, guard: &Arc<Mutex<ShmGuard>>) -> bool {
    // Both tables before the segment: see `unlink_key`.
    let ipc_ns = crate::ipc::ns::current();
    let mut key2shm = ipc_ns.key2shm.write();
    let ipc_ns = crate::ipc::ns::current();
    let mut ids = ipc_ns.shmid2shm.write();
    if !ids.get(&id).is_some_and(|filed| Arc::ptr_eq(filed, guard)) {
        return false;
    }
    unlink_key(&mut key2shm, guard);
    let nattch = {
        let g = guard.lock();
        let mut ds = g.shmid_ds.lock();
        // Linux: "Do not find it any more" by key; the id stays until destroy.
        ds.perm.key = 0;
        if ds.nattch > 0 {
            ds.perm.mode |= SHM_DEST;
            return true;
        }
        ds.nattch
    };
    debug_assert_eq!(nattch, 0);
    ids.remove(&id);
    true
}

/// After a detach (`shmdt`, `exit`, `execve`): if the segment was marked
/// [`SHM_DEST`] and nobody is attached any more, drop it from the id table.
///
/// Safe to call on every detach; a live or unmarked segment is a no-op.
pub fn shm_destroy_if_orphaned(id: ShmId, guard: &Arc<Mutex<ShmGuard>>) {
    // Tables before the segment -- same order as `shm_unlink`.
    let ipc_ns = crate::ipc::ns::current();
    let mut ids = ipc_ns.shmid2shm.write();
    if !ids.get(&id).is_some_and(|filed| Arc::ptr_eq(filed, guard)) {
        return;
    }
    let doomed = {
        let g = guard.lock();
        let ds = g.shmid_ds.lock();
        ds.nattch == 0 && ds.perm.mode & SHM_DEST != 0
    };
    if doomed {
        ids.remove(&id);
    }
}

/// `do_shmat`'s count before the map: one more attachment of `guard`, taken
/// only while `id` still names it.
///
/// `shmat` looks the segment up, checks permissions, maps it and only then
/// used to count the attachment. An `IPC_RMID` landing in that window saw
/// `nattch == 0` and destroyed the id, and the late attach still succeeded on
/// a segment nobody could name any more. Linux closes the window by taking
/// `shm_nattch++` under the segment's lock, after `ipc_valid_object`, and
/// before `do_mmap`; this is the same step. The id table is held (read) for
/// the check and the count, and [`shm_unlink`] holds it (write) for its own
/// read of `nattch`, so the two are ordered: either the remove sees the
/// attachment and only marks [`SHM_DEST`] (and a `SHM_DEST` segment may still
/// be attached, as on Linux), or the attach sees the id gone and answers
/// `EIDRM`, as `do_shmat` does when `ipc_valid_object` fails.
///
/// A failed map must hand the count back with [`shm_attach_cancel`]; a
/// successful one stamps it with [`ShmGuard::attached`].
pub fn shm_attach_reserve(id: ShmId, guard: &Arc<Mutex<ShmGuard>>) -> Result<(), LxError> {
    // Tables before the segment -- same order as `shm_unlink`.
    let ipc_ns = crate::ipc::ns::current();
    let ids = ipc_ns.shmid2shm.read();
    if !ids.get(&id).is_some_and(|filed| Arc::ptr_eq(filed, guard)) {
        return Err(LxError::EIDRM);
    }
    guard.lock().shmid_ds.lock().nattch += 1;
    Ok(())
}

/// `do_shmat`'s `out_nattch`: the map failed, so the attachment
/// [`shm_attach_reserve`] counted never existed. Destroys the segment when it
/// was removed meanwhile and this was the last count (`shm_may_destroy`).
pub fn shm_attach_cancel(id: ShmId, guard: &Arc<Mutex<ShmGuard>>) {
    {
        let g = guard.lock();
        let mut ds = g.shmid_ds.lock();
        ds.nattch = ds.nattch.saturating_sub(1);
    }
    shm_destroy_if_orphaned(id, guard);
}

/// Free the key of a segment nobody is going to remove by id. Only the tests
/// of this module need it; `shmctl` goes through [`shm_unlink`].
#[cfg(test)]
fn shm_unlink_key_only(guard: &Arc<Mutex<ShmGuard>>) {
    let ipc_ns = crate::ipc::ns::current();
    let mut key2shm = ipc_ns.key2shm.write();
    unlink_key(&mut key2shm, guard);
}

/// shmid data structure
///
/// struct shmid_ds
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ShmidDs {
    /// Ownership and permissions
    pub perm: IpcPerm,
    /// Size of segment (bytes)
    pub segsz: usize,
    /// Last attach time
    pub atime: usize,
    /// Last detach time
    pub dtime: usize,
    /// Last change time
    pub ctime: usize,
    /// PID of creator
    pub cpid: u32,
    /// PID of last shmat(2)/shmdt(2)
    pub lpid: u32,
    /// number of current attaches
    pub nattch: usize,
    /// `__unused4` and `__unused5` of `shmid64_ds`, the reserved tail that
    /// makes this struct the 112 bytes a libc hands to `shmctl`. Same story
    /// as [`SemidDs`](crate::ipc::SemidDs): without them `IPC_STAT` wrote 96
    /// bytes into a 112-byte buffer.
    __unused4: usize,
    __unused5: usize,
}

/// shared memory Identifier for process
#[derive(Clone)]
pub struct ShmIdentifier {
    /// Shared memory address
    pub addr: usize,
    /// Shared memory buffer and data
    pub guard: Arc<Mutex<ShmGuard>>,
}

/// shared memory buffer and data
pub struct ShmGuard {
    /// shared memory buffer
    pub shared_guard: Arc<VmObject>,
    /// shared memory data
    pub shmid_ds: Mutex<ShmidDs>,
}

impl ShmIdentifier {
    /// set the shared memory address on attach
    pub fn set_addr(&mut self, addr: usize) {
        self.addr = addr;
    }

    /// Get or create a ShmGuard, following shmget(2).
    ///
    /// `key == 0` is `IPC_PRIVATE`, and the whole point of it is that the
    /// caller gets a segment nobody else can name. This used to look `0` up in
    /// the key map like any other key, so the *second* `shmget(IPC_PRIVATE, ..)`
    /// in the lifetime of the first segment came back with that same segment:
    /// two unrelated buffers on the same pages, and a caller that asked for
    /// more bytes than the first one silently got the smaller VMO. X11's
    /// MIT-SHM allocates every image with `shmget(IPC_PRIVATE, ...)`, so an X
    /// session aliased all of them onto one buffer; Wayland, which uses
    /// `memfd`, never went through here. A private segment now bypasses the
    /// map on the way in and on the way out.
    ///
    /// The other half is the one `msgget` already had and this did not: a key
    /// that does not exist and no `IPC_CREAT` is `ENOENT`, not a silent
    /// create. Programs use a bare `shmget(key, 0, 0)` to ask whether a
    /// segment is there.
    ///
    /// And a segment is created only at a size `newseg` accepts: between
    /// `SHMMIN` and `SHMMAX` (`EINVAL`). Zero created an empty segment, and a
    /// size near `usize::MAX` had `pages()` wrap to nothing while `shm_segsz`
    /// reported the whole request, so `shmat` handed out a mapping of no
    /// pages under a size the caller believed in.
    pub fn new_shared_guard(
        key: u32,
        memsize: usize,
        flags: usize,
        cpid: u32,
        uid: u32,
        gid: u32,
        groups: &[u32],
    ) -> Result<Arc<Mutex<ShmGuard>>, LxError> {
        // `SHM_HUGETLB` with a size other than the pool's (`SHM_HUGE_*`, the
        // same bits as `MAP_HUGE_*`) names no `hstate`.
        let huge = flags & SHM_HUGETLB != 0;
        if huge && !crate::hugetlb::size_ok(flags) {
            return Err(LxError::EINVAL);
        }
        let ipc_ns = crate::ipc::ns::current();
        // The pages of the segments there are, for `shm_ctlall` below:
        // counted before the key table is locked (they take each segment's
        // lock), and only when `kernel.shmall` was lowered from its
        // unreachable default.
        let shm_tot = if ipc_ns.limits.shmall() < SHMMAX {
            shm_totals().1
        } else {
            0
        };
        let mut key2shm = ipc_ns.key2shm.write();
        let flag = IpcGetFlag::from_bits_truncate(flags);

        if key != 0 {
            // found in the map
            if let Some(weak_guard) = key2shm.get(&key) {
                if let Some(guard) = weak_guard.upgrade() {
                    if flag.contains(IpcGetFlag::CREAT) && flag.contains(IpcGetFlag::EXCLUSIVE) {
                        // exclusive
                        return Err(LxError::EEXIST);
                    }
                    // `semget` already refused an existing set smaller than
                    // what was asked for; this is the same question, and the
                    // answer here was a segment the caller believes is bigger
                    // than it is, so every access past the end is a fault it
                    // had no way to see coming.
                    if memsize > guard.lock().segsz() {
                        return Err(LxError::EINVAL);
                    }
                    // Somebody else's segment. See `msg_get`.
                    if !guard
                        .lock()
                        .may_access(uid, gid, groups, IpcPerm::requested_mode(flags))
                    {
                        return Err(LxError::EACCES);
                    }
                    return Ok(guard);
                }
            }
            if !flag.contains(IpcGetFlag::CREAT) {
                return Err(LxError::ENOENT);
            }
        }
        let npages = shm_segment_pages_under(memsize, ipc_ns.limits.shmmax())?;
        // `shm_ctlall`: pages of segments in this namespace, `ENOSPC` past
        // it (`newseg`'s `ns->shm_tot + numpages > ns->shm_ctlall`).
        if shm_tot.saturating_add(npages) > ipc_ns.limits.shmall() {
            return Err(LxError::ENOSPC);
        }
        let shared_guard = Arc::new(Mutex::new(ShmGuard {
            shared_guard: {
                // A huge-page segment is whole huge pages from the pool,
                // taken now (`hugetlb_file_setup`): `ENOMEM` when it is short.
                let vmo = if huge {
                    let n = memsize.div_ceil(crate::hugetlb::HPAGE_SIZE);
                    crate::hugetlb::new_object(n, flags & SHM_NORESERVE != 0, true)?
                } else {
                    VmObject::new_paged(npages)
                };
                // A SysV segment is shared memory by definition; a fork must
                // never privatize an attached segment.
                vmo.set_share_on_fork();
                vmo
            },
            shmid_ds: Mutex::new(ShmidDs {
                perm: IpcPerm {
                    key,
                    uid,
                    gid,
                    cuid: uid,
                    cgid: gid,
                    // least significant 9 bits
                    mode: (flags as u32) & 0x1ff,
                    __seq: 0,
                    __pad1: 0,
                    __pad2: 0,
                    __pad0: Default::default(),
                },
                segsz: memsize,
                atime: 0,
                dtime: 0,
                ctime: TimeSpec::now().sec,
                cpid,
                lpid: 0,
                nattch: 0,
                __unused4: 0,
                __unused5: 0,
            }),
        }));
        // insert to global map — but never a private segment: it has no name,
        // so nothing may ever find it again.
        if key != 0 {
            key2shm.insert(key, Arc::downgrade(&shared_guard));
        }
        Ok(shared_guard)
    }
}

impl ShmGuard {
    /// `shmat(2)` by `pid`: one more attachment, and the last pid to touch
    /// the segment.
    pub fn attach(&self, pid: u32) {
        self.account_attach();
        self.shmid_ds.lock().lpid = pid;
    }

    /// The attachment [`shm_attach_reserve`] counted is mapped: its time,
    /// and `pid` as the last to touch the segment (`shm_open`).
    pub fn attached(&self, pid: u32) {
        let mut ds = self.shmid_ds.lock();
        ds.atime = TimeSpec::now().sec;
        ds.lpid = pid;
    }

    /// `shmdt(2)` by `pid`: one attachment fewer, and the last pid to touch
    /// the segment.
    pub fn detach(&self, pid: u32) {
        self.account_detach();
        self.shmid_ds.lock().lpid = pid;
    }

    /// One more attachment, with its time: what `shmat` and the copy a
    /// `fork` makes have in common (`shm_open` in ipc/shm.c).
    pub fn account_attach(&self) {
        let mut ds = self.shmid_ds.lock();
        ds.atime = TimeSpec::now().sec;
        ds.nattch += 1;
    }

    /// One attachment fewer, with its time: what `shmdt`, `exit` and
    /// `execve` have in common (`shm_close`).
    pub fn account_detach(&self) {
        let mut ds = self.shmid_ds.lock();
        ds.dtime = TimeSpec::now().sec;
        // Guard against underflow if detach is called without a matching
        // attach, which would otherwise wrap `nattch` to a huge value and
        // prevent the segment from ever being cleaned up.
        ds.nattch = ds.nattch.saturating_sub(1);
    }

    /// set last change time
    pub fn ctime(&self) {
        self.shmid_ds.lock().ctime = TimeSpec::now().sec;
    }

    /// `IPC_SET`: owner and permission bits, per shmctl(2).
    ///
    /// Only the owner, the creator or a privileged caller may do this; anyone
    /// else gets `EPERM`. Without that check the `shmid_ds` userspace handed
    /// in rewrote `uid` and `gid`, so naming the id was enough to take the
    /// segment over -- see [`IpcPerm::may_control`].
    pub fn set(&self, new: &ShmidDs, euid: u32) -> Result<(), LxError> {
        let mut lock = self.shmid_ds.lock();
        if !lock.perm.may_control(euid) {
            return Err(LxError::EPERM);
        }
        lock.perm.uid = new.perm.uid;
        lock.perm.gid = new.perm.gid;
        // Linux keeps SHM_DEST / SHM_LOCKED; only the nine permission bits
        // come from userspace.
        lock.perm.mode = (lock.perm.mode & !0x1ff) | (new.perm.mode & 0x1ff);
        Ok(())
    }

    /// `SHM_LOCK` (`locked`) or `SHM_UNLOCK`: the [`SHM_LOCKED`] bit that
    /// `IPC_STAT` shows. There is no swap, so the pages already stay in RAM.
    pub fn set_locked(&self, locked: bool) {
        let mut ds = self.shmid_ds.lock();
        if locked {
            ds.perm.mode |= SHM_LOCKED;
        } else {
            ds.perm.mode &= !SHM_LOCKED;
        }
    }

    /// Whether `euid` may `IPC_SET` or `IPC_RMID` this segment.
    pub fn may_control(&self, euid: u32) -> bool {
        self.shmid_ds.lock().perm.may_control(euid)
    }

    /// Whether `euid`/`egid` may use this segment for `want`: `IPC_R` to
    /// attach read-only, `IPC_R | IPC_W` otherwise, `IPC_R` for an
    /// `IPC_STAT`. See [`IpcPerm::may_access`].
    pub fn may_access(&self, euid: u32, egid: u32, groups: &[u32], want: u32) -> bool {
        self.shmid_ds
            .lock()
            .perm
            .may_access(euid, egid, groups, want)
    }

    /// [`may_access`](Self::may_access), with `CAP_IPC_OWNER` said: see
    /// [`IpcPerm::may_access_cap`].
    pub fn may_access_cap(
        &self,
        ipc_owner: bool,
        euid: u32,
        egid: u32,
        groups: &[u32],
        want: u32,
    ) -> bool {
        self.shmid_ds
            .lock()
            .perm
            .may_access_cap(ipc_owner, euid, egid, groups, want)
    }

    /// The segment's size in bytes, as `shmget` and `IPC_STAT` report it.
    pub fn segsz(&self) -> usize {
        self.shmid_ds.lock().segsz
    }
}

/// System V shared memory had no tests, and `shmget` had the same two gaps as
/// `semget` — with a much sharper edge on one of them.
///
/// `shmget(IPC_PRIVATE, size, ...)` is how X11's MIT-SHM allocates every
/// single image, and how most code asks for "a shared buffer that is mine".
/// Key 0 was looked up in the key table like any other key, so from the second
/// call onwards, for as long as the first segment stayed alive, every caller
/// got **that same segment back**: unrelated buffers on the same pages, and a
/// caller asking for more bytes than the first one silently handed a VMO too
/// small for what it was about to write. Wayland allocates through `memfd` and
/// never comes here, which is the shape of "it works under Wayland and not
/// under X".
/// `SHMMIN`: the smallest segment `shmget` creates (`include/uapi/linux/shm.h`).
pub const SHMMIN: usize = 1;
/// `SHMMAX`: the largest, Linux's `ULONG_MAX - (1UL << 24)` default. The
/// same number `shmctl(IPC_INFO)` reports.
pub const SHMMAX: usize = usize::MAX - (1 << 24);
/// `SHM_HUGETLB`: a segment of huge pages from the hugetlb pool
/// (`crate::hugetlb`), its size rounded up to whole huge pages. It shares the numeric value of `IPC_NOWAIT` (which
/// `shmget` does not take), and `from_bits_truncate` used to swallow it
/// while creating a normal paged VMO.
pub const SHM_HUGETLB: usize = 0o4000;
/// `SHM_NORESERVE`: a huge-page segment takes each page on its first use
/// instead of at `shmget` (`SIGBUS` then when the pool has none).
pub const SHM_NORESERVE: usize = 0o10000;

/// `newseg`'s size check, and the page count the segment gets: `size <
/// SHMMIN || size > ns->shm_ctlmax` is `EINVAL`; what is left cannot
/// overflow the page rounding, which is what `SHMMAX` is for.
pub fn shm_segment_pages(size: usize) -> Result<usize, LxError> {
    shm_segment_pages_under(size, SHMMAX)
}

/// [`shm_segment_pages`] against a `kernel.shmmax` of `shmmax` (`newseg`:
/// `size < SHMMIN || size > ns->shm_ctlmax` is `EINVAL`; LTP shmget02).
pub fn shm_segment_pages_under(size: usize, shmmax: usize) -> Result<usize, LxError> {
    if size < SHMMIN || size > shmmax {
        return Err(LxError::EINVAL);
    }
    Ok(pages(size))
}

#[cfg(test)]
mod shm_tests {
    use super::*;
    use crate::ipc::{IPC_R, IPC_W};

    extern crate std;

    /// `IPC_CREAT`, as userspace spells it.
    const CREAT: usize = 0o1000;
    /// `IPC_EXCL`.
    const EXCL: usize = 0o2000;
    /// Any pid; the field is only bookkeeping here.
    const PID: u32 = 42;
    /// `euid == 0`.
    const ROOT: u32 = 0;
    /// The owner in the ownership tests.
    const OWNER: u32 = 1000;
    /// Somebody else.
    const STRANGER: u32 = 1001;

    /// `KEY2SHM` is process-wide and cargo runs a crate's tests in threads.
    fn test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn get(key: u32, size: usize, flags: usize) -> Result<Arc<Mutex<ShmGuard>>, LxError> {
        owned_get(key, size, flags, ROOT)
    }

    /// `shmget` as `uid` -- the creator `shmctl` then measures a caller
    /// against.
    fn owned_get(
        key: u32,
        size: usize,
        flags: usize,
        uid: u32,
    ) -> Result<Arc<Mutex<ShmGuard>>, LxError> {
        ShmIdentifier::new_shared_guard(key, size, flags, PID, uid, uid, &[])
    }

    /// Clear the system-wide id table between tests: it is process-wide and
    /// other tests in this module create segments too.
    fn clear_ids() {
        crate::ipc::ns::current().shmid2shm.write().clear();
    }

    // ---- the id `shmget` hands out ---------------------------------------

    /// The bug that broke the X11 shared-memory extension. The id was an
    /// index into the CALLING process's own map, counted from 0 per process,
    /// so the number a client sent to the X server named a different segment
    /// there -- or nothing at all. It has to mean the same segment
    /// everywhere, because passing it to another program is what it is for.
    /// `ipcs -m` reads `/proc/sysvipc/shm`, which did not exist.
    #[test]
    fn the_proc_table_lists_every_registered_segment_in_the_kernels_layout() {
        let _guard = test_lock();
        clear_ids();
        let header = "       key      shmid perms                  size  cpid  lpid nattch   uid   gid  cuid  cgid      atime      dtime      ctime                   rss                  swap\n";
        assert_eq!(
            shm_proc_table(),
            header,
            "an empty system is the header alone"
        );
        let seg = owned_get(0xffff_fff0, 8192, CREAT | 0o640, OWNER).unwrap();
        let id = shm_register(&seg).unwrap();
        seg.lock().attach(77);
        let table = shm_proc_table();
        let lines: std::vec::Vec<&str> = table.lines().collect();
        assert_eq!(
            lines.len(),
            2,
            "a header and one line per segment:\n{table}"
        );
        use alloc::string::ToString as _;
        let row: std::vec::Vec<&str> = lines[1].split_whitespace().collect();
        assert_eq!(row[0], "-16", "the key, as a signed int");
        assert_eq!(row[1], id.to_string());
        assert_eq!(row[2], "640");
        assert_eq!(row[3], "8192", "segsz");
        assert_eq!(row[4], PID.to_string(), "cpid");
        assert_eq!(row[5], "77", "lpid, the last to attach");
        assert_eq!(row[6], "1", "nattch");
        assert_eq!(
            &row[7..11],
            [
                OWNER.to_string(),
                OWNER.to_string(),
                OWNER.to_string(),
                OWNER.to_string()
            ]
        );
        assert_ne!(row[11], "0", "atime: attached now");
        assert_eq!(row[12], "0", "dtime: never detached");
        assert_ne!(row[13], "0", "ctime");
        assert_eq!(row.len(), 16, "rss and swap close the line");
        assert!(shm_unregister(id));
        assert_eq!(shm_proc_table(), header);
        clear_ids();
    }

    /// busybox `ipcs -m`: `maxid = shmctl(0, SHM_INFO, &info)`, then
    /// `SHM_STAT` over `0..=maxid`, skipping the indexes that answer EINVAL.
    /// `SHM_INFO` used to answer 0 and all-zero totals whatever existed,
    /// and `SHM_STAT` took its argument as an id, not an index.
    #[test]
    fn the_index_walk_of_ipcs_finds_every_segment() {
        let _guard = test_lock();
        clear_ids();
        assert_eq!(shm_max_index(), None, "nothing to walk");
        assert_eq!(shm_totals(), (0, 0, 0));
        let a = shm_register(&get(0xffff_ff01, 8192, CREAT | 0o600).unwrap()).unwrap();
        let b = shm_register(&get(0xffff_ff02, 4096 * 3, CREAT | 0o600).unwrap()).unwrap();
        assert_eq!(shm_max_index(), Some(b - 1));
        let (id, _) = shm_at_index(b - 1).unwrap();
        assert_eq!(id, b);
        assert_eq!(shm_at_index(a - 1).unwrap().0, a);
        assert!(shm_at_index(b).is_none(), "one past the last slot");
        assert!(shm_at_index(usize::MAX).is_none());
        let (used, tot, rss) = shm_totals();
        assert_eq!(used, 2);
        assert_eq!(tot, 2 + 3, "pages, not bytes");
        assert!(rss <= tot);
        // A removed segment leaves its slot empty and the walk skips it.
        shm_unregister(a);
        assert!(shm_at_index(a - 1).is_none());
        assert_eq!(shm_max_index(), Some(b - 1));
        assert_eq!(shm_totals().0, 1);
    }

    #[test]
    fn an_id_names_the_same_segment_from_anywhere() {
        let _guard = test_lock();
        clear_ids();
        let client_image = get(0, 4096, CREAT | 0o666).unwrap();
        let id = shm_register(&client_image).unwrap();
        // The other program has only the number.
        let seen_by_the_server = shm_lookup(id).unwrap();
        assert!(Arc::ptr_eq(&seen_by_the_server, &client_image));
        // And what it writes is what the client reads.
        seen_by_the_server
            .lock()
            .shared_guard
            .write(0, b"un frame")
            .unwrap();
        let mut back = [0u8; 8];
        client_image.lock().shared_guard.read(0, &mut back).unwrap();
        assert_eq!(&back, b"un frame");
    }

    /// Two segments never share an id, whoever made them. Per-process
    /// counting gave both of them 0.
    #[test]
    fn two_segments_never_share_an_id() {
        let _guard = test_lock();
        clear_ids();
        let a = get(0, 4096, CREAT | 0o666).unwrap();
        let b = get(0, 4096, CREAT | 0o666).unwrap();
        let ia = shm_register(&a).unwrap();
        let ib = shm_register(&b).unwrap();
        assert_ne!(ia, ib);
        assert!(Arc::ptr_eq(&shm_lookup(ia).unwrap(), &a));
        assert!(Arc::ptr_eq(&shm_lookup(ib).unwrap(), &b));
    }

    /// `shmget` on a key that already has a segment answers with the id that
    /// segment already has, as Linux does.
    #[test]
    fn the_same_segment_keeps_the_same_id() {
        let _guard = test_lock();
        clear_ids();
        let first = get(0x515e, 4096, CREAT | 0o666).unwrap();
        let again = get(0x515e, 4096, 0o666).unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(shm_register(&first).unwrap(), shm_register(&again).unwrap());
    }

    /// An id is never handed out twice, so a program holding a stale one
    /// finds nothing rather than somebody else's memory.
    #[test]
    fn an_id_is_never_reused() {
        let _guard = test_lock();
        clear_ids();
        let a = get(0, 4096, CREAT | 0o666).unwrap();
        let id = shm_register(&a).unwrap();
        assert!(shm_unregister(id));
        drop(a);
        let b = get(0, 4096, CREAT | 0o666).unwrap();
        assert_ne!(shm_register(&b).unwrap(), id);
        assert!(shm_lookup(id).is_none());
    }

    /// `IPC_RMID` with nobody attached destroys the id immediately; the
    /// memory stays alive for whoever still holds an `Arc` to the guard.
    #[test]
    fn removing_the_id_does_not_take_the_memory_with_it() {
        let _guard = test_lock();
        clear_ids();
        let attached = get(0, 4096, CREAT | 0o666).unwrap();
        let id = shm_register(&attached).unwrap();
        assert!(shm_unregister(id));
        assert!(shm_lookup(id).is_none());
        // Still writable by whoever holds it.
        attached
            .lock()
            .shared_guard
            .write(0, b"sigue viva")
            .unwrap();
        // And removing it twice is not an error the second time round.
        assert!(!shm_unregister(id));
    }

    /// Mesa / MIT-SHM: `shmget` + `shmat` + `IPC_RMID`, then the X server
    /// `shmat`s the same id. Linux keeps the id under `SHM_DEST` until the
    /// last detach; removing it early is exactly `Failed to attach to x11 shm`.
    #[test]
    fn ipc_rmid_keeps_the_id_alive_while_anyone_is_attached() {
        let _guard = test_lock();
        clear_ids();
        let seg = get(0, 4096, CREAT | 0o600).unwrap();
        let id = shm_register(&seg).unwrap();
        seg.lock().attach(1); // client shmat
        assert!(shm_unlink(id, &seg), "IPC_RMID after client attach");
        assert!(
            shm_lookup(id).is_some(),
            "id must still name the segment for the X server"
        );
        assert_ne!(
            seg.lock().shmid_ds.lock().perm.mode & SHM_DEST,
            0,
            "marked SHM_DEST"
        );
        // Xwayland shmat -- the path es2gears_x11 takes every frame.
        assert!(seg.lock().may_access(ROOT, ROOT, &[], IPC_R | IPC_W));
        seg.lock().attach(2);
        assert_eq!(seg.lock().shmid_ds.lock().nattch, 2);
        seg.lock().detach(2);
        shm_destroy_if_orphaned(id, &seg);
        assert!(shm_lookup(id).is_some(), "client still holds it");
        seg.lock().detach(1);
        shm_destroy_if_orphaned(id, &seg);
        assert!(
            shm_lookup(id).is_none(),
            "last detach destroys a SHM_DEST segment"
        );
        clear_ids();
    }

    /// `IPC_RMID` makes the key private in the SEGMENT's own `shmid_ds`, not
    /// only in the key table. Linux's `do_shm_rmid` writes
    /// `shp->shm_perm.key = IPC_PRIVATE`, and that field is the first column
    /// of `/proc/sysvipc/shm`: `ipcs -m` shows a removed-but-attached segment
    /// with key 0, and nothing goes looking for it under a key that no longer
    /// leads anywhere. It is also what makes a second `unlink_key` on the
    /// same segment a no-op by its own first line.
    ///
    /// Every test of that pair before this one used a PRIVATE segment, whose
    /// key was 0 before the removal as well, so leaving the field alone
    /// answered the same for all of them.
    #[test]
    fn ipc_rmid_makes_the_key_private_in_the_segment_itself() {
        let _guard = test_lock();
        clear_ids();
        const KEY: u32 = 0x5b_2012;
        let seg = get(KEY, PAGE_SIZE, CREAT | 0o666).unwrap();
        let id = shm_register(&seg).unwrap();
        assert_eq!(seg.lock().shmid_ds.lock().perm.key, KEY);

        // Attached, so the segment outlives the removal and can be asked.
        seg.lock().attach(1);
        assert!(shm_unlink(id, &seg), "IPC_RMID on a segment with a key");
        assert_eq!(
            seg.lock().shmid_ds.lock().perm.key,
            0,
            "a removed segment carries no key of its own any more"
        );
        let table = shm_proc_table();
        let line = table.lines().nth(1).expect("the one segment registered");
        assert_eq!(
            line.split_whitespace().next(),
            Some("0"),
            "and ipcs -m reads that zero out of /proc/sysvipc/shm: {}",
            line
        );

        seg.lock().detach(1);
        shm_destroy_if_orphaned(id, &seg);
        clear_ids();
    }

    /// The `shmat`/`IPC_RMID` race, both ways round. An attach counted
    /// before the remove keeps the id alive under `SHM_DEST`; one that comes
    /// after the id is gone is `EIDRM`, never a mapping of a nameless
    /// segment; and a map that fails after counting hands the count back and
    /// destroys what the remove left for the last detach.
    #[test]
    fn shmat_counts_before_mapping_so_ipc_rmid_cannot_slip_in_between() {
        let _guard = test_lock();
        clear_ids();
        // Reserved first: the remove sees the attachment.
        let seg = get(0, 4096, CREAT | 0o600).unwrap();
        let id = shm_register(&seg).unwrap();
        shm_attach_reserve(id, &seg).unwrap();
        assert!(shm_unlink(id, &seg));
        assert!(shm_lookup(id).is_some(), "an attach in flight keeps the id");
        assert_ne!(seg.lock().shmid_ds.lock().perm.mode & SHM_DEST, 0);
        seg.lock().attached(PID);
        assert_eq!(seg.lock().shmid_ds.lock().lpid, PID);
        seg.lock().detach(PID);
        shm_destroy_if_orphaned(id, &seg);
        assert!(shm_lookup(id).is_none());

        // Removed first: the late attach is refused.
        let seg = get(0, 4096, CREAT | 0o600).unwrap();
        let id = shm_register(&seg).unwrap();
        assert!(shm_unlink(id, &seg));
        assert_eq!(shm_attach_reserve(id, &seg), Err(LxError::EIDRM));
        assert_eq!(seg.lock().shmid_ds.lock().nattch, 0);

        // Counted, removed, then the map failed: nothing is left behind.
        let seg = get(0, 4096, CREAT | 0o600).unwrap();
        let id = shm_register(&seg).unwrap();
        shm_attach_reserve(id, &seg).unwrap();
        assert!(shm_unlink(id, &seg));
        shm_attach_cancel(id, &seg);
        assert_eq!(seg.lock().shmid_ds.lock().nattch, 0);
        assert!(shm_lookup(id).is_none(), "the failed attach was the last");
        clear_ids();
    }

    /// `IPC_RMID` with no attaches removes the id at once (Linux `do_shm_rmid`
    /// when `shm_nattch == 0`).
    #[test]
    fn ipc_rmid_with_no_attaches_destroys_immediately() {
        let _guard = test_lock();
        clear_ids();
        let seg = get(0, 4096, CREAT | 0o666).unwrap();
        let id = shm_register(&seg).unwrap();
        assert!(shm_unlink(id, &seg));
        assert!(shm_lookup(id).is_none());
        assert!(!shm_unlink(id, &seg), "second IPC_RMID is EINVAL");
        clear_ids();
    }

    /// A segment outlives the process that created it, so the table is the
    /// only thing keeping it alive -- and a loop of `shmget` would pin memory
    /// for ever. Linux bounds it at `SHMMNI` and answers `ENOSPC`.
    #[test]
    fn the_number_of_segments_is_bounded() {
        let _guard = test_lock();
        clear_ids();
        {
            let ipc_ns = crate::ipc::ns::current();
            let mut table = ipc_ns.shmid2shm.write();
            let one = get(0, 4096, CREAT | 0o666).unwrap();
            for i in 0..SHMMNI {
                table.insert(1_000_000 + i, one.clone());
            }
        }
        let extra = get(0, 4096, CREAT | 0o666).unwrap();
        assert_eq!(shm_register(&extra), Err(LxError::ENOSPC));
        clear_ids();
        // The number is Linux's, so it is asserted apart from the code that
        // uses it -- a test built out of the constant moves with it.
        assert_eq!(SHMMNI, 4096);
    }

    /// The per-process map records where this process attached the segment,
    /// and that is what `shmdt(addr)` looks up. A later `shmget` for the same
    /// id must not reset it to 0, or the detach finds nothing and the mapping
    /// stays in the address space for good.
    #[test]
    fn asking_again_for_a_segment_does_not_forget_where_it_is_attached() {
        let _guard = test_lock();
        let seg = get(0, 4096, CREAT | 0o666).unwrap();
        let mut proc = crate::ipc::ShmProc::default();
        proc.add(7, seg.clone());
        proc.set(
            7,
            ShmIdentifier {
                addr: 0x4000,
                guard: seg.clone(),
            },
        );
        proc.add(7, seg.clone());
        assert_eq!(proc.get(7).unwrap().addr, 0x4000);
        assert_eq!(proc.get_id(0x4000), Some(7));
        proc.pop(7);
        assert!(proc.get(7).is_none());
    }

    #[test]
    fn a_number_that_names_nothing_is_not_a_segment() {
        let _guard = test_lock();
        clear_ids();
        assert!(shm_lookup(0).is_none());
        assert!(shm_lookup(999_999).is_none());
    }

    #[test]
    fn a_private_segment_is_fresh_every_time() {
        let _guard = test_lock();
        // The first one is kept alive on purpose: that is the whole condition
        // for the bug — an existing key-0 entry to alias onto.
        let a = get(0, 4096, CREAT | 0o666).unwrap();
        let b = get(0, 4096, CREAT | 0o666).unwrap();
        let c = get(0, 4096, CREAT | 0o666).unwrap();
        assert!(!Arc::ptr_eq(&a, &b));
        assert!(!Arc::ptr_eq(&a, &c));
        assert!(!Arc::ptr_eq(&b, &c));
    }

    #[test]
    fn a_private_segment_leaves_nothing_behind_in_the_key_table() {
        let _guard = test_lock();
        // The invariant the fix rests on, stated where a later edit will trip
        // over it: key 0 is never a row in the table, so no lookup can come
        // back with somebody's private segment.
        let _private = get(0, 4096, CREAT | 0o666).unwrap();
        assert!(!crate::ipc::ns::current().key2shm.read().contains_key(&0));
    }

    #[test]
    fn a_private_segment_never_needs_ipc_creat() {
        let _guard = test_lock();
        // shmget(2): with IPC_PRIVATE a new segment is created whatever the
        // flags say, so the ENOENT rule must not reach this path.
        let a = get(0, 8192, 0o666).unwrap();
        assert_eq!(a.lock().shared_guard.len(), 8192);
    }

    /// `SHM_HUGETLB` shares the value of `IPC_NOWAIT`; truncating it used to
    /// create a normal segment and answer success. A huge page size this
    /// kernel has no pool of (1 GiB) is `EINVAL`; the pool itself is the
    /// machine's, and `hugetlb`'s own test drives it.
    #[test]
    fn hugetlb_of_an_unknown_size_is_einval() {
        let _guard = test_lock();
        assert_eq!(
            get(0, 4096, CREAT | 0o666 | SHM_HUGETLB | (30 << 26)).err(),
            Some(LxError::EINVAL)
        );
        // Without the bit, the same request still works.
        assert!(get(0, 4096, CREAT | 0o666).is_ok());
    }

    #[test]
    fn two_private_segments_do_not_share_memory() {
        let _guard = test_lock();
        // This is what the aliasing actually did to a program: one buffer's
        // pixels turning up in another's.
        let a = get(0, 4096, CREAT | 0o666).unwrap();
        let b = get(0, 4096, CREAT | 0o666).unwrap();
        a.lock().shared_guard.write(0, b"del primero").unwrap();
        b.lock().shared_guard.write(0, b"del segundo").unwrap();
        let mut buf = [0u8; 11];
        a.lock().shared_guard.read(0, &mut buf).unwrap();
        assert_eq!(&buf, b"del primero");
    }

    #[test]
    fn a_private_segment_gets_the_size_it_asked_for() {
        let _guard = test_lock();
        // The nastiest form of the aliasing: ask for 64 KiB, be handed the
        // 4 KiB segment somebody else made first, then write 64 KiB into it.
        let _small = get(0, 4096, CREAT | 0o666).unwrap();
        let big = get(0, 64 * 1024, CREAT | 0o666).unwrap();
        assert_eq!(big.lock().shared_guard.len(), 64 * 1024);
        assert_eq!(big.lock().shmid_ds.lock().segsz, 64 * 1024);
        // And the far end of it is really there.
        big.lock()
            .shared_guard
            .write(64 * 1024 - 4, b"fin")
            .unwrap();
    }

    #[test]
    fn a_private_segment_records_key_zero() {
        let _guard = test_lock();
        let a = get(0, 4096, CREAT | 0o666).unwrap();
        assert_eq!(a.lock().shmid_ds.lock().perm.key, 0);
    }

    #[test]
    fn a_key_that_does_not_exist_without_ipc_creat_is_enoent() {
        let _guard = test_lock();
        // A bare shmget is how a program asks whether a segment is there. It
        // used to make one and answer "yes".
        assert_eq!(get(0x5b_0001, 4096, 0o666).err(), Some(LxError::ENOENT));
        let made = get(0x5b_0001, 4096, CREAT | 0o666).unwrap();
        let found = get(0x5b_0001, 4096, 0o666).unwrap();
        assert!(Arc::ptr_eq(&made, &found));
    }

    #[test]
    fn the_same_key_comes_back_as_the_same_segment() {
        let _guard = test_lock();
        let a = get(0x5b_0002, 4096, CREAT | 0o666).unwrap();
        let b = get(0x5b_0002, 4096, CREAT | 0o666).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        a.lock().shared_guard.write(0, b"compartido").unwrap();
        let mut buf = [0u8; 10];
        b.lock().shared_guard.read(0, &mut buf).unwrap();
        assert_eq!(&buf, b"compartido");
    }

    #[test]
    fn creat_and_excl_together_on_an_existing_key_is_eexist() {
        let _guard = test_lock();
        let _a = get(0x5b_0003, 4096, CREAT | 0o666).unwrap();
        assert_eq!(
            get(0x5b_0003, 4096, CREAT | EXCL | 0o666).err(),
            Some(LxError::EEXIST)
        );
    }

    #[test]
    fn excl_without_creat_returns_the_segment_that_is_there() {
        let _guard = test_lock();
        // shmget(2): IPC_EXCL only means anything alongside IPC_CREAT.
        let a = get(0x5b_0004, 4096, CREAT | 0o666).unwrap();
        let b = get(0x5b_0004, 4096, EXCL | 0o666).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
    }

    #[test]
    fn dropping_the_last_reference_frees_the_key() {
        let _guard = test_lock();
        let a = get(0x5b_0005, 4096, CREAT | 0o666).unwrap();
        drop(a);
        assert_eq!(get(0x5b_0005, 4096, 0o666).err(), Some(LxError::ENOENT));
    }

    #[test]
    fn removing_a_segment_frees_its_key_even_while_it_is_still_referenced() {
        let _guard = test_lock();
        let a = get(0x5b_0006, 4096, CREAT | 0o666).unwrap();
        shm_unlink_key_only(&a);
        assert_eq!(get(0x5b_0006, 4096, 0o666).err(), Some(LxError::ENOENT));
        let b = get(0x5b_0006, 4096, CREAT | 0o666).unwrap();
        assert!(!Arc::ptr_eq(&a, &b));
    }

    #[test]
    fn removing_a_private_segment_touches_nobody_elses_key() {
        let _guard = test_lock();
        // A private segment carries key 0, and `remove` used to take key 0 out
        // of the table — which, back when private segments were filed under
        // key 0, took the *next* caller's segment with it.
        let keyed = get(0x5b_0007, 4096, CREAT | 0o666).unwrap();
        let private = get(0, 4096, CREAT | 0o666).unwrap();
        shm_unlink_key_only(&private);
        let still_there = get(0x5b_0007, 4096, 0o666).unwrap();
        assert!(Arc::ptr_eq(&keyed, &still_there));
    }

    #[test]
    fn the_size_is_rounded_up_to_whole_pages_but_segsz_is_what_was_asked() {
        let _guard = test_lock();
        // shmat maps `vmo.len()`, so a segment of 100 bytes must still be a
        // whole page of mapping; `shmid_ds.segsz` is what shmctl(IPC_STAT)
        // reports and stays the requested size, as Linux does.
        let a = get(0, 100, CREAT | 0o666).unwrap();
        assert_eq!(a.lock().shared_guard.len(), 4096);
        assert_eq!(a.lock().shmid_ds.lock().segsz, 100);
        let b = get(0, 4097, CREAT | 0o666).unwrap();
        assert_eq!(b.lock().shared_guard.len(), 8192);
    }

    #[test]
    fn a_segment_survives_a_fork_as_shared_memory() {
        let _guard = test_lock();
        // A System V segment is shared by definition: were it privatised on
        // fork, a parent and child sharing a buffer would stop seeing each
        // other's writes.
        let a = get(0, 4096, CREAT | 0o666).unwrap();
        assert!(a.lock().shared_guard.is_shared_object());
    }

    #[test]
    fn attaching_and_detaching_counts_and_never_goes_below_zero() {
        let _guard = test_lock();
        let a = get(0, 4096, CREAT | 0o666).unwrap();
        let g = a.lock();
        assert_eq!(g.shmid_ds.lock().nattch, 0);
        g.attach(7);
        g.attach(8);
        assert_eq!(g.shmid_ds.lock().nattch, 2);
        assert_eq!(g.shmid_ds.lock().lpid, 8);
        g.detach(8);
        assert_eq!(g.shmid_ds.lock().nattch, 1);
        // A detach with no attach behind it must not wrap the count to
        // 2^64-1, which would keep the segment alive for ever.
        g.detach(9);
        g.detach(9);
        assert_eq!(g.shmid_ds.lock().nattch, 0);
        assert_eq!(g.shmid_ds.lock().lpid, 9);
    }

    #[test]
    fn the_shmid_ds_records_the_key_the_mode_and_the_creator() {
        let _guard = test_lock();
        let a = get(0x5b_0008, 4096, CREAT | 0o1666).unwrap();
        let g = a.lock();
        let ds = *g.shmid_ds.lock();
        assert_eq!(ds.perm.key, 0x5b_0008);
        assert_eq!(ds.cpid, PID);
        // Only the low nine bits are permissions; IPC_CREAT is not one.
        assert_eq!(ds.perm.mode, 0o666);
        assert_eq!(ds.atime, 0);
        assert_eq!(ds.dtime, 0);
    }

    #[test]
    fn ipc_set_takes_the_owner_and_the_low_nine_bits_of_the_mode() {
        let _guard = test_lock();
        let a = get(0x5b_0009, 4096, CREAT | 0o666).unwrap();
        let g = a.lock();
        let mut ds = *g.shmid_ds.lock();
        ds.perm.uid = 1000;
        ds.perm.gid = 1001;
        ds.perm.mode = 0o7654;
        ds.segsz = 1;
        assert_eq!(g.set(&ds, ROOT), Ok(()));
        let now = *g.shmid_ds.lock();
        assert_eq!(now.perm.uid, 1000);
        assert_eq!(now.perm.gid, 1001);
        assert_eq!(now.perm.mode, 0o654);
        assert_eq!(now.perm.key, 0x5b_0009, "IPC_SET never moves the key");
        assert_eq!(now.segsz, 4096, "nor resizes the segment");
    }

    // ---- who may change the segment --------------------------------------

    /// `shmget` filled `uid`, `gid`, `cuid` and `cgid` with zeros, whoever
    /// called it, so `shmctl(IPC_STAT)` reported every segment in the system
    /// as root's and there was nothing for a permission check to read.
    #[test]
    fn shmget_records_the_caller_as_owner_and_creator() {
        let _guard = test_lock();
        let a = ShmIdentifier::new_shared_guard(0, 4096, CREAT | 0o666, PID, OWNER, OWNER + 5, &[])
            .unwrap();
        let perm = a.lock().shmid_ds.lock().perm;
        assert_eq!(perm.uid, OWNER);
        assert_eq!(perm.gid, OWNER + 5);
        assert_eq!(perm.cuid, OWNER);
        assert_eq!(perm.cgid, OWNER + 5);
    }

    /// The whole of the old `set`: uid, gid and mode straight out of the
    /// buffer userspace handed in, with nobody asked, so naming the id was
    /// enough to take the segment over (shmctl(2): `EPERM`).
    #[test]
    fn ipc_set_from_a_stranger_is_eperm_and_changes_nothing() {
        let _guard = test_lock();
        let a = owned_get(0, 4096, CREAT | 0o600, OWNER).unwrap();
        let g = a.lock();
        let mut ds = *g.shmid_ds.lock();
        ds.perm.uid = STRANGER;
        ds.perm.mode = 0o666;
        assert_eq!(g.set(&ds, STRANGER), Err(LxError::EPERM));
        let now = g.shmid_ds.lock().perm;
        assert_eq!(now.uid, OWNER);
        assert_eq!(now.mode, 0o600);
        assert_eq!(g.set(&ds, OWNER), Ok(()));
        assert_eq!(g.shmid_ds.lock().perm.uid, STRANGER);
    }

    /// The same predicate gates `IPC_RMID`, which is how `shmctl` decides
    /// whether a caller may destroy somebody else's segment.
    #[test]
    fn only_the_owner_the_creator_and_root_may_control_a_segment() {
        let _guard = test_lock();
        let a = owned_get(0, 4096, CREAT | 0o666, OWNER).unwrap();
        let g = a.lock();
        assert!(g.may_control(OWNER));
        assert!(g.may_control(ROOT));
        assert!(!g.may_control(STRANGER));
        // Handed over, the creator keeps its rights (ipcctl_obtain_check).
        let mut ds = *g.shmid_ds.lock();
        ds.perm.uid = STRANGER;
        assert_eq!(g.set(&ds, OWNER), Ok(()));
        assert!(g.may_control(OWNER));
        assert!(g.may_control(STRANGER));
    }

    // ---------------------------------------------- who may USE the segment

    /// The hole this tanda closes: a `0600` segment could be attached, read
    /// and written by any process that could name its key or id, because
    /// naming it *was* the check.
    #[test]
    fn shmget_refuses_a_key_that_belongs_to_somebody_else() {
        let _guard = test_lock();
        clear_ids();
        let owned = owned_get(6601, 4096, CREAT | 0o600, OWNER).unwrap();
        assert!(Arc::ptr_eq(
            &owned_get(6601, 4096, 0o600, OWNER).unwrap(),
            &owned
        ));
        assert_eq!(
            owned_get(6601, 4096, 0o600, STRANGER).err(),
            Some(LxError::EACCES)
        );
        assert!(
            owned_get(6601, 4096, 0, STRANGER).is_ok(),
            "a bare existence probe asks for nothing"
        );
        assert!(owned_get(6601, 4096, 0o600, ROOT).is_ok(), "root passes");
        drop(owned);
        clear_ids();
    }

    /// `semget` already refused an existing set smaller than what was asked
    /// for. This is the same question about a segment, and the answer used to
    /// be a segment the caller believes is bigger than it is -- so every
    /// access past the end is a fault it had no way to see coming.
    #[test]
    fn shmget_refuses_an_existing_segment_smaller_than_what_was_asked_for() {
        let _guard = test_lock();
        clear_ids();
        let owned = get(6602, 4096, CREAT | 0o666).unwrap();
        assert_eq!(get(6602, 8192, 0o600).err(), Some(LxError::EINVAL));
        assert!(get(6602, 4096, 0o600).is_ok(), "exactly as big is fine");
        assert!(get(6602, 0, 0o600).is_ok(), "and asking for less");
        drop(owned);
        clear_ids();
    }

    /// `shmat` needs read always and write unless `SHM_RDONLY`; `IPC_STAT`
    /// needs read.
    #[test]
    fn a_segment_answers_for_itself_who_may_attach_it() {
        let _guard = test_lock();
        clear_ids();
        let seg = owned_get(6603, 4096, CREAT | 0o640, OWNER).unwrap();
        let guard = seg.lock();
        assert!(guard.may_access(OWNER, OWNER, &[], IPC_R | IPC_W));
        assert!(guard.may_access(STRANGER, OWNER, &[], IPC_R));
        assert!(!guard.may_access(STRANGER, OWNER, &[], IPC_R | IPC_W));
        assert!(!guard.may_access(STRANGER, STRANGER, &[], IPC_R));
        assert_eq!(guard.segsz(), 4096);
        drop(guard);
        drop(seg);
        clear_ids();
    }

    // ---- IPC_RMID: two locks, and a key that is no longer ours -----------

    /// `shmctl(id, IPC_RMID)` twice on the same id. The second one must be
    /// `EINVAL` and must change nothing -- it used to free the key of whatever
    /// segment had been filed under this one's key in the meantime, so two
    /// programs that believed they shared memory ended up on separate pages
    /// (or got `ENOENT` from a `shmget(key, 0, 0)` probe).
    #[test]
    fn a_stale_ipc_rmid_does_not_free_the_new_owner_of_the_key() {
        let _guard = test_lock();
        clear_ids();
        const KEY: u32 = 0x5b_2001;
        let a = get(KEY, PAGE_SIZE, CREAT | 0o666).unwrap();
        let id_a = shm_register(&a).unwrap();
        assert!(shm_unlink(id_a, &a), "the first IPC_RMID names the segment");

        // The key is free now, so the next `shmget` files a NEW segment under
        // it -- `a` is still alive, attached, exactly as the X11 idiom leaves
        // it.
        let b = get(KEY, PAGE_SIZE, CREAT | 0o666).unwrap();
        assert!(!Arc::ptr_eq(&a, &b), "a fresh segment, not the removed one");
        let id_b = shm_register(&b).unwrap();

        assert!(
            !shm_unlink(id_a, &a),
            "a second IPC_RMID on a retired id is EINVAL"
        );
        let found = get(KEY, PAGE_SIZE, 0o666).expect("B kept its key");
        assert!(Arc::ptr_eq(&b, &found));
        assert!(shm_lookup(id_b).is_some(), "and kept its id");
    }

    /// Freeing a key frees it only while it is still this segment's. Once the
    /// key has been handed to somebody else, a stale caller must not take it
    /// out from under them.
    #[test]
    fn freeing_a_key_only_frees_it_while_it_is_still_ours() {
        let _guard = test_lock();
        clear_ids();
        const KEY: u32 = 0x5b_2004;
        let a = get(KEY, PAGE_SIZE, CREAT | 0o666).unwrap();
        shm_unlink_key_only(&a);
        let b = get(KEY, PAGE_SIZE, CREAT | 0o666).unwrap();
        assert!(!Arc::ptr_eq(&a, &b));
        // `a` no longer owns the key, so this must be a no-op.
        shm_unlink_key_only(&a);
        assert!(Arc::ptr_eq(
            &b,
            &get(KEY, PAGE_SIZE, 0o666).expect("B still holds the key")
        ));
    }

    /// An `IPC_RMID` on an id that no longer names THIS segment must do
    /// nothing at all -- not free the caller's key, and above all not drop
    /// the stranger now sitting under that number.
    ///
    /// Ids here climb and are never handed out twice, so the comparison is a
    /// defence rather than a case userspace can reach today; Linux's are idr
    /// slots and ARE reused, and the module already says the id "does not
    /// name `guard` any more" is what `false` means. Asking only whether the
    /// id is in the table at all answers the same for every test there is, so
    /// the collision is built here on purpose: the second segment is filed
    /// under the first one's number by hand.
    #[test]
    fn an_ipc_rmid_on_an_id_that_names_another_segment_now_does_nothing() {
        let _guard = test_lock();
        clear_ids();
        const MINE: u32 = 0x5b_2010;
        const THEIRS: u32 = 0x5b_2011;
        let mine = get(MINE, PAGE_SIZE, CREAT | 0o666).unwrap();
        let id = shm_register(&mine).unwrap();
        let theirs = get(THEIRS, PAGE_SIZE, CREAT | 0o666).unwrap();
        assert!(!Arc::ptr_eq(&mine, &theirs));
        crate::ipc::ns::current()
            .shmid2shm
            .write()
            .insert(id, theirs.clone());

        assert!(
            !shm_unlink(id, &mine),
            "the id does not name this segment any more"
        );
        assert!(
            crate::ipc::ns::current()
                .shmid2shm
                .read()
                .get(&id)
                .is_some_and(|filed| Arc::ptr_eq(filed, &theirs)),
            "the stranger under that number stays in the table"
        );
        assert!(
            Arc::ptr_eq(
                &theirs,
                &get(THEIRS, PAGE_SIZE, 0o666).expect("the stranger still holds its key")
            ),
            "and keeps its own key"
        );
        assert!(
            Arc::ptr_eq(
                &mine,
                &get(MINE, PAGE_SIZE, 0o666).expect("the caller still holds its key")
            ),
            "a refused IPC_RMID frees nothing of the caller's either"
        );
    }

    /// A private segment has no key of its own, so removing it must leave key
    /// 0 -- and everybody else -- alone.
    #[test]
    fn removing_a_private_segment_by_id_frees_no_key() {
        let _guard = test_lock();
        clear_ids();
        const KEY: u32 = 0x5b_2002;
        let keyed = get(KEY, PAGE_SIZE, CREAT | 0o666).unwrap();
        let private = get(0, PAGE_SIZE, CREAT | 0o666).unwrap();
        let id = shm_register(&private).unwrap();
        assert!(shm_unlink(id, &private));
        assert!(Arc::ptr_eq(
            &keyed,
            &get(KEY, PAGE_SIZE, 0o666).expect("the keyed segment is untouched")
        ));
    }

    /// The same two locks in opposite orders, which is the whole bug.
    ///
    /// `shmget` on an existing key holds `KEY2SHM` and then locks the segment,
    /// to compare the size asked for and the permissions. `shmctl(IPC_RMID)`
    /// held the segment and then took `KEY2SHM` (and `SHMID2SHM` after it).
    /// `kernel_hal::sync` locks spin with the interrupts off, so on real SMP
    /// the two CPUs never come back -- and `shmget` + `shmat` +
    /// `shmctl(IPC_RMID)` is what every client of the X11 shared-memory
    /// extension runs, on every image it allocates.
    ///
    /// With the orders crossed this test does not fail, it HANGS, and a hung
    /// suite names nothing: hence the watchdog.
    #[test]
    fn opening_a_key_while_another_thread_removes_it_does_not_wedge() {
        use core::sync::atomic::{AtomicBool, Ordering};
        let _guard = test_lock();
        clear_ids();
        const KEY: u32 = 0x5b_2003;
        const ROUNDS: usize = 4000;

        let stop = Arc::new(AtomicBool::new(false));
        let opener_stop = stop.clone();
        // `shmget(KEY, ...)`: KEY2SHM, then the segment.
        let opener = std::thread::spawn(move || {
            while !opener_stop.load(Ordering::Relaxed) {
                let _ = owned_get(KEY, PAGE_SIZE, CREAT | 0o666, ROOT);
            }
        });

        let (tx, rx) = std::sync::mpsc::channel();
        // `shmget` + `shmctl(IPC_RMID)`: the segment, and then both tables.
        let remover = std::thread::spawn(move || {
            for _ in 0..ROUNDS {
                let g = match owned_get(KEY, PAGE_SIZE, CREAT | 0o666, ROOT) {
                    Ok(g) => g,
                    Err(_) => continue,
                };
                if let Ok(id) = shm_register(&g) {
                    shm_unlink(id, &g);
                }
            }
            let _ = tx.send(());
        });

        let verdict = rx.recv_timeout(std::time::Duration::from_secs(30));
        stop.store(true, Ordering::Relaxed);
        assert!(
            verdict.is_ok(),
            "shmget and shmctl(IPC_RMID) took KEY2SHM and the segment lock in \
             opposite orders and deadlocked"
        );
        remover.join().unwrap();
        opener.join().unwrap();
        clear_ids();
    }
}

#[cfg(test)]
mod shm_size_tests {
    //! The size a segment may be created at, which was never checked.

    use super::*;

    extern crate std;

    const CREAT: usize = 0o1000;

    fn test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn get(key: u32, size: usize, flags: usize) -> Result<Arc<Mutex<ShmGuard>>, LxError> {
        ShmIdentifier::new_shared_guard(key, size, flags, 42, 0, 0, &[])
    }

    /// `newseg`: below `SHMMIN` or above `SHMMAX` is `EINVAL`, and the page
    /// count of what passes rounds up without wrapping.
    #[test]
    fn a_segment_is_created_between_shmmin_and_shmmax_and_rounds_up_to_pages() {
        assert_eq!(shm_segment_pages(0), Err(LxError::EINVAL));
        assert_eq!(shm_segment_pages(1), Ok(1));
        assert_eq!(shm_segment_pages(PAGE_SIZE), Ok(1));
        assert_eq!(shm_segment_pages(PAGE_SIZE + 1), Ok(2));
        // The cap is Linux's, and it is what keeps the rounding from wrapping.
        assert_eq!(SHMMAX, usize::MAX - (1 << 24));
        assert_eq!(
            shm_segment_pages(SHMMAX),
            Ok((usize::MAX >> 12) - (1 << 12) + 1)
        );
        assert_eq!(shm_segment_pages(SHMMAX + 1), Err(LxError::EINVAL));
        assert_eq!(shm_segment_pages(usize::MAX), Err(LxError::EINVAL));
    }

    /// The check is a creation check: a lookup by key passes size 0, as
    /// `shmget(key, 0, 0)` always has.
    #[test]
    fn the_size_is_checked_on_create_and_not_on_lookup() {
        let _guard = test_lock();
        assert_eq!(get(0, 0, CREAT | 0o666).err(), Some(LxError::EINVAL));
        assert_eq!(
            get(0, usize::MAX, CREAT | 0o666).err(),
            Some(LxError::EINVAL)
        );
        const KEY: u32 = 0x5a5a_0e01;
        assert_eq!(get(KEY, 0, CREAT | 0o666).err(), Some(LxError::EINVAL));
        assert_eq!(
            get(KEY, 0, 0o666).err(),
            Some(LxError::ENOENT),
            "nothing was made"
        );
        let made = get(KEY, PAGE_SIZE + 1, CREAT | 0o666).unwrap();
        assert_eq!(made.lock().segsz(), PAGE_SIZE + 1);
        assert!(Arc::ptr_eq(&made, &get(KEY, 0, 0o666).unwrap()));
    }
}

/// The wire layout of [`ShmidDs`], Linux's `struct shmid64_ds`.
///
/// `shm_segsz` is a `size_t` and the three timestamps are `__kernel_long_t`,
/// all four the same width here, so the size can trade places with a
/// timestamp without rustc noticing. Numbers from
/// `arch/x86/include/uapi/asm/shmbuf.h`.
#[cfg(test)]
mod shmid_layout_tests {
    use super::ShmidDs;
    use core::mem::{align_of, offset_of, size_of};

    #[test]
    fn shmid64_ds_is_one_hundred_and_twelve_bytes() {
        assert_eq!(size_of::<ShmidDs>(), 112);
        assert_eq!(align_of::<ShmidDs>(), 8);
        assert_eq!(offset_of!(ShmidDs, perm), 0);
    }

    #[test]
    fn the_size_comes_first_then_attach_detach_change() {
        assert_eq!(offset_of!(ShmidDs, segsz), 48);
        assert_eq!(offset_of!(ShmidDs, atime), 56);
        assert_eq!(offset_of!(ShmidDs, dtime), 64);
        assert_eq!(offset_of!(ShmidDs, ctime), 72);
    }

    #[test]
    fn the_creator_pid_comes_before_the_last_operator_pid() {
        assert_eq!(offset_of!(ShmidDs, cpid), 80);
        assert_eq!(offset_of!(ShmidDs, lpid), 84);
        assert_eq!(offset_of!(ShmidDs, nattch), 88);
        assert_eq!(offset_of!(ShmidDs, __unused4), 96);
        assert_eq!(offset_of!(ShmidDs, __unused5), 104);
    }

    #[test]
    fn a_default_shmid_ds_leaves_the_reserved_tail_zero() {
        // `IPC_STAT` copies the struct out byte for byte, so a non-zero
        // reserved word would be kernel state handed to userspace.
        let ds = ShmidDs::default();
        assert_eq!(ds.__unused4, 0);
        assert_eq!(ds.__unused5, 0);
    }
}
