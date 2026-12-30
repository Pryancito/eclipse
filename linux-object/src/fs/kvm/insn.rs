//! The bridge between a vCPU and [`crate::fs::x86_emul`]: its state in and
//! out, and guest memory as the emulator's [`Bus`].

use super::*;
use crate::fs::x86_emul::{self as emul, Bus, Cpu, Effects, Seg};
use kernel_hal::vcpu::Segment;

/// Guest-physical memory of one VM: RAM through its VMAR.
pub(super) struct GuestBus<'a>(pub &'a Guest);

impl Bus for GuestBus<'_> {
    fn ram_read(&mut self, gpa: u64, buf: &mut [u8]) -> bool {
        self.0.vmar().read_memory(gpa as usize, buf).is_ok()
    }

    fn ram_write(&mut self, gpa: u64, buf: &[u8]) -> bool {
        // A read-only slot (KVM_MEM_READONLY) is not RAM to a write: the
        // write goes out as MMIO.
        if self
            .0
            .handle_fault(gpa as usize & !(PAGE_SIZE - 1), MMUFlags::WRITE)
            .is_err()
        {
            return false;
        }
        self.0.vmar().write_memory(gpa as usize, buf).is_ok()
    }

    fn ram_writable(&mut self, gpa: u64) -> bool {
        self.0
            .handle_fault(gpa as usize & !(PAGE_SIZE - 1), MMUFlags::WRITE)
            .is_ok()
    }
}

/// L2's guest-physical memory when it runs on L1's nested page table:
/// each address through L1's table first (`l1` maps a page of L2's to
/// L1's), then L1's memory. An address L1's table does not map is not RAM.
pub(super) struct NestedBus<'a> {
    pub guest: &'a Guest,
    pub l1: &'a dyn Fn(u64) -> Option<u64>,
}

impl NestedBus<'_> {
    fn each(
        &self,
        gpa: u64,
        len: usize,
        mut f: impl FnMut(u64, core::ops::Range<usize>) -> bool,
    ) -> bool {
        let mut done = 0;
        while done < len {
            let at = gpa + done as u64;
            let n = (PAGE_SIZE - (at as usize & (PAGE_SIZE - 1))).min(len - done);
            let Some(p) = (self.l1)(at) else {
                return false;
            };
            if !f(p, done..done + n) {
                return false;
            }
            done += n;
        }
        true
    }
}

impl Bus for NestedBus<'_> {
    fn ram_read(&mut self, gpa: u64, buf: &mut [u8]) -> bool {
        let g = self.guest;
        self.each(gpa, buf.len(), |p, r| GuestBus(g).ram_read(p, &mut buf[r]))
    }

    fn ram_write(&mut self, gpa: u64, buf: &[u8]) -> bool {
        let g = self.guest;
        self.each(gpa, buf.len(), |p, r| GuestBus(g).ram_write(p, &buf[r]))
    }

    fn ram_writable(&mut self, gpa: u64) -> bool {
        (self.l1)(gpa).is_some_and(|p| GuestBus(self.guest).ram_writable(p))
    }
}

fn seg_in(s: &Segment) -> Seg {
    Seg {
        base: s.base,
        limit: s.limit,
        sel: s.selector,
        ty: s.type_,
        s: s.s != 0,
        dpl: s.dpl,
        p: s.present != 0,
        db: s.db != 0,
        l: s.l != 0,
        g: s.g != 0,
        avl: s.avl != 0,
        unusable: s.unusable != 0,
    }
}

fn seg_out(s: &Seg) -> Segment {
    Segment {
        base: s.base,
        limit: s.limit,
        selector: s.sel,
        type_: s.ty,
        present: s.p as u8,
        dpl: s.dpl,
        db: s.db as u8,
        s: s.s as u8,
        l: s.l as u8,
        g: s.g as u8,
        avl: s.avl as u8,
        unusable: s.unusable as u8,
        padding: 0,
    }
}

fn cpuid_reg(hw: &Vcpu, leaf: u32, f: impl Fn(&CpuidEntry) -> u32) -> u32 {
    hw.cpuid()
        .iter()
        .find(|e| e.function == leaf && e.index == 0)
        .map_or(0, f)
}

