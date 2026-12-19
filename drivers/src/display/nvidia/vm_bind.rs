//! The `VM_BIND` ops of the nouveau uAPI: what Linux refuses before it
//! touches anything ([`NvidiaGpu::vm_bind_check_op`],
//! [`NvidiaGpu::vm_bind_unknown_op`]), one op applied in the RM
//! ([`NvidiaGpu::vm_bind_op`]), and the bookkeeping of the mappings a range
//! overlaps ([`NvidiaGpu::split_vm_mappings`]). Moved out of `nvidia.rs`
//! as they were; the arm that loops them over an op list stays there.

use super::super::nouveau_uapi;
use super::{comptag_caps, comptags, gem_usable_by, NvidiaGpu};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

/// `nvidia.vm_bind_unwind`, ON by default: a `VM_BIND` whose op the RM
/// refuses puts back what its earlier ops (and its own replace) changed
/// ([`NvidiaGpu::vm_bind_unwind`]). `nvidia.vm_bind_unwind=off` leaves
/// them applied, as before: op[0..i] stay, and a MAP the RM refuses after
/// it took the overlapped mapping out leaves the range unmapped.
static UNWIND: AtomicBool = AtomicBool::new(true);

pub fn unwind_enabled() -> bool {
    UNWIND.load(Ordering::Relaxed)
}

pub fn set_unwind_enabled(on: bool) {
    UNWIND.store(on, Ordering::Relaxed);
}

/// One change a `VM_BIND` op made to the caller's VA space, in the order it
/// made them: the undo log of one ioctl. Linux's
/// `nouveau_uvmm_bind_job_submit` prepares every op before it writes a PTE
/// and, when op *i* fails, walks ops 0..i back with
/// `nouveau_uvmm_sm_*_prepare_unwind`. Here every op is applied in the RM
/// as it goes, so the log is what has to be walked back instead: in
/// reverse, a mapping that was added is unmapped and one that was taken out
/// is mapped again. Reverse order is what makes an op over an earlier op's
/// work come out right (a MAP then an UNMAP of the same range: the UNMAP's
/// removal is undone first, then the MAP's addition).
pub(super) enum BindChange {
    /// A mapping put in the table: its RM handle, and `(va, size)`. The
    /// handle is what the unwind takes out, so a mapping another thread put
    /// at the same range since is not.
    Added { h_virt: u32, va: u64, size: u64 },
    /// A mapping taken out of the table whole, as it was.
    Removed(Piece),
}

/// What it takes to map a piece of an object again: the object, where, how
/// much of it from where, and with which kind, in which context.
#[derive(Clone, Copy)]
pub(super) struct Piece {
    gem_handle: u32,
    ctx_idx: u32,
    va: u64,
    size: u64,
    bo_offset: u64,
    pte_kind: u32,
}

impl Piece {
    /// The whole of mapping `m`, as it is.
    pub(super) fn of(m: &nouveau_uapi::NouveauVmMapping) -> Self {
        Piece {
            gem_handle: m.gem_handle,
            ctx_idx: m.ctx_idx,
            va: m.va,
            size: m.size,
            bo_offset: m.bo_offset,
            pte_kind: m.pte_kind,
        }
    }
}

