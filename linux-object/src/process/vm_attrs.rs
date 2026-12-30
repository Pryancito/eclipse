//! What Linux keeps in a VMA's flags and policy and this kernel's mappings
//! do not carry: whether a range is locked (`VM_LOCKED`, `VM_LOCKONFAULT`)
//! and the memory policy `mbind(2)` gave it.
//!
//! The mappings themselves live in the Zircon VMAR, which knows nothing of
//! either. So the Linux side keeps them here, by address, and the system
//! calls that change the layout tell it: `mmap` (a new mapping starts with
//! nothing, or locked under `MAP_LOCKED` / `mlockall(MCL_FUTURE)`), `munmap`
//! (its range forgets), `mremap` (the range moves with the pages), `brk`,
//! `fork` (`dup_mmap` clears the locks in the child and copies the policy)
//! and `execve` (a new address space has neither).
//!
//! An entry for an address nothing maps any more is possible only if a
//! mapping went away by a road that does not pass through those calls;
//! every reader asks about addresses it has just found mapped, so such an
//! entry is never reported, and the next `mmap` over the range clears it.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

/// Non-overlapping runs `[start, end)` of a value, adjacent equal runs
/// merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeMap<V> {
    runs: BTreeMap<usize, (usize, V)>,
}

impl<V> Default for RangeMap<V> {
    fn default() -> Self {
        Self {
            runs: BTreeMap::new(),
        }
    }
}

impl<V: Copy + Eq> RangeMap<V> {
    /// Give `[start, end)` the value `v`, or none.
    pub fn set(&mut self, start: usize, end: usize, v: Option<V>) {
        if start >= end {
            return;
        }
        self.split_at(start);
        self.split_at(end);
        let inside: Vec<usize> = self.runs.range(start..end).map(|(k, _)| *k).collect();
        for k in inside {
            self.runs.remove(&k);
        }
        if let Some(v) = v {
            self.runs.insert(start, (end, v));
            self.merge_around(start);
        }
    }

    /// Cut the run that straddles `at` in two there.
    fn split_at(&mut self, at: usize) {
        if let Some((&s, &(e, v))) = self.runs.range(..at).next_back() {
            if e > at {
                self.runs.insert(s, (at, v));
                self.runs.insert(at, (e, v));
            }
        }
    }

    /// Join the run at `start` with equal neighbours that touch it.
    fn merge_around(&mut self, start: usize) {
        let Some(&(mut end, v)) = self.runs.get(&start) else {
            return;
        };
        let mut start = start;
        if let Some((&ps, &(pe, pv))) = self.runs.range(..start).next_back() {
            if pe == start && pv == v {
                self.runs.remove(&start);
                start = ps;
                self.runs.insert(start, (end, v));
            }
        }
        if let Some(&(ne, nv)) = self.runs.get(&end) {
            if nv == v {
                self.runs.remove(&end);
                end = ne;
                self.runs.insert(start, (end, v));
            }
        }
    }

    /// The value at `addr`.
    pub fn get(&self, addr: usize) -> Option<V> {
        self.runs
            .range(..=addr)
            .next_back()
            .filter(|(_, &(e, _))| e > addr)
            .map(|(_, &(_, v))| v)
    }

    /// The runs that meet `[start, end)`, cut to it.
    pub fn pieces(&self, start: usize, end: usize) -> Vec<(usize, usize, V)> {
        let mut out = Vec::new();
        if start >= end {
            return out;
        }
        let first = self
            .runs
            .range(..=start)
            .next_back()
            .map(|(&s, _)| s)
            .unwrap_or(start);
        for (&s, &(e, v)) in self.runs.range(first..end) {
            if e > start {
                out.push((s.max(start), e.min(end), v));
            }
        }
        out
    }

    /// Bytes of `[start, end)` that have a value.
    pub fn bytes_in(&self, start: usize, end: usize) -> usize {
        self.pieces(start, end).iter().map(|(s, e, _)| e - s).sum()
    }

    /// Whether any byte of `[start, end)` has a value.
    pub fn any_in(&self, start: usize, end: usize) -> bool {
        !self.pieces(start, end).is_empty()
    }

