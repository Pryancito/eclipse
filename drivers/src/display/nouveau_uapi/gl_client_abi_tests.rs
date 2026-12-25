use super::*;
use core::mem::size_of;

/// `struct drm_nouveau_*`, byte for byte, as libdrm lays them out on
/// x86_64. Verified against the vendored `nouveau_drm.h` for every struct
/// that header defines; the `VM_*`/`EXEC`/`sync` group is newer than it and
/// comes from the upstream header the new submission uAPI was added with.
#[test]
fn every_request_struct_matches_the_real_uapi_layout() {
    // (what it is, ours, the ABI's)
    let table: &[(&str, usize, usize)] = &[
        ("drm_nouveau_getparam", size_of::<DrmNouveauGetparam>(), 16),
        (
            "drm_nouveau_channel_alloc",
            size_of::<DrmNouveauChannelAlloc>(),
            88,
        ),
        (
            "drm_nouveau_channel_free",
            size_of::<DrmNouveauChannelFree>(),
            4,
        ),
        ("drm_nouveau_gem_info", size_of::<DrmNouveauGemInfo>(), 40),
        ("drm_nouveau_gem_new", size_of::<DrmNouveauGemNew>(), 48),
        (
            "drm_nouveau_gem_cpu_prep",
            size_of::<DrmNouveauGemCpuPrep>(),
            8,
        ),
        (
            "drm_nouveau_gem_cpu_fini",
            size_of::<DrmNouveauGemCpuFini>(),
            4,
        ),
        // The legacy submission path, which is what the image's Mesa
        // (mesa-dri-gallium, i.e. nvc0) actually uses for OpenGL.
        (
            "drm_nouveau_gem_pushbuf_bo_presumed",
            size_of::<DrmNouveauGemPushbufBoPresumed>(),
            16,
        ),
        (
            "drm_nouveau_gem_pushbuf_bo",
            size_of::<DrmNouveauGemPushbufBo>(),
            40,
        ),
        (
            "drm_nouveau_gem_pushbuf_reloc",
            size_of::<DrmNouveauGemPushbufReloc>(),
            28,
        ),
        (
            "drm_nouveau_gem_pushbuf_push",
            size_of::<DrmNouveauGemPushbufPush>(),
            24,
        ),
        (
            "drm_nouveau_gem_pushbuf",
            size_of::<DrmNouveauGemPushbuf>(),
            64,
        ),
        // The new submission uAPI, which NVK uses.
        ("drm_nouveau_vm_init", size_of::<DrmNouveauVmInit>(), 16),
        (
            "drm_nouveau_vm_bind_op",
            size_of::<DrmNouveauVmBindOp>(),
            40,
        ),
        ("drm_nouveau_vm_bind", size_of::<DrmNouveauVmBind>(), 40),
        ("drm_nouveau_sync", size_of::<DrmNouveauSync>(), 16),
        ("drm_nouveau_exec_push", size_of::<DrmNouveauExecPush>(), 16),
        ("drm_nouveau_exec", size_of::<DrmNouveauExec>(), 40),
    ];
    for &(what, ours, abi) in table {
        assert_eq!(
            ours, abi,
            "{} is {} bytes here and {} in the ABI: Mesa's ioctl number for \
             it will not be the one we answer",
            what, ours, abi,
        );
    }
}

/// The command numbers themselves, against `nouveau_drm.h`'s
/// `DRM_NOUVEAU_*` offsets plus `DRM_COMMAND_BASE`. Getting one wrong routes
/// a client's call to another arm, which is worse than not handling it.
#[test]
// The table below is `DRM_COMMAND_BASE + <offset>` spelled out, so the
// 0x40 + 0x00 row is the same shape as its neighbours on purpose.
#[allow(clippy::identity_op)]
fn the_command_numbers_are_the_ones_nouveau_publishes() {
    assert_eq!(DRM_COMMAND_BASE, 0x40, "DRM_COMMAND_BASE is fixed at 0x40");
    let table: &[(&str, u32, u32)] = &[
        ("GETPARAM", NR_GETPARAM, 0x40 + 0x00),
        ("CHANNEL_ALLOC", NR_CHANNEL_ALLOC, 0x40 + 0x02),
        ("CHANNEL_FREE", NR_CHANNEL_FREE, 0x40 + 0x03),
        ("GROBJ_ALLOC", NR_GROBJ_ALLOC, 0x40 + 0x04),
        ("NOTIFIEROBJ_ALLOC", NR_NOTIFIEROBJ_ALLOC, 0x40 + 0x05),
        ("GPUOBJ_FREE", NR_GPUOBJ_FREE, 0x40 + 0x06),
        ("NVIF", NR_NVIF, 0x40 + 0x07),
        (
            "SVM_INIT is 0x08 and SVM_BIND 0x09: not ours",
            NR_VM_INIT,
            0x40 + 0x10,
        ),
        ("VM_BIND", NR_VM_BIND, 0x40 + 0x11),
        ("EXEC", NR_EXEC, 0x40 + 0x12),
        ("GET_ZCULL_INFO", NR_GET_ZCULL_INFO, 0x40 + 0x13),
        ("GEM_NEW", NR_GEM_NEW, 0x40 + 0x40),
        ("GEM_PUSHBUF", NR_GEM_PUSHBUF, 0x40 + 0x41),
        ("GEM_CPU_PREP", NR_GEM_CPU_PREP, 0x40 + 0x42),
        ("GEM_CPU_FINI", NR_GEM_CPU_FINI, 0x40 + 0x43),
        ("GEM_INFO", NR_GEM_INFO, 0x40 + 0x44),
    ];
    let mut seen = alloc::vec::Vec::new();
    for &(what, ours, abi) in table {
        assert_eq!(ours, abi, "{} is filed under the wrong NR", what);
        assert!(
            !seen.contains(&ours),
            "NR {:#04x} is claimed twice ({})",
            ours,
            what
        );
        seen.push(ours);
        // Every one has to fit the 8-bit NR field of an ioctl number.
        assert!(ours <= 0xff, "{} does not fit the NR field", what);
    }
}

