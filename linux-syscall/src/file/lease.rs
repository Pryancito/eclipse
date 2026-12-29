//! File leases (`fcntl(F_SETLEASE/F_GETLEASE)`, `fs/locks.c`): a process
//! holding one is told with `SIGIO` (or the `F_SETSIG` signal) when
//! another opens the file in a way that conflicts with it, or truncates
//! it, and that open or truncate waits until the lease is given up or
//! `lease-break-time` (45 s) has passed. xfstests generic/571.

use super::*;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use linux_object::fs::{File, FileLike};
use lock::Mutex;

pub(super) const F_SETLEASE: usize = 1024;
pub(super) const F_GETLEASE: usize = 1025;
const F_RDLCK: usize = 0;
const F_WRLCK: usize = 1;
const F_UNLCK: usize = 2;
/// `CAP_LEASE`.
const CAP_LEASE: u32 = 28;
/// `/proc/sys/fs/lease-break-time`'s default.
const LEASE_BREAK_TIME: Duration = Duration::from_secs(45);

struct Lease {
    key: (usize, usize),
    file: Weak<dyn FileLike>,
    write: bool,
    fd: i32,
    breaking: bool,
}

static LEASES: Mutex<Vec<Lease>> = Mutex::new(Vec::new());
/// Whether any lease was ever taken: the open path asks nothing until then.
static ANY: AtomicBool = AtomicBool::new(false);

fn same(entry: &Weak<dyn FileLike>, file: &Arc<dyn FileLike>) -> bool {
    core::ptr::addr_eq(entry.as_ptr(), Arc::as_ptr(file))
}

/// The opens of the inode `key` in every process: how many distinct open
/// files, and how many of them write. `check_conflicting_open`.
fn opens_of(key: (usize, usize), except: &Arc<dyn FileLike>) -> (usize, usize) {
    let mut seen: Vec<*const ()> = Vec::new();
    let (mut others, mut writers) = (0, 0);
    for process in linux_object::process::all_live_processes() {
        let Some(linux) = process.try_linux() else {
            continue;
        };
        let Ok(files) = linux.get_files() else {
            continue;
        };
        for f in files.values() {
            let ptr = Arc::as_ptr(f) as *const ();
            if seen.contains(&ptr) {
                continue;
            }
            seen.push(ptr);
            let Some(file) = f.downcast_ref::<File>() else {
                continue;
            };
            let Ok(m) = file.inode().metadata() else {
                continue;
            };
            if (m.dev, m.inode) != key {
                continue;
            }
            if f.flags().writable() {
                writers += 1;
            }
            if !core::ptr::addr_eq(ptr, Arc::as_ptr(except)) {
                others += 1;
            }
        }
    }
    (others, writers)
}

/// Whether any lease was ever taken.
pub(super) fn active() -> bool {
    ANY.load(Ordering::Relaxed)
}

