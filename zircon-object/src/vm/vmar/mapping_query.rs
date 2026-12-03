//! What a mapping says about itself to code outside the VMAR.
//!
//! In a file of its own because `vmar.rs` sits at its size ceiling.

use super::*;

impl VmMapping {
    /// The VMO this mapping covers. Used by `msync` to write back shared
    /// file-backed objects without walking internal VMAR state again.
    pub fn vmo(&self) -> &Arc<VmObject> {
        &self.vmo
    }

    /// The most this mapping may ever be given: `mprotect` can raise the
    /// pages up to these flags and no further. Linux keeps the same thing
    /// as a VMA's `VM_MAY*` bits; a mapping whose ceiling holds `WRITE` is
    /// one Linux counts in `i_mmap_writable` (`VM_SHARED | VM_MAYWRITE`)
    /// when its object is a shared file cache.
    pub fn permissions(&self) -> MMUFlags {
        self.permissions
    }
}
