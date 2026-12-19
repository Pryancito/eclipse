use super::page_table::{MemFlags, PageTableEntry};
use core::time::Duration;
use cortex_a::{asm, asm::barrier, registers::*};
use tock_registers::interfaces::{ReadWriteable, Readable, Writeable};

#[repr(align(4096))]
struct PageTable([PageTableEntry; 512]);

#[repr(align(4096))]
pub struct NormalMem(pub [u8; 0x4000]);

#[no_mangle]
pub static mut STACK: NormalMem = NormalMem([0; 0x4000]);
#[no_mangle]
static mut BOOT_PT0: PageTable = PageTable([PageTableEntry::empty(); 512]);
#[no_mangle]
static mut BOOT_PT1: PageTable = PageTable([PageTableEntry::empty(); 512]);

/*
   函数：uptime
   传入参数：无
   返回值类型：时间Duration
   作用：获取从上电到现在经历的时间
*/
pub fn uptime() -> Duration {
    unsafe { barrier::isb(barrier::SY) }
    let cur_cnt = CNTPCT_EL0.get() * 1_000_000_000;
    let freq = CNTFRQ_EL0.get() as u64;
    Duration::from_nanos(cur_cnt / freq)
}

/*
   函数:switch_to_el1
   传入参数：无
   返回值类型：无
   作用：切换到EL1特权级
*/
pub unsafe fn switch_to_el1() {
    SPSel.write(SPSel::SP::ELx);
    let current_el = CurrentEL.read(CurrentEL::EL);
    if current_el >= 2 {
        if current_el == 3 {
            // Set EL2 to 64bit and enable the HVC instruction.
            SCR_EL3.write(
                SCR_EL3::NS::NonSecure + SCR_EL3::HCE::HvcEnabled + SCR_EL3::RW::NextELIsAarch64,
            );
            // Set the return address and exception level.
            SPSR_EL3.write(
                SPSR_EL3::M::EL1h
                    + SPSR_EL3::D::Masked
                    + SPSR_EL3::A::Masked
                    + SPSR_EL3::I::Masked
                    + SPSR_EL3::F::Masked,
            );
            ELR_EL3.set(LR.get());
        }
        // EL1 may use FP/SIMD: the reset value of CPACR_EL1 traps it, and
        // firmware that ran at EL2 never set it (the first `stp q..` of this
        // very loader faulted with EC 0x07 under QEMU virtualization=on).
        // CPTR_EL2: RES1 bits, nothing trapped to EL2.
        core::arch::asm!(
            "mov x9, #0x33ff",
            "msr cptr_el2, x9",
            "mov x9, #(3 << 20)",
            "msr cpacr_el1, x9",
            out("x9") _,
        );
        // Leave a stub at EL2 so the kernel can take EL2 over later, and run
        // EL2 with its MMU and caches off from here on: the firmware's EL2
        // page tables live in memory the kernel will reuse.
        install_el2_stub();
        // Disable EL1 timer traps and the timer offset.
        CNTHCTL_EL2.modify(CNTHCTL_EL2::EL1PCEN::SET + CNTHCTL_EL2::EL1PCTEN::SET);
        CNTVOFF_EL2.set(0);
        // Set EL1 to 64bit.
        HCR_EL2.write(HCR_EL2::RW::EL1IsAarch64);
        // Set the return address and exception level.
        SPSR_EL2.write(
            SPSR_EL2::M::EL1h
                + SPSR_EL2::D::Masked
                + SPSR_EL2::A::Masked
                + SPSR_EL2::I::Masked
                + SPSR_EL2::F::Masked,
        );
        // EL1 starts with its MMU and caches off (the reset value of
        // SCTLR_EL1 is UNKNOWN); `init_mmu` turns them on.
        core::arch::asm!("ldr x9, =0x30d00800", "msr sctlr_el1, x9", out("x9") _);
        SP_EL1.set(STACK.0.as_ptr_range().end as u64);
        ELR_EL2.set(LR.get());
        asm::eret();
    }
}