/// What the async pre-wait matches on, and what it refuses.
///
/// The pre-wait sleeps, and a sleep on the wrong ioctl is a stall, so
/// this recognises `GEM_CPU_PREP` the way the dispatch does -- by NR,
/// inside the DRM type, with a size floor -- and nothing else. Pinning
/// the whole 32-bit command instead would lose the wait the first time
/// the struct grew a field, which has happened to three waits in this
/// tree already.
#[test]
fn only_a_cpu_prep_long_enough_to_read_takes_the_pre_wait() {
    let ioc = |dir: u32, ty: u32, nr: u32, size: usize| -> u32 {
        (dir << 30) | ((size as u32) << 16) | (ty << 8) | nr
    };
    const DRM: u32 = 0x64;
    const RW: u32 = 0x3;
    let full = size_of::<DrmNouveauGemCpuPrep>();
    assert!(is_cpu_prep_ioctl(ioc(RW, DRM, NR_GEM_CPU_PREP, full)));
    // A struct that grew a field is still this ioctl.
    assert!(is_cpu_prep_ioctl(ioc(RW, DRM, NR_GEM_CPU_PREP, full + 8)));
    // Direction is advisory, as the dispatch treats it.
    assert!(is_cpu_prep_ioctl(ioc(0, DRM, NR_GEM_CPU_PREP, full)));
    // One byte short of what the reader parses: left to the sync arm
    // rather than read past the end of the caller's struct.
    assert!(!is_cpu_prep_ioctl(ioc(RW, DRM, NR_GEM_CPU_PREP, full - 1)));
    // Its neighbours, and another subsystem's ioctl of the same NR.
    assert!(!is_cpu_prep_ioctl(ioc(RW, DRM, NR_GEM_CPU_FINI, full)));
    assert!(!is_cpu_prep_ioctl(ioc(RW, DRM, NR_GEM_PUSHBUF, full)));
    assert!(!is_cpu_prep_ioctl(ioc(RW, 0x65, NR_GEM_CPU_PREP, full)));
}

/// `EXEC` is found the same way as `GEM_CPU_PREP`: by NR, with a floor
/// on the bytes the pre-wait reads, and with the DRM type byte checked.
/// Nothing exercised this one at all, and it decides whether an EXEC's
/// waits are waited for on the CPU: taken for another subsystem's ioctl
/// of the same NR, the pre-wait reads that caller's struct as an EXEC.
#[test]
fn only_an_exec_long_enough_to_read_takes_the_wait_pre_pass() {
    let ioc = |dir: u32, ty: u32, nr: u32, size: usize| -> u32 {
        (dir << 30) | ((size as u32) << 16) | (ty << 8) | nr
    };
    const DRM: u32 = 0x64;
    const RW: u32 = 0x3;
    let full = size_of::<DrmNouveauExec>();
    assert_eq!(full, EXEC_REQUEST_BYTES);
    assert!(is_exec_ioctl(ioc(RW, DRM, NR_EXEC, full)));
    // A struct that grew a field is still this ioctl, and the direction
    // is advisory, as the dispatch treats it.
    assert!(is_exec_ioctl(ioc(RW, DRM, NR_EXEC, full + 8)));
    assert!(is_exec_ioctl(ioc(0, DRM, NR_EXEC, full)));
    // One byte short of what the pre-wait parses: left to the sync arm.
    assert!(!is_exec_ioctl(ioc(RW, DRM, NR_EXEC, full - 1)));
    assert!(!is_exec_ioctl(ioc(RW, DRM, NR_EXEC, 0)));
    // Its neighbours, and another subsystem's ioctl of the same NR.
    assert!(!is_exec_ioctl(ioc(RW, DRM, NR_VM_BIND, full)));
    assert!(!is_exec_ioctl(ioc(RW, DRM, NR_GEM_NEW, full)));
    assert!(
        !is_exec_ioctl(ioc(RW, 0x65, NR_EXEC, full)),
        "the DRM type byte is part of finding it"
    );
}

