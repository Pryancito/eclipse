//! The robust list is how a thread that dies holding a lock stops being
//! everyone else's problem: the kernel walks it, marks each lock's owner
//! dead and wakes a waiter, and the next thread to take the lock gets
//! `EOWNERDEAD` instead of blocking forever. Both glibc and musl register
//! one for every thread they create, so this runs at every thread exit in
//! the system -- on a list that lives in user memory and can say anything.

use super::*;
use alloc::collections::BTreeMap;

const HEAD: usize = 0x7000_0000;
const W: usize = core::mem::size_of::<usize>();

/// The head's three words plus whatever entries a test lays out.
fn memory(next: usize, offset: isize, pending: usize) -> BTreeMap<usize, usize> {
    BTreeMap::from([
        (HEAD, next),
        (HEAD + W, offset as usize),
        (HEAD + 2 * W, pending),
    ])
}

fn walk(mem: &BTreeMap<usize, usize>) -> Vec<RobustFutex> {
    walk_robust_list(HEAD, W, |addr| mem.get(&addr).copied())
}

#[test]
fn an_empty_list_points_back_at_its_own_head() {
    // This is how both libcs initialise it, and it is what almost every
    // thread exit sees. Treating the head as an entry would hand the
    // futex code an address inside the list head itself.
    assert!(walk(&memory(HEAD, -16, 0)).is_empty());
}

#[test]
fn a_list_that_was_never_linked_up_is_empty() {
    assert!(walk(&memory(0, -16, 0)).is_empty());
    // And a thread that never called `set_robust_list` at all.
    assert!(walk_robust_list(0, W, |_| panic!("must not read anything")).is_empty());
}

#[test]
fn the_futex_word_is_found_by_a_signed_offset_from_the_node() {
    // `futex_offset` is a `long`, and in both glibc and musl it is
    // NEGATIVE: the lock word sits before the list node inside
    // `pthread_mutex_t`. Read as unsigned it becomes a huge number, the
    // address wraps, and the kernel marks a word nowhere near the mutex.
    let node = HEAD + 0x1000;
    let mut mem = memory(node, -16, 0);
    mem.insert(node, HEAD);
    let held = walk(&mem);
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].addr, node - 16, "the word is before the node");
}

#[test]
fn a_positive_offset_works_too() {
    let node = HEAD + 0x1000;
    let mut mem = memory(node, 24, 0);
    mem.insert(node, HEAD);
    assert_eq!(walk(&mem)[0].addr, node + 24);
}

#[test]
fn every_entry_of_a_chain_is_visited_in_order() {
    // Newest lock first: a thread pushes each lock onto the head as it
    // takes it, so the walk releases in reverse order of acquisition.
    let (a, b, c) = (HEAD + 0x1000, HEAD + 0x2000, HEAD + 0x3000);
    let mut mem = memory(a, -8, 0);
    mem.insert(a, b);
    mem.insert(b, c);
    mem.insert(c, HEAD);
    let held = walk(&mem);
    assert_eq!(
        held.iter().map(|f| f.addr).collect::<Vec<_>>(),
        vec![a - 8, b - 8, c - 8]
    );
}

#[test]
fn the_low_bit_of_a_pointer_is_the_pi_flag_and_not_an_address() {
    // Each list pointer carries the PI flag in bit 0. Leaving it in the
    // address would misalign every entry by one byte -- and `get_futex`
    // refuses an unaligned word, so every robust lock would be skipped
    // in silence.
    let node = HEAD + 0x1000;
    let mut mem = memory(node | 1, -8, 0);
    mem.insert(node, HEAD);
    let held = walk(&mem);
    assert_eq!(held.len(), 1);
    assert_eq!(
        held[0].addr,
        node - 8,
        "the flag is not part of the address"
    );
    assert!(held[0].pi, "and it is not lost either");
}

#[test]
fn each_entry_keeps_its_own_pi_flag() {
    let (a, b) = (HEAD + 0x1000, HEAD + 0x2000);
    let mut mem = memory(a, 0, 0);
    mem.insert(a, b | 1);
    mem.insert(b, HEAD);
    let held = walk(&mem);
    assert!(!held[0].pi, "the first entry was named by the head");
    assert!(held[1].pi, "the second by the first entry's own pointer");
}

