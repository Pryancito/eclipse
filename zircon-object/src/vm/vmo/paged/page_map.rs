//! The pages of an object by index: the part of a `BTreeMap<usize, V>` that
//! `VMObjectPagedInner` uses, kept in blocks of [`LEAF`] consecutive pages.
//!
//! A `BTreeMap` asked for one page after another, which is what demand
//! faults on anonymous memory do, takes a new node from the kernel heap
//! every five or six pages and gives it back on `munmap`: about 500 of the
//! ~4,400 instructions of a write fault (QEMU icount, x86_64), and as much
//! again per page torn down. Here a block of 32 pages is one heap block of
//! about 800 bytes, found through a map that holds one key per block, and a
//! page is an index into it. The iteration order (by index) and every
//! answer are the `BTreeMap`'s.

use alloc::{boxed::Box, collections::BTreeMap};
use core::ops::{Bound, RangeBounds};

const LEAF_BITS: usize = 5;
/// Pages per block.
pub(super) const LEAF: usize = 1 << LEAF_BITS;

struct Leaf<V> {
    count: usize,
    slots: [Option<V>; LEAF],
}

impl<V> Leaf<V> {
    fn new() -> Box<Self> {
        Box::new(Leaf {
            count: 0,
            slots: core::array::from_fn(|_| None),
        })
    }
}

fn split(key: usize) -> (usize, usize) {
    (key >> LEAF_BITS, key & (LEAF - 1))
}

/// `[lo, hi)` of a range of keys; `hi` is `None` for one with no end.
fn bounds(range: impl RangeBounds<usize>) -> (usize, Option<usize>) {
    let lo = match range.start_bound() {
        Bound::Included(&s) => s,
        Bound::Excluded(&s) => s.saturating_add(1),
        Bound::Unbounded => 0,
    };
    let hi = match range.end_bound() {
        Bound::Included(&e) => e.checked_add(1),
        Bound::Excluded(&e) => Some(e),
        Bound::Unbounded => None,
    };
    (lo, hi)
}

pub(super) struct PageMap<V> {
    leaves: BTreeMap<usize, Box<Leaf<V>>>,
    len: usize,
}

impl<V> Default for PageMap<V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<V> PageMap<V> {
    pub(super) const fn new() -> Self {
        PageMap {
            leaves: BTreeMap::new(),
            len: 0,
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn len(&self) -> usize {
        self.len
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(super) fn get(&self, key: &usize) -> Option<&V> {
        let (leaf, slot) = split(*key);
        self.leaves.get(&leaf)?.slots[slot].as_ref()
    }

    pub(super) fn get_mut(&mut self, key: &usize) -> Option<&mut V> {
        let (leaf, slot) = split(*key);
        self.leaves.get_mut(&leaf)?.slots[slot].as_mut()
    }

    pub(super) fn contains_key(&self, key: &usize) -> bool {
        self.get(key).is_some()
    }

    pub(super) fn insert(&mut self, key: usize, value: V) -> Option<V> {
        let (leaf, slot) = split(key);
        let leaf = self.leaves.entry(leaf).or_insert_with(Leaf::new);
        let old = leaf.slots[slot].replace(value);
        if old.is_none() {
            leaf.count += 1;
            self.len += 1;
        }
        old
    }

    pub(super) fn remove(&mut self, key: &usize) -> Option<V> {
        let (index, slot) = split(*key);
        let leaf = self.leaves.get_mut(&index)?;
        let old = leaf.slots[slot].take()?;
        leaf.count -= 1;
        self.len -= 1;
        if leaf.count == 0 {
            self.leaves.remove(&index);
        }
        Some(old)
    }

    pub(super) fn entry(&mut self, key: usize) -> Entry<'_, V> {
        if self.contains_key(&key) {
            let (leaf, slot) = split(key);
            let value = self.leaves.get_mut(&leaf).unwrap().slots[slot]
                .as_mut()
                .unwrap();
            Entry::Occupied(OccupiedEntry { value })
        } else {
            Entry::Vacant(VacantEntry { map: self, key })
        }
    }

    /// The entries with keys in `range`, by key.
    pub(super) fn range(
        &self,
        range: impl RangeBounds<usize>,
    ) -> impl Iterator<Item = (usize, &V)> + '_ {
        let (lo, hi) = bounds(range);
        let first = lo >> LEAF_BITS;
        let last = hi.map(|hi| hi.saturating_sub(1) >> LEAF_BITS);
        let empty = hi.is_some_and(|hi| hi <= lo);
        let leaves = match (empty, last) {
            (true, _) => self.leaves.range(1..1),
            (false, Some(last)) => self.leaves.range(first..=last),
            (false, None) => self.leaves.range(first..),
        };
        leaves.flat_map(move |(&index, leaf)| {
            leaf.slots
                .iter()
                .enumerate()
                .filter_map(move |(slot, value)| {
                    let key = (index << LEAF_BITS) | slot;
                    let inside = key >= lo && hi.is_none_or(|hi| key < hi);
                    value.as_ref().filter(|_| inside).map(|value| (key, value))
                })
        })
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (usize, &V)> + '_ {
        self.range(..)
    }

    pub(super) fn iter_mut(&mut self) -> impl Iterator<Item = (usize, &mut V)> + '_ {
        self.leaves.iter_mut().flat_map(|(&index, leaf)| {
            leaf.slots
                .iter_mut()
                .enumerate()
                .filter_map(move |(slot, value)| {
                    value
                        .as_mut()
                        .map(|value| ((index << LEAF_BITS) | slot, value))
                })
        })
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &V> + '_ {
        self.iter().map(|(_, value)| value)
    }

