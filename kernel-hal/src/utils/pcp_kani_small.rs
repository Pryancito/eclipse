//! zCore's per-CPU frame lists in a world of 16 frames, any of them free, any operations; see
//! `pcp_kani.rs`.
#![allow(dead_code)]

#[path = "../../../zCore/src/memory_x86_64/pcp.rs"]
mod pcp;

pcp_world!(
    bitmap_allocator::BitAlloc16,
    16,
    false,
    2,
    any_steps_keep_every_frame_in_one_place,
    66
);