/// The four ioctls that cannot be served right with the RM cold, and only
/// those four. Each one's absence is a whole session: a client refused
/// `GEM_NEW` reports `VK_ERROR_OUT_OF_DEVICE_MEMORY` and wlroots falls
/// back to pixman, and the ones beside it are the next calls that would.
/// `CHANNEL_ALLOC` on a cold card gives a discovery channel that NVK
/// keeps as its queue, and the first `EXEC` on it is device-lost (see
/// `needs_rm_attached`). The ones deliberately NOT here -- `GETPARAM`,
/// `NVIF` and the rest -- answer correctly on a cold card.
#[test]
fn only_the_ioctls_that_need_the_rm_take_the_bring_up_wait() {
    let ioc = |dir: u32, ty: u32, nr: u32, size: usize| -> u32 {
        (dir << 30) | ((size as u32) << 16) | (ty << 8) | nr
    };
    const DRM: u32 = 0x64;
    const RW: u32 = 0x3;
    for (name, nr) in [
        ("GEM_NEW", NR_GEM_NEW),
        ("VM_BIND", NR_VM_BIND),
        ("EXEC", NR_EXEC),
        ("CHANNEL_ALLOC", NR_CHANNEL_ALLOC),
    ] {
        assert!(
            needs_rm_attached(ioc(RW, DRM, nr, 48)),
            "{} needs a live RM and must wait for one",
            name
        );
        // No size floor: the wait reads none of the request, so a struct
        // that grew a field is still this ioctl.
        assert!(
            needs_rm_attached(ioc(0, DRM, nr, 0)),
            "{} by NR alone",
            name
        );
        // Another subsystem's ioctl of the same NR is not ours.
        assert!(
            !needs_rm_attached(ioc(RW, 0x65, nr, 48)),
            "{} outside the DRM type is somebody else's",
            name
        );
    }
    for (name, nr) in [
        ("GETPARAM", NR_GETPARAM),
        ("NVIF", NR_NVIF),
        ("VM_INIT", NR_VM_INIT),
        ("GEM_PUSHBUF", NR_GEM_PUSHBUF),
        ("GEM_CPU_PREP", NR_GEM_CPU_PREP),
    ] {
        assert!(
            !needs_rm_attached(ioc(RW, DRM, nr, 48)),
            "{} is served on a cold card and must not be held",
            name
        );
    }
}

/// NOWAIT promises not to block, so nothing may sleep ahead of it: the
/// pre-wait reads the same bit the blocking arm does, bit 0, and treats
/// no other bit as a promise.
#[test]
fn the_pre_wait_stands_aside_for_a_nowait_prep_and_for_nothing_else() {
    assert!(cpu_prep_is_nowait(NOUVEAU_GEM_CPU_PREP_NOWAIT));
    assert!(cpu_prep_is_nowait(
        NOUVEAU_GEM_CPU_PREP_NOWAIT | NOUVEAU_GEM_CPU_PREP_WRITE
    ));
    assert!(!cpu_prep_is_nowait(0));
    assert!(!cpu_prep_is_nowait(NOUVEAU_GEM_CPU_PREP_WRITE));
    // Bit 1 is nothing in `nouveau_drm.h`, and reading it as NOWAIT is
    // the bug this file already fixed once in the blocking arm.
    assert!(!cpu_prep_is_nowait(0x2));
}

/// The request reader picks the two fields out in the order the ABI has
/// them: a swap here hands the pre-wait a handle of flags.
#[test]
fn the_pre_wait_reads_handle_then_flags() {
    let req = DrmNouveauGemCpuPrep {
        handle: 0x1234_5678,
        flags: NOUVEAU_GEM_CPU_PREP_WRITE,
    };
    let got = unsafe { cpu_prep_request(&req as *const _ as usize) };
    assert_eq!(got, (0x1234_5678, NOUVEAU_GEM_CPU_PREP_WRITE));
}

/// The payload floor every arm leans on before it casts. Present for each
/// NR that is dispatched, and equal to that NR's own struct --- a floor that
/// is too small lets a short request through and the arm then writes past
/// the end of the caller's buffer.
#[test]
fn each_dispatched_command_declares_its_own_struct_as_the_floor() {
    let table: &[(u32, usize)] = &[
        (NR_GETPARAM, size_of::<DrmNouveauGetparam>()),
        (NR_CHANNEL_ALLOC, size_of::<DrmNouveauChannelAlloc>()),
        (NR_CHANNEL_FREE, size_of::<DrmNouveauChannelFree>()),
        (NR_GROBJ_ALLOC, size_of::<DrmNouveauGrobjAlloc>()),
        (
            NR_NOTIFIEROBJ_ALLOC,
            size_of::<DrmNouveauNotifierobjAlloc>(),
        ),
        (NR_GPUOBJ_FREE, size_of::<DrmNouveauGpuobjFree>()),
        (NR_VM_INIT, size_of::<DrmNouveauVmInit>()),
        (NR_VM_BIND, size_of::<DrmNouveauVmBind>()),
        (NR_EXEC, size_of::<DrmNouveauExec>()),
        (NR_GEM_NEW, size_of::<DrmNouveauGemNew>()),
        (NR_GEM_PUSHBUF, size_of::<DrmNouveauGemPushbuf>()),
        (NR_GEM_CPU_PREP, size_of::<DrmNouveauGemCpuPrep>()),
        (NR_GEM_CPU_FINI, size_of::<DrmNouveauGemCpuFini>()),
        (NR_GEM_INFO, size_of::<DrmNouveauGemInfo>()),
    ];
    for &(nr, want) in table {
        assert_eq!(
            min_payload_for_nr(nr),
            Some(want),
            "{} has the wrong payload floor",
            nouveau_ioctl_name(nr),
        );
    }
    // NVIF is the one exception, and deliberately: five different request
    // layouts ride one NR, so it validates its own header instead. A floor
    // here would reject four of the five.
    assert_eq!(
        min_payload_for_nr(NR_NVIF),
        None,
        "NVIF must not carry a fixed floor",
    );
    // And a number that is not ours declares nothing.
    assert_eq!(min_payload_for_nr(DRM_COMMAND_BASE + 0x7f), None);
}