/*
   函数：init_mmu
   传入参数：无
   返回值类型：无
   作用：初始化MMU
*/
pub unsafe fn init_mmu() {
    // Device-nGnRE memory
    let attr0 = MAIR_EL1::Attr0_Device::nonGathering_nonReordering_EarlyWriteAck;
    // Normal memory
    let attr1 = MAIR_EL1::Attr1_Normal_Inner::WriteBack_NonTransient_ReadWriteAlloc
        + MAIR_EL1::Attr1_Normal_Outer::WriteBack_NonTransient_ReadWriteAlloc;
    MAIR_EL1.write(attr0 + attr1); // 0xff_04

    // Enable TTBR0 and TTBR1 walks, page size = 4K, vaddr size = 48 bits, paddr size = 40 bits.
    let tcr_flags0 = TCR_EL1::EPD0::EnableTTBR0Walks
        + TCR_EL1::TG0::KiB_4
        + TCR_EL1::SH0::Inner
        + TCR_EL1::ORGN0::WriteBack_ReadAlloc_WriteAlloc_Cacheable
        + TCR_EL1::IRGN0::WriteBack_ReadAlloc_WriteAlloc_Cacheable
        + TCR_EL1::T0SZ.val(16);
    let tcr_flags1 = TCR_EL1::EPD1::EnableTTBR1Walks
        + TCR_EL1::TG1::KiB_4
        + TCR_EL1::SH1::Inner
        + TCR_EL1::ORGN1::WriteBack_ReadAlloc_WriteAlloc_Cacheable
        + TCR_EL1::IRGN1::WriteBack_ReadAlloc_WriteAlloc_Cacheable
        + TCR_EL1::T1SZ.val(16);
    TCR_EL1.write(TCR_EL1::IPS::Bits_40 + tcr_flags0 + tcr_flags1);
    barrier::isb(barrier::SY);

    // Set both TTBR0 and TTBR1
    let root_paddr = BOOT_PT0.0.as_ptr() as u64;
    TTBR0_EL1.set(root_paddr);
    TTBR1_EL1.set(root_paddr);
    core::arch::asm!("tlbi vmalle1; dsb sy; isb"); // flush tlb all
                                                   // Enable the MMU and turn on I-cache and D-cache
    SCTLR_EL1.modify(SCTLR_EL1::M::Enable + SCTLR_EL1::I::Cacheable + SCTLR_EL1::C::Cacheable);
    barrier::isb(barrier::SY);
}

/*
   函数：init_qemu_boot_page_table
   传入参数：无
   返回值类型：无
   作用：初始化qemu启动时页表
*/
pub unsafe fn init_qemu_boot_page_table() {
    // 0x0000_0000_0000 ~ 0x0080_0000_0000, table
    BOOT_PT0.0[0] = PageTableEntry::new_table(BOOT_PT1.0.as_ptr() as u64);
    // 0x0000_0000_0000..0x0000_4000_0000, block, device memory
    BOOT_PT1.0[0] =
        PageTableEntry::new_page(0, MemFlags::READ | MemFlags::WRITE | MemFlags::DEVICE, true);
    // 0x0000_4000_0000..0x0040_0000_0000, 1 GiB blocks, normal memory: all
    // of the `virt` board's RAM window (RAM starts at 1 GiB and may reach
    // 256 GiB; the high-memory devices start right after). UEFI places this
    // loader, its stack and these tables near the TOP of RAM, so with more
    // than 1 GiB of RAM a map of only the first GiB faults on the very next
    // instruction fetch once the MMU is on, and the boot hangs silently
    // after "jump to kernel".
    for gib in 1..QEMU_RAM_END_GIB {
        BOOT_PT1.0[gib] = PageTableEntry::new_page(
            (gib as u64) << 30,
            MemFlags::READ | MemFlags::WRITE | MemFlags::EXECUTE,
            true,
        );
    }
}

