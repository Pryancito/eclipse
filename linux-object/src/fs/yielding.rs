//! Locks for a filesystem whose holder may wait for its disk.
//!
//! A disk served from userspace (`loader/src/linux/block_serve.rs`) is
//! waited for by giving the CPU away ([`SyncWait`]): the caller's poll is
//! parked, and the CPU runs its other tasks, the driver among them. A
//! filesystem read under a spin lock is then a parked holder, and any task
//! of the same CPU that spins on that lock -- a second writer, the
//! filesystem's own committer -- keeps the CPU for ever: the driver never
//! runs, the holder is never taken up again, and the machine stops.
//!
//! These locks spin a little, as a spin lock does, and then give the CPU
//! away between tries, the way the disk's wait does, so the holder and the
//! driver it waits for run.
//!
//! # Not the kernel's own locks underneath
//!
//! A holder of these parks with them: that is what they are for. So they are
//! `spin`'s locks, not `lock::Mutex`/`lock::RwLock`. Those `push_off`: they
//! mask interrupts and count in the **CPU's** `lock::lock_depth()`, and a
//! park takes neither with the frame. A flush of EclipseFS's buffer cache to
//! a served NVMe parked with the cache's lock so, and the CPU it left went on
//! with depth 1 for as long as the disk took: every fault there was refused
//! containment (`zcore::oops`), every guard dropped there left interrupts
//! masked, and the served disk said, on every boot of an installed system,
//! that a request waited "with 1 kernel lock(s) held". A `spin` lock counts
//! in `lock::spin_lock_depth()`, which the park takes with the frame and
//! gives back when it is taken up (`vendor/PreemptiveScheduler`'s
//! `sched_yield`), and masks nothing. Kernel code is not preempted from an
//! interrupt, so a holder with interrupts open still runs until it lets go
//! or parks; and a task that waits for it here gives the CPU away.

use core::mem::ManuallyDrop;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use kernel_hal::thread::{SyncKick, SyncWait};
use spin::{
    mutex::{SpinMutex as Mutex, SpinMutexGuard as SpinGuard},
    RwLock, RwLockReadGuard as SpinReadGuard, RwLockWriteGuard as SpinWriteGuard,
};

/// A held [`YieldingMutex`]: letting it go kicks the CPUs where someone
/// waits for one of these locks ([`released`]).
pub type MutexGuard<'a, T> = Kicks<SpinGuard<'a, T>>;
/// The shared side of a lock taken here, held.
pub type RwLockReadGuard<'a, T> = Kicks<SpinReadGuard<'a, T>>;
/// The exclusive side of a lock taken here, held.
pub type RwLockWriteGuard<'a, T> = Kicks<SpinWriteGuard<'a, T>>;

/// A guard of a lock taken here, which tells the waiters when it goes.
///
/// A task that waits for one of these locks gives its CPU away between
/// tries (`take`), and the CPU gives the wait its next try only between
/// its other tasks: with a program computing there, after its time slice,
/// and after up to 512 polls once tries kept failing. On hardware a
/// program that opened its fonts on several threads while anything wrote to
/// the same EclipseFS spent about a millisecond in each `openat` (halloy,
/// 2026-12-11); in QEMU, four readers beside a writer and four busy
/// programs took 3.2 ms an open where 0.25 ms with nobody writing. Letting
/// go now kicks the CPUs that have a waiter parked ([`SyncKick`]), and
/// their next try comes before the next task, as a disk's answer does.
pub struct Kicks<G>(ManuallyDrop<G>);

impl<G> Kicks<G> {
    fn new(guard: G) -> Self {
        Self(ManuallyDrop::new(guard))
    }
}

impl<G: Deref> Deref for Kicks<G> {
    type Target = G::Target;

    fn deref(&self) -> &G::Target {
        &self.0
    }
}

impl<G: DerefMut> DerefMut for Kicks<G> {
    fn deref_mut(&mut self) -> &mut G::Target {
        &mut self.0
    }
}

