//! What `/dev/kvm` (x86_64) answers out of plain tables: the capabilities
//! of [`check_extension`] and the GSI routing of the in-kernel irqchips.
//!
//! This is the part of the shim that needs no hypervisor, so it is compiled
//! on the host too (`fs::kvm_tables`) and the tests below reach it; the rest
//! of `fs::kvm` wants `kernel_hal::vcpu`, which only the bare-metal build
//! has.

use crate::error::{LxError, LxResult};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

/// The most vCPUs one VM may have (`KVM_CAP_NR_VCPUS`/`MAX_VCPUS`).
pub const MAX_VCPUS: usize = 64;

/// GSIs a routing table may name (`KVM_MAX_IRQ_ROUTES`).
pub const MAX_ROUTES: usize = 4096;

/// Machine-check banks a guest may have (`KVM_MAX_MCE_BANKS`).
const MCE_BANKS: u64 = 32;

/// `MCG_CTL_P | MCG_SER_P`: what `KVM_X86_SETUP_MCE` accepts beyond the
/// bank count, as KVM.
const MCE_CAP_SUPPORTED: u64 = (1 << 8) | (1 << 24);

/// `KVM_X86_GET_MCE_CAP_SUPPORTED`: the `IA32_MCG_CAP` a guest may be
/// given.
pub fn mce_cap_supported() -> u64 {
    MCE_CAP_SUPPORTED | MCE_BANKS
}

/// Whether `KVM_X86_SETUP_MCE` takes this `IA32_MCG_CAP`: at least one
/// bank, no more than there are, and nothing but the features above
/// ([`mce_cap_supported`] reports them).
pub fn mce_cap_ok(cap: u64) -> bool {
    let banks = cap & 0xff;
    banks != 0 && banks <= MCE_BANKS && cap & !(MCE_CAP_SUPPORTED | 0xff) == 0
}

/// `KVM_CAP_*` this kernel answers yes to (and with what); `max_slots` is
/// how many memory slots a VM may have (`kvm_common::MAX_SLOTS`, which the
/// architectures share).
///
/// Both in-kernel irqchips are there: the full one (`KVM_CREATE_IRQCHIP`,
/// QEMU's default `kernel-irqchip=on`: local APICs, PICs, IOAPIC and PIT)
/// and the split one (`KVM_ENABLE_CAP(KVM_CAP_SPLIT_IRQCHIP)`,
/// `kernel-irqchip=split`: only the local APICs). QEMU's
/// `kernel-irqchip=off` is refused by QEMU itself ("KVM does not support
/// userspace APIC").
pub fn check_extension(cap: usize, max_slots: usize) -> usize {
    match cap {
        0 => 1,                   // IRQCHIP
        3 => 1,                   // USER_MEMORY
        4 => 1,                   // SET_TSS_ADDR
        7 => 1,                   // EXT_CPUID
        9 => MAX_VCPUS,           // NR_VCPUS
        10 => max_slots,          // NR_MEMSLOTS
        14 => 1,                  // MP_STATE
        21 => 1,                  // DESTROY_MEMORY_REGION_WORKS
        25 => MAX_ROUTES,         // IRQ_ROUTING (how many GSIs)
        32 => 1,                  // IRQFD
        33 => 1,                  // PIT2
        35 => 1,                  // PIT_STATE2
        24 => 1,                  // REINJECT_CONTROL
        30 => 1,                  // JOIN_MEMORY_REGIONS_WORKS
        31 => MCE_BANKS as usize, // MCE
        36 => 1,                  // IOEVENTFD
        37 => 1,                  // SET_IDENTITY_MAP_ADDR
        39 => 1,                  // ADJUST_CLOCK
        40 => 1,                  // INTERNAL_ERROR_DATA
        41 => 1,                  // VCPU_EVENTS
        50 => 1,                  // DEBUGREGS
        51 => 1,                  // X86_ROBUST_SINGLESTEP
        55 => 1,                  // XSAVE
        56 => 1,                  // XCRS
        61 => 1,                  // GET_TSC_KHZ
        66 => MAX_VCPUS,          // MAX_VCPUS
        77 => 1,                  // SIGNAL_MSI
        81 => 1,                  // READONLY_MEM
        121 => 1,                 // SPLIT_IRQCHIP
        122 => 1,                 // IOEVENTFD_ANY_LENGTH
        // Hyper-V: the SynIC (SYNIC2: pages not zeroed when enabled) and
        // its timers, the reference TSC page, VP index set by user space,
        // HvSignalEvent through eventfds, and the CPUID leaves of it all
        // (from the vCPU and from /dev/kvm).
        44 => 1,  // HYPERV
        96 => 1,  // HYPERV_TIME
        123 => 1, // HYPERV_SYNIC
        148 => 1, // HYPERV_SYNIC2
        149 => 1, // HYPERV_VP_INDEX
        154 => 1, // HYPERV_EVENTFD
        167 => 1, // HYPERV_CPUID
        191 => 1, // SYS_HYPERV_CPUID
        _ => 0,
    }
}

