//! Credentials per THREAD, as Linux keeps them.
//!
//! Linux has no process credentials: every task has its own `cred`, and a
//! raw `setresuid`, `capset` or `prctl(PR_SET_NO_NEW_PRIVS)` moves only the
//! thread that made it. That every thread of a program agrees is libc's work
//! (glibc's `setxid` and musl's `__synccall` repeat the call in each thread),
//! not the kernel's. Programs and tests use the difference on purpose: a
//! worker thread drops to another user to try an operation as that user
//! while the main thread stays the owner (gVisor's
//! `MsgCtlIpcRmidPermission`, `RmidOwnership`, `RemoveWithoutPermission`).
//!
//! Here the process keeps ONE set ([`LinuxProcessInner`]'s `credentials`,
//! `keep_caps` and `no_new_privs`), which every thread uses for as long as
//! they all agree, and a thread whose set has moved on its own gets an entry
//! of its own in `thread_creds`. Reading costs one `is_empty` while nobody
//! has diverged. A call made by a thread with an entry swaps the entry into
//! the process's fields for the length of the lock ([`CredsGuard`]), so
//! every rule written against `inner.credentials` keeps working unchanged
//! and sees the caller's own set.
//!
//! Entries go away again on their own: a write that leaves a thread equal to
//! the shared set drops its entry, and once every live thread has an entry
//! and they all agree (libc's broadcast has reached the last thread) the
//! agreed set becomes the shared one. `execve`, which leaves one thread,
//! ends the same way.
//!
//! A reader that is not one of the process's threads (`kill`, `/proc`,
//! `ptrace` asking about another process) is answered from the shared set:
//! the set of the threads that did not move, which is the leader's in every
//! program that diverges a worker.
//!
//! `umask` rides in [`Credentials`] but is the `fs_struct`'s on Linux, shared
//! by the threads: [`LinuxProcess::set_umask`] writes it into every entry.

use super::*;
use alloc::collections::BTreeMap;

/// What a thread may hold apart from its siblings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ThreadCred {
    pub(super) credentials: Credentials,
    /// `SECBIT_KEEP_CAPS`, part of `cred->securebits`.
    pub(super) keep_caps: bool,
    /// `PFA_NO_NEW_PRIVS`, a task flag.
    pub(super) no_new_privs: bool,
    /// The rest of `cred->securebits`.
    pub(super) securebits: u32,
}

/// The entries of the threads that have diverged, by thread id.
pub(super) type ThreadCreds = BTreeMap<KoID, ThreadCred>;

impl LinuxProcessInner {
    fn shared_cred(&self) -> ThreadCred {
        ThreadCred {
            credentials: self.credentials.clone(),
            keep_caps: self.keep_caps,
            no_new_privs: self.no_new_privs,
            securebits: self.securebits,
        }
    }

    fn shared_eq(&self, c: &ThreadCred) -> bool {
        c.credentials == self.credentials
            && c.keep_caps == self.keep_caps
            && c.no_new_privs == self.no_new_privs
            && c.securebits == self.securebits
    }

    /// Exchange `c` with the process's fields.
    fn swap_shared(&mut self, c: &mut ThreadCred) {
        core::mem::swap(&mut self.credentials, &mut c.credentials);
        core::mem::swap(&mut self.keep_caps, &mut c.keep_caps);
        core::mem::swap(&mut self.no_new_privs, &mut c.no_new_privs);
        core::mem::swap(&mut self.securebits, &mut c.securebits);
    }

    /// Put `tid`'s entry, if it has one, in the process's fields.
    fn swap_in(&mut self, tid: KoID) -> bool {
        let Some(mut c) = self.thread_creds.remove(&tid) else {
            return false;
        };
        self.swap_shared(&mut c);
        // `c` now holds the shared set; keep it where the entry was.
        self.thread_creds.insert(tid, c);
        true
    }

    /// Undo [`Self::swap_in`].
    fn swap_out(&mut self, tid: KoID) {
        if let Some(mut c) = self.thread_creds.remove(&tid) {
            self.swap_shared(&mut c);
            self.thread_creds.insert(tid, c);
        }
    }