impl<G> Drop for Kicks<G> {
    fn drop(&mut self) {
        // SAFETY: dropped once, here, and never used again.
        unsafe { ManuallyDrop::drop(&mut self.0) };
        released();
    }
}

/// CPUs, by how many waits for a lock taken here are parked on each.
static PARKED: [AtomicU32; kernel_hal::config::MAX_CORE_NUM] =
    [const { AtomicU32::new(0) }; kernel_hal::config::MAX_CORE_NUM];

/// The CPUs of [`PARKED`] with a wait counted, one bit each: what a lock
/// let go looks at, one load whatever the number of CPUs.
static PARKED_CPUS: AtomicU64 = AtomicU64::new(0);

/// Whether letting go kicks the waiters: on by default, `LOCKKICK=0` at boot
/// leaves them to their CPU's next turn, as before.
static KICK_ON_RELEASE: AtomicBool = AtomicBool::new(true);

/// Turn the kick of [`Kicks`] on or off (`LOCKKICK=0`).
pub fn set_kick_on_release(on: bool) {
    KICK_ON_RELEASE.store(on, Ordering::Relaxed);
}

/// A wait for a lock taken here, counted on its CPU in [`PARKED`] for as
/// long as it lasts. A parked thread is taken up again on the CPU it was
/// put down on, so the CPU stays the same.
struct Waiting(usize);

impl Waiting {
    fn here() -> Option<Self> {
        if !KICK_ON_RELEASE.load(Ordering::Relaxed) {
            return None;
        }
        let cpu = kernel_hal::cpu::cpu_id() as usize;
        let slot = PARKED.get(cpu).filter(|_| cpu < 64)?;
        // The count and the bit of one CPU change only on that CPU, and
        // nothing between the two gives it away, so they never cross. Were
        // they to (host tests, where every thread is CPU 0), a bit left set
        // is a kick too many and a bit cleared early is a waiter that waits
        // for its turn, as before the kicks.
        if slot.fetch_add(1, Ordering::SeqCst) == 0 {
            PARKED_CPUS.fetch_or(1 << cpu, Ordering::SeqCst);
        }
        Some(Self(cpu))
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if PARKED[self.0].fetch_sub(1, Ordering::SeqCst) == 1 {
            PARKED_CPUS.fetch_and(!(1 << self.0), Ordering::SeqCst);
        }
    }
}

/// A lock taken here was let go: kick every CPU with a wait parked.
///
/// Not only the waiters of this lock: which lock a wait is for is not kept,
/// and a kick too many is a look that finds the lock still taken. With
/// nobody waiting, which is nearly always, this is one load. Without a
/// fence after the unlock, so a waiter that counted itself just then may be
/// missed: it waits as it did before the kicks, for its CPU's next turn,
/// and no longer than that (`take` never waits for a kick alone).
fn released() {
    let mut cpus = PARKED_CPUS.load(Ordering::Relaxed);
    while cpus != 0 {
        let cpu = cpus.trailing_zeros() as usize;
        cpus &= cpus - 1;
        SyncKick::of_cpu(cpu).kick();
    }
}

/// Between two holds of a lock by the same thread: if anyone waits for a
/// lock taken here, give the CPU away once, so that a waiter kicked by the
/// release gets its try in before this thread takes the lock again.
pub(crate) fn make_way() {
    if PARKED_CPUS.load(Ordering::Relaxed) != 0 {
        SyncWait::new().yield_now();
    }
}

/// Tries before the CPU is given away: a holder that does not wait for a
/// disk lets go well before.
const SPINS: usize = 128;