/// One destination of a GSI (`struct kvm_irq_routing_entry`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// `KVM_IRQ_ROUTING_MSI`: address, data.
    Msi(u64, u32),
    /// `KVM_IRQ_ROUTING_IRQCHIP` to a PIC pin (0-15).
    Pic(u8),
    /// `KVM_IRQ_ROUTING_IRQCHIP` to an IOAPIC pin.
    Ioapic(u8),
    /// `KVM_IRQ_ROUTING_HV_SINT`: a SynIC's SINT (VP index, SINT).
    HvSint(u32, u8),
}

/// KVM's routing after `KVM_CREATE_IRQCHIP`: GSI n to PIC pin n (below 16)
/// and to IOAPIC pin n.
pub fn default_routes() -> BTreeMap<u32, Vec<Route>> {
    (0..crate::fs::x86_irqchip::IOAPIC_PINS as u32)
        .map(|g| {
            let mut r = Vec::new();
            if g < 16 {
                r.push(Route::Pic(g as u8));
            }
            r.push(Route::Ioapic(g as u8));
            (g, r)
        })
        .collect()
}

/// `KVM_SET_GSI_ROUTING`'s entries: 12 words (48 bytes) each, as `struct
/// kvm_irq_routing_entry` has them -- gsi, type, flags, pad, then for an
/// MSI address_lo, address_hi, data, and for an irqchip the chip and its
/// pin.
///
/// `full` is whether `KVM_CREATE_IRQCHIP` was done: with a split irqchip
/// the PICs and the IOAPIC are user space's, so its routes to them say
/// nothing to this kernel and are dropped.
pub fn parse_routes(words: &[u32], full: bool) -> LxResult<BTreeMap<u32, Vec<Route>>> {
    let mut routes: BTreeMap<u32, Vec<Route>> = BTreeMap::new();
    for e in words.chunks(12) {
        let (gsi, ty) = (e[0], e[1]);
        if gsi as usize >= MAX_ROUTES {
            return Err(LxError::EINVAL);
        }
        let route = match ty {
            // KVM_IRQ_ROUTING_IRQCHIP: irqchip (0 master PIC, 1 slave,
            // 2 IOAPIC), pin.
            1 if !full => continue,
            1 => match (e[4], e[5]) {
                (0, p) if p < 8 => Route::Pic(p as u8),
                (1, p) if p < 8 => Route::Pic(p as u8 + 8),
                (2, p) if (p as usize) < crate::fs::x86_irqchip::IOAPIC_PINS => {
                    Route::Ioapic(p as u8)
                }
                _ => return Err(LxError::EINVAL),
            },
            // KVM_IRQ_ROUTING_MSI: address_lo, address_hi, data.
            2 => Route::Msi(e[4] as u64 | (e[5] as u64) << 32, e[6]),
            // KVM_IRQ_ROUTING_HV_SINT: vcpu (its VP index), sint.
            4 if e[5] < 16 => Route::HvSint(e[4], e[5] as u8),
            _ => return Err(LxError::EINVAL),
        };
        routes.entry(gsi).or_default().push(route);
    }
    Ok(routes)
}

