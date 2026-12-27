//! A VRAM allocation must NOT reach the RM with the GPU lock already held.
//!
//! `vidmemAllocResources` (video_mem.c) allocates from PMA first and only
//! then takes the device GPU lock, and says why in the source: "Can't move
//! locking up as PMA locks need to be taken first. Acquire the lock *only
//! after* PMA is done allocating." If the caller already holds it, the RM
//! takes the other branch and asserts `Assertion failed: 0 @
//! video_mem.c:705` -- one per VRAM `GEM_NEW`, which is what filled Moebius'
//! dmesg on 27-dic. Holding it also means PMA's own recovery when VRAM is
//! tight (scrub-wait, eviction, both of which deschedule) runs with every
//! other RM user shut out, and a card with free-but-unscrubbed pages answers
//! `NV_ERR_NO_MEMORY`: «Not enough memory left.» on a card with gigabytes
//! free.
//!
//! These tests read the source because the crate links the real RM and there
//! is no double to call these against.

fn source() -> &'static str {
    include_str!("../vendor/eclipse_rm_init.c")
}

/// The body of a top-level `NV_STATUS <name>(...)` definition, comments
/// stripped -- a rule that is only written down in a comment is not a rule.
fn body(name: &str) -> String {
    let src = source();
    let start = src
        .find(&format!("\nNV_STATUS {}(", name))
        .unwrap_or_else(|| panic!("no definition of `{}` in eclipse_rm_init.c", name))
        + 1;
    let rest = &src[start..];
    let end = rest[1..]
        .find("\nNV_STATUS ")
        .map(|p| p + 1)
        .unwrap_or(rest.len());
    let mut out = String::new();
    let mut in_block = false;
    for line in rest[..end].lines() {
        let t = line.trim_start();
        if in_block {
            if let Some(close) = t.find("*/") {
                in_block = false;
                out.push_str(&t[close + 2..]);
                out.push('\n');
            }
            continue;
        }
        if t.starts_with("/*") {
            in_block = !t.contains("*/");
            continue;
        }
        if t.starts_with("//") {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

#[test]
fn el_camino_de_vram_no_coge_el_cerrojo_de_gpu() {
    let b = body("eclipse_rm_gem_alloc");
    assert!(
        b.contains("if (!bVidmem)"),
        "the GPU lock is taken unconditionally again:\n{}",
        b
    );
    let acquire = b
        .find("rmGpuLocksAcquire")
        .expect("gem_alloc no longer takes the GPU lock at all");
    let guard = b.find("if (!bVidmem)").unwrap();
    assert!(
        guard < acquire,
        "the acquire is not under the sysmem-only guard"
    );
    assert_eq!(
        b.matches("rmGpuLocksAcquire").count(),
        1,
        "a second, unguarded acquire crept in"
    );
}

/// And the release has to be just as conditional, or a path that never took
/// the lock gives back one it does not hold.
#[test]
fn solo_se_suelta_el_cerrojo_que_se_cogio() {
    let b = body("eclipse_rm_gem_alloc");
    let release = b
        .find("rmGpuLocksRelease")
        .expect("gem_alloc no longer releases the GPU lock");
    let guard = b
        .find("if (bGpuLocked)")
        .expect("the release is not guarded by whether the lock was taken");
    assert!(guard < release);
}

/// `RMAPI_GPU_LOCK_INTERNAL` means "the caller owns the GPU lock"; the VRAM
/// path no longer does, so it must ask for the interface that takes it where
/// the RM means to (`RMAPI_API_LOCK_INTERNAL`, rmapi.c:117). Asking for the
/// wrong one is how this reverts in silence.
#[test]
fn la_interfaz_de_vram_deja_el_cerrojo_al_rm() {
    let b = body("eclipse_rm_gem_alloc");
    assert!(
        b.contains("bVidmem ? RMAPI_API_LOCK_INTERNAL"),
        "the VRAM path is back on an interface that assumes the GPU lock:\n{}",
        b
    );
    assert!(
        b.contains(": RMAPI_GPU_LOCK_INTERNAL"),
        "sysmem changed too"
    );
}

/// The sysmem path keeps BOTH: it has no constructor that takes the GPU lock
/// itself, and the reason written there (a mid-RPC SAFE_LOCK_UPGRADE against
/// the kernel's VMAR spinlock) has not gone anywhere.
#[test]
fn el_camino_de_sysmem_sigue_con_su_cerrojo() {
    let b = body("eclipse_rm_gem_alloc");
    assert!(b.contains("const NvBool bVidmem = ((bSysmem & ECLIPSE_GEM_ALLOC_SYSMEM) == 0);"));
    assert!(
        b.contains("bGpuLocked = NV_TRUE;"),
        "nothing records that the lock was taken"
    );
}

/// The heap figures a refused `GEM_NEW` prints come from the card, over the
/// control that reports them, under the locks that RPC asserts on.
#[test]
fn el_monton_se_le_pregunta_a_la_tarjeta() {
    let b = body("eclipse_rm_fb_heap");
    for needle in [
        "NV2080_CTRL_FB_INFO_INDEX_HEAP_SIZE",
        "NV2080_CTRL_FB_INFO_INDEX_HEAP_FREE",
        "NV2080_CTRL_CMD_FB_GET_INFO_V2",
        "rmapiLockAcquire",
        "rmGpuGroupLockAcquire",
    ] {
        assert!(b.contains(needle), "fb_heap lost `{}`:\n{}", needle, b);
    }
    assert!(
        !b.contains("->Alloc") && !b.contains("->Free") && !b.contains("AllocWithHandle"),
        "fb_heap is read-only and has to stay that way:\n{}",
        b
    );
}