impl NvidiaGpu {
    /// Takes the caller's mappings that overlap `[addr, addr + range)` out
    /// of its VAS and maps back the parts outside the range. Linux's gpuvm
    /// answers an UNMAP over part of a mapping, or a MAP over part of one,
    /// with REMAP ops: the head and the tail of the old mapping stay, same
    /// object and kind, offsets moved along. Before this, any overlap took
    /// the WHOLE old mapping: NVK's bind context merges adjacent
    /// `vkQueueBindSparse` binds into one mapping, so unbinding (or
    /// rebinding) one page of a sparse-binding buffer later unmapped
    /// everything merged around it, and the next draw faulted on it. The RM
    /// knows a mapping only whole (one `h_virt`), so the old one is unmapped
    /// first and the kept parts are mapped again; a part the RM refuses is
    /// reported and lost, the op itself still succeeds (Linux cannot fail
    /// here either). Returns how many mappings were taken.
    pub(super) fn split_vm_mappings(
        &self,
        device_instance: u32,
        ctx_idx: u32,
        owner_pid: u64,
        addr: u64,
        range: u64,
        context: &str,
        mut journal: Option<&mut Vec<BindChange>>,
    ) -> usize {
        let end = addr.wrapping_add(range);
        let taken = self.take_vm_mappings(|m| {
            m.owner_pid == owner_pid && m.va < end && addr < m.va.wrapping_add(m.size)
        });
        let count = taken.len();
        // (gem_handle, va, size, bo_offset, pte_kind) of every kept part.
        let mut kept = Vec::new();
        for m in &taken {
            let m_end = m.va.wrapping_add(m.size);
            if m.va < addr {
                kept.push((m.gem_handle, m.va, addr - m.va, m.bo_offset, m.pte_kind));
            }
            if end < m_end {
                kept.push((
                    m.gem_handle,
                    end,
                    m_end - end,
                    m.bo_offset + (end - m.va),
                    m.pte_kind,
                ));
            }
        }
        if let Some(log) = journal.as_deref_mut() {
            log.extend(taken.iter().map(|m| BindChange::Removed(Piece::of(m))));
        }
        self.rm_unmap_mappings(context, taken);
        for (gem_handle, va, size, bo_offset, pte_kind) in kept {
            let piece = Piece {
                gem_handle,
                ctx_idx,
                va,
                size,
                bo_offset,
                pte_kind,
            };
            match self.map_piece(device_instance, owner_pid, piece) {
                Some(h_virt) => {
                    if let Some(log) = journal.as_deref_mut() {
                        log.push(BindChange::Added { h_virt, va, size });
                    }
                    log::info!(
                        "[nouveau-uapi] {}: kept VA={:#x}+{:#x} of the split mapping (handle={} bo_offset={:#x})",
                        context, va, size, gem_handle, bo_offset
                    );
                }
                None => {
                    crate::klog_warn!(
                        "[nouveau-uapi] {}: the part VA={:#x}+{:#x} outside the range (handle={} bo_offset={:#x}) could not be mapped again -- that part of the object is now UNMAPPED",
                        context, va, size, gem_handle, bo_offset
                    );
                }
            }
        }
        count
    }

    /// Map `piece` of its object into its context's VAS and record it in
    /// the table, as the split above keeps a head or a tail: the new
    /// mapping's RM handle, `None` when the object is gone or the RM
    /// refuses. The owning context rides with the handle: the rebind's dup
    /// has to source from the client that actually holds the object.
    fn map_piece(&self, device_instance: u32, owner_pid: u64, piece: Piece) -> Option<u32> {
        let Piece {
            gem_handle,
            ctx_idx,
            va,
            size,
            bo_offset,
            pte_kind,
        } = piece;
        let h_memory = self
            .nouveau_gem
            .lock()
            .iter()
            .find(|o| o.handle == gem_handle)
            .map(|o| {
                (
                    o.h_memory,
                    o.owner_ctx,
                    comptags::honour_for_bind(device_instance, pte_kind, o),
                )
            });
        let mapped = h_memory
            .and_then(|(h, owner_ctx, honour_compressed)| {
                nvidia_rm_sys::rm_init::vm_bind_map(
                    device_instance,
                    ctx_idx,
                    owner_ctx,
                    h,
                    size,
                    va,
                    bo_offset,
                    pte_kind,
                    // The object's placement decides, as on the MAP that
                    // made the mapping: a compressed piece mapped back
                    // uncompressed reads its compressed bytes as garbage.
                    honour_compressed,
                )
                .ok()
            })
            .filter(|b| b.map_status == 0);
        let b = mapped?;
        self.nouveau_vm_mappings
            .lock()
            .push(nouveau_uapi::NouveauVmMapping {
                gem_handle,
                h_virt: b.h_virt,
                h_dup: b.h_dup,
                ctx_idx,
                owner_pid,
                va: b.actual_va,
                size,
                bo_offset,
                pte_kind,
            });
        Some(b.h_virt)
    }