#[test]
fn the_pending_entry_is_handled_last_and_only_once() {
    // `list_op_pending` is the lock a thread was part-way through adding
    // or removing when it died, so it may or may not be on the list.
    // Releasing it twice would mark a word the thread no longer owns.
    let (a, b) = (HEAD + 0x1000, HEAD + 0x2000);
    let mut mem = memory(a, 0, b);
    mem.insert(a, b);
    mem.insert(b, HEAD);
    let held = walk(&mem);
    assert_eq!(
        held.iter().map(|f| f.addr).collect::<Vec<_>>(),
        vec![a, b],
        "b appears once, at the end"
    );
}

#[test]
fn a_pending_entry_that_never_made_it_onto_the_list_is_still_released() {
    // The other half of the same race: the thread died before linking it.
    // This is the entry the mechanism exists for -- a lock taken and not
    // yet recorded is exactly what no one else can clean up.
    let pending = HEAD + 0x5000;
    let held = walk(&memory(HEAD, -8, pending));
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].addr, pending - 8);
}

#[test]
fn a_pending_entry_carries_its_own_pi_flag() {
    let pending = HEAD + 0x5000;
    let held = walk(&memory(HEAD, 0, pending | 1));
    assert_eq!(held[0].addr, pending);
    assert!(held[0].pi);
}

#[test]
fn a_circular_list_does_not_keep_the_cpu_forever() {
    // The list is user memory and the kernel walks it at every thread
    // exit. Two entries pointing at each other is all it takes, and a
    // process can build one deliberately. Linux caps the walk at
    // ROBUST_LIST_LIMIT for this reason and so do we.
    let (a, b) = (HEAD + 0x1000, HEAD + 0x2000);
    let mut mem = memory(a, 0, 0);
    mem.insert(a, b);
    mem.insert(b, a);
    assert_eq!(walk(&mem).len(), ROBUST_LIST_LIMIT);
}

#[test]
fn the_limit_is_the_one_linux_uses() {
    // A number, not a constant compared to itself: userspace can rely on
    // a list of this length being walked completely.
    assert_eq!(ROBUST_LIST_LIMIT, 2048);
}

#[test]
fn a_self_referential_entry_stops_at_the_limit_too() {
    let a = HEAD + 0x1000;
    let mut mem = memory(a, 0, 0);
    mem.insert(a, a);
    assert_eq!(walk(&mem).len(), ROBUST_LIST_LIMIT);
}

#[test]
fn an_unreadable_word_ends_the_walk_where_it_is() {
    // Every read is a `get_user` on a dying thread's address space, and
    // the page may already be gone. Linux stops; it does not guess, and
    // it does not give up on the entries it already has.
    let (a, b) = (HEAD + 0x1000, HEAD + 0x2000);
    let mut mem = memory(a, 0, 0);
    mem.insert(a, b);
    // `b` is deliberately absent: reading its `next` fails.
    let held = walk(&mem);
    assert_eq!(
        held.iter().map(|f| f.addr).collect::<Vec<_>>(),
        vec![a, b],
        "both known entries are released before the walk stops"
    );
}

#[test]
fn a_broken_list_does_not_cost_the_pending_entry_its_release() {
    // Linux returns outright when a `next` read fails, pending entry and
    // all (`if (rc) return;` in `exit_robust_list`). We go on to the
    // pending one instead, on purpose: its address came from a read of
    // the head that *did* succeed, a failed read somewhere down the list
    // says nothing about it, and it is the entry most likely to be held
    // and unrecorded -- which is the whole case this mechanism exists
    // for. Marking a word this thread owns costs nothing if it is wrong.
    let (a, b, pending) = (HEAD + 0x1000, HEAD + 0x2000, HEAD + 0x5000);
    let mut mem = memory(a, 0, pending);
    mem.insert(a, b);
    // `b`'s own `next` is unreadable, so the walk stops there.
    let held = walk(&mem);
    assert_eq!(
        held.iter().map(|f| f.addr).collect::<Vec<_>>(),
        vec![a, b, pending]
    );
}

#[test]
fn an_unreadable_head_releases_nothing() {
    // Each of the head's three words is a separate read, and any of them
    // can fail. None of them may be guessed: an offset read as zero would
    // mark the list node instead of the lock.
    for missing in [HEAD, HEAD + W, HEAD + 2 * W] {
        let mut mem = memory(HEAD + 0x1000, -8, 0);
        mem.insert(HEAD + 0x1000, HEAD);
        mem.remove(&missing);
        assert!(
            walk(&mem).is_empty(),
            "a head with {:#x} unreadable must release nothing",
            missing
        );
    }
}

// ---- the same list at HALF the width --------------------------------

