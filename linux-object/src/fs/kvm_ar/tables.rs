//! What `/dev/kvm` on aarch64 and riscv64 answers out of plain tables: the
//! capabilities both architectures share and the size of a
//! `KVM_GET/SET_ONE_REG` register id.
//!
//! This is the part of the shim that needs no hypervisor, so it is compiled
//! on the host too (`fs::kvm_ar_tables`) and the tests below reach it; the
//! rest of `fs::kvm` wants `kernel_hal::vcpu`, which only the bare-metal
//! build has.

use crate::error::{LxError, LxResult};

/// The most vCPUs one VM may have (`KVM_CAP_NR_VCPUS`/`MAX_VCPUS`).
pub const MAX_VCPUS: usize = 64;

/// `KVM_CAP_*` both architectures answer, with `max_slots` memory slots a
/// VM (`kvm_common::MAX_SLOTS`); `None` for a capability only the
/// architecture can answer, which the caller asks it about.
pub fn check_extension(cap: usize, max_slots: usize) -> Option<usize> {
    Some(match cap {
        3 => 1,           // USER_MEMORY
        9 => MAX_VCPUS,   // NR_VCPUS
        10 => max_slots,  // NR_MEMSLOTS
        14 => 1,          // MP_STATE
        16 => 1,          // SYNC_MMU
        21 => 1,          // DESTROY_MEMORY_REGION_WORKS
        30 => 1,          // JOIN_MEMORY_REGIONS_WORKS
        36 => 1,          // IOEVENTFD
        40 => 1,          // INTERNAL_ERROR_DATA
        66 => MAX_VCPUS,  // MAX_VCPUS
        70 => 1,          // ONE_REG
        81 => 1,          // READONLY_MEM
        105 => 1,         // CHECK_EXTENSION_VM
        122 => 1,         // IOEVENTFD_ANY_LENGTH
        128 => MAX_VCPUS, // MAX_VCPU_ID
        136 => 1,         // IMMEDIATE_EXIT
        _ => return None,
    })
}

/// The bytes of the register a `struct kvm_one_reg` id names
/// (`KVM_REG_SIZE_MASK`, bits 52-55: a power of two from a byte up),
/// `EINVAL` for one wider than the 128 bits the widest register here has.
pub fn one_reg_size(id: u64) -> LxResult<usize> {
    let size = 1usize << ((id >> 52) & 0xf);
    if size > 16 {
        return Err(LxError::EINVAL);
    }
    Ok(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `KVM_REG_SIZE_U*`, as `linux/kvm.h` encodes them.
    const SIZE_U8: u64 = 0x0000 << 48;
    const SIZE_U32: u64 = 0x0020 << 48;
    const SIZE_U64: u64 = 0x0030 << 48;
    const SIZE_U128: u64 = 0x0040 << 48;
    const SIZE_U256: u64 = 0x0050 << 48;
    /// `KVM_REG_ARM64`, to show the rest of the id says nothing about size.
    const ARM64: u64 = 0x6000_0000_0000_0000;

    #[test]
    fn check_extension_answers_the_limits_under_their_own_caps() {
        // NR_VCPUS (9), MAX_VCPUS (66) and MAX_VCPU_ID (128) are the vCPU
        // limit; NR_MEMSLOTS (10) is the slot count the caller passes.
        assert_eq!(check_extension(9, 509), Some(MAX_VCPUS));
        assert_eq!(check_extension(66, 509), Some(MAX_VCPUS));
        assert_eq!(check_extension(128, 509), Some(MAX_VCPUS));
        assert_eq!(check_extension(10, 509), Some(509));
        assert_eq!(check_extension(10, 3), Some(3));
    }

    #[test]
    fn check_extension_leaves_what_is_the_architecture_s_to_answer() {
        // The interrupt controller is user space's here, so the irqchip
        // capabilities are NOT answered in common: IRQCHIP (0), IRQFD (32)
        // and SIGNAL_MSI (77) are the architecture's to answer (riscv64's
        // AIA does, aarch64's GIC does not), and so is anything unknown.
        for cap in [0, 32, 77, 121, 1000, usize::MAX] {
            assert_eq!(check_extension(cap, 509), None, "cap {}", cap);
        }
        // ONE_REG (70) is how user space reads a register here, and
        // IMMEDIATE_EXIT (136) how it leaves KVM_RUN: both in common.
        assert_eq!(check_extension(70, 509), Some(1));
        assert_eq!(check_extension(136, 509), Some(1));
    }

    #[test]
    fn one_reg_size_is_the_power_of_two_in_the_id() {
        assert_eq!(one_reg_size(ARM64 | SIZE_U8).unwrap(), 1);
        assert_eq!(one_reg_size(ARM64 | SIZE_U32).unwrap(), 4);
        assert_eq!(one_reg_size(ARM64 | SIZE_U64).unwrap(), 8);
        assert_eq!(one_reg_size(ARM64 | SIZE_U128).unwrap(), 16);
        // The low half of the id names the register, not its size.
        assert_eq!(one_reg_size(ARM64 | SIZE_U64 | 0xffff_ffff).unwrap(), 8);
    }

    #[test]
    fn one_reg_size_refuses_a_register_wider_than_128_bits() {
        assert_eq!(one_reg_size(ARM64 | SIZE_U256), Err(LxError::EINVAL));
        // 1 << 15, the widest the field can say.
        assert_eq!(one_reg_size(ARM64 | (0xf << 52)), Err(LxError::EINVAL));
    }
}