/// Dispatch is by NR alone, so neither the direction bits nor the size a
/// client encoded can hide an arm. This is not a style preference: Mesa
/// issues `VM_INIT` with `drmCommandWrite` (`_IOW`) although the header says
/// `_IOWR`, and matching the full request number made it unreachable --- and
/// with it the whole GPU, because NVK calls it while creating the physical
/// device.
#[test]
fn a_command_is_found_by_its_nr_whatever_size_and_direction_it_carries() {
    /// `_IOC(dir, 'd', nr, size)`.
    fn ioc(dir: u32, nr: u32, size: usize) -> u32 {
        (dir << 30) | (0x64 << 8) | (nr & 0xff) | (((size as u32) & 0x3fff) << 16)
    }
    const WRITE: u32 = 1;
    const READ_WRITE: u32 = 3;

    for &(dir, size) in &[
        (WRITE, size_of::<DrmNouveauVmInit>()), // what Mesa really sends
        (READ_WRITE, size_of::<DrmNouveauVmInit>()), // what the header says
        (READ_WRITE, size_of::<DrmNouveauVmInit>() + 8), // a grown struct
        (WRITE, size_of::<DrmNouveauVmInit>() + 64),
    ] {
        let (got_dir, nr, got_size) = decode_ioc(ioc(dir, NR_VM_INIT, size));
        assert_eq!(nr, NR_VM_INIT, "VM_INIT stopped being reachable");
        assert_eq!(got_dir, dir);
        assert_eq!(got_size as usize, size);
    }

    // And the five NVIF layouts, which is the case that forced this design.
    for size in [16usize, 24, 32, 40, 48] {
        let (_, nr, _) = decode_ioc(ioc(READ_WRITE, NR_NVIF, size));
        assert_eq!(nr, NR_NVIF, "NVIF at {} bytes lost its arm", size);
    }
}

/// The tile-kind boundary. Turing's UNCOMPRESSED kind set is `0x00..=0x06`
/// (PITCH, the Z/S family Z16/S8/S8Z24/ZF32_X24S8/Z24S8, and
/// GENERIC_MEMORY, per tu102's `dev_mmu.h`): all of those go into the PTEs
/// verbatim and need no compression tags. `0x07` is INVALID and
/// `0x08..=0x0f` are the COMPRESSIBLE kinds, which this driver does not
/// program yet -- see `pte_kind_is_supported` for why "no comptag
/// allocator" is the wrong reason.
///
/// Where the line is drawn matters in both directions. Too strict and a
/// depth surface NVK is entitled to allocate gets refused; too loose and a
/// compressed kind reaches the page tables, where the bytes are
/// byte-inexact. And it has to be enforced at `GEM_NEW`, while NVK can
/// still choose another kind --- refusing it at `VM_BIND` instead left the
/// surface unmapped and hung the channel on the first draw that used it,
/// with no MMU fault to point at it (seen on the RTX with kind `0x01`).
/// `nvif_mmu_kind_valid` on the Turing table: 0x00..=0x06 and the
/// compressible 0x08..=0x0e exist, 0x07 and 0x0f are the table's
/// invalid entries, and nothing past the 16 entries does. The kind is
/// the second byte of `tile_flags`.
#[test]
fn the_turing_mmu_kind_table_says_which_kinds_exist() {
    for kind in (0x00u32..=0x06).chain(0x08..=0x0e) {
        assert!(mmu_kind_valid(kind), "kind {:#04x} is in the table", kind);
    }
    assert!(!mmu_kind_valid(0x07), "0x07 is the invalid entry");
    assert!(!mmu_kind_valid(0x0f), "0x0f maps to the invalid entry");
    for kind in 0x10u32..=0xff {
        assert!(
            !mmu_kind_valid(kind),
            "kind {:#04x} is past the table",
            kind
        );
    }
    assert_eq!(tile_flags_kind(0x0000_0600), 0x06);
    assert_eq!(tile_flags_kind(0x00ff_07ff), 0x07, "the second byte only");
    assert_eq!(tile_flags_kind(0), 0);
}

