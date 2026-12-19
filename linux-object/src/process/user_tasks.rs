//! How many tasks each user has, counted as they come and go: what
//! `RLIMIT_NPROC` is held against.
//!
//! The limit used to be asked of a census ([`tasks_of_user`]) taken before
//! the new task existed, so two `clone`s racing on two CPUs could both see
//! one place left and both take it, and N of them could go N-1 past the
//! limit. Now the place is taken first: [`UserUnit::charge`] tests and
//! counts in one step under one lock, the `fork` or `clone` carries the
//! place it took into the task it makes, and a call that fails gives it back
//! when the place is dropped. Linux does the same (`copy_creds` charges,
//! `is_rlimit_overlimit` tests after), for the same reason.
//!
//! What counts is what the census counts, kept as a number instead of
//! walked: a live process counts its threads, and at least one (a process
//! between `fork` and its first thread, or a zombie, is one task); a reaped
//! one counts nothing. Each process keeps its own number ([`UserTasks`]) so
//! that a `setuid` that changes its real uid moves the whole of it to the
//! new user in one step, as Linux's `commit_creds` moves the task.
//!
//! Lock order: a process's `inner`, then its [`UserTasks`], then
//! [`USER_TASKS`]; the last two take nothing else.

use super::*;
use alloc::collections::BTreeMap;

/// Tasks per real uid, machine-wide. A user with none has no entry.
static USER_TASKS: Mutex<BTreeMap<u32, u64>> = Mutex::new(BTreeMap::new());

/// How many tasks user `uid` has now, by the count `RLIMIT_NPROC` is held
/// against.
pub fn user_tasks(uid: u32) -> u64 {
    USER_TASKS.lock().get(&uid).copied().unwrap_or(0)
}

/// One more task for `uid`, unless `limit` says it already has as many as it
/// may: test and count are one step.
fn charge(uid: u32, limit: Option<u64>) -> bool {
    let mut users = USER_TASKS.lock();
    let n = users.entry(uid).or_insert(0);
    if limit.is_some_and(|limit| *n >= limit) {
        if *n == 0 {
            users.remove(&uid);
        }
        return false;
    }
    *n += 1;
    true
}

/// `count` more tasks for `uid`, past any limit: places that move.
fn charge_many(uid: u32, count: u64) {
    if count != 0 {
        *USER_TASKS.lock().entry(uid).or_insert(0) += count;
    }
}

fn uncharge(uid: u32, count: u64) {
    if count == 0 {
        return;
    }
    let mut users = USER_TASKS.lock();
    if let Some(n) = users.get_mut(&uid) {
        debug_assert!(*n >= count, "uid {} gives back more tasks than it has", uid);
        *n = n.saturating_sub(count);
        if *n == 0 {
            users.remove(&uid);
        }
    }
}

/// One task's place in its user's count, taken before the task exists.
/// Dropped without being given to a task, it is given back.
#[derive(Debug)]
pub struct UserUnit {
    uid: u32,
}

impl UserUnit {
    /// The place of one more task of `uid`, or `None` when `limit` is
    /// reached. `limit: None` always succeeds: the task counts all the same.
    pub fn charge(uid: u32, limit: Option<u64>) -> Option<Self> {
        // `then`, not `then_some`: a unit made and dropped gives a place back.
        charge(uid, limit).then(|| UserUnit { uid })
    }

    /// The uid this place is counted to.
    pub fn uid(&self) -> u32 {
        self.uid
    }

    /// Hand the place over to `uid`'s count: it stops being this unit's to
    /// give back.
    fn spend_on(self, uid: u32) {
        if self.uid != uid {
            // The process changed users between the charge and here: the
            // place moves with it, past any limit, as `commit_creds` moves.
            uncharge(self.uid, 1);
            charge_many(uid, 1);
        }
        core::mem::forget(self);
    }
}

impl Drop for UserUnit {
    fn drop(&mut self) {
        uncharge(self.uid, 1);
    }
}

#[derive(Debug)]
struct State {
    /// The real uid the process's tasks count to.
    uid: u32,
    /// Its threads that have joined ([`UserTasks::join`]) and not left.
    threads: u64,
    /// Not reaped yet.
    alive: bool,
    /// How many places `uid` holds for it now.
    charged: u64,
}

impl State {
    fn due(&self) -> u64 {
        if self.alive {
            self.threads.max(1)
        } else {
            0
        }
    }

    /// Bring `charged` to what is due, spending `unit` first on a place
    /// that is missing; a `unit` that is not needed is given back.
    fn settle(&mut self, mut unit: Option<UserUnit>) {
        let due = self.due();
        while self.charged < due {
            match unit.take() {
                Some(unit) => unit.spend_on(self.uid),
                None => charge_many(self.uid, 1),
            }
            self.charged += 1;
        }
        if self.charged > due {
            uncharge(self.uid, self.charged - due);
            self.charged = due;
        }
        drop(unit);
    }
}

/// One process's tasks in its user's count.
#[derive(Debug)]
pub struct UserTasks {
    state: Mutex<State>,
}

impl UserTasks {
    /// A new process of real uid `uid`, one task until it has threads: the
    /// place `unit` took for it, or one taken now.
    pub fn new(uid: u32, unit: Option<UserUnit>) -> Arc<Self> {
        let mut state = State {
            uid,
            threads: 0,
            alive: true,
            charged: 0,
        };
        state.settle(unit);
        Arc::new(UserTasks {
            state: Mutex::new(state),
        })
    }

    /// One more thread, on the place `unit` took for it if it needs one.
    pub fn join(self: &Arc<Self>, unit: Option<UserUnit>) -> UserTaskMember {
        let mut state = self.state.lock();
        state.threads += 1;
        state.settle(unit);
        UserTaskMember(self.clone())
    }

    fn leave(&self) {
        let mut state = self.state.lock();
        state.threads = state.threads.saturating_sub(1);
        state.settle(None);
    }

    /// The process was reaped: its pid names nothing, and it counts nothing.
    pub fn release(&self) {
        let mut state = self.state.lock();
        state.alive = false;
        state.settle(None);
    }

    /// Its real uid is `uid` now: everything it holds moves there.
    pub fn follow(&self, uid: u32) {
        let mut state = self.state.lock();
        if state.uid == uid {
            return;
        }
        let held = state.charged;
        uncharge(state.uid, held);
        charge_many(uid, held);
        state.uid = uid;
    }

    /// What it holds now, and for whom: for the tests.
    pub fn charged(&self) -> (u32, u64) {
        let state = self.state.lock();
        (state.uid, state.charged)
    }
}

impl Drop for UserTasks {
    fn drop(&mut self) {
        let state = self.state.get_mut();
        uncharge(state.uid, state.charged);
    }
}

/// A thread's membership of its process's [`UserTasks`], for as long as the
/// thread lives.
#[derive(Debug)]
pub struct UserTaskMember(Arc<UserTasks>);

impl Drop for UserTaskMember {
    fn drop(&mut self) {
        self.0.leave();
    }
}