    /// Walk a `VM_BIND`'s undo log back after one of its ops failed, so the
    /// caller's VA space is what it was before the ioctl: what Linux's
    /// `nouveau_uvmm_sm_*_prepare_unwind` gives for ops 0..i. In reverse, a
    /// mapping an op added is unmapped, and one an op took out (an UNMAP's,
    /// a split's, the overlapped mapping a MAP replaced) is mapped again
    /// whole. Linux cannot fail here: its PTEs are written only after every
    /// op was prepared. Here the RM can refuse the re-map too; then the
    /// rest is still walked, the hole is said loudly, and `false` comes
    /// back -- no worse than leaving it, which is what happened before.
    pub(super) fn vm_bind_unwind(
        &self,
        device_instance: u32,
        owner_pid: u64,
        log: Vec<BindChange>,
    ) -> bool {
        let mut whole = true;
        for change in log.into_iter().rev() {
            match change {
                BindChange::Added { h_virt, va, size } => {
                    let taken = self.take_vm_mappings(|m| {
                        m.owner_pid == owner_pid
                            && m.h_virt == h_virt
                            && m.va == va
                            && m.size == size
                    });
                    self.rm_unmap_mappings("VM_BIND unwind", taken);
                }
                BindChange::Removed(piece) if self.range_taken(piece) => {
                    // Another bind of this VA space put a mapping there
                    // since; it stays, as Linux's would (its binds are
                    // serialised, so the later one wins).
                    whole = false;
                    crate::klog_warn!(
                        "[nouveau-uapi] VM_BIND unwind: VA={:#x}+{:#x} (handle={}) not mapped back -- another bind holds that range now",
                        piece.va,
                        piece.size,
                        piece.gem_handle
                    );
                }
                BindChange::Removed(piece) => {
                    if self.map_piece(device_instance, owner_pid, piece).is_some() {
                        log::info!(
                            "[nouveau-uapi] VM_BIND unwind: VA={:#x}+{:#x} (handle={}) mapped back",
                            piece.va,
                            piece.size,
                            piece.gem_handle
                        );
                    } else {
                        whole = false;
                        crate::klog_warn!(
                            "[nouveau-uapi] VM_BIND unwind: VA={:#x}+{:#x} (handle={} bo_offset={:#x}) could not be mapped back -- VA space left partially unbound",
                            piece.va,
                            piece.size,
                            piece.gem_handle,
                            piece.bo_offset
                        );
                    }
                }
            }
        }
        whole
    }

    /// Whether a mapping in the table overlaps `piece` in its VA space.
    fn range_taken(&self, piece: Piece) -> bool {
        let end = piece.va.wrapping_add(piece.size);
        self.nouveau_vm_mappings.lock().iter().any(|m| {
            m.ctx_idx == piece.ctx_idx && m.va < end && piece.va < m.va.wrapping_add(m.size)
        })
    }

    /// Take every mapping `matches` out of the table, in order, without
    /// touching the RM: the caller unmaps them (`rm_unmap_mappings`) now or
    /// later.
    pub(super) fn take_vm_mappings(
        &self,
        mut matches: impl FnMut(&nouveau_uapi::NouveauVmMapping) -> bool,
    ) -> Vec<nouveau_uapi::NouveauVmMapping> {
        let mut maps = self.nouveau_vm_mappings.lock();
        let mut drained = Vec::new();
        let mut i = 0;
        while i < maps.len() {
            if matches(&maps[i]) {
                drained.push(maps.remove(i));
            } else {
                i += 1;
            }
        }
        drained
    }

    /// Unmap mappings already taken out of the table from the RM's VAS.
    pub(super) fn rm_unmap_mappings(
        &self,
        context: &str,
        stale: Vec<nouveau_uapi::NouveauVmMapping>,
    ) {
        let device_instance = *self.rm_device_instance.lock();
        for mapping in stale {
            lock::pump();
            let Some(device_instance) = device_instance else {
                log::warn!(
                    "[nouveau-uapi] {}: VA={:#x} (gem_handle={}) leaked -- GPU not attached to RM, can't vm_bind_unmap",
                    context, mapping.va, mapping.gem_handle
                );
                continue;
            };
            let status = nvidia_rm_sys::rm_init::vm_bind_unmap(
                device_instance,
                mapping.ctx_idx,
                mapping.h_virt,
                mapping.h_dup,
                mapping.size,
                mapping.va,
            );
            log::info!(
                "[nouveau-uapi] {}: dropped stale VM_BIND VA={:#x} (gem_handle={}) -> vm_bind_unmap status={:#x}",
                context, mapping.va, mapping.gem_handle, status
            );
        }
    }

