use crate::{
    platform::{
        interrupt::{
            Apic, InterruptModel, InterruptSourceOverride, IoApic, LocalInterruptLine, NmiLine, NmiProcessor,
            NmiSource, Polarity, TriggerMode,
        },
        Processor, ProcessorInfo, ProcessorState,
    },
    sdt::SdtHeader,
    AcpiError, AcpiTable,
};
use alloc::vec::Vec;
use bit_field::BitField;
use core::{marker::PhantomData, mem};

#[derive(Debug)]
pub enum MadtError {
    UnexpectedEntry,
    InterruptOverrideEntryHasInvalidBus,
    InvalidLocalNmiLine,
    MpsIntiInvalidPolarity,
    MpsIntiInvalidTriggerMode,
}

/// Represents the MADT - this contains the MADT header fields. You can then iterate over a `Madt`
/// to read each entry from it.
///
/// In modern versions of ACPI, the MADT can detail one of four interrupt models:
///     * The ancient dual-i8259 legacy PIC model
///     * The Advanced Programmable Interrupt Controller (APIC) model
///     * The Streamlined Advanced Programmable Interrupt Controller (SAPIC) model (for Itanium systems)
///     * The Generic Interrupt Controller (GIC) model (for ARM systems)
#[repr(C, packed)]
pub struct Madt {
    header: SdtHeader,
    local_apic_address: u32,
    flags: u32,
}

impl AcpiTable for Madt {
    fn header(&self) -> &SdtHeader {
        &self.header
    }
}

impl Madt {
    pub fn parse_interrupt_model(&self) -> Result<(InterruptModel, Option<ProcessorInfo>), AcpiError> {
        /*
         * We first do a pass through the MADT to determine which interrupt model is being used.
         *
         * Eclipse: any APIC-family entry anywhere in the table means the APIC model. Upstream
         * returned on the FIRST entry and hit `unimplemented!()` (a kernel panic at boot) when that
         * one happened to be an IO SAPIC, local SAPIC, platform interrupt source or GIC entry --
         * none of which this kernel can use, and none of which should cost the boot.
         */
        let is_apic = self.entries().any(|entry| {
            matches!(
                entry,
                MadtEntry::LocalApic(_)
                    | MadtEntry::LocalX2Apic(_)
                    | MadtEntry::IoApic(_)
                    | MadtEntry::InterruptSourceOverride(_)
                    | MadtEntry::NmiSource(_)
                    | MadtEntry::LocalApicNmi(_)
                    | MadtEntry::X2ApicNmi(_)
                    | MadtEntry::LocalApicAddressOverride(_)
            )
        });
        if is_apic {
            return self.parse_apic_model();
        }

        Ok((InterruptModel::Unknown, None))
    }