/// Whether the EOI of `vector` must go out to user space
/// (`KVM_EXIT_IOAPIC_EOI`): with a split irqchip the IOAPIC is user
/// space's, and a level-triggered route of one of its `pins` pins -- an MSI
/// with the remote-IRR bit (15) of its data set -- has to be re-checked
/// there.
pub fn eoi_to_user(routes: &BTreeMap<u32, Vec<Route>>, pins: u32, vector: u8) -> bool {
    routes.range(..pins).any(|(_, r)| {
        r.iter().any(|r| match *r {
            Route::Msi(_, d) => d & (1 << 15) != 0 && d as u8 == vector,
            _ => false,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::x86_irqchip::IOAPIC_PINS;

    /// One `struct kvm_irq_routing_entry` of 12 words.
    fn entry(gsi: u32, ty: u32, body: [u32; 3]) -> [u32; 12] {
        let mut e = [0u32; 12];
        e[0] = gsi;
        e[1] = ty;
        e[4] = body[0];
        e[5] = body[1];
        e[6] = body[2];
        e
    }

    fn words(entries: &[[u32; 12]]) -> Vec<u32> {
        entries.iter().flatten().copied().collect()
    }

    #[test]
    fn check_extension_answers_the_limits_under_their_own_caps() {
        // NR_VCPUS (9) and MAX_VCPUS (66) are the vCPU limit, NR_MEMSLOTS
        // (10) the slot count the caller passes, IRQ_ROUTING (25) the GSIs
        // and MCE (31) the machine-check banks: five different numbers,
        // each under its own cap.
        assert_eq!(check_extension(9, 509), MAX_VCPUS);
        assert_eq!(check_extension(66, 509), MAX_VCPUS);
        assert_eq!(check_extension(10, 509), 509);
        assert_eq!(check_extension(10, 7), 7);
        assert_eq!(check_extension(25, 509), MAX_ROUTES);
        assert_eq!(check_extension(31, 509), MCE_BANKS as usize);
    }

    #[test]
    fn check_extension_says_no_to_what_this_kernel_has_not() {
        // Both irqchips are offered: IRQCHIP (0) and SPLIT_IRQCHIP (121).
        assert_eq!(check_extension(0, 509), 1);
        assert_eq!(check_extension(121, 509), 1);
        // And these are not: x2APIC (`KVM_CAP_X2APIC_API`, 129), the TSC
        // deadline timer (`KVM_CAP_TSC_DEADLINE_TIMER`, 72), nested VMX
        // (`KVM_CAP_NESTED_STATE`, 157), and anything beyond the table.
        for cap in [72, 129, 157, 200, usize::MAX] {
            assert_eq!(check_extension(cap, 509), 0, "cap {}", cap);
        }
    }

    #[test]
    fn the_reported_mce_cap_is_one_setup_mce_accepts() {
        let reported = mce_cap_supported();
        // 32 banks, MCG_CTL_P (bit 8) and MCG_SER_P (bit 24).
        assert_eq!(reported, 32 | (1 << 8) | (1 << 24));
        assert!(mce_cap_ok(reported));
    }

    #[test]
    fn setup_mce_wants_a_bank_count_this_kernel_has() {
        assert!(mce_cap_ok(1));
        assert!(mce_cap_ok(32));
        // No bank at all, and one bank more than there are.
        assert!(!mce_cap_ok(0));
        assert!(!mce_cap_ok(1 << 8));
        assert!(!mce_cap_ok(33));
    }

    #[test]
    fn setup_mce_refuses_features_this_kernel_has_not() {
        // MCG_CTL_P and MCG_SER_P, together or alone, with a bank count.
        assert!(mce_cap_ok(4 | (1 << 8)));
        assert!(mce_cap_ok(4 | (1 << 24)));
        // MCG_EXT_P (9), MCG_CMCI_P (10) and MCG_LMCE_P (27) are not
        // offered, so a guest may not be set up with them.
        for bit in [9, 10, 27, 63] {
            assert!(!mce_cap_ok(4 | (1u64 << bit)), "bit {}", bit);
        }
    }

    #[test]
    fn default_routes_give_the_low_gsis_both_chips() {
        let r = default_routes();
        assert_eq!(r.len(), IOAPIC_PINS);
        // Below 16 a GSI is a PIC pin and an IOAPIC pin, in that order.
        assert_eq!(r[&0], alloc::vec![Route::Pic(0), Route::Ioapic(0)]);
        assert_eq!(r[&15], alloc::vec![Route::Pic(15), Route::Ioapic(15)]);
        // From 16 up the PIC has no pin for it.
        assert_eq!(r[&16], alloc::vec![Route::Ioapic(16)]);
        assert_eq!(
            r[&(IOAPIC_PINS as u32 - 1)],
            alloc::vec![Route::Ioapic(IOAPIC_PINS as u8 - 1)]
        );
        // And nothing above the IOAPIC's last pin.
        assert!(!r.contains_key(&(IOAPIC_PINS as u32)));
    }

    #[test]
    fn parse_routes_reads_an_msi_address_and_data() {
        let got = parse_routes(
            &words(&[entry(24, 2, [0xfee0_1000, 0xdead_beef, 0x4030])]),
            false,
        )
        .unwrap();
        // address_lo is the low half and address_hi the high half.
        assert_eq!(
            got[&24],
            alloc::vec![Route::Msi(0xdead_beef_fee0_1000, 0x4030)]
        );
    }

    #[test]
    fn parse_routes_maps_the_slave_pic_pins_above_the_master() {
        let got = parse_routes(
            &words(&[
                entry(3, 1, [0, 3, 0]),
                entry(9, 1, [1, 1, 0]),
                entry(20, 1, [2, 20, 0]),
            ]),
            true,
        )
        .unwrap();
        assert_eq!(got[&3], alloc::vec![Route::Pic(3)]);
        // Chip 1 is the slave: its pin 1 is PIC pin 9.
        assert_eq!(got[&9], alloc::vec![Route::Pic(9)]);
        assert_eq!(got[&20], alloc::vec![Route::Ioapic(20)]);
    }

    #[test]
    fn parse_routes_refuses_a_pin_the_chip_has_not() {
        // Eight pins a PIC, IOAPIC_PINS the IOAPIC.
        for e in [
            entry(3, 1, [0, 8, 0]),
            entry(3, 1, [1, 8, 0]),
            entry(3, 1, [2, IOAPIC_PINS as u32, 0]),
            // Chip 3 is no chip, and type 3 is no type.
            entry(3, 1, [3, 0, 0]),
            entry(3, 3, [0, 0, 0]),
        ] {
            assert_eq!(parse_routes(&words(&[e]), true), Err(LxError::EINVAL));
        }
        // A GSI above the table is refused whatever it routes to.
        assert_eq!(
            parse_routes(&words(&[entry(MAX_ROUTES as u32, 2, [0, 0, 0])]), true),
            Err(LxError::EINVAL)
        );
        assert!(parse_routes(&words(&[entry(MAX_ROUTES as u32 - 1, 2, [0, 0, 0])]), true).is_ok());
    }

    #[test]
    fn parse_routes_drops_chip_routes_of_a_split_irqchip() {
        let w = words(&[entry(5, 1, [0, 5, 0]), entry(5, 2, [0xfee0_0000, 0, 0x21])]);
        // Split: the PICs and the IOAPIC are user space's, the MSI is ours.
        let split = parse_routes(&w, false).unwrap();
        assert_eq!(split[&5], alloc::vec![Route::Msi(0xfee0_0000, 0x21)]);
        // Full: both, in the order the caller gave them.
        let full = parse_routes(&w, true).unwrap();
        assert_eq!(
            full[&5],
            alloc::vec![Route::Pic(5), Route::Msi(0xfee0_0000, 0x21)]
        );
    }

    #[test]
    fn parse_routes_reads_a_hyperv_sint_route() {
        let got = parse_routes(&words(&[entry(30, 4, [1, 9, 0])]), true).unwrap();
        assert_eq!(got[&30], alloc::vec![Route::HvSint(1, 9)]);
        // There are 16 SINTs.
        assert!(parse_routes(&words(&[entry(30, 4, [1, 16, 0])]), true).is_err());
    }

    #[test]
    fn parse_routes_of_no_entries_is_an_empty_table() {
        assert!(parse_routes(&[], true).unwrap().is_empty());
    }

    #[test]
    fn eoi_goes_to_user_space_only_for_a_level_msi_of_an_ioapic_pin() {
        let mut routes = BTreeMap::new();
        // GSI 7: level-triggered (bit 15), vector 0x31.
        routes.insert(7, alloc::vec![Route::Msi(0xfee0_0000, 0x8031)]);
        assert!(eoi_to_user(&routes, 24, 0x31));
        // Another vector of the same route is not it.
        assert!(!eoi_to_user(&routes, 24, 0x32));
        // Only the pins user space's IOAPIC has: GSI 7 is not below 7.
        assert!(!eoi_to_user(&routes, 7, 0x31));
        assert!(eoi_to_user(&routes, 8, 0x31));
        // An edge-triggered MSI of the same vector needs no EOI exit.
        routes.insert(7, alloc::vec![Route::Msi(0xfee0_0000, 0x0031)]);
        assert!(!eoi_to_user(&routes, 24, 0x31));
        // Neither does a chip route (the chips are user space's here).
        routes.insert(7, alloc::vec![Route::Pic(7), Route::Ioapic(7)]);
        assert!(!eoi_to_user(&routes, 24, 0x31));
        // No route at all: nothing to tell user space about.
        assert!(!eoi_to_user(&BTreeMap::new(), 24, 0x31));
    }
}
