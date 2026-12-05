//! zCore's per-CPU frame lists in a world of 48 frames, empty lists: a
//! refill can take a whole batch; see `pcp_kani.rs`.
#![allow(dead_code)]

#[path = "../../../zCore/src/memory_x86_64/pcp.rs"]
mod pcp;

pcp_world!(
    bitmap_allocator::BitAlloc256,
    48,
    false,
    1,
    a_refill_takes_a_whole_batch,
    66
);