    pub(super) fn values_mut(&mut self) -> impl Iterator<Item = &mut V> + '_ {
        self.iter_mut().map(|(_, value)| value)
    }

    /// The entries with keys `key` and over, taken out into a map of their own.
    pub(super) fn split_off(&mut self, key: &usize) -> Self {
        let (index, slot) = split(*key);
        let mut leaves = self.leaves.split_off(&index);
        let mut moved: usize = leaves.values().map(|leaf| leaf.count).sum();
        // The block `key` falls in stays half here: its slots below `key`.
        if slot != 0 {
            if let Some(mut high) = leaves.remove(&index) {
                let mut low = Leaf::new();
                for (to, from) in low.slots[..slot].iter_mut().zip(&mut high.slots[..slot]) {
                    if let Some(value) = from.take() {
                        *to = Some(value);
                        low.count += 1;
                        high.count -= 1;
                    }
                }
                moved -= low.count;
                if low.count != 0 {
                    self.leaves.insert(index, low);
                }
                if high.count != 0 {
                    leaves.insert(index, high);
                }
            }
        }
        self.len -= moved;
        PageMap { leaves, len: moved }
    }
}

impl<V> IntoIterator for PageMap<V> {
    type Item = (usize, V);
    type IntoIter = IntoIter<V>;

    fn into_iter(self) -> IntoIter<V> {
        IntoIter {
            leaves: self.leaves.into_iter(),
            current: None,
        }
    }
}

/// [`PageMap`]'s entries by value, by key.
pub(super) struct IntoIter<V> {
    leaves: alloc::collections::btree_map::IntoIter<usize, Box<Leaf<V>>>,
    current: Option<(usize, Box<Leaf<V>>, usize)>,
}

impl<V> Iterator for IntoIter<V> {
    type Item = (usize, V);

    fn next(&mut self) -> Option<(usize, V)> {
        loop {
            if let Some((index, leaf, next)) = &mut self.current {
                while *next < LEAF {
                    let slot = *next;
                    *next += 1;
                    if let Some(value) = leaf.slots[slot].take() {
                        return Some(((*index << LEAF_BITS) | slot, value));
                    }
                }
            }
            let (index, leaf) = self.leaves.next()?;
            self.current = Some((index, leaf, 0));
        }
    }
}

pub(super) enum Entry<'a, V> {
    Vacant(VacantEntry<'a, V>),
    Occupied(OccupiedEntry<'a, V>),
}

pub(super) struct VacantEntry<'a, V> {
    map: &'a mut PageMap<V>,
    key: usize,
}