    /// Bytes that have a value, everywhere.
    pub fn total(&self) -> usize {
        self.runs.iter().map(|(s, (e, _))| e - s).sum()
    }

    /// Forget everything.
    pub fn clear(&mut self) {
        self.runs.clear();
    }

    /// `mremap` moved `[from, from + old_len)` to `[to, to + new_len)`: the
    /// kept part keeps its values at the new place, and a grown tail takes
    /// the value of the last page it grew from, as the VMA it extends has
    /// one set of flags. `to == from` is a resize in place.
    pub fn moved(&mut self, from: usize, old_len: usize, to: usize, new_len: usize) {
        let keep = old_len.min(new_len);
        let pieces = self.pieces(from, from + keep);
        let tail = if new_len > old_len && old_len > 0 {
            self.get(from + old_len - 1)
        } else {
            None
        };
        self.set(from, from + old_len, None);
        self.set(to, to + new_len, None);
        for (s, e, v) in pieces {
            self.set(s - from + to, e - from + to, Some(v));
        }
        if new_len > old_len {
            self.set(to + old_len, to + new_len, tail);
        }
    }
}

/// How a locked range was locked: `mlock`/`MAP_LOCKED` populate it at once,
/// `MLOCK_ONFAULT` / `MCL_ONFAULT` only as it is touched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockKind {
    /// `VM_LOCKED`.
    Locked,
    /// `VM_LOCKED | VM_LOCKONFAULT`.
    OnFault,
}

/// A memory policy: the mode word `get_mempolicy` reports, mode flags
/// included, and the node mask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemPolicy {
    /// `MPOL_*`, with `MPOL_F_STATIC_NODES` / `MPOL_F_RELATIVE_NODES`.
    pub mode: u32,
    /// The nodes, bit `n` for node `n`.
    pub nodes: u64,
}

/// The per-address-space half of what a VMA carries here.
#[derive(Debug, Clone, Default)]
pub struct MmAttrs {
    /// The locked ranges.
    pub locked: RangeMap<LockKind>,
    /// `mm->def_flags & VM_LOCKED`: what `mlockall(MCL_FUTURE)` makes every
    /// new mapping.
    pub lock_future: Option<LockKind>,
    /// The ranges `mbind` gave a policy.
    pub policy: RangeMap<MemPolicy>,
    /// `VM_DONTCOPY`: the ranges `MADV_DONTFORK` keeps out of a forked
    /// child.
    pub dontfork: RangeMap<()>,
    /// `VM_DONTDUMP`: the ranges `MADV_DONTDUMP` keeps out of a core dump,
    /// the `dd` of `/proc/<pid>/smaps`. A forked child keeps them.
    pub dontdump: RangeMap<()>,
    /// `VM_SEALED`: the ranges `mseal(2)` sealed. A forked child keeps them.
    pub sealed: RangeMap<()>,
    /// `VM_GROWSDOWN`: the `MAP_GROWSDOWN` ranges, which a fault below
    /// grows (`super::grows_down`). A forked child keeps them.
    pub grows_down: RangeMap<()>,
}

impl MmAttrs {
    /// What a forked child's address space starts with: `dup_mmap` clears
    /// `VM_LOCKED` and `VM_LOCKONFAULT` from every copied VMA, `mm_init`
    /// keeps nothing of `def_flags` but `VM_NOHUGEPAGE`, and `vma_dup_policy`
    /// copies the policy.
    pub fn forked(&self) -> Self {
        Self {
            locked: RangeMap::default(),
            lock_future: None,
            policy: self.policy.clone(),
            dontfork: RangeMap::default(),
            dontdump: self.dontdump.clone(),
            sealed: self.sealed.clone(),
            grows_down: self.grows_down.clone(),
        }
    }

    /// A new mapping went in at `[start, end)`: it replaces whatever was
    /// there, with no policy, locked if `MAP_LOCKED` asked or
    /// `MCL_FUTURE` is on.
    pub fn mapped(&mut self, start: usize, end: usize, map_locked: bool) {
        self.policy.set(start, end, None);
        self.dontfork.set(start, end, None);
        self.dontdump.set(start, end, None);
        self.grows_down.set(start, end, None);
        let lock = if map_locked {
            Some(self.lock_future.unwrap_or(LockKind::Locked))
        } else {
            self.lock_future
        };
        self.locked.set(start, end, lock);
    }