    /// Drop what is no longer needed: entries of threads that are gone,
    /// entries equal to the shared set, and every entry once all `live`
    /// threads have one and they agree.
    fn settle_thread_creds(&mut self, live: &[KoID]) {
        if self.thread_creds.is_empty() {
            return;
        }
        let mut creds = core::mem::take(&mut self.thread_creds);
        creds.retain(|tid, c| live.contains(tid) && !self.shared_eq(c));
        if !creds.is_empty() && creds.len() == live.len() {
            let mut all = creds.values();
            let first = all.next().cloned().expect("not empty");
            if all.all(|c| *c == first) {
                self.credentials = first.credentials;
                self.keep_caps = first.keep_caps;
                self.no_new_privs = first.no_new_privs;
                self.securebits = first.securebits;
                creds.clear();
            }
        }
        self.thread_creds = creds;
    }

    /// A new thread `child` of the thread `parent` starts with its set.
    pub(super) fn thread_inherits_creds(&mut self, parent: KoID, child: KoID) {
        if let Some(c) = self.thread_creds.get(&parent).cloned() {
            self.thread_creds.insert(child, c);
        }
    }
}

/// The calling thread's id; 0 for none (the kernel's own work, a host test).
fn current_tid() -> KoID {
    kernel_hal::thread::get_current_thread()
        .and_then(|t| t.downcast::<zircon_object::task::Thread>().ok())
        .map_or(0, |t| t.id())
}

/// The process's lock, with the caller's own set in its fields.
pub(super) struct CredsGuard<'a> {
    inner: MutexGuard<'a, LinuxProcessInner>,
    swapped: Option<KoID>,
    /// For a write: the process's live threads, to settle the entries by.
    live: Option<Vec<KoID>>,
}

impl core::ops::Deref for CredsGuard<'_> {
    type Target = LinuxProcessInner;
    fn deref(&self) -> &LinuxProcessInner {
        &self.inner
    }
}

impl core::ops::DerefMut for CredsGuard<'_> {
    fn deref_mut(&mut self) -> &mut LinuxProcessInner {
        &mut self.inner
    }
}

impl Drop for CredsGuard<'_> {
    fn drop(&mut self) {
        if let Some(tid) = self.swapped {
            self.inner.swap_out(tid);
        }
        if let Some(live) = self.live.take() {
            self.inner.settle_thread_creds(&live);
        }
    }
}

impl LinuxProcess {
    /// The lock, for READING credentials as the caller sees them.
    pub(super) fn lock_creds(&self) -> CredsGuard<'_> {
        let mut inner = self.inner.lock();
        let mut swapped = None;
        if !inner.thread_creds.is_empty() {
            let tid = current_tid();
            if inner.swap_in(tid) {
                swapped = Some(tid);
            }
        }
        CredsGuard {
            inner,
            swapped,
            live: None,
        }
    }

    /// The lock, for CHANGING the caller's credentials: what is written goes
    /// to the calling thread alone when the process has others, and to the
    /// shared set when it has not (or the caller is not one of its threads).
    pub(super) fn lock_creds_mut(&self) -> CredsGuard<'_> {
        let caller = kernel_hal::thread::get_current_thread()
            .and_then(|t| t.downcast::<zircon_object::task::Thread>().ok())
            .filter(|t| {
                t.proc()
                    .try_linux()
                    .is_some_and(|lp| core::ptr::eq(lp, self))
            });
        // Taken before the Linux lock, never under it.
        let live = caller.as_ref().map(|t| t.proc().thread_ids());
        let mut inner = self.inner.lock();
        let mut swapped = None;
        if let (Some(t), Some(live)) = (&caller, &live) {
            let tid = t.id();
            if live.len() > 1 || !inner.thread_creds.is_empty() {
                if !inner.thread_creds.contains_key(&tid) {
                    let c = inner.shared_cred();
                    inner.thread_creds.insert(tid, c);
                }
                inner.swap_in(tid);
                swapped = Some(tid);
            }
        }
        CredsGuard {
            inner,
            swapped,
            live,
        }
    }

    /// A thread `child` created by the calling thread `parent` with
    /// `CLONE_THREAD` starts with `parent`'s credentials, as `copy_creds`
    /// gives it.
    pub fn thread_inherits_creds(&self, parent: KoID, child: KoID) {
        let mut inner = self.inner.lock();
        if !inner.thread_creds.is_empty() {
            inner.thread_inherits_creds(parent, child);
        }
    }

    /// `SECCOMP_FILTER_FLAG_TSYNC` from a thread with `no_new_privs`: every
    /// thread gets it too, as `seccomp_sync_threads` does.
    pub fn tsync_no_new_privs(&self) {
        let mut inner = self.inner.lock();
        inner.no_new_privs = true;
        for c in inner.thread_creds.values_mut() {
            c.no_new_privs = true;
        }
    }

    /// How many threads hold a set of their own: for `/proc` and tests.
    pub fn diverged_threads(&self) -> usize {
        self.inner.lock().thread_creds.len()
    }
}