/// A 32-bit process's head: the same three fields, four bytes each, and
/// a `futex_offset` whose sign lives in bit 31.
///
/// This is Linux's `compat_exit_robust_list`, and it runs at the exit of
/// every thread of every 32-bit program --- glibc and musl both register
/// a list per thread.
fn memory32(next: u32, offset: i32, pending: u32) -> BTreeMap<usize, usize> {
    BTreeMap::from([
        (HEAD, next as usize),
        (HEAD + 4, offset as u32 as usize),
        (HEAD + 8, pending as usize),
    ])
}

fn walk32(mem: &BTreeMap<usize, usize>) -> Vec<RobustFutex> {
    walk_robust_list(HEAD, 4, |addr| mem.get(&addr).copied())
}

/// **The head's three fields are four bytes apart**, so the offset is
/// read at `head + 4` and the pending entry at `head + 8`.
///
/// Walked at the native stride, the offset read would be the pending
/// pointer and the pending read would be past the structure altogether.
#[test]
fn a_32_bit_head_is_read_at_its_own_stride() {
    let node = (HEAD + 0x1000) as u32;
    let mut mem = memory32(node, -4, 0);
    mem.insert(node as usize, HEAD);
    let held = walk32(&mem);
    assert_eq!(held.len(), 1, "one lock was held");
    assert_eq!(held[0].addr, node as usize - 4);
    // The same bytes at the native stride: `head + 8` holds the pending
    // field, so the offset comes out as zero and the lock is reported at
    // the list node instead of at the word four bytes before it.
    let wide = walk(&mem);
    assert!(
        wide.is_empty() || wide[0].addr != node as usize - 4,
        "the native stride must not happen to read a 32-bit head right"
    );
}

/// **And its `futex_offset` is a 32-bit `long`**: the `-4` both libcs
/// write is `0xfffffffc`, which read as a 64-bit quantity puts the lock
/// word four gigabytes past the mutex.
#[test]
fn the_offset_of_a_32_bit_head_is_signed_at_thirty_two_bits() {
    let node = (HEAD + 0x1000) as u32;
    let mut mem = memory32(node, -4, 0);
    mem.insert(node as usize, HEAD);
    assert_eq!(walk32(&mem)[0].addr, node as usize - 4);
    // What not sign-extending would have given.
    assert_eq!(
        (node as usize).wrapping_add(0xffff_fffc),
        node as usize + 0xffff_fffc,
        "the unsigned reading is a different address entirely"
    );
    // A positive offset is itself at either width.
    let mut plus = memory32(node, 16, 0);
    plus.insert(node as usize, HEAD);
    assert_eq!(walk32(&plus)[0].addr, node as usize + 16);
}

/// The rest of the walk is the same walk: the terminator is still the
/// head's own address, the PI flag is still bit 0, and the pending entry
/// is still handled once and last.
#[test]
fn a_32_bit_list_ends_flags_and_pends_like_any_other() {
    assert!(walk32(&memory32(HEAD as u32, -4, 0)).is_empty());
    assert!(walk32(&memory32(0, -4, 0)).is_empty());
    let (a, b) = ((HEAD + 0x1000) as u32, (HEAD + 0x2000) as u32);
    let mut mem = memory32(a | 1, -4, b);
    mem.insert(a as usize, b as usize);
    mem.insert(b as usize, HEAD);
    let held = walk32(&mem);
    assert_eq!(
        held.iter().map(|f| f.addr).collect::<Vec<_>>(),
        vec![a as usize - 4, b as usize - 4],
        "b is the pending entry and comes once, at the end"
    );
    assert!(held[0].pi, "bit 0 is the PI flag at this width too");
}

// ---- what to write into each word -----------------------------------

const WAITERS: i32 = 0x8000_0000_u32 as i32;
const OWNER_DIED: i32 = 0x4000_0000;

#[test]
fn a_lock_owned_by_someone_else_is_left_alone() {
    // A stale list entry, or a lock this thread released without
    // unlinking. Marking it would tell its real owner's waiters that the
    // owner is dead while it is still running.
    assert_eq!(robust_death_action(99, 7), RobustDeath::NotOurs);
    assert_eq!(robust_death_action(0, 7), RobustDeath::NotOurs);
}

#[test]
fn a_lock_we_hold_is_marked_dead_and_keeps_its_waiters_bit() {
    // The waiters bit has to survive: it is what tells the next unlock
    // that it must come into the kernel at all.
    assert_eq!(
        robust_death_action(7 | WAITERS, 7),
        RobustDeath::Died {
            new_value: WAITERS | OWNER_DIED,
            wake: true
        }
    );
    // Uncontended: marked, but there is nobody to wake.
    assert_eq!(
        robust_death_action(7, 7),
        RobustDeath::Died {
            new_value: OWNER_DIED,
            wake: false
        }
    );
}

