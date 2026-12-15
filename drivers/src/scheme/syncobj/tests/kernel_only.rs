//! The fence objects the kernel makes for itself are no process's handle.
//!
//! In Linux a `sync_file`'s fence, a merge (`dma_fence_array`) and the
//! `dma_resv` singleton are `dma_fence`s, with no syncobj handle, so no
//! ioctl can signal, reset, transfer into or export them. Here they are
//! syncobjs in the one global handle space with no holder, and a holder-less
//! handle was usable by every process: a client naming the right number
//! could complete another process's sync_file before the GPU had.

use super::*;

#[test]
fn a_sync_file_carrier_or_a_merge_is_no_process_s_handle() {
    let _g = test_lock();
    arm_hooks();
    let client = 4242;
    let src = create_for(client, false);
    let gpu = Landing::new();
    assert!(attach_hw_fence(src, 1, gpu.va(), 0, 3, 1, true));
    let file = export_fence(src).expect("a live source");
    let merged = merge_fences(&[(file, 1)]);
    let bundled = bundle_fence(
        &[HwFence {
            fence_va: gpu.va(),
            fence_gpu_va: 0,
            payload: 3,
            ctx_idx: 1,
        }],
        &[],
    );
    for (what, h) in [("carrier", file), ("merge", merged), ("bundle", bundled)] {
        assert!(!usable_by(client, h), "{} usable by a client", what);
        assert!(!usable_by(7, h), "{} usable by another process", what);
        assert!(usable_by(0, h), "{} is still the kernel's", what);
    }
    assert_eq!(first_unusable_by(client, [src, file]), Some(file));
    // A syncobj the kernel made with plain `create` (no holder) stays
    // usable by anyone, as before.
    let plain = create(false);
    assert!(usable_by(client, plain));
    for h in [bundled, merged, file, src, plain] {
        destroy(h);
    }
}