/// End of the QEMU `virt` board's RAM window, in GiB (exclusive).
const QEMU_RAM_END_GIB: usize = 256;

/*
   函数：init_raspi4_boot_page_table
   传入参数：无
   返回值类型：无
   作用：初始化树莓派4b启动时页表
*/
pub unsafe fn init_raspi4_boot_page_table() {
    // 0x0000_0000_0000 ~ 0x0080_0000_0000, table
    BOOT_PT0.0[0] = PageTableEntry::new_table(BOOT_PT1.0.as_ptr() as u64);

    // 0x0000_0000_0000..0x0000_4000_0000, block, normal memory
    BOOT_PT1.0[0] = PageTableEntry::new_page(
        0,
        MemFlags::READ | MemFlags::WRITE | MemFlags::EXECUTE,
        true,
    );
    // 0x0000_4000_0000..0x0000_8000_0000, block, normal memory
    BOOT_PT1.0[1] = PageTableEntry::new_page(
        0x4000_0000,
        MemFlags::READ | MemFlags::WRITE | MemFlags::EXECUTE,
        true,
    );
    // 0x0000_8000_0000..0x0000_c000_0000, block, normal memory
    BOOT_PT1.0[2] = PageTableEntry::new_page(
        0x8000_0000,
        MemFlags::READ | MemFlags::WRITE | MemFlags::EXECUTE,
        true,
    );
    // 0x0000_c000_0000..0x0001_0000_0000, block, device
    BOOT_PT1.0[3] = PageTableEntry::new_page(
        0xc000_0000,
        // 在树莓派4b平台上uart输出会乱码
        // MemFlags::READ | MemFlags::WRITE | MemFlags::DEVICE
        // 改成下面的就不会
        MemFlags::READ | MemFlags::WRITE | MemFlags::EXECUTE | MemFlags::DEVICE,
        true,
    );
}