/// `try_` until it gives the lock, spinning [`SPINS`] times and then
/// giving the CPU away between tries.
pub(crate) fn take<G>(mut try_: impl FnMut() -> Option<G>) -> G {
    // A free lock is taken at once: nothing parks, so there is nothing for
    // the tripwire below to decide. This is every open file's read, write
    // and poll (`File::inner`), so the check costs on every one of them
    // otherwise: poll of 64 pipes paid it 64 times, +12 % in QEMU.
    if let Some(guard) = try_() {
        return guard;
    }
    // A caller that holds a VMO's family lock must not park with it: the
    // next task of this CPU to want that lock spins on it with interrupts
    // off, for ever. No page is read from its file under that lock any more
    // (`zircon-object/src/vm/vmo/paged.rs`, `FillNeed`), so this is a
    // tripwire. A caller that holds some other lock still parks: the holder
    // of this one may itself be parked, waiting for a disk served from
    // userspace, and a caller that spun for it could be keeping the CPU
    // from that disk's driver -- every boot of a served root hung so in
    // `metadata`, which asks its inode with the file's lock held.
    if zircon_object::vm::family_lock_held_here() {
        // With interrupts off (the family lock is the kernel's own), so deaf
        // to TLB shootdowns: a peer waiting for this CPU's ack may be what
        // holds the lock up. Drain them now and then, as `lock::Mutex` does.
        let mut turns: u32 = 0;
        loop {
            if let Some(guard) = try_() {
                return guard;
            }
            core::hint::spin_loop();
            turns = turns.wrapping_add(1);
            if turns & 511 == 0 {
                lock::pump();
            }
        }
    }
    for _ in 0..SPINS {
        if let Some(guard) = try_() {
            return guard;
        }
        core::hint::spin_loop();
    }
    // Counted before the next try, so a holder that lets go after it sees
    // this CPU and kicks it ([`released`]); dropped with the wait.
    let _waiting = Waiting::here();
    // Dropped after the guard is taken: the thread is taken up again, with
    // its address space (nothing in between touches user memory).
    let mut away = SyncWait::new();
    loop {
        if let Some(guard) = try_() {
            return guard;
        }
        away.yield_now();
    }
}

/// A [`Mutex`] that gives the CPU away while it waits.
pub struct YieldingMutex<T>(Mutex<T>);

impl<T> YieldingMutex<T> {
    pub const fn new(value: T) -> Self {
        Self(Mutex::new(value))
    }

    pub fn lock(&self) -> MutexGuard<'_, T> {
        Kicks::new(take(|| self.0.try_lock()))
    }

    /// The lock if nobody holds it, without waiting: for reclaim, which
    /// must not wait for anything.
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        self.0.try_lock().map(Kicks::new)
    }
}

/// An [`RwLock`] whose two sides give the CPU away while they wait: for a
/// lock held while a filesystem is asked something, as an open file's.
pub struct YieldingRwLock<T>(RwLock<T>);

impl<T> YieldingRwLock<T> {
    pub fn new(value: T) -> Self {
        Self(RwLock::new(value))
    }

    #[track_caller]
    pub fn read(&self) -> RwLockReadGuard<'_, T> {
        read(&self.0)
    }

    #[track_caller]
    pub fn write(&self) -> RwLockWriteGuard<'_, T> {
        write(&self.0)
    }

    /// The exclusive side if nobody holds the lock, without waiting.
    pub fn try_write(&self) -> Option<RwLockWriteGuard<'_, T>> {
        self.0.try_write().map(Kicks::new)
    }

    pub fn get_mut(&mut self) -> &mut T {
        self.0.get_mut()
    }
}

/// The exclusive side of `rw`, giving the CPU away while it waits.
pub(crate) fn write<T>(rw: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    Kicks::new(take(|| rw.try_write()))
}

/// The exclusive side of `rw` if nobody holds it, without waiting.
pub(crate) fn try_write<T>(rw: &RwLock<T>) -> Option<RwLockWriteGuard<'_, T>> {
    rw.try_write().map(Kicks::new)
}

/// The shared side of `rw`, giving the CPU away while it waits.
pub(crate) fn read<T>(rw: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    Kicks::new(take(|| rw.try_read()))
}