    /// What Linux refuses before it touches anything, for ONE op, in its
    /// order. `nouveau_uvmm_bind_job_submit` walks the list once: for a
    /// `MAP` it looks the object up first (`drm_gem_object_lookup`: a
    /// handle the caller does not hold is ENOENT), then `bind_validate_op`
    /// measures the window (`bo_offset`, `range`) against the object and
    /// `nouveau_uvmm_validate_range` the VA (off the page, empty, wrapping,
    /// past the VA space, inside the kernel-managed reservation: EINVAL).
    /// An op it does not know is refused by its second walk, once every
    /// op was looked up and measured, so that one is the arm's job (see
    /// [`Self::vm_bind_unknown_op`]). A sparse region is not implemented
    /// here and is refused before anything (EOPNOTSUPP). The `VM_BIND`
    /// arm runs this over the WHOLE op list before the first op is
    /// applied: a batch with a bad op in it binds nothing and unbinds
    /// nothing. The range used to be measured before the object, so a
    /// `MAP` of no object off the page, past the VA space or inside the
    /// reservation was EINVAL where Linux says ENOENT.
    pub(super) fn vm_bind_check_op(
        &self,
        owner_pid: u64,
        op: &nouveau_uapi::DrmNouveauVmBindOp,
    ) -> Result<(), i32> {
        use nouveau_uapi as nv;
        if op.flags & nv::VM_BIND_SPARSE != 0 {
            crate::klog_warn!(
                "[nouveau-uapi] VM_BIND: SPARSE regions are not implemented (op={} addr={:#x} \
                 range={:#x}) -- sparse Vulkan resources will fail, everything else is unaffected",
                op.op,
                op.addr,
                op.range
            );
            return Err(nv::EOPNOTSUPP);
        }
        const VM_PAGE: u64 = 4096;
        if op.op == nv::VM_BIND_OP_MAP {
            // Only a holder may bind the object into its VAS: binding
            // another process's buffer is a GPU read/write of it. Handle 0
            // names no object (`drm_gem_object_lookup` misses it like any
            // other): ENOENT, whatever the range holds. It used to skip
            // this lookup and be applied as an unmap of the range -- a
            // shape no client sends Linux (NVK unbinds with UNMAP, and its
            // sparse regions are MAP with the SPARSE flag, refused above),
            // so a stray handle took a live mapping with it instead of an
            // error.
            let obj_size = {
                let gem = self.nouveau_gem.lock();
                let Some(obj) = gem
                    .iter()
                    .find(|o| o.handle == op.handle && gem_usable_by(o, owner_pid))
                else {
                    return Err(nv::ENOENT);
                };
                obj.size
            };
            // The window must lie inside the object (`bind_validate_op`:
            // the offset on a page, below the end, the range within what
            // is left). The object's size is what was asked for; Linux
            // rounds a BO up to whole pages, so measure against that, or a
            // 100-byte object could never be mapped for its page. Past the
            // end the RM either refused (EIO, after the drain had already
            // unmapped the live range) or mapped whatever followed the
            // allocation into the caller's VAS.
            let obj_pages = obj_size.div_ceil(VM_PAGE).saturating_mul(VM_PAGE);
            if !op.bo_offset.is_multiple_of(VM_PAGE)
                || op.bo_offset >= obj_pages
                || op.range > obj_pages - op.bo_offset
            {
                crate::klog_warn!(
                    "[nouveau-uapi] VM_BIND MAP handle={} bo_offset={:#x} range={:#x} does not \
                     fit the object ({} bytes) -> EINVAL",
                    op.handle,
                    op.bo_offset,
                    op.range,
                    obj_size
                );
                return Err(nv::EINVAL);
            }
        }
        if op.range == 0
            || !op.addr.is_multiple_of(VM_PAGE)
            || !op.range.is_multiple_of(VM_PAGE)
            || op.addr.checked_add(op.range).is_none()
        {
            crate::klog_warn!(
                "[nouveau-uapi] VM_BIND: op={} VA={:#x} range={:#x} is empty, wraps, or is off the \
                 page -> EINVAL",
                op.op,
                op.addr,
                op.range
            );
            return Err(nv::EINVAL);
        }
        // `drm_gpuvm_range_valid`: the window lies in the VA space
        // (`drm_gpuvm_in_mm_range`, [0, 1 << 47)) and off the range the
        // client reserved for the kernel at VM_INIT
        // (`drm_gpuvm_in_kernel_node`: an empty reservation blocks
        // nothing). Both held for MAP and UNMAP alike, and an op past the
        // VA space or inside the reservation used to reach the RM.
        let end = op.addr + op.range;
        if end > nv::NOUVEAU_VA_SPACE_END {
            crate::klog_warn!(
                "[nouveau-uapi] VM_BIND: op={} VA={:#x} range={:#x} ends past the {:#x} VA space \
                 -> EINVAL",
                op.op,
                op.addr,
                op.range,
                nv::NOUVEAU_VA_SPACE_END
            );
            return Err(nv::EINVAL);
        }
        if let Some((kstart, krange)) = self.nouveau_kernel_managed(owner_pid) {
            // VM_INIT already checked that this sum fits the VA space.
            let kend = kstart + krange;
            if krange != 0 && op.addr < kend && kstart < end {
                crate::klog_warn!(
                    "[nouveau-uapi] VM_BIND: op={} VA={:#x} range={:#x} overlaps the kernel-managed \
                     range [{:#x}, {:#x}) of VM_INIT -> EINVAL",
                    op.op,
                    op.addr,
                    op.range,
                    kstart,
                    kend
                );
                return Err(nv::EINVAL);
            }
        }
        Ok(())
    }

