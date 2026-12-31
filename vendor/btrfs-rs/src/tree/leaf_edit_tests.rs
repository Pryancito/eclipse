//! The in-place leaf edit gives the bytes the item-by-item rebuild gives,
//! and a leaf it cannot edit in place still gets the rebuild.

use super::*;
use alloc::vec;

const NODE: usize = 4096;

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

fn blank(fill: u8) -> Vec<u8> {
    let mut b = vec![0u8; NODE];
    // A header the edit must keep: the template's bytes.
    b[..HEADER_SIZE - 4].fill(fill);
    b
}

fn edit(old: &[u8], e: LeafEdit<'_>) -> (bool, Vec<u8>, bool, Vec<u8>) {
    let (mut fast, mut slow) = (blank(0x5a), blank(0x5a));
    let a = edit_leaf_into(old, &mut fast, e);
    let b = rebuild_leaf_into(old, &mut slow, e);
    (a, fast, b, slow)
}

fn items(b: &[u8]) -> Vec<(Key, Vec<u8>)> {
    (0..header::nritems(b) as usize)
        .map(|s| (leaf::key(b, s), leaf::data(b, s).to_vec()))
        .collect()
}

#[test]
fn an_edit_in_place_writes_what_the_rebuild_writes() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut leaf = blank(0);
    header::set_nritems(&mut leaf, 0);
    let mut edits = [0usize; 3];
    for step in 0..20_000 {
        let n = header::nritems(&leaf) as usize;
        let big = rng.below(8) == 0;
        let len = rng.below(if big { 900 } else { 60 });
        let payload: Vec<u8> = (0..len).map(|i| (step + i) as u8).collect();
        let pick = rng.below(3);
        let e = match pick {
            _ if n == 0 => LeafEdit::Insert(
                0,
                Key {
                    objectid: step as u64,
                    item_type: 1,
                    offset: 0,
                },
                &payload,
            ),
            0 => {
                let at = rng.below(n + 1);
                let key = Key {
                    objectid: rng.next(),
                    item_type: rng.next() as u8,
                    offset: rng.next(),
                };
                LeafEdit::Insert(at, key, &payload)
            }
            1 => LeafEdit::Remove(rng.below(n)),
            _ => LeafEdit::Replace(rng.below(n), &payload),
        };
        let kind = match e {
            LeafEdit::Insert(..) => 0,
            LeafEdit::Remove(_) => 1,
            LeafEdit::Replace(..) => 2,
        };
        let (fits, fast, fits_slow, slow) = edit(&leaf, e);
        assert_eq!(fits, fits_slow, "step {step}: whether it fits");
        if !fits {
            assert_eq!(fast, blank(0x5a), "step {step}: a refused edit wrote");
            // Make room, so the walk goes on through full leaves.
            if n > 0 {
                let s = rng.below(n);
                let (_, b, _, _) = edit(&leaf, LeafEdit::Remove(s));
                leaf = b;
            }
            continue;
        }
        assert!(fast == slow, "step {step}: {:?} edit differs", kind);
        edits[kind] += 1;
        leaf = fast;
    }
    assert!(
        edits.iter().all(|&n| n > 1000),
        "the walk covered each edit: {edits:?}"
    );
}

/// Data out of slot order (a leaf from another writer): the edit is the
/// rebuild's, items in the same order with the same data.
#[test]
fn a_leaf_not_packed_in_slot_order_is_rebuilt() {
    let mut leaf = blank(0);
    header::set_nritems(&mut leaf, 3);
    let cap = NODE - HEADER_SIZE;
    // Slot 0's data lowest, slot 2's highest, with a gap between.
    for (slot, (off, byte)) in [(cap - 300, 0xa0u8), (cap - 200, 0xb0), (cap - 100, 0xc0)]
        .iter()
        .enumerate()
    {
        leaf::set_key(
            &mut leaf,
            slot,
            &Key {
                objectid: slot as u64 + 1,
                item_type: 1,
                offset: 0,
            },
        );
        leaf::set_data_off(&mut leaf, slot, *off);
        leaf::set_data_size(&mut leaf, slot, 50);
        leaf[HEADER_SIZE + off..HEADER_SIZE + off + 50].fill(*byte);
    }
    let new = [7u8; 10];
    for e in [
        LeafEdit::Insert(
            1,
            Key {
                objectid: 9,
                item_type: 2,
                offset: 3,
            },
            &new[..],
        ),
        LeafEdit::Remove(1),
        LeafEdit::Replace(2, &new[..]),
    ] {
        let (fits, fast, _, slow) = edit(&leaf, e);
        assert!(fits);
        assert!(fast == slow);
    }
    let (_, b, _, _) = edit(&leaf, LeafEdit::Remove(0));
    assert_eq!(
        items(&b),
        vec![
            (
                Key {
                    objectid: 2,
                    item_type: 1,
                    offset: 0
                },
                vec![0xb0; 50]
            ),
            (
                Key {
                    objectid: 3,
                    item_type: 1,
                    offset: 0
                },
                vec![0xc0; 50]
            ),
        ]
    );
}
