//! zCore's per-CPU frame lists in a world of 256 frames, a full list first; see
//! `pcp_kani.rs`.
#![allow(dead_code)]

#[path = "../../../zCore/src/memory_x86_64/pcp.rs"]
mod pcp;

pcp_world!(
    bitmap_allocator::BitAlloc256,
    256,
    true,
    1,
    a_full_list_gives_a_batch_back,
    130
);