    fn parse_apic_model(&self) -> Result<(InterruptModel, Option<ProcessorInfo>), AcpiError> {
        let mut local_apic_address = self.local_apic_address as u64;
        let mut io_apic_count = 0;
        let mut iso_count = 0;
        let mut nmi_source_count = 0;
        let mut local_nmi_line_count = 0;
        let mut processor_count = 0usize;

        // Do a pass over the entries so we know how much space we should reserve in the vectors
        for entry in self.entries() {
            match entry {
                MadtEntry::IoApic(_) => io_apic_count += 1,
                MadtEntry::InterruptSourceOverride(_) => iso_count += 1,
                MadtEntry::NmiSource(_) => nmi_source_count += 1,
                MadtEntry::LocalApicNmi(_) | MadtEntry::X2ApicNmi(_) => local_nmi_line_count += 1,
                MadtEntry::LocalApic(_) | MadtEntry::LocalX2Apic(_) => processor_count += 1,
                _ => (),
            }
        }

        let mut io_apics = Vec::with_capacity(io_apic_count);
        let mut interrupt_source_overrides = Vec::with_capacity(iso_count);
        let mut nmi_sources = Vec::with_capacity(nmi_source_count);
        let mut local_apic_nmi_lines = Vec::with_capacity(local_nmi_line_count);
        let mut boot_processor = None;
        let mut application_processors = Vec::with_capacity(processor_count.saturating_sub(1)); // Subtract one for the BSP

        /*
         * Eclipse: the first ENABLED processor is taken as the BSP. Upstream took the first entry
         * whatever its flags, so a disabled entry listed first became the "BSP" and the real one
         * was demoted to an AP. The MADT cannot say which CPU is the BSP (the ACPI spec only asks
         * firmware to list it first); a caller that can read its own APIC id should treat
         * `boot_processor` and `application_processors` as one list and pick the BSP by id.
         */
        let mut add_processor = |processor_uid: u32, local_apic_id: u32, flags: u32| {
            let is_disabled = !flags.get_bit(0);
            let is_ap = is_disabled || boot_processor.is_some();
            let state = match (is_ap, is_disabled) {
                (_, true) => ProcessorState::Disabled,
                (true, false) => ProcessorState::WaitingForSipi,
                (false, false) => ProcessorState::Running,
            };
            let processor = Processor { processor_uid, local_apic_id, state, is_ap };
            if is_ap {
                application_processors.push(processor);
            } else {
                boot_processor = Some(processor);
            }
        };

        for entry in self.entries() {
            match entry {
                MadtEntry::LocalApic(entry) => {
                    add_processor(entry.processor_id as u32, entry.apic_id as u32, entry.flags)
                }

                MadtEntry::LocalX2Apic(entry) => add_processor(entry.processor_uid, entry.x2apic_id, entry.flags),

                MadtEntry::IoApic(entry) => {
                    io_apics.push(IoApic {
                        id: entry.io_apic_id,
                        address: entry.io_apic_address,
                        global_system_interrupt_base: entry.global_system_interrupt_base,
                    });
                }

                /*
                 * Eclipse: the entries below used to fail the whole parse when one of them was
                 * malformed, and with it every I/O APIC and every AP. A firmware bug in one
                 * override or NMI line now costs that entry alone.
                 */
                MadtEntry::InterruptSourceOverride(entry) => {
                    if entry.bus != 0 {
                        log::warn!("MADT: skipping interrupt source override on bus {}", entry.bus);
                        continue;
                    }

                    let Ok((polarity, trigger_mode)) = parse_mps_inti_flags(entry.flags) else {
                        log::warn!("MADT: skipping interrupt source override with bad flags");
                        continue;
                    };

                    interrupt_source_overrides.push(InterruptSourceOverride {
                        isa_source: entry.irq,
                        global_system_interrupt: entry.global_system_interrupt,
                        polarity,
                        trigger_mode,
                    });
                }

                MadtEntry::NmiSource(entry) => {
                    let Ok((polarity, trigger_mode)) = parse_mps_inti_flags(entry.flags) else {
                        log::warn!("MADT: skipping NMI source with bad flags");
                        continue;
                    };

                    nmi_sources.push(NmiSource {
                        global_system_interrupt: entry.global_system_interrupt,
                        polarity,
                        trigger_mode,
                    });
                }

                MadtEntry::LocalApicNmi(entry) => {
                    let Some(line) = local_interrupt_line(entry.nmi_line) else {
                        log::warn!("MADT: skipping local APIC NMI on LINT{}", entry.nmi_line);
                        continue;
                    };
                    local_apic_nmi_lines.push(NmiLine {
                        processor: if entry.processor_id == 0xff {
                            NmiProcessor::All
                        } else {
                            NmiProcessor::ProcessorUid(entry.processor_id as u32)
                        },
                        line,
                    })
                }

                MadtEntry::X2ApicNmi(entry) => {
                    let Some(line) = local_interrupt_line(entry.nmi_line) else {
                        log::warn!("MADT: skipping x2APIC NMI on LINT{}", entry.nmi_line);
                        continue;
                    };
                    local_apic_nmi_lines.push(NmiLine {
                        processor: if entry.processor_uid == 0xffffffff {
                            NmiProcessor::All
                        } else {
                            NmiProcessor::ProcessorUid(entry.processor_uid)
                        },
                        line,
                    })
                }

                MadtEntry::LocalApicAddressOverride(entry) => {
                    local_apic_address = entry.local_apic_address;
                }

                /*
                 * Eclipse: entry types this model has no use for (SAPIC, GIC, multiprocessor
                 * wakeup...) are skipped. Upstream returned `UnexpectedEntry` for them, and with
                 * it no I/O APICs and no APs: a machine whose MADT carries an ACPI 6.4 MP wakeup
                 * structure (type 0x10) booted on one core with no PCI interrupts.
                 */
                _ => {}
            }
        }

        // Eclipse: no enabled processor at all is "no processor info", not an `unwrap` panic.
        let processor_info =
            boot_processor.map(|boot_processor| ProcessorInfo { boot_processor, application_processors });

        Ok((
            InterruptModel::Apic(Apic {
                local_apic_address,
                io_apics,
                local_apic_nmi_lines,
                interrupt_source_overrides,
                nmi_sources,
                also_has_legacy_pics: self.supports_8259(),
            }),
            processor_info,
        ))
    }