impl Syscall<'_> {
    /// `truncate(2)` as the dispatcher makes it: the leases on the file are
    /// broken first (`vfs_truncate` -> `break_lease`), then
    /// [`sys_truncate`](Self::sys_truncate).
    pub async fn sys_truncate_waiting(&self, path: UserInPtr<u8>, len: usize) -> SysResult {
        if super::lease::active() {
            let p = &*path.as_c_path()?;
            let inode = self.linux_process().lookup_inode(p)?;
            let meta = inode.metadata()?;
            if meta.type_ == FileType::File {
                self.break_leases((meta.dev, meta.inode), None, true, false)
                    .await?;
            }
        }
        self.sys_truncate(path, len)
    }

    /// `F_SETLEASE` and `F_GETLEASE` on `fd`.
    pub(super) fn fcntl_lease(
        &self,
        fd: FileDesc,
        file_like: &Arc<dyn FileLike>,
        cmd: usize,
        arg: usize,
    ) -> SysResult {
        let file = file_like.downcast_ref::<File>().ok_or(LxError::EINVAL)?;
        let meta = file.inode().metadata()?;
        let key = (meta.dev, meta.inode);
        if cmd == F_GETLEASE {
            let mut leases = LEASES.lock();
            leases.retain(|l| l.file.strong_count() > 0);
            return Ok(leases
                .iter()
                .find(|l| same(&l.file, file_like))
                .map_or(F_UNLCK, |l| if l.write { F_WRLCK } else { F_RDLCK }));
        }
        // `generic_setlease`: regular files only, the owner's or `CAP_LEASE`.
        if meta.type_ != FileType::File {
            return Err(LxError::EINVAL);
        }
        let proc = self.linux_process();
        if proc.credentials().fsuid != meta.uid as u32 && !proc.capable(CAP_LEASE) {
            return Err(LxError::EACCES);
        }
        match arg {
            F_UNLCK => {
                LEASES
                    .lock()
                    .retain(|l| l.file.strong_count() > 0 && !same(&l.file, file_like));
                Ok(0)
            }
            F_RDLCK | F_WRLCK => {
                let write = arg == F_WRLCK;
                // A write lease given back as a read lease, as a holder told
                // of a reader does (`lease_modify`): no new checks.
                if !write {
                    let mut leases = LEASES.lock();
                    if let Some(l) = leases.iter_mut().find(|l| same(&l.file, file_like)) {
                        l.write = false;
                        return Ok(0);
                    }
                }
                let (others, writers) = opens_of(key, file_like);
                // A read lease with any writer (this open too), a write
                // lease with any other open: `EAGAIN`.
                let mine_writes = file_like.flags().writable() as usize;
                if (!write && writers > 0) || (write && (others > 0 || writers > mine_writes)) {
                    return Err(LxError::EAGAIN);
                }
                let mut leases = LEASES.lock();
                leases.retain(|l| l.file.strong_count() > 0);
                if leases.iter().any(|l| l.key == key && l.breaking) {
                    return Err(LxError::EAGAIN);
                }
                if write
                    && leases
                        .iter()
                        .any(|l| l.key == key && !same(&l.file, file_like))
                {
                    return Err(LxError::EAGAIN);
                }
                match leases.iter_mut().find(|l| same(&l.file, file_like)) {
                    Some(l) => l.write = write,
                    None => leases.push(Lease {
                        key,
                        file: Arc::downgrade(file_like),
                        write,
                        fd: usize::from(fd) as i32,
                        breaking: false,
                    }),
                }
                drop(leases);
                ANY.store(true, Ordering::Relaxed);
                // `__f_setown(filp, task_pid(current), PIDTYPE_TGID, 0)`:
                // the break goes to whoever took the lease.
                let pid = self.zircon_process().id() as i32;
                let cred = proc.credentials();
                super::fown::set_owner(file_like, pid, |_| true, || (cred.ruid, cred.euid))?;
                Ok(0)
            }
            _ => Err(LxError::EINVAL),
        }
    }

    /// `break_lease`: an open of inode `key` (through `opener`, none for a
    /// truncate) that writes or not. The holders of leases it conflicts
    /// with are told, and this waits for them to give them up, at most
    /// `lease-break-time`. `EWOULDBLOCK` for a non-blocking open.
    pub(super) async fn break_leases(
        &self,
        key: (usize, usize),
        opener: Option<&Arc<dyn FileLike>>,
        writes: bool,
        nonblock: bool,
    ) -> LxResult<()> {
        if !ANY.load(Ordering::Relaxed) {
            return Ok(());
        }
        let conflicts = |l: &Lease| {
            l.key == key
                && l.file.strong_count() > 0
                && opener.map_or(true, |o| !same(&l.file, o))
                && (l.write || writes)
        };
        let mut tell = Vec::new();
        {
            let mut leases = LEASES.lock();
            leases.retain(|l| l.file.strong_count() > 0);
            if !leases.iter().any(|l| conflicts(l)) {
                return Ok(());
            }
            // Told even when the opener may not wait (`__break_lease`
            // sends before it asks).
            for l in leases.iter_mut().filter(|l| conflicts(l) && !l.breaking) {
                l.breaking = true;
                if let Some(f) = l.file.upgrade() {
                    tell.push((f, l.fd));
                }
            }
        }
        for (f, fd) in tell {
            super::fown::lease_break_signal(&f, fd);
        }
        if nonblock {
            return Err(LxError::EAGAIN);
        }
        let deadline = kernel_hal::timer::timer_now() + LEASE_BREAK_TIME;
        loop {
            {
                let leases = LEASES.lock();
                if !leases.iter().any(|l| conflicts(l)) {
                    return Ok(());
                }
            }
            let now = kernel_hal::timer::timer_now();
            if now >= deadline {
                // `time_out_leases`: what was not given up is taken away.
                LEASES.lock().retain(|l| !conflicts(l));
                return Ok(());
            }
            let tick = (now + Duration::from_millis(10)).min(deadline);
            linux_object::process::interruptible_sleep_until(self.thread, tick).await?;
        }
    }
}