    /// The second walk of `nouveau_uvmm_bind_job_submit`, for ONE op: an
    /// op that is neither `MAP` nor `UNMAP` is EINVAL, but only once every
    /// op of the list passed [`Self::vm_bind_check_op`], so a `MAP` of no
    /// object behind an unknown op is still ENOENT and an unknown op off
    /// the page is still measured first. It used to be the first thing
    /// refused, ahead of every lookup.
    pub(super) fn vm_bind_unknown_op(op: &nouveau_uapi::DrmNouveauVmBindOp) -> Result<(), i32> {
        use nouveau_uapi as nv;
        if op.op != nv::VM_BIND_OP_MAP && op.op != nv::VM_BIND_OP_UNMAP {
            log::warn!("[nouveau-uapi] VM_BIND: unknown op {:#x}", op.op);
            return Err(nv::EINVAL);
        }
        Ok(())
    }

    /// Applies a single `VM_BIND` op (`MAP` or `UNMAP`) the `VM_BIND` arm
    /// has already passed through [`Self::vm_bind_check_op`] -- the only
    /// caller, which runs that over the whole list first. Factored out so
    /// the arm can loop it over an `op_count > 1` array. Every change it
    /// makes to the table goes into `journal` when there is one, the
    /// overlapped mappings a failed MAP took out included, for
    /// [`Self::vm_bind_unwind`].
    pub(super) fn vm_bind_op(
        &self,
        device_instance: u32,
        ctx_idx: u32,
        owner_pid: u64,
        op: &nouveau_uapi::DrmNouveauVmBindOp,
        mut journal: Option<&mut Vec<BindChange>>,
    ) -> Result<(), i32> {
        use nouveau_uapi as nv;
        // Sparse regions have no GEM object behind them (`handle` is 0), so the
        // generic MAP path below -- which resolves `handle` to an RM memory
        // object and calls `Map` -- cannot serve them. Say so explicitly
        // instead of failing with a confusing "no such handle": NVK only asks
        // for these for sparse Vulkan resources, so a client that hits this is
        // using a feature this milestone does not have, not tripping over a
        // bookkeeping bug.
        let pte_kind = nv::vm_bind_pte_kind(op.flags);
        // On the Turing+ architectures this driver supports (Volta and later),
        // the GPU MMU addresses the uncompressed "generic" block-linear kind
        // (0x06, NV_MMU_VER2_PTE_KIND_GENERIC_MEMORY) IDENTICALLY to pitch
        // (0x00): the block-linear swizzle is performed by the ENGINE, through
        // the surface's block-height methods, not by the page table. The PTE
        // kind only changes how the L2/MMU interprets the bytes for COMPRESSED
        // surfaces (comptag/PLC lookups) -- and those we genuinely cannot
        // program yet. So a 0x06 surface can be mapped exactly like pitch and
        // reads back byte-for-byte correctly; only a compressed kind would
        // render garbage under a pitch mapping.
        //
        // Confirmed on real RTX hardware (dmesg): NVK's `nil` layout library
        // picks GENERIC_MEMORY (0x06) for every uncompressed tiled surface on
        // Turing/Ampere/Ada -- colour, depth and stencil alike -- and a
        // compositor's swapchain is always uncompressed. Refusing 0x06 here
        // was the SOLE reason vkBindImageMemory failed: labwc's swapchain for
        // HDMI-A-1 never allocated (VA=0x3ffd09c000 range=0x408000), Mesa fell
        // through gbm_bo_create, and the Wayland session could not start.
        // (Pre-Turing GPUs, which this driver does not claim to support, WOULD
        // need the MMU to do the tiling -- that is the case the old blanket
        // refusal was really guarding against.)
        let supported_pte_kind = nv::pte_kind_is_supported(pte_kind);
        // The kind actually handed to the RM map (programmed into the PTEs):
        //
        //  * 0x00..=0x06 -- the Turing UNCOMPRESSED kinds (PITCH, the Z/S
        //    family Z16/S8/S8Z24/ZF32_X24S8/Z24S8, GENERIC_MEMORY) -- are
        //    programmed VERBATIM, exactly like Linux nouveau (nouveau_uvmm
        //    passes the VM_BIND op's kind untouched down to the PTE writer).
        //    NVK bakes the SAME kind into its ZETA/texture descriptors, so
        //    the PTE and engine views must agree: substituting generic here
        //    was the "compositor fine / glxgears+vkcube garbage" split on
        //    real TU106 -- depth surfaces ask for Z16(0x01)/S8Z24(0x03) and
        //    were silently downgraded, so depth reads went through the wrong
        //    kind. These kinds have NO comptag requirement; programming them
        //    costs nothing.
        //  * 0x08..=0x0F -- the COMPRESSIBLE kinds -- are passed through and
        //    converted to their uncompressed pair by the RM's own HAL
        //    (memmgrGetUncompressedKind_TU102) on the C side: correct bytes,
        //    no comptags programmed, and the Z/S identity of the kind is
        //    PRESERVED (Z16_COMPRESSIBLE -> Z16), unlike the old blanket
        //    generic downgrade. The reason is NOT that a comptag allocator is
        //    missing -- on Turing there is none to have, because the comptag
        //    line is a slice of the surface's physical address rather than
        //    something allocated (`memmgrDetermineComptag_TU102` =
        //    `1 + physAddr[35:16]`). See `pte_kind_is_supported` in
        //    `nouveau_uapi.rs` for the derivation and the three things that
        //    are actually missing.
        //  * anything else (0x07 = INVALID, or out of table) -- mapped with
        //    the RM default (pitch/generic), loudly.
        //
        // We never REFUSE a kind, and that is load-bearing: the old refusal
        // left the surface UNMAPPED and NVK's first draw that referenced it
        // froze the channel (PBDMA stall, no MMU fault). An imperfect mapping
        // is strictly better than a hang.
        let rm_pte_kind = if supported_pte_kind || (0x08..=0x0F).contains(&pte_kind) {
            pte_kind
        } else {
            nv::PTE_KIND_PITCH
        };
        if !supported_pte_kind {
            crate::klog_warn!(
                "[nouveau-uapi] VM_BIND: PTE kind {:#04x} {} handle={} VA={:#x} range={:#x}",
                pte_kind,
                if rm_pte_kind != 0 {
                    "is compressible -- programming its uncompressed pair (no comptag support here)"
                } else {
                    "is not in the Turing kind table -- mapping with the default kind"
                },
                op.handle,
                op.addr,
                op.range
            );
        }
        // Feed the /proc/gpudbg memory summary before the sparse/map dispatch,
        // so every op is counted (including the SPARSE ones refused just below).
        nouveau_uapi::record_vm_bind(
            op.op == nv::VM_BIND_OP_MAP,
            op.flags & nv::VM_BIND_SPARSE != 0,
            pte_kind,
            !supported_pte_kind,
        );
        // `rm_pte_kind` (an uncompressed kind verbatim, a compressible kind
        // for the C side to convert to its uncompressed pair, or 0 for the RM
        // default) is handed to rm_init::vm_bind_map below, which programs it
        // into the GEM memory's descriptor before the Map so it lands in the
        // PTEs -- Linux-nouveau-faithful kind handling.
        // What Linux refuses before it touches anything was checked by the
        // caller (`vm_bind_check_op`, over the whole list) ahead of the
        // "last binder wins" drain below, so a malformed op never costs the
        // caller the live mapping it overlaps: that drain unmaps in the RM
        // first, and a map the RM then refuses cannot put the old one back.
        match op.op {
            nv::VM_BIND_OP_MAP => {
                // Asked for once: static after state load, and a game binds
                // dozens of surfaces a second.
                comptag_caps::ensure_read_once(device_instance);
                // The holder check and the window check ran in
                // `vm_bind_check_op` (handle 0 included: no object, ENOENT);
                // the lookup here is for `h_memory`, and an object that went
                // away in between is ENOENT. The placement comes out of the
                // SAME lock: the compressed-kind decision reads the object's
                // domain and page-rounded size, and reading those separately
                // would race a concurrent GEM_FREE.
                // `owner_ctx` comes from the object, not from `owner_pid`:
                // a buffer bound here may have been allocated by ANOTHER
                // process (an imported dma-buf, or the compositor binding a
                // client's scanout), and the dup has to source from whichever
                // client actually holds it.
                let (h_memory, owner_ctx, honour_compressed) = {
                    let gem = self.nouveau_gem.lock();
                    let Some(obj) = gem
                        .iter()
                        .find(|o| o.handle == op.handle && gem_usable_by(o, owner_pid))
                    else {
                        return Err(nv::ENOENT);
                    };
                    (
                        obj.h_memory,
                        obj.owner_ctx,
                        comptags::honour_for_bind(device_instance, rm_pte_kind, obj),
                    )
                };
                // REPLACE semantics, like Linux's gpuvm: a MAP over an
                // already-mapped range unmaps the old mapping first instead
                // of failing. On real hardware the missing half of this bit:
                // every Mesa VA heap starts at the SAME top address, this
                // driver's VAS is one global space, and the RM refuses a
                // fixed-VA reservation over a live one (eheap fixed-address
                // alloc -> 0x51) -- so the FIRST device of a boot worked and
                // every later one died at its first bind (vkCreateDevice
                // -13 in both labwc renderers). The displaced owner cannot
                // be executing anyway: EXEC is restricted to the RM
                // channel's owner, so the last binder is the one that runs.
                // Scoped to THIS process's context: two clients each have
                // their own VA space, so the SAME VA in a different context
                // is not a conflict -- replacing it would corrupt the other
                // client. Only the overlapped part of an old mapping goes;
                // what lies outside the range stays mapped (gpuvm's REMAP).
                let replaced = self.split_vm_mappings(
                    device_instance,
                    ctx_idx,
                    owner_pid,
                    op.addr,
                    op.range,
                    &alloc::format!(
                        "VM_BIND MAP replace VA={:#x}+{:#x} (this ctx, last binder wins)",
                        op.addr,
                        op.range
                    ),
                    journal.as_deref_mut(),
                );
                if replaced > 0 {
                    crate::klog_warn!(
                        "[nouveau-uapi] VM_BIND MAP VA={:#x}+{:#x}: replaced {} mapping(s) it overlapped \
                         (last binder wins; the parts outside the range stay mapped)",
                        op.addr,
                        op.range,
                        replaced
                    );
                }
                // Capture the RM's own narration around the call. Those
                // `[eclipse-rm-trace] vm_bind_map: ...` lines carry the exact
                // per-stage NV_STATUS, but they are logged at DEBUG and so are
                // dropped at the boot log level real hardware uses -- they only
                // survive in the capture buffer. On failure, replay them through
                // klog, which bypasses the level filter entirely, so one boot
                // shows WHY the RM refused without needing a special LOG=.
                nvidia_rm_sys::os_interface::capture_begin();
                let rm_result = nvidia_rm_sys::rm_init::vm_bind_map(
                    device_instance,
                    ctx_idx,
                    owner_ctx,
                    h_memory,
                    op.range,
                    op.addr,
                    op.bo_offset,
                    rm_pte_kind,
                    honour_compressed,
                );
                let rm_narration = nvidia_rm_sys::os_interface::capture_take();
                let replay_rm = |narration: Option<alloc::string::String>| {
                    if let Some(text) = narration {
                        for line in text.lines().filter(|l| !l.trim().is_empty()) {
                            crate::klog_warn!("[nouveau-uapi] rm: {}", line);
                        }
                    }
                };
                match rm_result {
                    Ok(b) if b.map_status == 0 => {
                        self.nouveau_vm_mappings.lock().push(nv::NouveauVmMapping {
                            gem_handle: op.handle,
                            h_virt: b.h_virt,
                            h_dup: b.h_dup,
                            ctx_idx,
                            owner_pid,
                            va: b.actual_va,
                            size: op.range,
                            bo_offset: op.bo_offset,
                            pte_kind: rm_pte_kind,
                        });
                        if let Some(log) = journal {
                            log.push(BindChange::Added {
                                h_virt: b.h_virt,
                                va: b.actual_va,
                                size: op.range,
                            });
                        }
                        log::info!(
                            "[nouveau-uapi] VM_BIND MAP handle={} -> VA={:#x} ({} bytes)",
                            op.handle,
                            b.actual_va,
                            op.range
                        );
                        Ok(())
                    }
                    Ok(b) => {
                        replay_rm(rm_narration);
                        // Print WHAT was asked for, not just that it failed:
                        // the RM refuses a fixed-VA reservation whose address
                        // or size does not suit the VA space (alignment, or a
                        // range outside it), and those are exactly the numbers
                        // needed to tell those cases apart from a log alone.
                        crate::klog_warn!(
                            "[nouveau-uapi] VM_BIND MAP failed: handle={} VA={:#x} range={:#x} \
                             bo_offset={:#x} -> virt_status={:#x} map_status={:#x}",
                            op.handle,
                            op.addr,
                            op.range,
                            op.bo_offset,
                            b.virt_status,
                            b.map_status
                        );
                        Err(nv::EIO)
                    }
                    Err(status) => {
                        replay_rm(rm_narration);
                        crate::klog_warn!(
                            "[nouveau-uapi] VM_BIND MAP failed: handle={} VA={:#x} range={:#x} \
                             -- NV_STATUS={:#x}",
                            op.handle,
                            op.addr,
                            op.range,
                            status
                        );
                        Err(nv::EIO)
                    }
                }
            }
            nv::VM_BIND_OP_UNMAP => {
                // The real uAPI unmaps by VA RANGE -- the op carries no GEM
                // handle (Mesa's nvkmd_nouveau_va_free sends handle=0). The
                // old lookup required `gem_handle == op.handle`, which a
                // real client can never satisfy, so EVERY explicit unmap
                // returned ENOENT (the hardware log's "errno 2"), the
                // mapping stayed live in the shared VAS, and the next
                // device's fixed-VA reserve collided (0x51 -> EIO -> -13).
                // Match by overlap instead, and like Linux, unmapping a
                // range with nothing in it is a SUCCESS, not ENOENT --
                // Mesa's va_free unconditionally unmaps even reserve-only
                // VAs it never bound, and treats a refusal as "leak the VA".
                // Only the range asked for goes: a mapping the range cuts
                // through keeps its head and its tail (gpuvm's REMAP).
                self.split_vm_mappings(
                    device_instance,
                    ctx_idx,
                    owner_pid,
                    op.addr,
                    op.range,
                    &alloc::format!("VM_BIND UNMAP VA={:#x}+{:#x}", op.addr, op.range),
                    journal,
                );
                Ok(())
            }
            other => {
                log::warn!("[nouveau-uapi] VM_BIND: unknown op {:#x}", other);
                Err(nv::EINVAL)
            }
        }
    }
}