    pub fn entries(&self) -> MadtEntryIter<'_> {
        MadtEntryIter {
            pointer: unsafe { (self as *const Madt as *const u8).add(mem::size_of::<Madt>()) },
            // Eclipse: saturating, so a header shorter than the fixed fields is an empty table and
            // not a `u32` underflow into four gigabytes of "entries".
            remaining_length: { self.header.length }.saturating_sub(mem::size_of::<Madt>() as u32),
            _phantom: PhantomData,
        }
    }

    pub fn supports_8259(&self) -> bool {
        { self.flags }.get_bit(0)
    }
}

/// The LINT pin an NMI entry names, or `None` for a value the spec does not define.
fn local_interrupt_line(nmi_line: u8) -> Option<LocalInterruptLine> {
    match nmi_line {
        0 => Some(LocalInterruptLine::Lint0),
        1 => Some(LocalInterruptLine::Lint1),
        _ => None,
    }
}

pub struct MadtEntryIter<'a> {
    pointer: *const u8,
    /*
     * The iterator can only have at most `u32::MAX` remaining bytes, because the length of the
     * whole SDT can only be at most `u32::MAX`.
     */
    remaining_length: u32,
    _phantom: PhantomData<&'a ()>,
}

pub enum MadtEntry<'a> {
    LocalApic(&'a LocalApicEntry),
    IoApic(&'a IoApicEntry),
    InterruptSourceOverride(&'a InterruptSourceOverrideEntry),
    NmiSource(&'a NmiSourceEntry),
    LocalApicNmi(&'a LocalApicNmiEntry),
    LocalApicAddressOverride(&'a LocalApicAddressOverrideEntry),
    IoSapic(&'a IoSapicEntry),
    LocalSapic(&'a LocalSapicEntry),
    PlatformInterruptSource(&'a PlatformInterruptSourceEntry),
    LocalX2Apic(&'a LocalX2ApicEntry),
    X2ApicNmi(&'a X2ApicNmiEntry),
    Gicc(&'a GiccEntry),
    Gicd(&'a GicdEntry),
    GicMsiFrame(&'a GicMsiFrameEntry),
    GicRedistributor(&'a GicRedistributorEntry),
    GicInterruptTranslationService(&'a GicInterruptTranslationServiceEntry),
    MultiprocessorWakeup(&'a MultiprocessorWakeupEntry),
}

impl<'a> Iterator for MadtEntryIter<'a> {
    type Item = MadtEntry<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        while self.remaining_length >= mem::size_of::<EntryHeader>() as u32 {
            let entry_pointer = self.pointer;
            let header = unsafe { *(self.pointer as *const EntryHeader) };
            let length = header.length as u32;

            /*
             * Eclipse: an entry shorter than its own header, or one that runs past the end of the
             * table, ends the walk. Upstream advanced by `length` unconditionally: a zero-length
             * entry never advanced and hung the boot in this loop forever, and a length past the
             * end underflowed `remaining_length` into a walk off the mapped table.
             */
            if length < mem::size_of::<EntryHeader>() as u32 || length > self.remaining_length {
                log::warn!(
                    "MADT: entry type {:#x} has length {} with {} bytes left; ignoring the rest of the table",
                    header.entry_type,
                    length,
                    self.remaining_length
                );
                self.remaining_length = 0;
                return None;
            }

            self.pointer = unsafe { self.pointer.add(length as usize) };
            self.remaining_length -= length;

            macro_rules! construct_entry {
                ($entry_type:expr,
                 $entry_pointer:expr,
                 $(($value:expr => $variant:path as $type:ty)),*
                ) => {
                    match $entry_type {
                        $(
                            /*
                             * Eclipse: only an entry long enough for the structure it is read as.
                             * A truncated one (an older revision of a structure that grew, or a
                             * corrupt length) is skipped rather than read past its end.
                             */
                            $value => {
                                if length as usize >= mem::size_of::<$type>() {
                                    return Some($variant(unsafe {
                                        &*($entry_pointer as *const $type)
                                    }));
                                }
                            }
                         )*

                        /*
                         * These entry types are reserved by the ACPI standard. We should skip them
                         * if they appear in a real MADT.
                         */
                        0x11..=0x7f => {}

                        /*
                         * These entry types are reserved for OEM use. Atm, we just skip them too.
                         * TODO: work out if we should ever do anything else here
                         */
                        0x80..=0xff => {}
                    }
                }
            }

            #[rustfmt::skip]
            construct_entry!(
                header.entry_type,
                entry_pointer,
                (0x0 => MadtEntry::LocalApic as LocalApicEntry),
                (0x1 => MadtEntry::IoApic as IoApicEntry),
                (0x2 => MadtEntry::InterruptSourceOverride as InterruptSourceOverrideEntry),
                (0x3 => MadtEntry::NmiSource as NmiSourceEntry),
                (0x4 => MadtEntry::LocalApicNmi as LocalApicNmiEntry),
                (0x5 => MadtEntry::LocalApicAddressOverride as LocalApicAddressOverrideEntry),
                (0x6 => MadtEntry::IoSapic as IoSapicEntry),
                (0x7 => MadtEntry::LocalSapic as LocalSapicEntry),
                (0x8 => MadtEntry::PlatformInterruptSource as PlatformInterruptSourceEntry),
                (0x9 => MadtEntry::LocalX2Apic as LocalX2ApicEntry),
                (0xa => MadtEntry::X2ApicNmi as X2ApicNmiEntry),
                (0xb => MadtEntry::Gicc as GiccEntry),
                (0xc => MadtEntry::Gicd as GicdEntry),
                (0xd => MadtEntry::GicMsiFrame as GicMsiFrameEntry),
                (0xe => MadtEntry::GicRedistributor as GicRedistributorEntry),
                (0xf => MadtEntry::GicInterruptTranslationService as GicInterruptTranslationServiceEntry),
                (0x10 => MadtEntry::MultiprocessorWakeup as MultiprocessorWakeupEntry)
            );
        }

        None
    }
}

#[derive(Clone, Copy)]
#[repr(C, packed)]
pub struct EntryHeader {
    entry_type: u8,
    length: u8,
}

#[repr(C, packed)]
pub struct LocalApicEntry {
    header: EntryHeader,
    processor_id: u8,
    apic_id: u8,
    flags: u32,
}

#[repr(C, packed)]
pub struct IoApicEntry {
    header: EntryHeader,
    io_apic_id: u8,
    _reserved: u8,
    io_apic_address: u32,
    global_system_interrupt_base: u32,
}

#[repr(C, packed)]
pub struct InterruptSourceOverrideEntry {
    header: EntryHeader,
    bus: u8, // 0 - ISA bus
    irq: u8, // This is bus-relative
    global_system_interrupt: u32,
    flags: u16,
}

#[repr(C, packed)]
pub struct NmiSourceEntry {
    header: EntryHeader,
    flags: u16,
    global_system_interrupt: u32,
}

#[repr(C, packed)]
pub struct LocalApicNmiEntry {
    header: EntryHeader,
    processor_id: u8,
    flags: u16,
    nmi_line: u8, // Describes which LINTn is the NMI connected to
}

#[repr(C, packed)]
pub struct LocalApicAddressOverrideEntry {
    header: EntryHeader,
    _reserved: u16,
    local_apic_address: u64,
}

/// If this entry is present, the system has an I/O SAPIC, which must be used instead of the I/O
/// APIC.
#[repr(C, packed)]
pub struct IoSapicEntry {
    header: EntryHeader,
    io_apic_id: u8,
    _reserved: u8,
    global_system_interrupt_base: u32,
    io_sapic_address: u64,
}

#[repr(C, packed)]
pub struct LocalSapicEntry {
    header: EntryHeader,
    processor_id: u8,
    local_sapic_id: u8,
    local_sapic_eid: u8,
    _reserved: [u8; 3],
    flags: u32,
    processor_uid: u32,

    /// This string can be used to associate this local SAPIC to a processor defined in the
    /// namespace when the `_UID` object is a string. It is a null-terminated ASCII string, and so
    /// this field will be `'\0'` if the string is not present, otherwise it extends from the
    /// address of this field.
    processor_uid_string: u8,
}

#[repr(C, packed)]
pub struct PlatformInterruptSourceEntry {
    header: EntryHeader,
    flags: u16,
    interrupt_type: u8,
    processor_id: u8,
    processor_eid: u8,
    io_sapic_vector: u8,
    global_system_interrupt: u32,
    platform_interrupt_source_flags: u32,
}

#[repr(C, packed)]
pub struct LocalX2ApicEntry {
    header: EntryHeader,
    _reserved: u16,
    x2apic_id: u32,
    flags: u32,
    processor_uid: u32,
}

#[repr(C, packed)]
pub struct X2ApicNmiEntry {
    header: EntryHeader,
    flags: u16,
    processor_uid: u32,
    nmi_line: u8,
    _reserved: [u8; 3],
}

/// This field will appear for ARM processors that support ACPI and use the Generic Interrupt
/// Controller. In the GICC interrupt model, each logical process has a Processor Device object in
/// the namespace, and uses this structure to convey its GIC information.
#[repr(C, packed)]
pub struct GiccEntry {
    header: EntryHeader,
    _reserved1: u16,
    cpu_interface_number: u32,
    processor_uid: u32,
    flags: u32,
    parking_protocol_version: u32,
    performance_interrupt_gsiv: u32,
    parked_address: u64,
    gic_registers_address: u64,
    gic_control_block_address: u64,
    vgic_maintenance_interrupt: u32,
    gicr_base_address: u64,
    mpidr: u64,
    processor_power_efficiency_class: u8,
    _reserved2: [u8; 3],
}

#[repr(C, packed)]
pub struct GicdEntry {
    header: EntryHeader,
    _reserved1: u16,
    gic_id: u32,
    physical_base_address: u64,
    system_vector_base: u32,

    /// The GIC version
    ///     0x00: Fall back to hardware discovery
    ///     0x01: GICv1
    ///     0x02: GICv2
    ///     0x03: GICv3
    ///     0x04: GICv4
    ///     0x05-0xff: Reserved for future use
    gic_version: u8,
    _reserved2: [u8; 3],
}

#[repr(C, packed)]
pub struct GicMsiFrameEntry {
    header: EntryHeader,
    _reserved: u16,
    frame_id: u32,
    physical_base_address: u64,
    flags: u32,
    spi_count: u16,
    spi_base: u16,
}

#[repr(C, packed)]
pub struct GicRedistributorEntry {
    header: EntryHeader,
    _reserved: u16,
    discovery_range_base_address: u64,
    discovery_range_length: u32,
}

#[repr(C, packed)]
pub struct GicInterruptTranslationServiceEntry {
    header: EntryHeader,
    _reserved1: u16,
    id: u32,
    physical_base_address: u64,
    _reserved2: u32,
}

#[repr(C, packed)]
pub struct MultiprocessorWakeupEntry {
    header: EntryHeader,
    mailbox_version: u16,
    _reserved: u32,
    mailbox_address: u64,
}

fn parse_mps_inti_flags(flags: u16) -> Result<(Polarity, TriggerMode), AcpiError> {
    let polarity = match flags.get_bits(0..2) {
        0b00 => Polarity::SameAsBus,
        0b01 => Polarity::ActiveHigh,
        0b11 => Polarity::ActiveLow,
        _ => return Err(AcpiError::InvalidMadt(MadtError::MpsIntiInvalidPolarity)),
    };

    let trigger_mode = match flags.get_bits(2..4) {
        0b00 => TriggerMode::SameAsBus,
        0b01 => TriggerMode::Edge,
        0b11 => TriggerMode::Level,
        _ => return Err(AcpiError::InvalidMadt(MadtError::MpsIntiInvalidTriggerMode)),
    };

    Ok((polarity, trigger_mode))
}

/*
 * Eclipse: host tests of the MADT walk, on tables built byte by byte. Upstream shipped none.
 */
#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    /// A MADT with the given raw entry bytes after its fixed fields.
    struct Table(Vec<u8>);

    impl Table {
        fn new(entries: &[&[u8]]) -> Self {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(b"APIC");
            bytes.extend_from_slice(&[0; 4]); // length, patched below
            bytes.extend_from_slice(&[0; 28]); // rest of the SDT header
            bytes.extend_from_slice(&0xfee0_0000u32.to_le_bytes());
            bytes.extend_from_slice(&1u32.to_le_bytes()); // PCAT_COMPAT
            for e in entries {
                bytes.extend_from_slice(e);
            }
            let len = bytes.len() as u32;
            bytes[4..8].copy_from_slice(&len.to_le_bytes());
            Table(bytes)
        }

        fn madt(&self) -> &Madt {
            assert!(self.0.len() >= mem::size_of::<Madt>());
            // SAFETY: `Madt` is `repr(C, packed)` (alignment 1) and the buffer holds at least its
            // fixed fields; `entries()` reads no further than the length written above.
            unsafe { &*(self.0.as_ptr() as *const Madt) }
        }

        fn parse(&self) -> (InterruptModel, Option<ProcessorInfo>) {
            self.madt().parse_interrupt_model().expect("parse_interrupt_model")
        }
    }

    fn lapic(uid: u8, apic_id: u8, enabled: bool) -> Vec<u8> {
        let mut e = vec![0x0, 8, uid, apic_id];
        e.extend_from_slice(&(enabled as u32).to_le_bytes());
        e
    }

    fn x2apic(uid: u32, x2apic_id: u32, enabled: bool) -> Vec<u8> {
        let mut e = vec![0x9, 16, 0, 0];
        e.extend_from_slice(&x2apic_id.to_le_bytes());
        e.extend_from_slice(&(enabled as u32).to_le_bytes());
        e.extend_from_slice(&uid.to_le_bytes());
        e
    }

    fn ioapic(id: u8, addr: u32, gsi_base: u32) -> Vec<u8> {
        let mut e = vec![0x1, 12, id, 0];
        e.extend_from_slice(&addr.to_le_bytes());
        e.extend_from_slice(&gsi_base.to_le_bytes());
        e
    }

    /// An ACPI 6.4 multiprocessor wakeup structure (type 0x10, 16 bytes).
    fn mp_wakeup() -> Vec<u8> {
        let mut e = vec![0x10, 16, 0, 0, 0, 0, 0, 0];
        e.extend_from_slice(&0x1000u64.to_le_bytes());
        e
    }

    fn all_ids(info: &ProcessorInfo) -> Vec<u32> {
        core::iter::once(&info.boot_processor)
            .chain(info.application_processors.iter())
            .map(|p| p.local_apic_id)
            .collect()
    }

    fn io_apic_ids(model: &InterruptModel) -> Vec<u8> {
        match model {
            InterruptModel::Apic(apic) => apic.io_apics.iter().map(|i| i.id).collect(),
            _ => panic!("expected the APIC model"),
        }
    }

    #[test]
    fn plain_table_parses() {
        let t = Table::new(&[&lapic(0, 0, true), &lapic(1, 1, true), &ioapic(2, 0xfec0_0000, 0)]);
        let (model, info) = t.parse();
        let info = info.unwrap();
        assert_eq!(info.boot_processor.local_apic_id, 0);
        assert_eq!(info.boot_processor.state, ProcessorState::Running);
        assert_eq!(all_ids(&info), [0, 1]);
        assert_eq!(io_apic_ids(&model), [2]);
    }

    #[test]
    fn zero_length_entry_ends_the_walk_instead_of_hanging() {
        // Upstream never advanced past this entry: an infinite loop at boot.
        let t = Table::new(&[&lapic(0, 0, true), &[0x0, 0, 0, 0, 0, 0, 0, 0], &lapic(1, 1, true)]);
        assert_eq!(t.madt().entries().count(), 1);
        let (_, info) = t.parse();
        assert_eq!(all_ids(&info.unwrap()), [0]);
    }

    #[test]
    fn length_one_and_overlong_entries_end_the_walk() {
        let t = Table::new(&[&lapic(0, 0, true), &[0x0, 1]]);
        assert_eq!(t.madt().entries().count(), 1);
        // A length running past the end of the table: upstream underflowed `remaining_length`.
        let t = Table::new(&[&lapic(0, 0, true), &[0x0, 200, 0, 0, 0, 0, 0, 0]]);
        assert_eq!(t.madt().entries().count(), 1);
        // A trailing single byte cannot hold an entry header.
        let t = Table::new(&[&lapic(0, 0, true), &[0x0]]);
        assert_eq!(t.madt().entries().count(), 1);
    }

    #[test]
    fn unknown_and_unused_entry_types_are_skipped() {
        // MP wakeup (0x10), a GICD (0xc, 24 bytes), an IO SAPIC (0x6, 16 bytes), a reserved
        // type and an OEM type: upstream failed the whole parse with `UnexpectedEntry` on the
        // first three, which cost every AP and every I/O APIC.
        let mut gicd = vec![0xc, 24];
        gicd.resize(24, 0);
        let mut iosapic = vec![0x6, 16];
        iosapic.resize(16, 0);
        let t = Table::new(&[
            &lapic(0, 0, true),
            &mp_wakeup(),
            &gicd,
            &iosapic,
            &[0x42, 4, 0, 0],
            &[0x80, 3, 0],
            &lapic(1, 4, true),
            &ioapic(9, 0xfec0_0000, 0),
        ]);
        let (model, info) = t.parse();
        assert_eq!(all_ids(&info.unwrap()), [0, 4]);
        assert_eq!(io_apic_ids(&model), [9]);
    }

    #[test]
    fn a_non_apic_entry_listed_first_does_not_panic() {
        // Upstream hit `unimplemented!()` when the first entry was a SAPIC or GIC entry.
        let mut iosapic = vec![0x6, 16];
        iosapic.resize(16, 0);
        let t = Table::new(&[&iosapic, &lapic(0, 0, true), &lapic(1, 1, true)]);
        let (_, info) = t.parse();
        assert_eq!(all_ids(&info.unwrap()), [0, 1]);
        // And a table with nothing of the APIC model is `Unknown`, not a panic.
        let t = Table::new(&[&iosapic]);
        assert!(matches!(t.parse(), (InterruptModel::Unknown, None)));
    }

    #[test]
    fn truncated_entry_is_skipped_not_read_past_its_end() {
        // A 6-byte "local APIC" cannot hold the 8-byte structure.
        let t = Table::new(&[&[0x0, 6, 3, 3, 1, 0], &lapic(0, 0, true)]);
        let (_, info) = t.parse();
        assert_eq!(all_ids(&info.unwrap()), [0]);
    }

    #[test]
    fn no_processor_entries_is_none_not_a_panic() {
        let t = Table::new(&[&ioapic(0, 0xfec0_0000, 0)]);
        let (model, info) = t.parse();
        assert!(info.is_none());
        assert_eq!(io_apic_ids(&model), [0]);
        // Only disabled ones: no BSP either.
        let t = Table::new(&[&lapic(0, 0, false), &ioapic(0, 0xfec0_0000, 0)]);
        assert!(t.parse().1.is_none());
    }

    #[test]
    fn a_disabled_first_entry_is_not_the_bsp() {
        let t = Table::new(&[&lapic(0, 7, false), &lapic(1, 0, true), &lapic(2, 1, true)]);
        let info = t.parse().1.unwrap();
        assert_eq!(info.boot_processor.local_apic_id, 0);
        assert_eq!(info.application_processors[0].state, ProcessorState::Disabled);
        assert_eq!(all_ids(&info), [0, 7, 1]);
    }

    #[test]
    fn x2apic_entries_are_processors() {
        let t = Table::new(&[&x2apic(0, 0x100, true), &x2apic(1, 0x101, true)]);
        let info = t.parse().1.unwrap();
        assert_eq!(all_ids(&info), [0x100, 0x101]);
        assert_eq!(info.application_processors[0].state, ProcessorState::WaitingForSipi);
    }

    #[test]
    fn malformed_override_or_nmi_costs_that_entry_only() {
        // ISO on bus 1, ISO with reserved polarity 0b10, LAPIC NMI on LINT5.
        let iso_bus1 = [0x2, 10, 1, 0, 0, 0, 0, 0, 0, 0];
        let iso_bad_flags = [0x2, 10, 0, 9, 9, 0, 0, 0, 0b10, 0];
        let iso_ok = [0x2, 10, 0, 0, 2, 0, 0, 0, 0, 0];
        let nmi_bad = [0x4, 6, 0xff, 0, 0, 5];
        let t =
            Table::new(&[&lapic(0, 0, true), &iso_bus1, &iso_bad_flags, &iso_ok, &nmi_bad, &lapic(1, 1, true)]);
        let (model, info) = t.parse();
        assert_eq!(all_ids(&info.unwrap()), [0, 1]);
        match model {
            InterruptModel::Apic(apic) => {
                assert_eq!(apic.interrupt_source_overrides.len(), 1);
                assert_eq!(apic.interrupt_source_overrides[0].global_system_interrupt, 2);
                assert!(apic.local_apic_nmi_lines.is_empty());
            }
            _ => panic!("expected the APIC model"),
        }
    }

    #[test]
    fn header_shorter_than_the_fixed_fields_is_empty() {
        let mut t = Table::new(&[&lapic(0, 0, true)]);
        t.0[4..8].copy_from_slice(&10u32.to_le_bytes());
        assert_eq!(t.madt().entries().count(), 0);
    }
}
