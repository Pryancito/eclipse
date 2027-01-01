//! The in-place node edit writes the pointers a rebuild from the list of
//! them writes, and refuses an insert into a full node.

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

fn key(n: u64) -> Key {
    Key {
        objectid: n,
        item_type: (n % 7) as u8,
        offset: n.wrapping_mul(31),
    }
}

/// The node `Tree::write_node` writes for `ptrs`, with the header bytes
/// the edit must not touch filled.
fn rebuilt(ptrs: &[(Key, u64, u64)]) -> Vec<u8> {
    let mut b = vec![0u8; NODE];
    b[..header::OFF_NRITEMS].fill(0x5a);
    header::set_nritems(&mut b, ptrs.len() as u32);
    for (slot, (k, p, g)) in ptrs.iter().enumerate() {
        node::set_key(&mut b, slot, k);
        node::set_blockptr(&mut b, slot, *p);
        node::set_generation(&mut b, slot, *g);
    }
    b
}

#[test]
fn an_edit_in_place_writes_what_the_rebuild_writes() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let max = node::max_items(NODE);
    let mut ptrs: Vec<(Key, u64, u64)> = vec![(key(0), 4096, 1)];
    let mut b = rebuilt(&ptrs);
    let mut made = [0usize; 4];
    for step in 1..20_000u64 {
        let n = ptrs.len();
        let slot = rng.below(n);
        // Inserts win, so that the node fills up now and then.
        let pick = match rng.below(10) {
            _ if n == 1 => 1,
            0 | 1 => 0,
            2..=6 => 1,
            _ => 2,
        };
        let edit = match pick {
            0 => NodeEdit::Key(slot, key(step)),
            1 => NodeEdit::Insert {
                slot,
                key0: key(step),
                key: key(step + 1_000_000),
                ptr: step * 4096,
                generation: step,
            },
            _ => NodeEdit::Remove(slot),
        };
        let before = b.clone();
        let done = edit_node_into(&mut b, NODE, edit);
        match edit {
            NodeEdit::Key(s, k) => ptrs[s].0 = k,
            NodeEdit::Insert {
                slot,
                key0,
                key,
                ptr,
                generation,
            } => {
                if n == max {
                    assert!(!done);
                    assert_eq!(b, before, "a refused insert changed the node");
                    made[3] += 1;
                    // Empty it a little, as a split would.
                    for _ in 0..n / 2 {
                        let s = rng.below(ptrs.len());
                        assert!(edit_node_into(&mut b, NODE, NodeEdit::Remove(s)));
                        ptrs.remove(s);
                    }
                    assert_eq!(b, rebuilt(&ptrs));
                    continue;
                }
                ptrs[slot].0 = key0;
                ptrs.insert(slot + 1, (key, ptr, generation));
            }
            NodeEdit::Remove(s) => {
                ptrs.remove(s);
            }
        }
        assert!(done, "step {step}: {edit:?} refused");
        made[pick] += 1;
        assert_eq!(b, rebuilt(&ptrs), "step {step}: {edit:?}");
    }
    // Every kind of edit was made, and nodes filled up.
    assert!(made.iter().all(|&m| m > 0), "{made:?}");
}

#[test]
fn the_last_pointer_can_go() {
    let mut b = rebuilt(&[(key(3), 8192, 2)]);
    assert!(edit_node_into(&mut b, NODE, NodeEdit::Remove(0)));
    assert_eq!(b, rebuilt(&[]));
}
