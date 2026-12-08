use {
    crate::{object::*, vm::VmAddressRegion},
    alloc::sync::Arc,
    kernel_hal::stage2::{GuestPageTable, GuestTlb},
    kernel_hal::{vm::GenericPageTable, MMUFlags, PhysAddr},
};

/// A virtual machine's physical address space. See [`super`].
pub struct Guest {
    base: KObjectBase,
    _counter: CountHelper,
    vmar: Arc<VmAddressRegion>,
    tlb: Arc<GuestTlb>,
    root: PhysAddr,
}

impl_kobject!(Guest);
define_count_helper!(Guest);

impl Guest {
    /// A guest with no memory, or `NOT_SUPPORTED` on a machine without
    /// hardware virtualization (or with `kvm=off`).
    pub fn new() -> ZxResult<Arc<Self>> {
        let format = kernel_hal::virt::stage2_format().ok_or(ZxError::NOT_SUPPORTED)?;
        let table = GuestPageTable::new(format).ok_or(ZxError::NO_MEMORY)?;
        let tlb = table.tlb();
        let root = table.table_phys();
        let vmar = VmAddressRegion::new_guest(table, format.limit());
        Ok(Arc::new(Guest {
            base: KObjectBase::new(),
            _counter: CountHelper::new(),
            vmar,
            tlb,
            root,
        }))
    }

    /// The guest's physical address space: guest-physical address 0 is
    /// offset 0. Map the VMOs that back its RAM here.
    pub fn vmar(&self) -> Arc<VmAddressRegion> {
        self.vmar.clone()
    }

    /// The guest TLB the vCPUs enter and leave by.
    pub fn tlb(&self) -> &GuestTlb {
        &self.tlb
    }

    /// The second-stage table's root, for the vCPUs.
    pub fn root(&self) -> PhysAddr {
        self.root
    }

    /// A second-stage fault at `gpa`: commit the page of the VMO mapped
    /// there and map it, as a process's page fault does. `NOT_FOUND` when
    /// nothing is mapped there (an MMIO access, for the vCPU to hand to user
    /// space), `ACCESS_DENIED` when the mapping does not allow `access`.
    pub fn handle_fault(&self, gpa: usize, access: MMUFlags) -> ZxResult {
        self.vmar.handle_page_fault(gpa, access)
    }
}
