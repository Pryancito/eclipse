//! The per-process knobs of the address space: `/proc/<pid>/coredump_filter`,
//! the attributes of its ranges ([`super::vm_attrs`]) and the lookups of
//! its two futex tables.

use super::*;

/// `/proc/<pid>/coredump_filter`: which mappings a core dump would hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoredumpFilter(pub u32);

impl CoredumpFilter {
    /// `MMF_DUMP_FILTER_MASK`: the nine bits the file holds.
    pub const MASK: u32 = 0x1ff;
}

impl Default for CoredumpFilter {
    /// `MMF_DUMP_FILTER_DEFAULT`: anonymous private and shared, ELF headers
    /// and private huge pages (`0x33`), what `CONFIG_CORE_DUMP_DEFAULT_ELF_HEADERS`
    /// kernels start every process with.
    fn default() -> Self {
        Self(0x33)
    }
}

impl LinuxProcess {
    /// Get futex object.
    ///
    /// Returns `None` if `uaddr` is null or not aligned for an `AtomicI32`;
    /// dereferencing such an address would otherwise fault or be undefined
    /// behaviour.
    #[allow(unsafe_code)]
    pub fn get_futex(&self, uaddr: VirtAddr) -> Option<Arc<Futex>> {
        self.futex_in(&self.live_mm()?.futexes, uaddr)
    }

    /// The futex a shared-kind operation (no `FUTEX_PRIVATE_FLAG`) reaches
    /// on a word in this process's private memory. Linux keys it by the
    /// address space and the address too, but marked shared
    /// (`FUT_OFF_MMSHARED`), so a private wake never finds a shared waiter
    /// on the same word, nor the other way round: it is a table of its own.
    pub fn get_shared_kind_futex(&self, uaddr: VirtAddr) -> Option<Arc<Futex>> {
        self.futex_in(&self.live_mm()?.shared_kind_futexes, uaddr)
    }

    /// [`Self::get_shared_kind_futex`] when `shared`, else
    /// [`Self::get_futex`].
    pub fn get_futex_of_kind(&self, uaddr: VirtAddr, shared: bool) -> Option<Arc<Futex>> {
        if shared {
            self.get_shared_kind_futex(uaddr)
        } else {
            self.get_futex(uaddr)
        }
    }

    fn futex_in(&self, table: &Mutex<FutexTable>, uaddr: VirtAddr) -> Option<Arc<Futex>> {
        if uaddr == 0 || !uaddr.is_multiple_of(core::mem::align_of::<AtomicI32>()) {
            return None;
        }
        // The table's sweep hands its victims out rather than dropping them in
        // place, so they go with the futex lock released: see
        // `FutexTable::get_or_create`.
        let mut swept = Vec::new();
        let futex = table.lock().get_or_create(
            uaddr,
            // By address: no `&'static` reference to a user word, which the
            // user can unmap at any time (see `Futex::new_at`).
            || Futex::new_at(uaddr),
            &mut swept,
        );
        drop(swept);
        Some(futex)
    }

    /// `/proc/<pid>/coredump_filter`'s value.
    pub fn coredump_filter(&self) -> u32 {
        self.inner.lock().coredump_filter.0
    }

    /// Set it, cut to the bits it holds (`proc_coredump_filter_write`).
    pub fn set_coredump_filter(&self, value: u32) {
        self.inner.lock().coredump_filter = CoredumpFilter(value & CoredumpFilter::MASK);
    }

    /// Read or change the locks and policies of its ranges.
    pub fn with_mm_attrs<R>(&self, f: impl FnOnce(&mut vm_attrs::MmAttrs) -> R) -> R {
        f(&mut self.inner.lock().mm_attrs)
    }
}