/// A thread's whole credential set, kept aside: what io_uring's
/// `IORING_REGISTER_PERSONALITY` saves (`get_current_cred`) and runs a
/// request with later.
#[derive(Clone, Debug)]
pub struct SavedCreds(ThreadCred);

impl LinuxProcess {
    /// The calling thread's credentials, to run with again later.
    pub fn save_creds(&self) -> SavedCreds {
        SavedCreds(self.lock_creds().shared_cred())
    }

    /// Give thread `tid` the set `c` (`override_creds`) until
    /// [`revert_creds`](Self::revert_creds) is handed what this returns.
    pub fn override_creds(&self, tid: KoID, c: &SavedCreds) -> Option<SavedCreds> {
        self.inner
            .lock()
            .thread_creds
            .insert(tid, c.0.clone())
            .map(SavedCreds)
    }

    /// Undo [`override_creds`](Self::override_creds).
    pub fn revert_creds(&self, tid: KoID, old: Option<SavedCreds>) {
        let mut inner = self.inner.lock();
        match old {
            Some(c) => {
                inner.thread_creds.insert(tid, c.0);
            }
            None => {
                inner.thread_creds.remove(&tid);
            }
        }
    }
}

impl LinuxProcess {
    /// `PR_GET_SECUREBITS`: the caller's securebits, `SECBIT_KEEP_CAPS`
    /// included.
    pub fn securebits(&self) -> u32 {
        let inner = self.lock_creds();
        inner.securebits | if inner.keep_caps { SECBIT_KEEP_CAPS } else { 0 }
    }

    /// `PR_SET_SECUREBITS`, checked by [`securebits_verdict`] against the
    /// caller's own bits and `CAP_SETPCAP`.
    pub fn set_securebits(&self, bits: u64) -> LxResult {
        let mut inner = self.lock_creds_mut();
        let old = inner.securebits | if inner.keep_caps { SECBIT_KEEP_CAPS } else { 0 };
        // `cap_capable(current_cred(), current_cred()->user_ns, CAP_SETPCAP)`:
        // in its own namespace.
        securebits_verdict(old, bits, || inner.credentials.own_capable(CAP_SETPCAP))?;
        let bits = bits as u32;
        inner.keep_caps = bits & SECBIT_KEEP_CAPS != 0;
        inner.securebits = bits & !SECBIT_KEEP_CAPS;
        Ok(())
    }

    /// `PR_SET_KEEPCAPS`: `EPERM` once `SECBIT_KEEP_CAPS_LOCKED` is set.
    pub fn try_set_keep_caps(&self, on: bool) -> LxResult {
        let mut inner = self.lock_creds_mut();
        if inner.securebits & SECBIT_KEEP_CAPS_LOCKED != 0 {
            return Err(LxError::EPERM);
        }
        inner.keep_caps = on;
        Ok(())
    }