/// The vCPU's state as the emulator sees it.
pub(super) fn cpu_from(hw: &Vcpu) -> Cpu {
    let r = hw.get_regs();
    let s = hw.get_sregs();
    let (dr, dr7) = hw.debug_regs();
    let mut c = Cpu {
        gpr: emulate::gprs(&r),
        rip: r.rip,
        rflags: r.rflags,
        seg: [
            seg_in(&s.es),
            seg_in(&s.cs),
            seg_in(&s.ss),
            seg_in(&s.ds),
            seg_in(&s.fs),
            seg_in(&s.gs),
        ],
        tr: seg_in(&s.tr),
        ldt: seg_in(&s.ldt),
        gdt: (s.gdt.base, s.gdt.limit),
        idt: (s.idt.base, s.idt.limit),
        cr0: s.cr0,
        cr2: s.cr2,
        cr3: s.cr3,
        cr4: s.cr4,
        cr8: s.cr8,
        efer: s.efer,
        dr: dr.db,
        dr6: dr.dr6,
        dr7,
        pkru: 0,
        fx: [0; 512],
        feat: Default::default(),
    };
    c.fx.copy_from_slice(&hw.fpu_area()[..512]);
    c.feat.movbe = cpuid_reg(hw, 1, |e| e.ecx) & (1 << 22) != 0;
    c.feat.umip = cpuid_reg(hw, 7, |e| e.ecx) & (1 << 2) != 0;
    c.feat.pku = cpuid_reg(hw, 7, |e| e.ecx) & (1 << 3) != 0;
    let pa = cpuid_reg(hw, 0x8000_0008, |e| e.eax) & 0xff;
    c.feat.maxphyaddr = if pa == 0 { 36 } else { pa as u8 };
    c
}

/// Put what the instruction did back into the vCPU.
pub(super) fn apply(hw: &mut Vcpu, old: &Cpu, c: &Cpu, eff: &Effects) {
    let mut r = hw.get_regs();
    emulate::set_gprs(&mut r, &c.gpr);
    r.rip = c.rip;
    r.rflags = c.rflags;
    hw.set_regs(&r);
    let sregs_changed = old.seg != c.seg
        || old.tr != c.tr
        || old.ldt != c.ldt
        || old.gdt != c.gdt
        || old.idt != c.idt
        || old.cr0 != c.cr0
        || old.cr2 != c.cr2
        || old.cr3 != c.cr3
        || old.cr4 != c.cr4
        || old.efer != c.efer;
    if sregs_changed {
        let mut s = hw.get_sregs();
        s.es = seg_out(&c.seg[emul::ES]);
        s.cs = seg_out(&c.seg[emul::CS]);
        s.ss = seg_out(&c.seg[emul::SS]);
        s.ds = seg_out(&c.seg[emul::DS]);
        s.fs = seg_out(&c.seg[emul::FS]);
        s.gs = seg_out(&c.seg[emul::GS]);
        s.tr = seg_out(&c.tr);
        s.ldt = seg_out(&c.ldt);
        s.gdt.base = c.gdt.0;
        s.gdt.limit = c.gdt.1;
        s.idt.base = c.idt.0;
        s.idt.limit = c.idt.1;
        s.cr0 = c.cr0;
        s.cr2 = c.cr2;
        s.cr3 = c.cr3;
        s.cr4 = c.cr4;
        s.efer = c.efer;
        hw.set_sregs(&s);
    }
    if old.cr8 != c.cr8 {
        hw.set_cr8(c.cr8);
    }
    if eff.fx {
        let xsave = hw.xsave_mask() != 0;
        let a = hw.fpu_area_mut();
        a[..512].copy_from_slice(&c.fx);
        if xsave {
            // XSTATE_BV: x87 and SSE hold what was written, not their
            // initial state.
            a[512] |= 3;
        }
    }
    if eff.dr {
        let (mut d, _) = hw.debug_regs();
        d.db = c.dr;
        d.dr6 = c.dr6;
        hw.set_debug_regs(d, c.dr7);
    }
    if eff.invlpg.is_some() || old.cr3 != c.cr3 {
        hw.flush_guest_tlb();
    }
    hw.set_interrupt_shadow(eff.shadow);
    if eff.single_step {
        hw.single_step_trap();
    }
}