/// [`read`], but only while `writer_waiting` says no: a reader that finds a
/// writer waiting lets it in first, and one that got in as a writer came
/// gives way again. The writer is in as soon as the readers already inside
/// leave, and the readers then go in together.
pub(crate) fn read_after_writers<T>(
    rw: &RwLock<T>,
    writer_waiting: impl Fn() -> bool,
) -> RwLockReadGuard<'_, T> {
    Kicks::new(take(|| {
        if writer_waiting() {
            return None;
        }
        rw.try_read().filter(|_| !writer_waiting())
    }))
}

#[cfg(test)]
mod tests {
    //! Held, these count where a park takes them along: in `spin`'s count
    //! (`lock::spin_lock_depth()` on bare metal), not in the CPU's
    //! `lock::lock_depth()`.

    extern crate std;

    use super::*;
    use core::cell::Cell;

    std::thread_local! {
        static HELD: Cell<i32> = const { Cell::new(0) };
    }

    fn acquiring() {
        HELD.with(|h| h.set(h.get() + 1));
    }

    fn released() {
        HELD.with(|h| h.set(h.get() - 1));
    }

    static HOOKS: spin::held::HostHooks = spin::held::HostHooks {
        acquiring,
        released,
    };

    fn held() -> i32 {
        // Process-wide, and the same for every test that sets them: each
        // thread counts its own.
        spin::held::set_host_hooks(Some(&HOOKS));
        HELD.with(|h| h.get())
    }

    #[test]
    fn a_held_mutex_counts_as_a_spin_lock_the_park_takes_along() {
        let before = held();
        let m = YieldingMutex::new(1u32);
        {
            let g = m.lock();
            assert_eq!(*g, 1);
            assert_eq!(held(), before + 1);
            assert!(m.try_lock().is_none());
            assert_eq!(held(), before + 1, "a refused try takes its count back");
        }
        assert_eq!(held(), before);
        assert!(m.try_lock().is_some());
        assert_eq!(held(), before);
    }

    /// A wait that gives the CPU away is counted on its CPU, for the holder
    /// that lets go to kick, and only until it ends.
    #[test]
    fn a_wait_is_counted_on_its_cpu_until_it_ends() {
        let cpu = kernel_hal::cpu::cpu_id() as usize;
        let w = Waiting::here().expect("letting go kicks by default");
        assert_eq!(w.0, cpu);
        assert!(PARKED[cpu].load(Ordering::SeqCst) >= 1);
        assert_ne!(PARKED_CPUS.load(Ordering::SeqCst) & (1 << cpu), 0);
        // Kicking with someone counted is safe from anywhere.
        released();
        drop(w);
    }

    /// A reader that finds the lock taken gets it once the holder, on
    /// another thread, lets go; the guard it gets lets go too.
    #[test]
    fn a_waiter_gets_the_lock_its_holder_lets_go() {
        use std::sync::Arc;
        let rw = Arc::new(RwLock::new(0u32));
        let mut w = write(&rw);
        *w = 5;
        let other = Arc::clone(&rw);
        let reader = std::thread::spawn(move || *read(&other));
        std::thread::sleep(std::time::Duration::from_millis(20));
        drop(w);
        assert_eq!(reader.join().unwrap(), 5);
        assert!(try_write(&rw).is_some(), "every guard was let go");
    }

    #[test]
    fn a_held_rwlock_counts_as_a_spin_lock_the_park_takes_along() {
        let before = held();
        let rw = RwLock::new(0u32);
        {
            let r1 = read(&rw);
            let r2 = read(&rw);
            assert_eq!(*r1 + *r2, 0);
            assert_eq!(held(), before + 2);
        }
        {
            let mut w = write(&rw);
            *w = 7;
            assert_eq!(held(), before + 1);
        }
        assert_eq!(held(), before);
        assert_eq!(*read(&rw), 7);
    }
}