/// `nouveau_bo_alloc`: the GPU page of a new object, the size it is
/// rounded to, and the kind it is reported with once compression is off
/// on a page that has none.
#[test]
fn a_gem_object_is_as_big_as_its_gpu_page_and_reports_the_kind_it_programs() {
    // Host memory is 4 KiB pages whatever the size; VRAM fills the
    // largest page it already reaches.
    assert_eq!(gem_page_shift(1, true, false), 12);
    assert_eq!(gem_page_shift(3 << 20, true, false), 12);
    assert_eq!(gem_page_shift(1, false, false), 12);
    assert_eq!(gem_page_shift((1 << 16) - 1, false, false), 12);
    assert_eq!(gem_page_shift(1 << 16, false, false), 16);
    assert_eq!(gem_page_shift((1 << 21) - 1, false, false), 16);
    assert_eq!(gem_page_shift(1 << 21, false, false), 21);
    assert_eq!(gem_page_shift(u64::from(u32::MAX), false, false), 21);

    assert_eq!(gem_alloc_size(1, 12), 4096);
    assert_eq!(gem_alloc_size(4096, 12), 4096);
    assert_eq!(gem_alloc_size(4097, 12), 8192);
    assert_eq!(gem_alloc_size(65537, 16), 131072);
    assert_eq!(gem_alloc_size(3 << 20, 21), 4 << 20);
    assert_eq!(gem_alloc_size(2 << 20, 21), 2 << 20);
    assert_eq!(
        gem_alloc_size(u64::from(u32::MAX), 21),
        1 << 32,
        "rounds past 32 bits rather than wrapping"
    );

    // A compressible kind is only kept on a page with compression.
    assert_eq!(gem_reported_kind(0x08, 12, true), 0x06);
    assert_eq!(gem_reported_kind(0x0a, 12, true), 0x02);
    assert_eq!(gem_reported_kind(0x08, 16, true), 0x08);
    assert_eq!(gem_reported_kind(0x08, 21, true), 0x08);
    assert_eq!(
        gem_reported_kind(0x06, 12, false),
        0x06,
        "uncompressed stays"
    );
    assert_eq!(gem_reported_kind(0x00, 12, false), 0x00);

    assert_eq!(gem_reported_tile_flags(0x00ff_08ff, 0x06), 0x0000_0608);
    assert_eq!(gem_reported_tile_flags(0x0000_0800, 0x08), 0x0000_0800);
    assert_eq!(
        gem_reported_tile_flags(0x0000_00f7, 0x00),
        0,
        "only NONCONTIG"
    );
}

/// `nouveau_bo_alloc` for a compressible kind (`nvbo->comp`, the table
/// mapping the kind elsewhere): in VRAM the page walk settles on the
/// 64 KiB page, the smallest with compression, for any request under
/// it, and the kind stays; on host pages compression is disabled and
/// the kind is its uncompressed pair. A uvmm client's object is not
/// `comp` at all: the page is the one the request fills and the kind
/// comes back as given. This put every request under 64 KiB on 4 KiB
/// pages, downgrading the kind, uvmm or not.
#[test]
fn a_compressible_kind_needs_a_page_with_compression_unless_the_client_has_a_uvmm() {
    for kind in 0x08u32..=0x0e {
        assert!(mmu_kind_compressible(kind), "{:#04x}", kind);
    }
    for kind in 0x00u32..=0x07 {
        assert!(!mmu_kind_compressible(kind), "{:#04x}", kind);
    }
    assert!(!mmu_kind_compressible(0x10), "past the table");

    // VRAM: 64 KiB is the floor of a compressed object.
    assert_eq!(gem_page_shift(1, false, true), 16);
    assert_eq!(gem_page_shift(4096, false, true), 16);
    assert_eq!(gem_page_shift((1 << 16) - 1, false, true), 16);
    assert_eq!(gem_page_shift(1 << 16, false, true), 16);
    assert_eq!(gem_page_shift((1 << 21) - 1, false, true), 16);
    assert_eq!(gem_page_shift(1 << 21, false, true), 21, "2 MiB still wins");
    // Host memory has 4 KiB pages only, compression or not.
    assert_eq!(gem_page_shift(1, true, true), 12);
    assert_eq!(gem_page_shift(1 << 16, true, true), 12);
    // Not `comp`: the page the request fills.
    assert_eq!(gem_page_shift(4096, false, false), 12);

    // The kind is downgraded on a 4 KiB page of a `comp` object only.
    assert_eq!(gem_reported_kind(0x0b, 12, true), 0x01);
    assert_eq!(gem_reported_kind(0x0b, 16, true), 0x0b);
    assert_eq!(
        gem_reported_kind(0x0b, 12, false),
        0x0b,
        "a uvmm client's kind is its own"
    );
    assert_eq!(gem_reported_kind(0x0e, 12, false), 0x0e);
}

/// `nouveau_gem_ioctl_pushbuf` caps a request at 512 pushes, 1024
/// buffers and 1024 relocs (`NOUVEAU_GEM_MAX_*`), each on its own.
#[test]
fn a_pushbuf_request_is_capped_at_512_pushes_and_1024_buffers_and_relocs() {
    assert!(pushbuf_counts_ok(1, 0, 0));
    assert!(pushbuf_counts_ok(512, 1024, 1024), "the caps themselves");
    assert!(!pushbuf_counts_ok(513, 0, 0), "one push too many");
    assert!(!pushbuf_counts_ok(1, 1025, 0), "one buffer too many");
    assert!(!pushbuf_counts_ok(1, 0, 1025), "one reloc too many");
    assert!(!pushbuf_counts_ok(u32::MAX, u32::MAX, u32::MAX));
}