    /// `[start, end)` was unmapped.
    pub fn unmapped(&mut self, start: usize, end: usize) {
        self.policy.set(start, end, None);
        self.dontfork.set(start, end, None);
        self.dontdump.set(start, end, None);
        self.grows_down.set(start, end, None);
        self.locked.set(start, end, None);
    }

    /// `mremap` moved or resized a range; see [`RangeMap::moved`].
    pub fn moved(&mut self, from: usize, old_len: usize, to: usize, new_len: usize) {
        self.policy.moved(from, old_len, to, new_len);
        self.dontfork.moved(from, old_len, to, new_len);
        self.dontdump.moved(from, old_len, to, new_len);
        self.grows_down.moved(from, old_len, to, new_len);
        self.locked.moved(from, old_len, to, new_len);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runs(m: &RangeMap<u8>) -> Vec<(usize, usize, u8)> {
        m.pieces(0, usize::MAX)
    }

    #[test]
    fn a_set_splits_and_merges() {
        let mut m = RangeMap::default();
        m.set(0x1000, 0x5000, Some(1));
        m.set(0x2000, 0x3000, Some(2));
        assert_eq!(
            runs(&m),
            vec![
                (0x1000, 0x2000, 1),
                (0x2000, 0x3000, 2),
                (0x3000, 0x5000, 1)
            ]
        );
        m.set(0x2000, 0x3000, Some(1));
        assert_eq!(runs(&m), vec![(0x1000, 0x5000, 1)]);
        m.set(0x1000, 0x2000, None);
        assert_eq!(runs(&m), vec![(0x2000, 0x5000, 1)]);
        assert_eq!(m.get(0x1fff), None);
        assert_eq!(m.get(0x2000), Some(1));
        assert_eq!(m.get(0x5000), None);
        assert_eq!(m.bytes_in(0x1000, 0x3000), 0x1000);
        assert_eq!(m.total(), 0x3000);
    }

    #[test]
    fn a_move_carries_the_values_and_a_grow_takes_the_last_one() {
        let mut m = RangeMap::default();
        m.set(0x1000, 0x2000, Some(1));
        m.set(0x2000, 0x3000, Some(2));
        m.moved(0x1000, 0x2000, 0x10000, 0x4000);
        assert_eq!(runs(&m), vec![(0x10000, 0x11000, 1), (0x11000, 0x14000, 2)]);
        // In place, shrinking: the tail goes.
        m.moved(0x10000, 0x4000, 0x10000, 0x1000);
        assert_eq!(runs(&m), vec![(0x10000, 0x11000, 1)]);
    }

    #[test]
    fn a_fork_keeps_the_policy_and_drops_the_locks() {
        let mut a = MmAttrs::default();
        a.lock_future = Some(LockKind::Locked);
        a.mapped(0x1000, 0x2000, false);
        a.policy
            .set(0x1000, 0x2000, Some(MemPolicy { mode: 1, nodes: 1 }));
        a.dontfork.set(0x1000, 0x2000, Some(()));
        let b = a.forked();
        assert_eq!(b.dontfork.total(), 0, "the child has none of those ranges");
        assert_eq!(b.locked.total(), 0);
        assert_eq!(b.lock_future, None);
        assert_eq!(b.policy.get(0x1000), Some(MemPolicy { mode: 1, nodes: 1 }));
        assert_eq!(a.locked.get(0x1000), Some(LockKind::Locked));
    }

    #[test]
    fn a_new_mapping_replaces_what_was_there() {
        let mut a = MmAttrs::default();
        a.mapped(0x1000, 0x3000, true);
        a.policy
            .set(0x1000, 0x3000, Some(MemPolicy { mode: 2, nodes: 1 }));
        a.mapped(0x2000, 0x3000, false);
        assert_eq!(a.locked.get(0x2000), None);
        assert_eq!(a.policy.get(0x2000), None);
        assert_eq!(a.locked.get(0x1000), Some(LockKind::Locked));
    }
}