    /// Run `change` on the caller's capability sets with its securebits,
    /// keeping the result only on `Ok` (`PR_CAP_AMBIENT`).
    pub fn change_capabilities_with_bits(
        &self,
        change: impl FnOnce(&mut Capabilities, u32) -> LxResult,
    ) -> LxResult {
        let mut inner = self.lock_creds_mut();
        let bits = inner.securebits;
        let mut new = inner.credentials.caps;
        change(&mut new, bits)?;
        inner.credentials.caps = new;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn as_user(uid: u32) -> ThreadCred {
        let mut c = LinuxProcessInner::default().shared_cred();
        c.credentials.ruid = uid;
        c.credentials.set_euid(uid);
        c
    }

    #[test]
    fn a_thread_that_moved_alone_keeps_its_own_set() {
        let mut inner = LinuxProcessInner::default();
        inner.thread_creds.insert(11, as_user(1));
        inner.settle_thread_creds(&[10, 11]);
        assert_eq!(inner.thread_creds.len(), 1);
        assert_eq!(inner.credentials.euid, ROOT_UID);
        // Its calls see its own set, and give it back afterwards.
        assert!(inner.swap_in(11));
        assert_eq!(inner.credentials.euid, 1);
        inner.swap_out(11);
        assert_eq!(inner.credentials.euid, ROOT_UID);
        assert_eq!(inner.thread_creds[&11].credentials.euid, 1);
        // Another thread has no entry: it reads the shared set.
        assert!(!inner.swap_in(10));
    }

    #[test]
    fn once_every_thread_agrees_the_set_is_shared_again() {
        // libc's setxid broadcast: each thread makes the same raw call.
        let mut inner = LinuxProcessInner::default();
        inner.thread_creds.insert(10, as_user(1));
        inner.settle_thread_creds(&[10, 11]);
        assert_eq!(inner.thread_creds.len(), 1);
        inner.thread_creds.insert(11, as_user(1));
        inner.settle_thread_creds(&[10, 11]);
        assert!(inner.thread_creds.is_empty());
        assert_eq!(inner.credentials.euid, 1);
    }

    #[test]
    fn entries_of_dead_threads_and_equal_entries_go() {
        let mut inner = LinuxProcessInner::default();
        inner.thread_creds.insert(10, as_user(1));
        inner.thread_creds.insert(12, inner.shared_cred());
        inner.thread_creds.insert(13, as_user(2));
        inner.settle_thread_creds(&[11, 12, 13]);
        assert_eq!(inner.thread_creds.keys().copied().collect::<Vec<_>>(), [13]);
        // The last thread left (execve): its set becomes the process's.
        inner.settle_thread_creds(&[13]);
        assert!(inner.thread_creds.is_empty());
        assert_eq!(inner.credentials.euid, 2);
    }

    #[test]
    fn a_new_thread_starts_with_its_creators_set() {
        let mut inner = LinuxProcessInner::default();
        inner.thread_creds.insert(10, as_user(1));
        inner.thread_inherits_creds(10, 14);
        inner.thread_inherits_creds(11, 15);
        assert_eq!(inner.thread_creds[&14].credentials.euid, 1);
        assert!(!inner.thread_creds.contains_key(&15));
    }

    #[test]
    fn no_new_privs_and_securebits_are_per_thread_too() {
        let mut inner = LinuxProcessInner::default();
        let mut c = inner.shared_cred();
        c.no_new_privs = true;
        c.securebits = SECBIT_NOROOT;
        inner.thread_creds.insert(11, c);
        inner.settle_thread_creds(&[10, 11]);
        assert!(!inner.no_new_privs);
        assert!(inner.swap_in(11));
        assert!(inner.no_new_privs);
        assert_eq!(inner.securebits, SECBIT_NOROOT);
        inner.swap_out(11);
        assert!(!inner.no_new_privs);
    }

    #[test]
    fn a_tsync_gives_no_new_privs_to_every_thread() {
        let lp = LinuxProcess::new(rcore_fs_ramfs::RamFS::new(), 0);
        {
            let mut inner = lp.inner.lock();
            let c = inner.shared_cred();
            inner.thread_creds.insert(11, c);
        }
        lp.tsync_no_new_privs();
        let inner = lp.inner.lock();
        assert!(inner.no_new_privs);
        assert!(inner.thread_creds[&11].no_new_privs);
    }
}