/// The GART budget of a PCIe board is the client VMM's 49-bit limit,
/// not the 47-bit uvmm range and not 0.
#[test]
fn the_gart_budget_is_the_49_bit_client_vmm() {
    assert_eq!(NOUVEAU_GART_AVAILABLE, 512 << 40, "512 TiB");
    assert_eq!(NOUVEAU_GART_AVAILABLE, 1 << (47 + 2));
    assert!(NOUVEAU_GART_AVAILABLE > NOUVEAU_VA_SPACE_END);
}

#[test]
fn the_supported_tile_kinds_are_exactly_the_uncompressed_turing_set() {
    for kind in 0x00u32..=0x06 {
        assert!(
            pte_kind_is_supported(kind),
            "tile kind {:#04x} is uncompressed on Turing and must be accepted",
            kind,
        );
    }
    assert!(
        !pte_kind_is_supported(0x07),
        "0x07 is INVALID in the Turing kind set",
    );
    for kind in 0x08u32..=0xff {
        assert!(
            !pte_kind_is_supported(kind),
            "tile kind {:#04x} needs comptags, which this driver does not \
             program yet",
            kind,
        );
    }

    // The kind is the low byte of a VM_BIND op's flags, so the op bits
    // above it must not leak into the decision.
    assert_eq!(vm_bind_pte_kind(PTE_KIND_GENERIC), PTE_KIND_GENERIC);
    assert_eq!(
        vm_bind_pte_kind(VM_BIND_SPARSE | PTE_KIND_GENERIC),
        PTE_KIND_GENERIC,
        "the SPARSE bit must not change the kind",
    );
    assert_eq!(vm_bind_pte_kind(0xABCD_EF00 | 0x06), PTE_KIND_GENERIC);
    assert_eq!(vm_bind_pte_kind(0x0000_0001), 0x01);
    assert_eq!(
        vm_bind_pte_kind(0xFFFF_FF00),
        PTE_KIND_PITCH,
        "no kind bits set is plain linear, whatever else is on",
    );
}