#[test]
fn the_owner_is_read_out_of_the_low_thirty_bits_only() {
    // The top two bits of the word are flags, not part of the tid.
    // Comparing the whole word would leave a contended lock -- the only
    // kind anyone is waiting on -- looking like someone else's.
    assert_eq!(
        robust_death_action(7 | WAITERS | OWNER_DIED, 7),
        RobustDeath::Died {
            new_value: WAITERS | OWNER_DIED,
            wake: true
        },
        "a lock already marked dead is marked again, waiters woken again"
    );
}

#[test]
fn the_highest_possible_tid_is_still_recognised() {
    // The tid mask is 30 bits. A thread whose id has bit 30 or 31 set
    // would otherwise never match its own locks.
    let tid = 0x3fff_ffff;
    assert!(matches!(
        robust_death_action(tid, tid),
        RobustDeath::Died { .. }
    ));
}

#[test]
fn a_priority_inheriting_lock_is_marked_and_a_waiter_woken() {
    // There is no pi_state here to hand the lock over at exit, as Linux's
    // `exit_pi_state_list` does, and the dead owner will never make the
    // FUTEX_UNLOCK_PI that is the only other wake a FUTEX_LOCK_PI sleeper
    // gets. Without this wake its waiters slept forever.
    assert_eq!(
        robust_death_action(7 | WAITERS, 7),
        RobustDeath::Died {
            new_value: WAITERS | OWNER_DIED,
            wake: true
        }
    );
}

#[test]
fn the_three_lock_word_bits_are_the_ones_the_libcs_use() {
    // These are the uAPI: glibc and musl write and read the same word.
    // Against the kernel's own constants, which is the whole point: this
    // module keeps its own copies to build the expectations below from,
    // and a test that compares its literal with its literal passes
    // whatever the kernel says. The constants lived inside
    // `robust_death_action` until the mutation run showed that nothing
    // named their numbers.
    assert_eq!(super::FUTEX_OWNER_DIED, 1 << 30);
    assert_eq!(super::FUTEX_WAITERS, 1i32 << 31);
    assert_eq!(super::FUTEX_TID_MASK, 0x3fff_ffff);
    assert_eq!(OWNER_DIED, super::FUTEX_OWNER_DIED);
    assert_eq!(WAITERS, super::FUTEX_WAITERS);
    // And the mask is everything below them.
    assert_eq!(
        robust_death_action(0x3fff_ffff, 0x3fff_ffff),
        RobustDeath::Died {
            new_value: OWNER_DIED,
            wake: false
        }
    );
}

#[test]
fn a_tid_too_wide_for_the_mask_claims_nothing() {
    // The comparison is the word's low thirty bits against the WHOLE tid,
    // as `handle_futex_death` does it. Masking the tid as well would
    // alias every pair of tids 0x4000_0000 apart, and these tids are
    // kernel object ids: a counter, with none of the `PID_MAX_LIMIT` cap
    // that keeps a Linux tid inside the mask. The thread that aliased
    // would mark a lock its owner still holds as owner-dead, and the
    // waiters would get EOWNERDEAD from a lock nobody abandoned.
    for wide in [7 | OWNER_DIED, 7 | WAITERS, 7 | WAITERS | OWNER_DIED] {
        assert_eq!(
            robust_death_action(7, wide),
            RobustDeath::NotOurs,
            "tid {:#x} claimed the lock of tid 7",
            wide
        );
    }
    // A tid that does fit is untouched: the mask is there to hide the two
    // flag bits the libc wrote into the word, nothing else.
    assert!(matches!(
        robust_death_action(7 | WAITERS, 7),
        RobustDeath::Died { .. }
    ));
}

#[test]
fn the_head_is_the_three_words_userspace_writes() {
    // `struct robust_list_head` is filled in by the libc and read back by
    // offset: a field out of place reads the offset as the head pointer.
    assert_eq!(core::mem::size_of::<RobustList>(), 3 * W);
    let head = RobustList {
        head: 0x1111_1111_1111_1111,
        off: -16,
        pending: 0x3333_3333_3333_3333,
    };
    let bytes: [u8; 24] = unsafe { core::mem::transmute(head) };
    let word = |at: usize| {
        let mut w = [0u8; 8];
        w.copy_from_slice(&bytes[at..at + 8]);
        usize::from_ne_bytes(w)
    };
    assert_eq!(word(0), 0x1111_1111_1111_1111);
    assert_eq!(word(8) as isize, -16);
    assert_eq!(word(16), 0x3333_3333_3333_3333);
}