impl<'a, V> VacantEntry<'a, V> {
    pub(super) fn insert(self, value: V) -> &'a mut V {
        let (leaf, slot) = split(self.key);
        let leaf = self.map.leaves.entry(leaf).or_insert_with(Leaf::new);
        leaf.count += 1;
        self.map.len += 1;
        leaf.slots[slot].insert(value)
    }
}

pub(super) struct OccupiedEntry<'a, V> {
    value: &'a mut V,
}

impl<'a, V> OccupiedEntry<'a, V> {
    pub(super) fn get(&self) -> &V {
        self.value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    /// A small xorshift: the same sequence on every run.
    fn rng(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    fn same(map: &PageMap<u32>, model: &BTreeMap<usize, u32>) {
        assert_eq!(map.len(), model.len());
        assert_eq!(map.is_empty(), model.is_empty());
        let got: Vec<_> = map.iter().map(|(k, v)| (k, *v)).collect();
        let want: Vec<_> = model.iter().map(|(k, v)| (*k, *v)).collect();
        assert_eq!(got, want);
    }

    /// Every operation answers what a `BTreeMap` answers, over keys that
    /// cross block boundaries and leave blocks empty.
    #[test]
    fn answers_as_a_btree_map() {
        let mut seed = 0x9e37_79b9_7f4a_7c15;
        let mut map = PageMap::new();
        let mut model = BTreeMap::new();
        for step in 0..20_000u32 {
            let key = (rng(&mut seed) % 300) as usize;
            match rng(&mut seed) % 8 {
                0..=2 => assert_eq!(map.insert(key, step), model.insert(key, step)),
                3 | 4 => assert_eq!(map.remove(&key), model.remove(&key)),
                5 => {
                    assert_eq!(map.get(&key), model.get(&key));
                    assert_eq!(map.contains_key(&key), model.contains_key(&key));
                    if let Some(v) = map.get_mut(&key) {
                        *v += 1;
                        *model.get_mut(&key).unwrap() += 1;
                    }
                }
                6 => {
                    let end = key + (rng(&mut seed) % 80) as usize;
                    let got: Vec<_> = map.range(key..end).map(|(k, v)| (k, *v)).collect();
                    let want: Vec<_> = model.range(key..end).map(|(k, v)| (*k, *v)).collect();
                    assert_eq!(got, want);
                    let got: Vec<_> = map.range(key..).map(|(k, _)| k).collect();
                    let want: Vec<_> = model.range(key..).map(|(k, _)| *k).collect();
                    assert_eq!(got, want);
                }
                _ => match map.entry(key) {
                    Entry::Vacant(slot) => {
                        assert!(!model.contains_key(&key));
                        *slot.insert(step) += 0;
                        model.insert(key, step);
                    }
                    Entry::Occupied(page) => assert_eq!(Some(page.get()), model.get(&key)),
                },
            }
        }
        same(&map, &model);
        for v in map.values_mut() {
            *v ^= 1;
        }
        for v in model.values_mut() {
            *v ^= 1;
        }
        same(&map, &model);
    }

    #[test]
    fn split_off_and_into_iter_as_a_btree_map() {
        for at in [0usize, 1, 31, 32, 33, 64, 95, 200, 1000] {
            let mut map = PageMap::new();
            let mut model = BTreeMap::new();
            for key in (0..200).filter(|k| k % 3 != 1) {
                map.insert(key, key as u32);
                model.insert(key, key as u32);
            }
            let high = map.split_off(&at);
            let model_high = model.split_off(&at);
            same(&map, &model);
            same(&high, &model_high);
            let got: Vec<_> = high.into_iter().collect();
            let want: Vec<_> = model_high.into_iter().collect();
            assert_eq!(got, want);
        }
    }

    #[test]
    fn empty_and_backward_ranges_are_empty() {
        let mut map = PageMap::new();
        map.insert(5, 1u32);
        map.insert(40, 2);
        assert_eq!(map.range(5..5).count(), 0);
        assert_eq!(map.range(10..3).count(), 0);
        assert_eq!(map.range(..=5).count(), 1);
        assert_eq!(map.range(6..=40).count(), 1);
        assert_eq!(map.range(usize::MAX - 1..).count(), 0);
    }
}