/// Every field of every request struct, at the byte the ABI puts it.
///
/// `every_request_struct_matches_the_real_uapi_layout` above checks each
/// struct's SIZE, and a size cannot see the one mistake this file is most
/// exposed to: **two neighbouring fields of the same width swapped**. The
/// struct is still the right length, every test still passes, and the kernel
/// reads the right names off the wrong bytes. Across these 22 structs there
/// are 54 adjacent same-width pairs, and before this test a swap of ANY of
/// them survived the whole suite -- measured, not guessed.
///
/// What that costs is not subtle. `drm_nouveau_gem_info` is what `GEM_INFO`
/// hands back to Mesa: swap `offset` with `map_handle` and every buffer's GPU
/// address and its mmap offset are exchanged. Swap `channel_hint` with
/// `align` in `GEM_NEW` and the alignment NVK asked for becomes a channel id.
/// Swap `flags` with `handle` in `drm_nouveau_sync` and a syncobj handle is
/// read as a type.
///
/// The numbers are written out ON PURPOSE. A helper that derived them from
/// the field widths would be moved by the same mutation it is supposed to
/// catch, and measure nothing -- the trap `offset_of` exists to avoid.
#[test]
fn every_field_sits_at_the_byte_the_abi_puts_it_at() {
    use core::mem::offset_of;
    assert_eq!(
        offset_of!(DrmNouveauGetparam, param),
        0,
        "DrmNouveauGetparam.param"
    );
    assert_eq!(
        offset_of!(DrmNouveauGetparam, value),
        8,
        "DrmNouveauGetparam.value"
    );
    assert_eq!(
        offset_of!(DrmNouveauChannelAllocSubchan, handle),
        0,
        "DrmNouveauChannelAllocSubchan.handle"
    );
    assert_eq!(
        offset_of!(DrmNouveauChannelAllocSubchan, grclass),
        4,
        "DrmNouveauChannelAllocSubchan.grclass"
    );
    assert_eq!(
        offset_of!(DrmNouveauChannelFree, channel),
        0,
        "DrmNouveauChannelFree.channel"
    );
    assert_eq!(
        offset_of!(DrmNouveauGrobjAlloc, channel),
        0,
        "DrmNouveauGrobjAlloc.channel"
    );
    assert_eq!(
        offset_of!(DrmNouveauGrobjAlloc, handle),
        4,
        "DrmNouveauGrobjAlloc.handle"
    );
    assert_eq!(
        offset_of!(DrmNouveauGrobjAlloc, class),
        8,
        "DrmNouveauGrobjAlloc.class"
    );
    assert_eq!(
        offset_of!(DrmNouveauNotifierobjAlloc, channel),
        0,
        "DrmNouveauNotifierobjAlloc.channel"
    );
    assert_eq!(
        offset_of!(DrmNouveauNotifierobjAlloc, handle),
        4,
        "DrmNouveauNotifierobjAlloc.handle"
    );
    assert_eq!(
        offset_of!(DrmNouveauNotifierobjAlloc, size),
        8,
        "DrmNouveauNotifierobjAlloc.size"
    );
    assert_eq!(
        offset_of!(DrmNouveauNotifierobjAlloc, offset),
        12,
        "DrmNouveauNotifierobjAlloc.offset"
    );
    assert_eq!(
        offset_of!(DrmNouveauGpuobjFree, channel),
        0,
        "DrmNouveauGpuobjFree.channel"
    );
    assert_eq!(
        offset_of!(DrmNouveauGpuobjFree, handle),
        4,
        "DrmNouveauGpuobjFree.handle"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemInfo, handle),
        0,
        "DrmNouveauGemInfo.handle"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemInfo, domain),
        4,
        "DrmNouveauGemInfo.domain"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemInfo, size),
        8,
        "DrmNouveauGemInfo.size"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemInfo, offset),
        16,
        "DrmNouveauGemInfo.offset"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemInfo, map_handle),
        24,
        "DrmNouveauGemInfo.map_handle"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemInfo, tile_mode),
        32,
        "DrmNouveauGemInfo.tile_mode"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemInfo, tile_flags),
        36,
        "DrmNouveauGemInfo.tile_flags"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemCpuPrep, handle),
        0,
        "DrmNouveauGemCpuPrep.handle"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemCpuPrep, flags),
        4,
        "DrmNouveauGemCpuPrep.flags"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemCpuFini, handle),
        0,
        "DrmNouveauGemCpuFini.handle"
    );
    assert_eq!(
        offset_of!(DrmNouveauVmInit, kernel_managed_addr),
        0,
        "DrmNouveauVmInit.kernel_managed_addr"
    );
    assert_eq!(
        offset_of!(DrmNouveauVmInit, kernel_managed_size),
        8,
        "DrmNouveauVmInit.kernel_managed_size"
    );
    assert_eq!(
        offset_of!(DrmNouveauVmBindOp, op),
        0,
        "DrmNouveauVmBindOp.op"
    );
    assert_eq!(
        offset_of!(DrmNouveauVmBindOp, flags),
        4,
        "DrmNouveauVmBindOp.flags"
    );
    assert_eq!(
        offset_of!(DrmNouveauVmBindOp, handle),
        8,
        "DrmNouveauVmBindOp.handle"
    );
    assert_eq!(
        offset_of!(DrmNouveauVmBindOp, pad),
        12,
        "DrmNouveauVmBindOp.pad"
    );
    assert_eq!(
        offset_of!(DrmNouveauVmBindOp, addr),
        16,
        "DrmNouveauVmBindOp.addr"
    );
    assert_eq!(
        offset_of!(DrmNouveauVmBindOp, bo_offset),
        24,
        "DrmNouveauVmBindOp.bo_offset"
    );
    assert_eq!(
        offset_of!(DrmNouveauVmBindOp, range),
        32,
        "DrmNouveauVmBindOp.range"
    );
    assert_eq!(
        offset_of!(DrmNouveauVmBind, op_count),
        0,
        "DrmNouveauVmBind.op_count"
    );
    assert_eq!(
        offset_of!(DrmNouveauVmBind, flags),
        4,
        "DrmNouveauVmBind.flags"
    );
    assert_eq!(
        offset_of!(DrmNouveauVmBind, wait_count),
        8,
        "DrmNouveauVmBind.wait_count"
    );
    assert_eq!(
        offset_of!(DrmNouveauVmBind, sig_count),
        12,
        "DrmNouveauVmBind.sig_count"
    );
    assert_eq!(
        offset_of!(DrmNouveauVmBind, wait_ptr),
        16,
        "DrmNouveauVmBind.wait_ptr"
    );
    assert_eq!(
        offset_of!(DrmNouveauVmBind, sig_ptr),
        24,
        "DrmNouveauVmBind.sig_ptr"
    );
    assert_eq!(
        offset_of!(DrmNouveauVmBind, op_ptr),
        32,
        "DrmNouveauVmBind.op_ptr"
    );
    assert_eq!(offset_of!(DrmNouveauSync, flags), 0, "DrmNouveauSync.flags");
    assert_eq!(
        offset_of!(DrmNouveauSync, handle),
        4,
        "DrmNouveauSync.handle"
    );
    assert_eq!(
        offset_of!(DrmNouveauSync, timeline_value),
        8,
        "DrmNouveauSync.timeline_value"
    );
    assert_eq!(
        offset_of!(DrmNouveauExecPush, va),
        0,
        "DrmNouveauExecPush.va"
    );
    assert_eq!(
        offset_of!(DrmNouveauExecPush, va_len),
        8,
        "DrmNouveauExecPush.va_len"
    );
    assert_eq!(
        offset_of!(DrmNouveauExecPush, flags),
        12,
        "DrmNouveauExecPush.flags"
    );
    assert_eq!(
        offset_of!(DrmNouveauExec, channel),
        0,
        "DrmNouveauExec.channel"
    );
    assert_eq!(
        offset_of!(DrmNouveauExec, push_count),
        4,
        "DrmNouveauExec.push_count"
    );
    assert_eq!(
        offset_of!(DrmNouveauExec, wait_count),
        8,
        "DrmNouveauExec.wait_count"
    );
    assert_eq!(
        offset_of!(DrmNouveauExec, sig_count),
        12,
        "DrmNouveauExec.sig_count"
    );
    assert_eq!(
        offset_of!(DrmNouveauExec, wait_ptr),
        16,
        "DrmNouveauExec.wait_ptr"
    );
    assert_eq!(
        offset_of!(DrmNouveauExec, sig_ptr),
        24,
        "DrmNouveauExec.sig_ptr"
    );
    assert_eq!(
        offset_of!(DrmNouveauExec, push_ptr),
        32,
        "DrmNouveauExec.push_ptr"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbufBoPresumed, valid),
        0,
        "DrmNouveauGemPushbufBoPresumed.valid"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbufBoPresumed, domain),
        4,
        "DrmNouveauGemPushbufBoPresumed.domain"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbufBoPresumed, offset),
        8,
        "DrmNouveauGemPushbufBoPresumed.offset"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbufReloc, reloc_bo_index),
        0,
        "DrmNouveauGemPushbufReloc.reloc_bo_index"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbufReloc, reloc_bo_offset),
        4,
        "DrmNouveauGemPushbufReloc.reloc_bo_offset"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbufReloc, bo_index),
        8,
        "DrmNouveauGemPushbufReloc.bo_index"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbufReloc, flags),
        12,
        "DrmNouveauGemPushbufReloc.flags"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbufReloc, data),
        16,
        "DrmNouveauGemPushbufReloc.data"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbufReloc, vor),
        20,
        "DrmNouveauGemPushbufReloc.vor"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbufReloc, tor),
        24,
        "DrmNouveauGemPushbufReloc.tor"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbufPush, bo_index),
        0,
        "DrmNouveauGemPushbufPush.bo_index"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbufPush, pad),
        4,
        "DrmNouveauGemPushbufPush.pad"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbufPush, offset),
        8,
        "DrmNouveauGemPushbufPush.offset"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbufPush, length),
        16,
        "DrmNouveauGemPushbufPush.length"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbuf, channel),
        0,
        "DrmNouveauGemPushbuf.channel"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbuf, nr_buffers),
        4,
        "DrmNouveauGemPushbuf.nr_buffers"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbuf, buffers),
        8,
        "DrmNouveauGemPushbuf.buffers"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbuf, nr_relocs),
        16,
        "DrmNouveauGemPushbuf.nr_relocs"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbuf, nr_push),
        20,
        "DrmNouveauGemPushbuf.nr_push"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbuf, relocs),
        24,
        "DrmNouveauGemPushbuf.relocs"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbuf, push),
        32,
        "DrmNouveauGemPushbuf.push"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbuf, suffix0),
        40,
        "DrmNouveauGemPushbuf.suffix0"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbuf, suffix1),
        44,
        "DrmNouveauGemPushbuf.suffix1"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbuf, vram_available),
        48,
        "DrmNouveauGemPushbuf.vram_available"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbuf, gart_available),
        56,
        "DrmNouveauGemPushbuf.gart_available"
    );
    assert_eq!(
        offset_of!(DrmNouveauChannelAlloc, fb_ctxdma_handle),
        0,
        "DrmNouveauChannelAlloc.fb_ctxdma_handle"
    );
    assert_eq!(
        offset_of!(DrmNouveauChannelAlloc, tt_ctxdma_handle),
        4,
        "DrmNouveauChannelAlloc.tt_ctxdma_handle"
    );
    assert_eq!(
        offset_of!(DrmNouveauChannelAlloc, channel),
        8,
        "DrmNouveauChannelAlloc.channel"
    );
    assert_eq!(
        offset_of!(DrmNouveauChannelAlloc, pushbuf_domains),
        12,
        "DrmNouveauChannelAlloc.pushbuf_domains"
    );
    assert_eq!(
        offset_of!(DrmNouveauChannelAlloc, notifier_handle),
        16,
        "DrmNouveauChannelAlloc.notifier_handle"
    );
    assert_eq!(
        offset_of!(DrmNouveauChannelAlloc, subchan),
        20,
        "DrmNouveauChannelAlloc.subchan"
    );
    assert_eq!(
        offset_of!(DrmNouveauChannelAlloc, nr_subchan),
        84,
        "DrmNouveauChannelAlloc.nr_subchan"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemNew, info),
        0,
        "DrmNouveauGemNew.info"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemNew, channel_hint),
        40,
        "DrmNouveauGemNew.channel_hint"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemNew, align),
        44,
        "DrmNouveauGemNew.align"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbufBo, user_priv),
        0,
        "DrmNouveauGemPushbufBo.user_priv"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbufBo, handle),
        8,
        "DrmNouveauGemPushbufBo.handle"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbufBo, read_domains),
        12,
        "DrmNouveauGemPushbufBo.read_domains"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbufBo, write_domains),
        16,
        "DrmNouveauGemPushbufBo.write_domains"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbufBo, valid_domains),
        20,
        "DrmNouveauGemPushbufBo.valid_domains"
    );
    assert_eq!(
        offset_of!(DrmNouveauGemPushbufBo, presumed),
        24,
        "DrmNouveauGemPushbufBo.presumed"
    );
}
