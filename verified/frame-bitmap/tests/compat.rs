//! The `bitmap-allocator` crate's own tests, run on this one, and every
//! operation checked against a plain list of free bits on random sequences.

use frame_bitmap::{find_contiguous, BitAlloc, BitAlloc16, BitAlloc256, BitAlloc4K, BitAlloc64K};

#[test]
fn bitalloc16() {
    let mut ba = BitAlloc16::default();
    assert_eq!(BitAlloc16::CAP, 16);
    ba.insert(0..16);
    for i in 0..16 {
        assert!(ba.test(i));
    }
    ba.remove(2..8);
    assert_eq!(ba.alloc(), Some(0));
    assert_eq!(ba.alloc(), Some(1));
    assert_eq!(ba.alloc(), Some(8));
    ba.dealloc(0);
    ba.dealloc(1);
    ba.dealloc(8);

    assert!(!ba.is_empty());
    for _ in 0..10 {
        assert!(ba.alloc().is_some());
    }
    assert!(ba.is_empty());
    assert!(ba.alloc().is_none());
}

#[test]
fn bitalloc4k() {
    let mut ba = BitAlloc4K::default();
    assert_eq!(BitAlloc4K::CAP, 4096);
    ba.insert(0..4096);
    for i in 0..4096 {
        assert!(ba.test(i));
    }
    ba.remove(2..4094);
    for i in 0..4096 {
        assert_eq!(ba.test(i), !(2..4094).contains(&i));
    }
    assert_eq!(ba.alloc(), Some(0));
    assert_eq!(ba.alloc(), Some(1));
    assert_eq!(ba.alloc(), Some(4094));
    ba.dealloc(0);
    ba.dealloc(1);
    ba.dealloc(4094);

    assert!(!ba.is_empty());
    for _ in 0..4 {
        assert!(ba.alloc().is_some());
    }
    assert!(ba.is_empty());
    assert!(ba.alloc().is_none());
}

#[test]
fn bitalloc_contiguous() {
    let mut ba0 = BitAlloc16::default();
    ba0.insert(0..BitAlloc16::CAP);
    ba0.remove(3..6);
    assert_eq!(ba0.next(0), Some(0));
    assert_eq!(ba0.alloc_contiguous(1, 1), Some(0));
    assert_eq!(find_contiguous(&ba0, 2, 0), Some(1));

    let mut ba = BitAlloc4K::default();
    assert_eq!(BitAlloc4K::CAP, 4096);
    ba.insert(0..BitAlloc4K::CAP);
    ba.remove(3..6);
    assert_eq!(ba.next(0), Some(0));
    assert_eq!(ba.alloc_contiguous(1, 1), Some(0));
    assert_eq!(ba.next(0), Some(1));
    assert_eq!(ba.next(1), Some(1));
    assert_eq!(ba.next(2), Some(2));
    assert_eq!(find_contiguous(&ba, 2, 0), Some(1));
    assert_eq!(ba.alloc_contiguous(2, 0), Some(1));
    assert_eq!(ba.alloc_contiguous(2, 3), Some(8));
    ba.remove(0..4096 - 64);
    assert_eq!(ba.alloc_contiguous(128, 7), None);
    assert_eq!(ba.alloc_contiguous(7, 3), Some(4096 - 64));
    ba.insert(321..323);
    assert_eq!(ba.alloc_contiguous(2, 1), Some(4096 - 64 + 8));
    assert_eq!(ba.alloc_contiguous(2, 0), Some(321));
    assert_eq!(ba.alloc_contiguous(64, 6), None);
    assert_eq!(ba.alloc_contiguous(32, 4), Some(4096 - 48));
    for i in 0..4096 - 64 + 7 {
        ba.dealloc(i);
    }
    for i in 4096 - 64 + 8..4096 - 64 + 10 {
        ba.dealloc(i);
    }
    for i in 4096 - 48..4096 - 16 {
        ba.dealloc(i);
    }
}

#[test]
#[should_panic]
fn double_free_panics() {
    let mut ba = BitAlloc256::default();
    ba.insert(0..256);
    ba.dealloc(7);
}

#[test]
#[should_panic]
fn free_past_the_end_panics() {
    let mut ba = BitAlloc256::default();
    ba.dealloc(256);
}

#[test]
fn empty_ranges_change_nothing() {
    let mut ba = BitAlloc256::default();
    ba.insert(0..0);
    ba.insert(256..256);
    assert!(ba.is_empty());
    ba.insert(0..256);
    ba.remove(17..17);
    assert_eq!(ba.next(0), Some(0));
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// The first run of `size` free bits at a multiple of `2^align_log2`, as
/// `bitmap-allocator` defines it.
fn model_find(free: &[bool], size: usize, align_log2: usize) -> Option<usize> {
    if size == 0 || align_log2 >= 32 || free.len() < 1 << align_log2 {
        return None;
    }
    (0..free.len())
        .step_by(1 << align_log2)
        .find(|&b| b + size <= free.len() && free[b..b + size].iter().all(|&f| f))
}

fn against_model<B: BitAlloc>(seed: u64, steps: usize) {
    let n = B::CAP;
    let mut ba = B::DEFAULT;
    let mut free = vec![false; n];
    let mut rng = Rng(seed);
    for _ in 0..steps {
        match rng.below(7) {
            0 | 1 => {
                let s = rng.below(n + 1);
                let e = s + rng.below(n + 1 - s);
                let val = rng.below(2) == 0;
                if val {
                    ba.insert(s..e);
                } else {
                    ba.remove(s..e);
                }
                free[s..e].iter_mut().for_each(|f| *f = val);
            }
            2 => {
                let want = free.iter().position(|&f| f);
                assert_eq!(ba.alloc(), want);
                if let Some(k) = want {
                    free[k] = false;
                }
            }
            3 => {
                let k = rng.below(n);
                if !free[k] {
                    ba.dealloc(k);
                    free[k] = true;
                }
            }
            4 => {
                let key = rng.below(n + 8);
                let want = (key..n).find(|&k| free[k]);
                assert_eq!(ba.next(key), want);
            }
            5 => {
                let size = rng.below(40);
                let align = rng.below(8);
                let want = model_find(&free, size, align);
                assert_eq!(ba.alloc_contiguous(size, align), want);
                if let Some(b) = want {
                    free[b..b + size].iter_mut().for_each(|f| *f = false);
                }
            }
            _ => {
                let k = rng.below(n);
                assert_eq!(ba.test(k), free[k]);
                assert_eq!(ba.is_empty(), !free.contains(&true));
            }
        }
    }
    for (k, &f) in free.iter().enumerate() {
        assert_eq!(ba.test(k), f);
    }
}

#[test]
fn random_against_a_list() {
    for seed in 1..40 {
        against_model::<BitAlloc16>(seed, 400);
        against_model::<BitAlloc256>(seed, 2000);
        against_model::<BitAlloc4K>(seed, 2000);
    }
    against_model::<BitAlloc64K>(7, 3000);
}