/*
   函数：start_raspi4
   传入参数：无
   返回值类型：!
   作用：初始化树莓派4b内存环境
*/
#[naked]
#[no_mangle]
pub unsafe extern "C" fn start_raspi4() -> ! {
    // PC = 0x4008_0000
    core::arch::asm!("
        adrp    x8, BOOT_PT0
        mov     sp, x8
        bl      {switch_to_el1}
        bl      {init_boot_page_table}
        bl      {init_mmu}
        adrp    x8, BOOT_PT0
        mov     sp, x8
        adrp    x9, STACK
        ldr     x10, [x9]
        ldr     x0, [x9, #8]
        br      x10
        ",
        switch_to_el1 = sym switch_to_el1,
        init_boot_page_table = sym init_raspi4_boot_page_table,
        init_mmu = sym init_mmu,
        options(noreturn),
    )
}

/*
   函数：start_qemu
   传入参数：无
   返回值类型：!
   作用：初始化qemu内存环境
*/
#[naked]
#[no_mangle]
pub unsafe extern "C" fn start_qemu() -> ! {
    // PC = 0x4008_0000
    core::arch::asm!("
        adrp    x8, BOOT_PT0
        mov     sp, x8
        bl      {switch_to_el1}
        bl      {init_boot_page_table}
        bl      {init_mmu}
        adrp    x8, BOOT_PT0
        mov     sp, x8
        adrp    x9, STACK
        ldr     x10, [x9]
        ldr     x0, [x9, #8]
        br      x10
        ",
    switch_to_el1 = sym switch_to_el1,
    init_boot_page_table = sym init_qemu_boot_page_table,
    init_mmu = sym init_mmu,
    options(noreturn),
    )
}

/// Whether [`switch_to_el1`] left the EL2 stub (it was entered at EL2).
pub static mut EL2_STUB_INSTALLED: bool = false;

core::arch::global_asm!(
    "
    .section .text.el2_stub, \"ax\"
    .balign 2048
    .global rayboot_el2_stub
rayboot_el2_stub:
    // Current EL with SP_EL0 / SP_ELx (0x000 - 0x380): never taken.
    .rept 8
    b .
    .balign 128
    .endr
    // Lower EL, AArch64, synchronous (0x400): the kernel's hvc.
    b rayboot_el2_stub_hvc
    .balign 128
    // Everything else from a lower EL.
    .rept 7
    b .
    .balign 128
    .endr
rayboot_el2_stub_hvc:
    // x0 = 0: set VBAR_EL2 to x1 and answer 0. Anything else is a firmware
    // call made with `hvc` (the kernel calls PSCI that way): pass it on to
    // EL3 with `smc`, which is where PSCI lives once EL2 exists.
    cbnz x0, 1f
    msr vbar_el2, x1
    isb
    mov x0, xzr
    eret
1:  .inst 0xd4000003 // smc #0
    eret
    .global rayboot_el2_stub_end
rayboot_el2_stub_end:
    "
);

extern "C" {
    fn rayboot_el2_stub();
    fn rayboot_el2_stub_end();
}

/// Clean and invalidate every data cache line by set/way, all levels up to
/// the Level of Coherence (ARM ARM D7.? "cache maintenance by set/way"; the
/// sequence Linux had as `__flush_dcache_all`). Needed before the MMU and
/// caches are turned off, so nothing written with them on is lost or
/// written back over later.
unsafe fn dcache_clean_inval_all() {
    core::arch::asm!(
        "dmb sy",
        "mrs x0, clidr_el1",
        "and x3, x0, #0x7000000",
        "lsr x3, x3, #23",          // x3 = LoC * 2
        "cbz x3, 5f",
        "mov x10, #0",              // x10 = level * 2
        "1:",
        "add x2, x10, x10, lsr #1", // x2 = level * 3
        "lsr x1, x0, x2",
        "and x1, x1, #7",           // cache type at this level
        "cmp x1, #2",
        "b.lt 4f",                  // no data cache here
        "msr csselr_el1, x10",
        "isb",
        "mrs x1, ccsidr_el1",
        "and x2, x1, #7",
        "add x2, x2, #4",           // x2 = log2(line size)
        "mov x4, #0x3ff",
        "and x4, x4, x1, lsr #3",   // x4 = max way
        "clz w5, w4",               // w5 = way shift
        "mov x7, #0x7fff",
        "and x7, x7, x1, lsr #13",  // x7 = max set
        "2:",
        "mov x9, x4",
        "3:",
        "lsl x6, x9, x5",
        "orr x11, x10, x6",
        "lsl x6, x7, x2",
        "orr x11, x11, x6",
        "dc cisw, x11",
        "subs x9, x9, #1",
        "b.ge 3b",
        "subs x7, x7, #1",
        "b.ge 2b",
        "4:",
        "add x10, x10, #2",
        "cmp x3, x10",
        "b.gt 1b",
        "5:",
        "mov x10, #0",
        "msr csselr_el1, x10",
        "dsb sy",
        "isb",
        out("x0") _, out("x1") _, out("x2") _, out("x3") _, out("x4") _,
        out("x5") _, out("x6") _, out("x7") _, out("x9") _, out("x10") _,
        out("x11") _,
    );
}

/// Point VBAR_EL2 at the stub and turn the EL2 MMU and caches off.
/// Runs at EL2, on the firmware's identity map, so the stub's address is its
/// physical address.
unsafe fn install_el2_stub() {
    let start = rayboot_el2_stub as usize;
    let end = rayboot_el2_stub_end as usize;
    let _ = end;
    dcache_clean_inval_all();
    core::arch::asm!(
        "msr vbar_el2, {v}",
        "ic iallu",
        "dsb sy",
        "isb",
        // SCTLR_EL2: RES1 bits only = M, C, I off.
        "ldr {t}, =0x30c50830",
        "msr sctlr_el2, {t}",
        "isb",
        v = in(reg) start,
        t = out(reg) _,
    );
    EL2_STUB_INSTALLED = true;
}
