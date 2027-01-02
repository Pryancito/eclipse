//! User context.

use crate::{MMUFlags, VirtAddr};
use core::fmt;
use trapframe::UserContext as UserContextInner;

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub use trapframe::FpRegs;
pub use trapframe::GeneralRegs;

cfg_if! {
    if #[cfg(feature = "libos")] {
        pub use trapframe::syscall_fn_entry as syscall_entry;
    } else {
        pub use dummpy_syscall_entry as syscall_entry;
        pub fn dummpy_syscall_entry() {
            unreachable!("dummpy_syscall_entry")
        }
    }
}

/// For reading and writing fields in [`UserContext`].
#[derive(Debug)]
pub enum UserContextField {
    InstrPointer,
    StackPointer,
    ThreadPointer,
    AbiRegister,
    ReturnValue,
    /// The processor status word: `rflags`, `spsr_el1` or `sstatus`. The
    /// signal frame carries it so a handler can read the condition flags it
    /// was interrupted with (`MachineContext::from_context`); writing it back
    /// from a handler is filtered down to the bits userspace owns, because
    /// the rest decide the exception level and which interrupts are masked.
    CpuFlags,
}

/// Reason of the trap.
#[derive(Debug, PartialEq, Eq)]
pub enum TrapReason {
    Syscall,
    Interrupt(usize),
    PageFault(VirtAddr, MMUFlags),
    UndefinedInstruction,
    SoftwareBreakpoint,
    HardwareBreakpoint,
    UnalignedAccess,
    GernelFault(usize),
}

#[cfg(not(feature = "libos"))]
pub const TIMER_INTERRUPT_VEC: usize = crate::timer_interrupt_vector();

/// The name of an x86 exception vector.
///
/// Lives here rather than in the x86 trap handler because the panic handler
/// needs it too: the one-line summary it prints after the backtrace is built
/// from the vector alone, with no trap frame in reach. Not gated on the
/// architecture, for the same reason the error-code reading below is not.
pub fn x86_vector_name(vec: usize) -> &'static str {
    match vec {
        0 => "Divide Error (#DE)",
        1 => "Debug (#DB)",
        2 => "NMI",
        3 => "Breakpoint (#BP)",
        4 => "Overflow (#OF)",
        5 => "Bound Range Exceeded (#BR)",
        6 => "Invalid Opcode (#UD)",
        7 => "Device Not Available / No Math Coprocessor (#NM)",
        8 => "Double Fault (#DF)",
        9 => "Coprocessor Segment Overrun",
        10 => "Invalid TSS (#TS)",
        11 => "Segment Not Present (#NP)",
        12 => "Stack Segment Fault (#SS)",
        13 => "General Protection Fault (#GP)",
        14 => "Page Fault (#PF via GernelFault — should not happen)",
        16 => "x87 FPU Floating-Point Error (#MF)",
        17 => "Alignment Check (#AC)",
        18 => "Machine Check (#MC)",
        19 => "SIMD Floating-Point Exception (#XF)",
        _ => "Unknown CPU exception",
    }
}

/// The error code an x86 fault pushed, rendered as what it means.
///
/// `{:#x?}` of the trap frame prints `error_code: 0x0` and stops there, which
/// is the least useful thing it could say. On #TS, #NP, #SS and #GP a
/// *non-zero* code names the descriptor that was refused, which is most of the
/// diagnosis. Both readings were left to whoever was staring at a photo of the
/// screen.
///
/// Zero is weaker than it looks, and is worded as such: it means the CPU named
/// no descriptor, NOT that no descriptor was involved. A null selector has
/// nothing to name, so an `iretq` whose saved CS was overwritten with zero
/// also raises #GP(0) — with a perfectly canonical return address. That is a
/// live shape in this tree (an overwritten kernel return frame), so it is
/// listed as a cause rather than excluded.
///
/// Not gated on the architecture: these are the numbers the Intel manual
/// assigns (volume 3, "Error Code"), so a host of any architecture can check
/// the decision.
pub struct X86TrapErrorCode {
    /// The exception vector, as the trap frame carries it.
    pub vec: usize,
    /// The error code the CPU (or the entry stub, for a vector that has none)
    /// pushed under it.
    pub error_code: usize,
}

impl fmt::Display for X86TrapErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const SELECTOR_VECTORS: [usize; 4] = [10, 11, 12, 13];
        let ec = self.error_code;
        if SELECTOR_VECTORS.contains(&self.vec) && ec != 0 {
            // bit0 EXT, bit1 IDT, bit2 TI (GDT/LDT, only when IDT is clear),
            // bits 3.. the index into whichever table those two name.
            let table = if ec & 0b010 != 0 {
                "IDT"
            } else if ec & 0b100 != 0 {
                "LDT"
            } else {
                "GDT"
            };
            write!(
                f,
                "error_code {:#x} names a descriptor: {} index {}{}",
                ec,
                table,
                ec >> 3,
                if ec & 1 != 0 {
                    ", raised by an external event"
                } else {
                    ""
                },
            )?;
            // An LDT selector is not a thing this kernel can produce. Nothing
            // in the tree executes `lldt` and there is no `modify_ldt(2)`, so
            // LDTR is null on every CPU from boot: every selector this kernel
            // or its userspace ABI ever loads has TI clear and comes out of
            // the GDT, which `init_ap` extends per CPU for exactly that
            // reason. So TI set does not mean "a bad LDT entry" -- it means
            // the sixteen bits the CPU took as a selector were not a selector,
            // and the verdict belongs next to the decode rather than in
            // whoever reads it later. Seen on hardware as `error_code 0x4c`
            // (LDT index 9) on a #GP in kernel code, alongside heap deadlock
            // reports -- i.e. the same wild writes, reaching a segment
            // register this time.
            if ec & 0b110 == 0b100 {
                return f.write_str(
                    " -- but this kernel never loads an LDT (no `lldt`, no `modify_ldt(2)`, so \
                     LDTR is null on every CPU and every selector it uses is a GDT one), so the \
                     error code itself is the evidence: the value the faulting instruction took \
                     as a segment selector was not one. Look for what wrote a segment register, \
                     or the stack slot a return reloads it from, rather than for a descriptor \
                     table entry",
                );
            }
            return Ok(());
        }
        match self.vec {
            13 => f.write_str(
                "error_code 0 on a #GP names no descriptor, which is not the same \
                 as none being involved: a NULL selector has nothing to name. So \
                 look either at the selectors a return reloads (an iretq whose \
                 saved CS or SS was overwritten with 0) or at the causes that are \
                 not segmentation at all: a memory operand that is not canonical, \
                 an SSE access that is not 16-byte aligned (movaps/movdqa), \
                 RDMSR/WRMSR of a reserved MSR, a privileged instruction executed \
                 outside ring 0, or an iret/sysret returning to a non-canonical \
                 address",
            ),
            10..=12 => f.write_str(
                "error_code 0 names no descriptor; a NULL selector has none to \
                 name, so one is not ruled out",
            ),
            8 | 14 | 17 | 21 | 29 | 30 => write!(f, "error_code {ec:#x}"),
            _ => f.write_str(
                "this vector pushes no error code: the 0 above is the placeholder \
                 the entry stub pushed in its place",
            ),
        }
    }
}

/// How many 32-bit TLS slots a thread has. Linux has the same three.
///
/// Stated here as well as in `trapframe` because a hosted (libos) build has
/// no GDT module at all, and the system-call layer and its tests are built
/// there. The two are tied together below on the builds that have both.
#[cfg(target_arch = "x86_64")]
pub const COMPAT_TLS_ENTRIES: usize = 3;

#[cfg(all(target_arch = "x86_64", any(target_os = "none", target_os = "uefi")))]
const _: () = assert!(COMPAT_TLS_ENTRIES == trapframe::COMPAT_TLS_ENTRIES);

/// The GDT index of this thread's TLS slot number `slot`, which is the
/// `entry_number` of `set_thread_area(2)`.
///
/// It is the real index and not a number of our own choosing, because ring 3
/// builds the selector itself: musl does `(entry_number << 3) | 3`. Linux can
/// state its as a constant (`GDT_ENTRY_TLS_MIN`, 12) because Linux builds its
/// whole GDT; this one starts as the firmware's table, so the index depends on
/// how many descriptors were already in it.
///
/// On a hosted (libos) build there is no GDT, no thread that could load a
/// selector, and nothing that reads this but the tests. The stand-in keeps the
/// shape -- consecutive indices, away from zero -- so the system-call layer
/// runs there; no test should assert the number itself.
#[cfg(target_arch = "x86_64")]
pub fn compat_tls_entry_number(slot: usize) -> u32 {
    #[cfg(any(target_os = "none", target_os = "uefi"))]
    {
        (trapframe::compat_tls_index() + slot) as u32
    }
    #[cfg(not(any(target_os = "none", target_os = "uefi")))]
    {
        /// Linux's `GDT_ENTRY_TLS_MIN`, used only as the hosted stand-in: it
        /// is a plausible index, which makes a test that prints one readable.
        const HOSTED_TLS_INDEX: usize = 12;
        (HOSTED_TLS_INDEX + slot) as u32
    }
}

/// The slot `entry_number` names, or `None` when it names no slot of this
/// thread's.
#[cfg(target_arch = "x86_64")]
pub fn compat_tls_slot_of(entry_number: u32) -> Option<usize> {
    let base = compat_tls_entry_number(0);
    let slot = entry_number.checked_sub(base)? as usize;
    (slot < COMPAT_TLS_ENTRIES).then_some(slot)
}

/// The selector ring 3 loads into `%gs` to reach TLS slot `slot`: its
/// `entry_number` with RPL 3, which is the arithmetic ring 3 does itself.
#[cfg(target_arch = "x86_64")]
fn compat_tls_selector(slot: usize) -> u16 {
    ((compat_tls_entry_number(slot) as u16) << 3) | 3
}

/// Linux's `struct user_desc`, the sixteen bytes `set_thread_area(2)` takes.
///
/// It is a 32-bit ABI structure and it is read from a 32-bit caller, so every
/// field is four bytes and the last four are a bitfield. Kept as the bytes
/// rather than as a Rust struct with the same name: a `#[repr(C)]` with six
/// one-bit fields is not a thing Rust writes, and the bit numbering is the
/// part worth stating explicitly.
#[cfg(target_arch = "x86_64")]
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct CompatUserDesc {
    /// Which of the thread's slots, or `-1` for "pick one and tell me".
    pub entry_number: u32,
    /// The segment base, which for TLS is the thread pointer.
    pub base_addr: u32,
    /// The segment limit, in bytes or in pages (see `limit_in_pages`).
    pub limit: u32,
    /// `D/B`: a 32-bit segment rather than a 16-bit one.
    pub seg_32bit: bool,
    /// 0 data, 1 data expand-down, 2 code non-conforming, 3 code conforming.
    pub contents: u8,
    /// A code segment that cannot be written, or a data one that cannot.
    pub read_exec_only: bool,
    /// `G`: the limit counts 4 KiB pages.
    pub limit_in_pages: bool,
    /// The descriptor is NOT present, i.e. loading its selector faults.
    pub seg_not_present: bool,
    /// `AVL`, which the CPU does not look at. Linux keeps it for the "is this
    /// an empty descriptor" test and so does this.
    pub useable: bool,
}

#[cfg(target_arch = "x86_64")]
impl CompatUserDesc {
    /// The sixteen bytes as the 32-bit caller laid them out.
    pub fn from_bytes(b: &[u8; 16]) -> Self {
        let word = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let flags = word(12);
        Self {
            entry_number: word(0),
            base_addr: word(4),
            limit: word(8),
            seg_32bit: flags & (1 << 0) != 0,
            contents: ((flags >> 1) & 0b11) as u8,
            read_exec_only: flags & (1 << 3) != 0,
            limit_in_pages: flags & (1 << 4) != 0,
            seg_not_present: flags & (1 << 5) != 0,
            useable: flags & (1 << 6) != 0,
        }
    }

    /// Whether this is the "forget the slot" request rather than a
    /// descriptor: all zeroes but for the two negative flags.
    ///
    /// Linux's `LDT_empty`, and it has to be a special case rather than just
    /// a not-present descriptor, because glibc clears a slot this way and the
    /// kernel is expected to zero the entry rather than store something that
    /// looks like a descriptor and is not.
    pub fn is_empty(&self) -> bool {
        self.base_addr == 0
            && self.limit == 0
            && self.contents == 0
            && self.read_exec_only
            && self.seg_not_present
            && !self.seg_32bit
            && !self.limit_in_pages
            && !self.useable
    }

    /// The eight bytes of the GDT descriptor these fields describe, or 0 for
    /// an empty one.
    ///
    /// The field-by-field translation of Linux's `fill_ldt`, including the two
    /// parts that are not in the caller's structure at all:
    ///
    /// - **`DPL` is 3, always.** The caller does not get to say; a descriptor
    ///   a 32-bit thread loads into `%gs` is a ring-3 descriptor or it is a
    ///   way to run with the kernel's privileges.
    /// - **`L` is 0, always.** A 64-bit code segment is not something a
    ///   thread area can be, and the bit is `AVL`-adjacent in the same byte.
    /// - **The accessed bit is set**, as Linux sets it: the CPU would set it
    ///   on the first load anyway, and that would be a write to the GDT from
    ///   ring 3's point of view.
    pub fn to_descriptor(&self) -> u64 {
        if self.is_empty() {
            return 0;
        }
        let base = self.base_addr as u64;
        let limit = self.limit as u64;
        // The access byte: type in 0..4 (with the accessed bit at the bottom),
        // then S (a code/data segment, not a system one), DPL and P.
        let kind = u64::from(u8::from(!self.read_exec_only) << 1 | self.contents << 2 | 1);
        let access = kind | (1 << 4) | (3 << 5) | (u64::from(!self.seg_not_present) << 7);
        (limit & 0xffff)
            | ((base & 0xffff) << 16)
            | (((base >> 16) & 0xff) << 32)
            | (access << 40)
            | (((limit >> 16) & 0xf) << 48)
            // AVL = useable (Linux's `fill_ldt`: `desc->avl = info->useable`),
            // L 0 -- see above.
            | (u64::from(self.useable) << 52)
            | (u64::from(self.seg_32bit) << 54)
            | (u64::from(self.limit_in_pages) << 55)
            | (((base >> 24) & 0xff) << 56)
    }

    /// Linux's `LDT_zero`: every field zero. Linux takes it as "clear the
    /// slot" too, alongside [`Self::is_empty`].
    fn is_zero(&self) -> bool {
        self.base_addr == 0
            && self.limit == 0
            && self.contents == 0
            && !self.read_exec_only
            && !self.seg_not_present
            && !self.seg_32bit
            && !self.limit_in_pages
            && !self.useable
    }

    /// The descriptor `set_thread_area` may install, or `None` when the
    /// caller asked for one a thread area cannot be (`EINVAL`).
    ///
    /// Linux's `tls_desc_okay`: a clear request ([`Self::is_empty`] or
    /// `LDT_zero`) is `Some(0)`; anything else has to be a **present, 32-bit
    /// data** segment. The return path loads the saved selector into `%gs`
    /// in ring 0, with the user's GS base already swapped in, so a
    /// not-present or execute-only descriptor there faults in the kernel and
    /// takes it down -- reachable from any unprivileged 32-bit program.
    pub fn thread_area_descriptor(&self) -> Option<u64> {
        if self.is_empty() || self.is_zero() {
            return Some(0);
        }
        if !self.seg_32bit || self.contents > 1 || self.seg_not_present {
            return None;
        }
        Some(self.to_descriptor())
    }
}

#[cfg(target_arch = "x86_64")]
impl CompatUserDesc {
    /// The fields a GDT descriptor describes: the inverse of
    /// [`Self::to_descriptor`], for `get_thread_area(2)`.
    ///
    /// Not a perfect inverse: `DPL`, `S`, `L` and the accessed bit are not
    /// fields of a `user_desc` at all, so a descriptor that had other values
    /// in them comes back as one that does not. Nothing in this kernel writes
    /// such a descriptor --- [`Self::to_descriptor`] is the only thing that
    /// fills these slots. `useable` comes back from `AVL`, as Linux's
    /// `fill_user_desc` reads it (`info->useable = desc->avl`).
    pub fn from_descriptor(entry_number: u32, desc: u64) -> Self {
        let bits = |at: u32, width: u32| ((desc >> at) & ((1 << width) - 1)) as u32;
        let base_addr = bits(16, 16) | (bits(32, 8) << 16) | (bits(56, 8) << 24);
        let limit = bits(0, 16) | (bits(48, 4) << 16);
        let kind = bits(40, 4);
        Self {
            entry_number,
            base_addr,
            limit,
            seg_32bit: desc & (1 << 54) != 0,
            contents: ((kind >> 2) & 0b11) as u8,
            read_exec_only: kind & 0b10 == 0,
            limit_in_pages: desc & (1 << 55) != 0,
            seg_not_present: desc & (1 << 47) == 0,
            useable: desc & (1 << 52) != 0,
        }
    }

    /// The sixteen bytes a 32-bit caller reads back, little endian.
    pub fn to_bytes(self) -> [u8; 16] {
        let flags = u32::from(self.seg_32bit)
            | (u32::from(self.contents) << 1)
            | (u32::from(self.read_exec_only) << 3)
            | (u32::from(self.limit_in_pages) << 4)
            | (u32::from(self.seg_not_present) << 5)
            | (u32::from(self.useable) << 6);
        let mut out = [0u8; 16];
        let words = [self.entry_number, self.base_addr, self.limit, flags];
        for (at, word) in words.iter().enumerate() {
            out[at * 4..at * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        out
    }

    /// The descriptor an empty slot reads back as: not present, and nothing
    /// else set. Linux answers `get_thread_area` for a slot nobody claimed
    /// with exactly this, rather than with an error.
    pub fn empty(entry_number: u32) -> Self {
        Self {
            entry_number,
            base_addr: 0,
            limit: 0,
            seg_32bit: false,
            contents: 0,
            read_exec_only: true,
            limit_in_pages: false,
            seg_not_present: true,
            useable: false,
        }
    }
}

/// Is `a` a canonical 64-bit virtual address on x86-64 (48-bit, sign-extended)?
///
/// A load or store through a register that is not canonical raises `#GP(0)`,
/// which is the one #GP cause that names nothing at all: no descriptor, no
/// selector, just a register that stopped being an address. Five-level paging
/// would widen this to 57 bits; this kernel does not enable it, and a 57-bit
/// address would be rejected here as the corruption it would be on a 4-level
/// machine.
pub fn is_canonical(a: u64) -> bool {
    let top = a >> 47;
    top == 0 || top == 0x1_ffff
}

/// The eight bytes of `a`, in memory order, when every one of them is printable
/// ASCII.
///
/// A pointer-sized field that holds *text* did not drift: it was overwritten by
/// a string copy that ran past its buffer, or it was read from the wrong offset
/// inside a struct whose neighbour is a string. That is a completely different
/// bug from an arithmetic overflow, and the eight characters usually name the
/// message -- and so the writer -- outright. `0x74646977202c7874` says nothing;
/// `"tx, widt"` says a format string landed on a `&str`'s pointer.
pub fn ascii_word(a: u64) -> Option<[u8; 8]> {
    let b = a.to_le_bytes();
    if b.iter().all(|c| (0x20..0x7f).contains(c)) {
        Some(b)
    } else {
        None
    }
}

/// Every general-purpose register of a faulting frame, read as "which of these
/// could no longer be an address".
///
/// Printed under a `#GP(0)`, whose error code names no descriptor at all. The
/// trap frame is already dumped above it, and that dump is exactly where this
/// reading gets lost: sixteen hex numbers in a column, one of which may be the
/// whole diagnosis.
///
/// What this can and cannot establish is worth being exact about, because a
/// confident wrong verdict on a crash photograph is worse than none. A register
/// is untyped: non-canonical bits make it a **candidate** for the faulting
/// operand, not the proof of one -- a packed counter, a mask or eight bytes of
/// text match the same test and may never have been dereferenced. The converse
/// fails too: `base + index*scale + disp` can leave the canonical half from
/// parts that are each canonical, so an all-canonical frame does not rule a bad
/// address out. Naming the effective address would mean decoding the faulting
/// instruction; until something does, these are candidates and are worded as
/// such. Decoding the bytes when they are text is the part that does carry
/// weight: a pointer-sized field holding *text* was written over, whether or
/// not it is the one the CPU rejected.
pub struct X86NonCanonical<'a> {
    /// `(name, value)` for each register, in the order they should be read.
    pub regs: &'a [(&'static str, u64)],
}

impl fmt::Display for X86NonCanonical<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut found = false;
        for (name, v) in self.regs {
            if is_canonical(*v) {
                continue;
            }
            found = true;
            write!(
                f,
                "[#GP] candidate: {name} = {v:#x} is not a canonical address, so \
                 a memory operand through it would raise #GP(0) on its own",
            )?;
            match ascii_word(*v) {
                Some(bytes) => writeln!(
                    f,
                    ", and its bytes are the text {:?} -- that one is not \
                     arithmetic gone wrong: a pointer-sized field was written \
                     over by a string copy, or read from the wrong offset next \
                     to one",
                    core::str::from_utf8(&bytes).unwrap_or(""),
                )?,
                None => f.write_str("\n")?,
            }
        }
        if !found {
            f.write_str(
                "[#GP] no general-purpose register is non-canonical on its own. \
                 That does not rule out a bad address -- base + index*scale + \
                 disp can leave the canonical half from canonical parts -- but \
                 it does put the other #GP(0) causes in front: an unaligned SSE \
                 access (movaps/movdqa), RDMSR/WRMSR of a reserved MSR, or the \
                 selectors a return reloads\n",
            )?;
        }
        Ok(())
    }
}

/// The System V argument registers of the byte-moving routines, as a hint for
/// reading the frame above.
///
/// A `#GP` at a RIP inside `memcpy` is usually the caller's source or
/// destination rather than anything `memcpy` decides, so the useful thing to
/// print is which register carried which argument -- otherwise the reader goes
/// looking for a bug in compiler-builtins, where there is not one.
///
/// A hint, and worded as one. The symbol alone proves nothing: `#GP(0)` inside
/// such a routine can also come from an alignment-sensitive instruction of its
/// own (`movaps` on a 16-byte path), and by the faulting instruction the
/// argument registers may long since have been reused for something else. It
/// says where to look first, not what happened.
/// A fixed stack buffer that renders a whole diagnostic before any of it
/// reaches a device.
///
/// A `Display` impl that calls `write!` five times is five writes to the
/// console, and on this kernel each one takes the UART's own ticket mutex
/// inside `Uart16550Pmio::write_str`. In a fault handler, with interrupts off,
/// that is five chances to spin on a lock a wedged CPU holds, five entries
/// into the spin pump's indirect call, and five windows for a second fault to
/// land in the middle of the first fault's report. A hardware stop screen
/// caught one: a `#PF` with `rip=0x0` taken with this diagnostic's first line
/// printed and no more, and with `X86NonCanonical::fmt`, `core::fmt::write`
/// and `Uart16550Pmio::write_str` all still on the exception stack.
///
/// Rendering first and writing once does not make the fault survivable, but it
/// takes the lock once instead of once per fragment, and what the buffer holds
/// is complete before anything can interrupt it.
///
/// Overflow truncates and is counted rather than reported through `Err`: a
/// diagnostic that gives up because it did not fit is worse than a short one,
/// and the one caller is a fault path with nowhere to send an error.
pub struct SpinBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
    dropped: usize,
}

impl<const N: usize> Default for SpinBuf<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> SpinBuf<N> {
    pub const fn new() -> Self {
        Self {
            buf: [0; N],
            len: 0,
            dropped: 0,
        }
    }

    /// What was rendered, always valid UTF-8: only whole `char`s are copied in,
    /// so a buffer that filled mid-character keeps the bytes before it rather
    /// than half an encoding.
    pub fn as_str(&self) -> &str {
        // SAFETY: `write_str` only ever appends whole `char`s from a `&str`.
        unsafe { core::str::from_utf8_unchecked(&self.buf[..self.len]) }
    }

    /// Bytes that did not fit. Non-zero means the report is short.
    pub fn dropped(&self) -> usize {
        self.dropped
    }
}

impl<const N: usize> fmt::Write for SpinBuf<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for c in s.chars() {
            let mut enc = [0u8; 4];
            let bytes = c.encode_utf8(&mut enc).as_bytes();
            // Once anything has been dropped, everything after it is dropped
            // too. Letting a later short character slip into the gap a long one
            // left would reorder the report, which is worse than ending it.
            if self.dropped > 0 || self.len + bytes.len() > N {
                self.dropped += bytes.len();
                continue;
            }
            self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
            self.len += bytes.len();
        }
        Ok(())
    }
}

pub fn mem_routine_operands(name: &str) -> Option<&'static str> {
    // `compiler_builtins` names them plainly, and the kernel's own copies are
    // `__memcpy`/`copy_user` and friends; match on the stem so a prefix or a
    // suffix does not lose the reading.
    if name.contains("memcpy") || name.contains("memmove") || name.contains("copy_user") {
        Some("rdi = destination, rsi = source, rdx = length at entry")
    } else if name.contains("memset") || name.contains("set_bytes") {
        Some("rdi = destination, rsi = byte, rdx = length at entry")
    } else if name.contains("memcmp") || name.contains("bcmp") {
        Some("rdi and rsi = the two buffers, rdx = length at entry")
    } else {
        None
    }
}

/// The IDT vector a 32-bit program calls the kernel through:
/// `IA32_SYSCALL_VECTOR`. Reachable from ring 3 because `idt::init` gives this
/// one entry DPL 3, as Linux's `SYSG(IA32_SYSCALL_VECTOR, ..)` does.
#[cfg(target_arch = "x86_64")]
pub const X86_INT80_VECTOR: usize = 0x80;

impl TrapReason {
    /// Decode an x86 trap from the vector and error code the trap frame
    /// carries.
    ///
    /// `fault_vaddr` is asked for `CR2` -- the faulting linear address -- and
    /// only on the vector that has one, so no trap that is not a page fault
    /// pays for the read. It answers `None` when the register cannot be read
    /// back as an address.
    #[cfg(target_arch = "x86_64")]
    pub fn from_x86(
        trap_num: usize,
        error_code: usize,
        fault_vaddr: impl FnOnce() -> Option<VirtAddr>,
    ) -> Self {
        use x86::irq::*;
        const X86_INT_BASE: u8 = 0x20;
        const X86_INT_MAX: u8 = 0xff;

        // See https://github.com/rcore-os/trapframe-rs/blob/25cb5282aca8ceb4f7fc4dcd61e7e73b67d9ae00/src/arch/x86_64/syscall.S#L117
        if trap_num == 0x100 {
            return Self::Syscall;
        }
        // Everything below reads the vector as a `u8`, and 0x100 is the only
        // number above 0xff the trap frame ever carries. Say so rather than
        // truncating: 0x10e is not vector 14, and answering "page fault" for
        // it would send the kernel to read `CR2` about a fault that never
        // happened.
        if trap_num > X86_INT_MAX as usize {
            return Self::GernelFault(trap_num);
        }
        match trap_num as u8 {
            DEBUG_VECTOR => Self::HardwareBreakpoint,
            BREAKPOINT_VECTOR => Self::SoftwareBreakpoint,
            INVALID_OPCODE_VECTOR => Self::UndefinedInstruction,
            ALIGNMENT_CHECK_VECTOR => Self::UnalignedAccess,
            PAGE_FAULT_VECTOR => {
                bitflags::bitflags! {
                    struct PageFaultErrorCode: u32 {
                        const PRESENT =     1 << 0;
                        const WRITE =       1 << 1;
                        const USER =        1 << 2;
                        const RESERVED =    1 << 3;
                        const INST =        1 << 4;
                    }
                }
                let code = PageFaultErrorCode::from_bits_truncate(error_code as u32);
                let mut flags = MMUFlags::empty();
                if code.contains(PageFaultErrorCode::WRITE) {
                    flags |= MMUFlags::WRITE
                } else if !code.contains(PageFaultErrorCode::INST) {
                    // Instruction-fetch faults (INST=1) require EXECUTE
                    // permission, not READ. Only set READ for genuine data
                    // reads (WRITE=0 and INST=0).  Mixing in READ for
                    // INST faults overly restricts the vmar permission check
                    // (which tests `mapping_flags.contains(access_flags)`)
                    // and produces a misleading "flags=READ | EXECUTE" in
                    // the null-range #PF diagnostic.
                    flags |= MMUFlags::READ
                }
                if code.contains(PageFaultErrorCode::USER) {
                    flags |= MMUFlags::USER
                }
                if code.contains(PageFaultErrorCode::INST) {
                    flags |= MMUFlags::EXECUTE
                }
                if code.contains(PageFaultErrorCode::RESERVED) {
                    error!("page table entry has reserved bits set!");
                }
                match fault_vaddr() {
                    Some(vaddr) => Self::PageFault(vaddr, flags),
                    // `CR2` is the only thing that says where the fault was,
                    // so a fault whose address cannot be read is not one this
                    // can report as a page fault. It used to `expect()` here,
                    // which is a panic raised from inside the page-fault
                    // handler, where there is no handler left to take it.
                    None => {
                        error!("#PF with a fault address that is not an address");
                        Self::GernelFault(trap_num)
                    }
                }
            }
            vec @ X86_INT_BASE..=X86_INT_MAX => Self::Interrupt(vec as usize),
            _ => Self::GernelFault(trap_num),
        }
    }

    /// Get [`TrapReason`] from `trap_num` and `error_code` in trap frame for x86.
    #[cfg(target_arch = "x86_64")]
    pub fn from(trap_num: usize, error_code: usize) -> Self {
        Self::from_x86(trap_num, error_code, || {
            cfg_if! {
                if #[cfg(all(feature = "libos", target_os = "linux"))] {
                    // A hosted kernel cannot read `CR2`; the fault bridge
                    // kept the address the host reported.
                    crate::fault_bridge::fault_address()
                } else {
                    x86_64::registers::control::Cr2::read()
                        .ok()
                        .map(|addr| addr.as_u64() as VirtAddr)
                }
            }
        })
    }

    /// Decode a RISC-V trap from `scause`, split into its interrupt bit and
    /// its code, together with `stval`.
    ///
    /// Not gated on the architecture: there is no RISC-V register access left
    /// in here, and the numbers are the ones the privileged specification
    /// assigns (table "Supervisor cause register after trap"), so a host of
    /// any architecture can check the decision.
    pub fn from_riscv(is_interrupt: bool, code: usize, stval: VirtAddr) -> Self {
        const INSTRUCTION_MISALIGNED: usize = 0;
        const ILLEGAL_INSTRUCTION: usize = 2;
        const BREAKPOINT: usize = 3;
        const LOAD_MISALIGNED: usize = 4;
        const STORE_MISALIGNED: usize = 6;
        const USER_ENV_CALL: usize = 8;
        const INSTRUCTION_PAGE_FAULT: usize = 12;
        const LOAD_PAGE_FAULT: usize = 13;
        const STORE_PAGE_FAULT: usize = 15;

        if is_interrupt {
            return Self::Interrupt(code);
        }
        match code {
            USER_ENV_CALL => Self::Syscall,
            BREAKPOINT => Self::SoftwareBreakpoint,
            ILLEGAL_INSTRUCTION => Self::UndefinedInstruction,
            // There are three misaligned-access exceptions and this knew two
            // of them: a misaligned *load* was reported as a generic kernel
            // fault, so the one of the three a program is most likely to
            // cause was the one that could not be told apart from a fault the
            // kernel itself took.
            INSTRUCTION_MISALIGNED | LOAD_MISALIGNED | STORE_MISALIGNED => Self::UnalignedAccess,
            LOAD_PAGE_FAULT => Self::PageFault(stval, MMUFlags::READ),
            STORE_PAGE_FAULT => Self::PageFault(stval, MMUFlags::WRITE),
            INSTRUCTION_PAGE_FAULT => Self::PageFault(stval, MMUFlags::EXECUTE),
            _ => Self::GernelFault(code),
        }
    }

    /// Get [`TrapReason`] from `scause` in trap frame for RISC-V.
    #[cfg(target_arch = "riscv64")]
    pub fn from(scause: riscv::register::scause::Scause) -> Self {
        use riscv::register::scause::Trap;
        Self::from_riscv(
            matches!(scause.cause(), Trap::Interrupt(_)),
            scause.code(),
            riscv::register::stval::read(),
        )
    }

    /// Decode an AArch64 exception from the vector-table entry the trap frame
    /// carries (`trap_num`, which is the source and the kind, not the
    /// syndrome) plus `ESR_EL1` and `FAR_EL1`, which the caller reads.
    ///
    /// `irq_num` is asked only for an IRQ, because answering it means going to
    /// the interrupt controller.
    ///
    /// Not gated on the architecture: with the registers passed in there is
    /// nothing target-specific left, and the decision it makes -- what
    /// permission a fault needs, and whether user code took it -- is exactly
    /// what decides whether a process gets its page or a fatal fault.
    pub fn from_aarch64(
        trap_num: usize,
        esr: u32,
        fault_vaddr: VirtAddr,
        irq_num: impl FnOnce() -> usize,
    ) -> Self {
        use crate::{Fault, Kind, Source, Syndrome};

        /// ISS bit 6 of a data abort: set for a write, clear for a read.
        const WNR: u32 = 1 << 6;
        /// ISS bit 8 of a data abort: a cache maintenance instruction (`dc`,
        /// `ic`) faulted. Those report `WnR` set, but they read nothing from
        /// memory nor write it: Linux's `is_write_abort` calls them reads,
        /// and a clean of a page mapped `PROT_READ` that is not mapped yet
        /// (the vDSO's `zx_cache_flush` over a read-only mapping) asking for
        /// WRITE was a fatal `ACCESS_DENIED`.
        const CM: u32 = 1 << 8;

        let source = Source::from_num(trap_num & 0xffff);
        // An exception from a lower exception level is one user code took;
        // anything else the kernel took itself. The permission check a page
        // fault ends in is `mapping_flags.contains(access_flags)`, so calling
        // every abort a user one made the kernel's own touch of a
        // kernel-only mapping a fatal fault.
        let user = if source.is_some_and(Source::is_user) {
            MMUFlags::USER
        } else {
            MMUFlags::empty()
        };
        // Translation, access-flag and permission faults are the three the
        // address space can answer -- map the page, set its accessed bit,
        // or refuse. Anything else (an address-size fault, an external abort
        // off the bus, a TLB conflict) is not a question about a mapping, and
        // handing it to the fault handler turns a hardware error into a
        // retry loop. Linux splits them the same way (`fault_info` in
        // `arch/arm64/mm/fault.c`).
        let addressable = |kind: Fault| {
            matches!(
                kind,
                Fault::Translation | Fault::AccessFlag | Fault::Permission
            )
        };
        match Kind::from_num((trap_num >> 16) & 0xffff) {
            Some(Kind::Synchronous) => match Syndrome::from(esr) {
                // `brk #imm` is the software breakpoint on this architecture:
                // what a debugger plants, what `__builtin_trap()` and
                // `abort()` compile to. It used to fall through to
                // `GernelFault` -- SIGTRAP became SIGSEGV for user code, and
                // a `brk` the kernel took reached `sync_handler`'s catch-all,
                // which reports and returns *without advancing ELR*, so the
                // same instruction re-executed for ever.
                //
                // What did answer `SoftwareBreakpoint` was EC 0b11000x, the
                // hardware breakpoint armed through the debug registers.
                // That one is x86's #DB, not its int3, and `TrapReason` has
                // had a name for it all along: `from_x86` maps
                // `DEBUG_VECTOR` to `HardwareBreakpoint` and
                // `BREAKPOINT_VECTOR` to `SoftwareBreakpoint`.
                Syndrome::Brk(_) => Self::SoftwareBreakpoint,
                Syndrome::Breakpoint | Syndrome::Step | Syndrome::Watchpoint => {
                    Self::HardwareBreakpoint
                }
                // EC 0b000000 ("unknown reason") is what an unallocated
                // instruction raises, and 0b001110 an illegal execution
                // state. Both are SIGILL on the other two architectures
                // (`INVALID_OPCODE_VECTOR` on x86_64, `ILLEGAL_INSTRUCTION`
                // on riscv64) and were a generic kernel fault here, which
                // `cpu_fault_signal` turns into SIGSEGV.
                Syndrome::Unknown | Syndrome::IllegalExecutionState => Self::UndefinedInstruction,
                Syndrome::Svc(_) => Self::Syscall,
                // It used to ask for READ | WRITE on every data abort, which
                // no read-only mapping can satisfy: reading a page mapped
                // `PROT_READ` was a fatal fault rather than a page to map.
                // The architecture says which it was, in one bit.
                Syndrome::DataAbort { kind, level: _ } if addressable(kind) => {
                    let access = if esr & WNR != 0 && esr & CM == 0 {
                        MMUFlags::WRITE
                    } else {
                        MMUFlags::READ
                    };
                    Self::PageFault(fault_vaddr, access | user)
                }
                // And this knew only the permission fault, so an instruction
                // fetch from a page that was merely not mapped yet -- demand
                // paging, the ordinary case -- never reached the handler that
                // would have mapped it.
                Syndrome::InstructionAbort { kind, level: _ } if addressable(kind) => {
                    Self::PageFault(fault_vaddr, MMUFlags::EXECUTE | user)
                }
                Syndrome::PCAlignmentFault | Syndrome::SpAlignmentFault => Self::UnalignedAccess,
                _ => Self::GernelFault(esr as usize),
            },
            Some(Kind::Irq) => Self::Interrupt(irq_num()),
            _ => Self::GernelFault(esr as usize),
        }
    }

    /// Get [`TrapReason`] from `trap_num` in trap frame for AArch64.
    #[cfg(target_arch = "aarch64")]
    pub fn from(trap_num: usize) -> Self {
        use cortex_a::registers::{ESR_EL1, FAR_EL1};
        use tock_registers::interfaces::Readable;
        Self::from_aarch64(trap_num, ESR_EL1.get() as u32, FAR_EL1.get() as _, || {
            #[cfg(not(feature = "libos"))]
            {
                use crate::hal_fn::mem::phys_to_virt;
                use crate::KCONFIG;
                zcore_drivers::irq::gic_400::get_irq_num(
                    phys_to_virt(KCONFIG.gic_base + 0x1_0000),
                    phys_to_virt(KCONFIG.gic_base),
                )
            }
            #[cfg(feature = "libos")]
            {
                // TODO: interrupt in libOS
                usize::MAX
            }
        })
    }
}

/// The first register a return to ring 3 would load and the CPU refuses,
/// with its value; `None` when all three can make the trip.
///
/// `rip`, `fsbase` and `gsbase` reach the processor on the way OUT of the
/// kernel: the two bases through `wrmsr` in `syscall_return`, the
/// instruction pointer through `iretq` -- or `sysretq`, which on Intel checks
/// `rcx` before it drops to ring 3. Every one of them raises #GP when the
/// address is not canonical, and raises it in ring 0, where this kernel has
/// nothing to do with a #GP but panic. So a process that got a non-canonical
/// value into any of the three took the machine down with it: the `rip` of a
/// signal frame its handler rewrote before `sigreturn`, a handler address
/// passed to `sigaction`, an ELF entry point, a `CLONE_SETTLS` pointer.
///
/// Canonical for 4-level paging, bits 63..47 all equal: this kernel does not
/// turn on LA57, and user space ends far below 2^47 anyway.
#[cfg(target_arch = "x86_64")]
pub fn noncanonical_user_register(g: &GeneralRegs) -> Option<(&'static str, usize)> {
    let canonical = |addr: usize| ((addr << 16) as isize >> 16) as usize == addr;
    [("rip", g.rip), ("fsbase", g.fsbase), ("gsbase", g.gsbase)]
        .iter()
        .copied()
        .find(|&(_, value)| !canonical(value))
}

/// User context saved on trap.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct UserContext(UserContextInner);

/// DEBUG: dirección donde el asm de trap guardó el último `GeneralRegs` (x86_64
/// bare). Se compara con [`UserContext::dbg_ctx_addr`].
#[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
pub fn dbg_asm_save_addr() -> usize {
    trapframe::dbg_save_addr()
}
#[cfg(not(all(target_arch = "x86_64", not(feature = "libos"))))]
pub fn dbg_asm_save_addr() -> usize {
    0
}

impl UserContext {
    /// Create an empty user context.
    pub fn new() -> Self {
        let context = UserContextInner::default();
        Self(context)
    }

    /// An empty context that carries the raw x86 trap cause `trap_num` with
    /// `error_code`, so [`Self::trap_reason`] reports the trap it names.
    ///
    /// x86_64 only, and that is the fact rather than an omission: here the
    /// cause is saved in the frame by the trap entry, so it can be put there.
    /// On RISC-V `trap_reason` reads `scause` -- a live CSR of the hart, not
    /// anything the frame holds -- and on AArch64 the syndrome comes from
    /// `ESR_EL1`, so neither has a frame to write the cause into.
    ///
    /// For the layers above, which read the reason off a context and route on
    /// it: the trap router in `zcore-loader` turns each cause into a signal,
    /// and there is no other way to hand it one to decide about.
    /// `PAGE_FAULT_VECTOR` is the exception -- decoding it reads `CR2` for the
    /// faulting address, which is the live register of whoever is running --
    /// so a context built with vector 14 says nothing about any fault.
    #[cfg(target_arch = "x86_64")]
    pub fn with_raw_trap(trap_num: usize, error_code: usize) -> Self {
        Self(UserContextInner {
            trap_num,
            error_code,
            ..Default::default()
        })
    }

    /// The `rflags` a user thread starts with on x86_64: interrupts enabled,
    /// IOPL 0, bit 1 (always set). The same `0x202` Zircon and Linux use.
    #[cfg(target_arch = "x86_64")]
    pub const USER_RFLAGS: usize = 0x200 | 0x2;

    /// Initialize the context for entry into userspace.
    /// Note: if the number of args < 3, please fill with zeros
    /// Eg: ctx.setup_uspace(pc_, sp_, &[arg1, arg2, 0])
    pub fn setup_uspace(&mut self, pc: usize, sp: usize, args: &[usize; 3]) {
        cfg_if! {
            if #[cfg(target_arch = "x86_64")] {
                self.0.general.rip = pc;
                self.0.general.rsp = sp;
                self.0.general.rdi = args[0];
                self.0.general.rsi = args[1];
                self.0.general.rdx = args[2];
                // IF = 1, IOPL = 0 and the always-set bit 1: what Linux and
                // Zircon start a user thread with. IOPL 3 used to stand in
                // for an I/O permission bitmap, and it also let user code
                // run `cli`/`sti`; a thread's `rflags` written through
                // `zx_thread_write_state` keeps the kernel's bits, so with
                // IOPL 3 the value read back never matched the one written
                // (`Threads.WritingGeneralRegisterState`). Port I/O from
                // user space is `iopl(2)`/`ioperm(2)`'s to grant, like Linux.
                self.0.general.rflags = Self::USER_RFLAGS;
            } else if #[cfg(target_arch = "aarch64")] {
                self.0.elr = pc;
                self.0.sp = sp;
                self.0.general.x0 = args[0];
                self.0.general.x1 = args[1];
                self.0.general.x2 = args[2];
                // Mask SError exceptions (currently unhandled).
                // TODO
                self.0.spsr = 1 << 8;
            } else if #[cfg(target_arch = "riscv64")] {
                self.0.sepc = pc;
                self.0.general.sp = sp;
                self.0.general.a0 = args[0];
                self.0.general.a1 = args[1];
                self.0.general.a2 = args[2];
                // SUM = 1, FS = 0b11, SPIE = 1
                self.0.sstatus = 1 << 18 | 0b11 << 13 | 1 << 5;
                // VS = Off: the vector unit is switched on for this thread
                // by its first vector instruction, which traps as illegal
                // and is retried with a zeroed state (`vector_first_use`).
                // Entering with it on would hand a new thread whatever the
                // last thread left in the register file. See `enter_uspace`
                // and `trapframe::VectorState`.
            }
        }
    }

    /// Send this thread back to user mode in **32-bit compatibility mode**
    /// (i386) rather than 64-bit mode, or stop doing so.
    ///
    /// This is Linux's `CONFIG_COMPAT`: the thread keeps running on the same
    /// 64-bit kernel, under the same page tables, but ring 3 executes with a
    /// code segment whose descriptor has `L=0`, so the CPU decodes 32-bit
    /// instructions, truncates addresses to 32 bits and reaches the kernel
    /// through `int $0x80` instead of `syscall`.
    ///
    /// Set once, by the loader, for a thread whose image is an ELF32. There is
    /// no half-way state: everything that reads a register out of this context
    /// -- the syscall number and its arguments, a signal frame, `ptrace` --
    /// has to ask [`Self::is_compat32`] first, because the width of what the
    /// thread wrote there is not visible in the register itself.
    #[cfg(target_arch = "x86_64")]
    pub fn set_compat32(&mut self, compat: bool) {
        self.0.compat32 = usize::from(compat);
    }

    /// Whether this thread runs in 32-bit compatibility mode: see
    /// [`Self::set_compat32`].
    #[cfg(target_arch = "x86_64")]
    pub fn is_compat32(&self) -> bool {
        self.0.compat32 != 0
    }

    /// Install a 32-bit TLS descriptor in one of this thread's three slots,
    /// and hand back the selector ring 3 loads into `%gs` to reach it.
    ///
    /// This is the kernel half of `set_thread_area(2)`. The descriptor is
    /// already assembled -- see [`CompatUserDesc`] -- because the shape of
    /// the `struct user_desc` it came from is the system-call layer's
    /// business, and the shape of a GDT descriptor is this one's.
    ///
    /// The descriptors stay with the thread. They reach a CPU's GDT on the
    /// way to user mode, in [`UserContext::enter_uspace`], because the slots
    /// are per-CPU scratch and the thread does not always wake up where it
    /// stopped.
    #[cfg(target_arch = "x86_64")]
    pub fn set_compat_tls(&mut self, entry: usize, desc: u64) -> Option<u16> {
        if entry >= self.0.compat_tls.len() {
            return None;
        }
        self.0.compat_tls[entry] = desc;
        Some(compat_tls_selector(entry))
    }

    /// [`Self::set_compat_tls`] plus what it means for the saved `%gs`, which
    /// is what `set_thread_area(2)` and a 32-bit `CLONE_SETTLS` both do.
    ///
    /// A descriptor that is installed is the one ring 3 is about to load, so
    /// its selector is recorded. An emptied slot clears `%gs` **only if `%gs`
    /// names that slot**: the return path must not reload a selector whose
    /// descriptor is now zero, but a thread that frees one slot while its
    /// `%gs` points at another keeps its thread pointer.
    #[cfg(target_arch = "x86_64")]
    pub fn install_compat_tls(&mut self, entry: usize, desc: u64) -> Option<u16> {
        let selector = self.set_compat_tls(entry, desc)?;
        if desc != 0 {
            self.set_compat_gs(selector);
        } else if self.compat_gs() & !3 == selector & !3 {
            self.set_compat_gs(0);
        }
        Some(selector)
    }

    /// The descriptor in one of this thread's three 32-bit TLS slots, or
    /// `None` for a slot it never claimed. The kernel half of
    /// `get_thread_area(2)`.
    #[cfg(target_arch = "x86_64")]
    pub fn compat_tls(&self, entry: usize) -> Option<u64> {
        match self.0.compat_tls.get(entry) {
            Some(&0) | None => None,
            Some(&desc) => Some(desc),
        }
    }

    /// How many 32-bit TLS slots a thread has, which is the range
    /// `set_thread_area` accepts as an `entry_number`.
    #[cfg(target_arch = "x86_64")]
    pub fn compat_tls_slots() -> usize {
        COMPAT_TLS_ENTRIES
    }

    /// Remember the selector ring 3 put in `%gs`, so the return path can put
    /// it back: `iretq` reloads `CS` and `SS` and nothing else.
    ///
    /// Called with what `set_thread_area` just handed out, which is what musl
    /// loads immediately afterwards. A thread that loads some other selector
    /// itself is not followed -- the kernel would have to trap every `mov`
    /// into a segment register to know -- and that is the same bargain Linux
    /// makes.
    #[cfg(target_arch = "x86_64")]
    pub fn set_compat_gs(&mut self, selector: u16) {
        self.0.compat_gs = selector as usize;
    }

    /// The selector this thread has in `%gs`, or 0 if it never set one.
    #[cfg(target_arch = "x86_64")]
    pub fn compat_gs(&self) -> u16 {
        self.0.compat_gs as u16
    }

    /// Setup return addr
    pub fn set_ra(&mut self, _ra: usize) {
        cfg_if! {
            if #[cfg(target_arch = "riscv64")] {
                self.0.general.ra = _ra;
            } else if #[cfg(target_arch = "x86_64")] {
                error!("Please set return addr via stack!");
            } else if #[cfg(target_arch = "aarch64")] {
                self.0.general.x30 = _ra;
            } else {
                unimplemented!("Unsupported arch!");
            }
        }
    }

    pub fn enable_extended_state(&mut self) {}

    /// Stands in for the trip to user mode when [`noncanonical_user_register`]
    /// says the CPU would refuse it: the context comes back as though the
    /// processor had raised #GP(0) in ring 3. That is what Linux makes of the
    /// same state -- `fixup_bad_iret` hands the kernel's own #GP on the
    /// `iretq` to the user -- and what the run loops already answer, Linux's
    /// with `SIGSEGV`/`SI_KERNEL`. Returns whether it did.
    #[cfg(target_arch = "x86_64")]
    pub fn refuse_noncanonical_entry(&mut self) -> bool {
        let Some((reg, value)) = noncanonical_user_register(&self.0.general) else {
            return false;
        };
        warn!(
            "not entering user mode: {} = {:#x} is not canonical; reporting #GP",
            reg, value
        );
        self.0.trap_num = 13;
        self.0.error_code = 0;
        true
    }

    /// Stands in for the trip to user mode when the HOST would refuse to load
    /// a segment base this guest asked for. Returns whether it did.
    ///
    /// A libos guest's bases go out through `arch_prctl`, and Linux refuses a
    /// base that is not a user address: `ARCH_SET_FS` answers `EPERM` for
    /// anything in the kernel half. The asm that sets them has nowhere to
    /// report that, so the base silently stayed whatever it was, the guest ran
    /// on with the old one, and never took the fault it had asked for.
    ///
    /// Measured in a libos build in this container, from
    /// `Property.RegisterFsNonuser` and `Property.RegisterGsNonuser` of the
    /// Zircon core tests, which set a kernel-half base and then wait for the
    /// exception the thread must raise:
    ///
    /// ```text
    /// fsgsbase.cc:375: Expected wait_channel.pending & ZX_CHANNEL_READABLE
    ///   Expected: true
    ///   Which is: 0
    /// ```
    ///
    /// On hardware this does not arise: `wrmsr` takes a canonical kernel-half
    /// base, and the fault then comes from the guest's first FS-relative
    /// access, which is what the test is waiting for. So this is the libos
    /// path standing in for that fault, the same way
    /// [`refuse_noncanonical_entry`](Self::refuse_noncanonical_entry) stands
    /// in for the one the CPU would have raised on the way out.
    #[cfg(all(feature = "libos", target_arch = "x86_64"))]
    pub fn refuse_kernel_half_base(&mut self) -> bool {
        /// One past the highest base the HOST will accept.
        ///
        /// Not `0x0000_8000_0000_0000`, the first non-canonical address, but a
        /// page below it. Linux's `do_arch_prctl_64` refuses a base with
        /// `-EPERM` when `arg2 >= TASK_SIZE_MAX`, and `TASK_SIZE_MAX` on a
        /// four-level host is `(1 << 47) - PAGE_SIZE`: the last user page is
        /// reserved. A base of exactly `0x7fff_ffff_f000` is canonical, is a
        /// user address, and is still rejected -- which is precisely the case
        /// this check exists for, because the assembly setter has no way to
        /// report the refusal and would silently keep the previous base. A
        /// five-level host would take it; being a page strict there only means
        /// reporting the `#GP` that the guest's own 48-bit rules call for
        /// anyway.
        const USER_MAX: usize = 0x0000_7fff_ffff_f000;

        let bases = [
            ("fsbase", self.0.general.fsbase),
            ("gsbase", self.0.general.gsbase),
        ];
        let Some((reg, value)) = bases.iter().copied().find(|&(_, value)| value >= USER_MAX) else {
            return false;
        };
        warn!(
            "not entering user mode: {} = {:#x} is not a user address; reporting #GP",
            reg, value
        );
        self.0.trap_num = 13;
        self.0.error_code = 0;
        true
    }

    /// Switch to user mode.
    pub fn enter_uspace(&mut self) {
        // A wake this thread's poll kept from a halted CPU, expecting it to
        // block (`SCHED=eclipse` rule 1): it is going back to user mode
        // instead, so the wake is sent now. One load when there is none.
        #[cfg(target_os = "none")]
        executor::flush_deferred_wake();
        cfg_if! {
            if #[cfg(feature = "libos")] {
                // The two the host would refuse, answered here instead of
                // being dropped on the floor by the asm that loads them.
                #[cfg(target_arch = "x86_64")]
                if self.refuse_noncanonical_entry() || self.refuse_kernel_half_base() {
                    return;
                }
                // Before the trip out, while the kernel's own thread area is
                // still loaded: the fault bridge's handler needs a stack of
                // its own on this host thread. See `libos::fault_bridge`.
                #[cfg(all(
                    target_os = "linux",
                    any(target_arch = "x86_64", target_arch = "aarch64")
                ))]
                crate::fault_bridge::ensure_altstack();
                // The time slice: a host timer that ticks this thread every
                // 10 ms. A tick that lands out in the guest comes back as
                // the timer interrupt; one that landed on the kernel's side
                // since the last trip is honoured here, before going out, as
                // that same interrupt with nothing run. See
                // `libos::fault_bridge::PREEMPT_VECTOR`.
                #[cfg(all(
                    target_os = "linux",
                    any(target_arch = "x86_64", target_arch = "aarch64")
                ))]
                {
                    crate::fault_bridge::ensure_tick();
                    if crate::fault_bridge::take_resched() {
                        self.0.trap_num = crate::fault_bridge::PREEMPT_VECTOR;
                        #[cfg(target_arch = "x86_64")]
                        {
                            self.0.error_code = 0;
                        }
                        return;
                    }
                }
                // On aarch64 the guest never walks back into the kernel: every
                // way back is a host signal, and the handler fills THIS context
                // from the signal's. It has to be told which one is out.
                #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
                crate::fault_bridge::publish_context(&mut self.0);
                self.0.run_fncall()
            } else {
                // The TSS's I/O bitmap: on for this trip if and only if the
                // caller armed it for this thread (`crate::ioport`), off
                // otherwise. First, before any way back without going out,
                // so an arming never outlives the trip it was made for.
                #[cfg(target_arch = "x86_64")]
                trapframe::ioport::enter();
                #[cfg(target_arch = "x86_64")]
                if self.refuse_noncanonical_entry() {
                    return;
                }
                self.dbg_validate_user_ctx("before enter_uspace");
                // Linux's `load_TLS`, in the place Linux calls it from: the
                // three descriptors are the thread's, the GDT slots are the
                // running CPU's, and a thread does not always wake up on the
                // CPU it stopped on. Loading them here, on every trip out,
                // is what makes the selector in `%gs` mean the same thing
                // wherever the thread is scheduled.
                //
                // Only for a compat thread, and only when it has claimed a
                // slot: a 64-bit thread has no 32-bit thread area, and
                // writing the slots for one would cost a CPU's GDT write per
                // return for nothing.
                #[cfg(target_arch = "x86_64")]
                if self.0.compat32 != 0 && self.0.compat_tls.iter().any(|&d| d != 0) {
                    trapframe::load_compat_tls(&self.0.compat_tls);
                }
                // There used to be a `[rbpfix]` here that rewrote a user `rbp`
                // found inside the kernel physmap window (0xffff_8000_...) on
                // the theory that "ring 3 can never legitimately hold it". It
                // can. Alpine builds Firefox without frame pointers, so `rbp`
                // is an ordinary GPR there, and SpiderMonkey's NaN-boxing tag
                // mask is exactly 0xffff_8000_0000_0000 (`JSVAL_TAG_MASK`).
                // Every timer/IPI landing in libxul code that held that mask
                // in `rbp` came back with `rbp = 0`, silently breaking the
                // Value type tests the code was in the middle of -- that is a
                // content process crashing "at random" in JS. The kernel never
                // dereferences a user `rbp`; it must not edit it either.
                //
                // NMIs are the kernel's own business and must never reach the
                // thread: swallow them here and re-enter, exactly as the
                // kernel-mode `trap_handler` records and returns. The kernel
                // sends NMIs to its peers as a "where are you stuck?" probe and
                // to kick a CPU that is starving a TLB shootdown
                // (`nmi_kick_pending_targets`), and vector 2 is not in the
                // maskable-interrupt range, so `TrapReason::from` classified it
                // as `GernelFault(2)` -- which the Linux path turns into
                // SIGSEGV. Every user process running on another core when the
                // kernel broadcast an NMI died on the spot, at whatever
                // instruction it happened to be executing: lunarbg killed
                // mid-`subss` (a register-only SSE op that cannot fault),
                // labwc, the bar and PulseAudio going down together in the same
                // second, with a fault report naming innocent code.
                #[cfg(target_arch = "x86_64")]
                loop {
                    self.0.run();
                    if self.0.trap_num != 2 {
                        break;
                    }
                    // Same two jobs as the kernel-mode handler: record where
                    // this CPU was (a user RIP is a true answer to "stuck
                    // where?" -- it says the CPU is in userspace, not wedged in
                    // the kernel), then service a shootdown the peer escalated
                    // to an NMI because no maskable IPI could land. Both are
                    // NMI-safe: no locks, no allocation, nothing printed.
                    // No frame pointer: this NMI interrupted ring 3, and a
                    // user `rbp` is not a chain the banner may walk.
                    crate::kstats::note_nmi_rip(self.0.general.rip as u64, 0);
                    crate::common::ipi::tlb_shootdown_ack_nmi();
                    self.dbg_validate_user_ctx("after NMI from user");
                }
                // Interrupts OFF before `run_user`. The riscv trap entry
                // decides "from user?" by `sscratch != 0`, and `run_user`
                // sets `sscratch` to this context some seventy instructions
                // before its `sret` -- the whole register restore runs with
                // the flag already raised. A timer or IPI landing in that
                // window (the idle loop re-enables `SIE` on every hart but
                // the boot one, and nothing turned it off again before the
                // trip out) takes the from-user path: `sp` is set to this
                // `UserContext`, the kernel's registers are saved over the
                // user's, and the handler then runs with the context as its
                // stack, pushing frames into the heap below the `Box` -- over
                // the buddy's free-list nodes and whatever else lives there.
                // That was the `#PF` in `Node::insert` on riscv64 bare metal
                // under SMP, with trap_return addresses in the clobbered
                // words. The hardware clears `SIE` on the trap back in, so
                // the state after `run()` is unchanged.
                #[cfg(target_arch = "riscv64")]
                // SAFETY: masks interrupts on this hart for the register
                // restore and `sret`; the trap that returns here has already
                // cleared `SIE` itself, so nothing is left masked.
                unsafe {
                    riscv::register::sstatus::clear_sie();
                }
                // The same window on aarch64, with no flag to misread: the
                // first thing `run_user` does is `mov sp, x0`, so SP_EL1 IS
                // this `UserContext` for the forty-odd instructions up to the
                // `eret`. An IRQ taken there (PSTATE.I clear: the idle loop
                // and every kernel-mode `eret` leave it clear) goes through
                // the current-EL vector, which pushes its frame at `sp - 16`
                // and `__alltraps` another 38 words below that -- below the
                // `Box` when it lands early in the restore -- and
                // `trap_handler` then runs with the heap as its stack. That
                // was the `#PF` in `BuddyAllocator::deallocate` with a
                // non-kernel word where the return address should be, on the
                // aarch64 libc-test job (CI 42197041420). Taking the trap
                // back in sets PSTATE.I, so the state after `run()` is the
                // same as before.
                #[cfg(target_arch = "aarch64")]
                // SAFETY: masks IRQs on this CPU for the register restore and
                // `eret`; the exception that returns here has set PSTATE.I
                // itself, so nothing is left masked that was not already.
                unsafe {
                    core::arch::asm!("msr daifset, #2");
                }
                // A single step (`PTRACE_SINGLESTEP`): the thread goes out
                // with PSTATE.SS set, and the software-step exception comes
                // after its one instruction only while MDSCR_EL1.SS is on.
                // On for this trip exactly when the thread's own SS says so:
                // a thread that is not stepping, with SS clear, would take
                // the exception before its first instruction. The kernel
                // never takes one itself (MDSCR_EL1.KDE is clear).
                #[cfg(target_arch = "aarch64")]
                crate::arch::set_user_step(self.0.spsr & (1 << 21) != 0);
                // The vector register file is the one piece of user state
                // that neither `trap.S` nor the trip out touches: it is
                // switched here, around `run`, and only for the threads that
                // use it. In: a thread with saved state gets it back, since
                // whatever ran on this hart since may have loaded its own.
                // Out: `trap_entry` stored the hart's `sstatus` in the
                // context, and its `VS` says Dirty exactly when user code
                // wrote a vector register or CSR since the last save -- so
                // the state is saved then, and only then, and the field is
                // set back to Clean so the next trip can tell again. The
                // kernel is built without V and runs no vector instruction
                // of its own, so between the trap and this save nothing has
                // disturbed the registers.
                //
                // A thread starts with VS Off and no state. Its first vector
                // instruction traps as illegal; `vector_first_use` then gives
                // it a zeroed state, turns VS on in its `sstatus`, and the
                // instruction is retried. From then on the thread is `live`
                // and gets its own state put back before every trip out,
                // whether or not it wrote: a read of a register this thread
                // never loaded would otherwise see what the last thread on
                // this hart left there, and reads do not set Dirty. So the
                // register file never carries one thread's values into
                // another: a thread with VS Off cannot touch it, and a live
                // one always loads its own first.
                #[cfg(target_arch = "riscv64")]
                loop {
                    if self.0.vector.live {
                        // SAFETY: `live` is only set here and by `vector_save`
                        // below, both only on a hart `vector_vlenb()` vouched
                        // for.
                        unsafe { trapframe::vector_restore(&self.0.vector) };
                    }
                    self.0.run();
                    if self.0.sstatus & trapframe::SSTATUS_VS_MASK == trapframe::SSTATUS_VS_DIRTY {
                        // SAFETY: Dirty is only reachable from a context
                        // entered with VS on, which `vector_first_use` gives
                        // only on a hart with a unit the state can hold; and
                        // this is the first thing after `run` returned, on
                        // the same hart.
                        unsafe { trapframe::vector_save(&mut self.0.vector) };
                        self.0.sstatus = (self.0.sstatus & !trapframe::SSTATUS_VS_MASK)
                            | trapframe::SSTATUS_VS_CLEAN;
                    } else if self.vector_first_use() {
                        // The trap was the unit being Off: retry the
                        // instruction with it on. `SIE` is still clear from
                        // the trap in, as the restore above needs.
                        continue;
                    }
                    break;
                }
                #[cfg(not(any(target_arch = "x86_64", target_arch = "riscv64")))]
                self.0.run();
                self.dbg_validate_user_ctx("after trap from user");
            }
        }
    }

    /// riscv64: whether the trap `run` just came back from was this thread's
    /// first vector instruction, and if so, switch the unit on for it.
    ///
    /// The conditions are all three of: the hart has a unit the context can
    /// hold (`vector_vlenb() != 0`), this context's `VS` is still Off, and
    /// the trap is an illegal instruction. Then the state is zeroed and
    /// marked live, `VS` goes to Initial in the context's `sstatus`, and the
    /// caller retries the instruction, which the loader of the zeroed state
    /// precedes. An instruction that is illegal for another reason traps
    /// again on the retry, with `VS` no longer Off, and is reported as it
    /// would have been. This is Linux's `riscv_v_first_use_handler`, with a
    /// zeroed state in place of its allocation.
    #[cfg(target_arch = "riscv64")]
    fn vector_first_use(&mut self) -> bool {
        use riscv::register::scause::{self, Exception, Trap};
        if crate::imp::cpu::vector_vlenb() == 0 {
            return false;
        }
        if self.0.sstatus & trapframe::SSTATUS_VS_MASK != 0 {
            return false;
        }
        if scause::read().cause() != Trap::Exception(Exception::IllegalInstruction) {
            return false;
        }
        self.0.vector = trapframe::VectorState::default();
        self.0.vector.live = true;
        self.0.sstatus =
            (self.0.sstatus & !trapframe::SSTATUS_VS_MASK) | trapframe::SSTATUS_VS_INITIAL;
        true
    }

    /// DEBUG instrumentation: catch a corrupted saved user context (rip/rsp/rbp
    /// pointing into the kernel half) right before we (re)enter user mode and
    /// right after a trap returns. A "before" hit means the saved `GeneralRegs`
    /// were corrupted while sitting in kernel memory (or at save time); pairing
    /// it with the "after" hit localizes the intermittent register-state
    /// corruption behind the `apk` SIGSEGV / "BAD signature".
    #[inline]
    fn dbg_validate_user_ctx(&self, when: &str) {
        #[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
        {
            // No heartbeat counter here. It was one `static` every CPU
            // incremented twice per trip into the kernel and back -- the same
            // cacheline written from all of them on every syscall, which is
            // most of why `getpid` from 20 threads scaled to 13 % of 20x one
            // (Linux: >85 %) -- to print a line every 200 000 traps that said
            // only that traps were happening.
            const USER_MAX: usize = 0x0000_8000_0000_0000;
            // Do NOT treat a low rip/rsp/rbp as corruption: this loader maps PIE
            // executables (apk and the musl dynamic linker `ld-musl`) at base 0
            // (see `Loader::load_impl`: `app_base` is the start of an empty
            // address space, i.e. 0), so genuinely-valid user code, stack and
            // frame pointers legitimately live at very low virtual addresses —
            // a running PIE has rip well below the old 0x1_0000 floor. The
            // earlier `rip < USER_PC_MIN` heuristic therefore mis-fired on every
            // asynchronous trap taken while such a process ran low. The dump that
            // exposed this had trap_num=0xf3 (the IPI vector — an *interrupt*,
            // not a page fault), which proves the CPU was executing normally at
            // that low rip when the IPI arrived; a wild jump to an unmapped low
            // address would have raised #PF (trap_num=0xe) instead.
            //
            // The only reliable corruption signal is a user register pointing
            // into the *kernel* half (>= USER_MAX) — e.g. a user rbp that ended
            // up inside the physmap window (0xffff_8000_…) — so keep just that.
            let g = &self.0.general;
            // `rip` and `rsp` are consumed by the CPU on `sysret`/`iret`, so a
            // kernel-half value there is genuinely fatal. `rbp` (and every other
            // GPR) is never dereferenced by the kernel and may legitimately hold
            // anything: the System V outermost-frame marker `rbp = -1`, or --
            // in frame-pointer-less code such as Alpine's Firefox -- plain data
            // like SpiderMonkey's tag mask 0xffff_8000_0000_0000, which sits
            // exactly at the physmap base. Flagging `rbp` in that window fired
            // on every interrupt taken inside libxul and was the trigger for
            // the (since removed) `[rbpfix]` rewrite that zeroed it. So: rip
            // and rsp only.
            // Except a call into the vsyscall page (`0xffffffffff600000`),
            // which faults with `rip` there by design and which the kernel
            // answers and returns from: no `iret` ever goes there.
            const VSYSCALL_PAGE: usize = 0xffff_ffff_ff60_0000;
            let vsyscall = g.rip & !0xfff == VSYSCALL_PAGE;
            if (g.rip >= USER_MAX && !vsyscall) || g.rsp >= USER_MAX {
                // Out of line: inlined, the report's formatting made this
                // check (twice per trip to user mode) save every
                // callee-saved register and reserve a frame for a path that
                // never runs.
                self.dbg_report_corrupt_user_ctx(when);
            }
        }
        let _ = when;
    }

    /// The report of [`Self::dbg_validate_user_ctx`], kept out of its line.
    #[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
    #[cold]
    #[inline(never)]
    fn dbg_report_corrupt_user_ctx(&self, when: &str) {
        let g = &self.0.general;
        error!(
            "[ctxcheck] {} CORRUPT user ctx cpu={} ctx_addr={:#x}: rip={:#x} rsp={:#x} rbp={:#x} fsbase={:#x} \
             rax={:#x} rbx={:#x} rcx={:#x} rdx={:#x} rsi={:#x} rdi={:#x} \
             r8={:#x} r9={:#x} r10={:#x} r11={:#x} r12={:#x} r13={:#x} r14={:#x} r15={:#x} \
             rflags={:#x} trap_num={:#x} err={:#x}",
            when,
            crate::cpu::cpu_id(),
            core::ptr::addr_of!(self.0.general) as usize,
            g.rip, g.rsp, g.rbp, g.fsbase,
            g.rax, g.rbx, g.rcx, g.rdx, g.rsi, g.rdi,
            g.r8, g.r9, g.r10, g.r11, g.r12, g.r13, g.r14, g.r15,
            g.rflags, self.0.trap_num, self.0.error_code,
        );
    }

    /// DEBUG: leer el `rbp` del contexto de usuario guardado (frame pointer en
    /// x86_64). Usado por el handler de page-fault para comparar el `rbp` guardado
    /// con la dirección que falló.
    pub fn dbg_general_rbp(&self) -> usize {
        cfg_if! {
            if #[cfg(target_arch = "x86_64")] {
                self.0.general.rbp
            } else {
                0
            }
        }
    }

    /// DEBUG: dirección en memoria del `GeneralRegs` de este `UserContext`. Se
    /// compara con [`dbg_asm_save_addr`] (donde el asm guardó de verdad) para
    /// detectar si el save/restore usan memorias distintas.
    pub fn dbg_ctx_addr(&self) -> usize {
        core::ptr::addr_of!(self.0.general) as usize
    }

    /// DEBUG: registros del bucle de histograma de apk para ver cuál sostiene el
    /// puntero corrupto `physmap`. Devuelve (rsi, rdi, r8, r9, r10, r11).
    pub fn dbg_loop_regs(&self) -> (usize, usize, usize, usize, usize, usize) {
        cfg_if! {
            if #[cfg(target_arch = "x86_64")] {
                let g = &self.0.general;
                (g.rsi, g.rdi, g.r8, g.r9, g.r10, g.r11)
            } else {
                (0, 0, 0, 0, 0, 0)
            }
        }
    }

    /// Returns the `error_code` field of the context.
    #[cfg(any(target_arch = "x86_64", doc))]
    #[doc(cfg(target_arch = "x86_64"))]
    pub fn error_code(&self) -> usize {
        self.0.error_code
    }

    /// Returns the saved process status register, `spsr_el1`.
    ///
    /// `zx_thread_read_state`/`write_state` report and restore AArch64's CPSR
    /// from it; the inner context's field is private to this wrapper.
    #[cfg(any(target_arch = "aarch64", doc))]
    #[doc(cfg(target_arch = "aarch64"))]
    pub fn status_register(&self) -> usize {
        self.0.spsr
    }

    /// Sets the saved process status register, `spsr_el1`.
    #[cfg(any(target_arch = "aarch64", doc))]
    #[doc(cfg(target_arch = "aarch64"))]
    pub fn set_status_register(&mut self, spsr: usize) {
        self.0.spsr = spsr;
    }

    /// Returns [`TrapReason`] according to the context.
    ///
    /// Call it ONCE per trap. On aarch64 an interrupt's number comes from
    /// GICC_IAR, and reading that register acknowledges the interrupt: a
    /// second call answers 1023 (spurious) and the interrupt the first one
    /// took is never ended. Log [`raw_trap_reason`](Self::raw_trap_reason).
    pub fn trap_reason(&self) -> TrapReason {
        cfg_if! {
            if #[cfg(target_arch = "x86_64")] {
                // A 32-bit thread reaches the kernel through the `int $0x80`
                // gate, so for it vector 0x80 is a system call and not the
                // software interrupt it would be for anyone else. Decided here
                // rather than in [`TrapReason::from_x86`], which is handed two
                // numbers out of a frame and has no thread to ask -- and it is
                // the thread's mode, not the vector, that settles it.
                if self.0.compat32 != 0 && self.0.trap_num == X86_INT80_VECTOR {
                    return TrapReason::Syscall;
                }
                TrapReason::from(self.0.trap_num, self.0.error_code)
            } else if #[cfg(all(target_arch = "aarch64", feature = "libos"))] {
                // No `ESR_EL1` to read at EL0 (`mrs` of it is SIGILL on the
                // host): the fault bridge wrote the syndrome and the address
                // into the context from what the host's signal said.
                TrapReason::from_aarch64(
                    self.0.trap_num,
                    self.0.esr as u32,
                    self.0.far,
                    || usize::MAX,
                )
            } else if #[cfg(target_arch = "aarch64")] {
                TrapReason::from(self.0.trap_num)
            } else if #[cfg(target_arch = "riscv64")] {
                TrapReason::from(riscv::register::scause::read())
            } else {
                unimplemented!()
            }
        }
    }
    /// Returns a `usize` representing the trap reason. (i.e., IDT vector for x86, `scause` for RISC-V)
    pub fn raw_trap_reason(&self) -> usize {
        cfg_if! {
            if #[cfg(target_arch = "x86_64")] {
                self.0.trap_num
            } else if #[cfg(all(target_arch = "aarch64", feature = "libos"))] {
                self.0.esr
            } else if #[cfg(target_arch = "aarch64")] {
                // `trap_num` is the vector table entry -- source and kind --
                // not the syndrome, so this is the same read `TrapReason::from`
                // makes two functions up, for the same reason: the register is
                // what says *which* fault this was. It was `unimplemented!()`,
                // and `ExceptionContext::from_user_context` reaches it on every
                // page fault that becomes an exception report, so the first
                // unhandled fault in a Zircon process panicked the kernel.
                use cortex_a::registers::ESR_EL1;
                use tock_registers::interfaces::Readable;
                ESR_EL1.get() as usize
            } else if #[cfg(target_arch = "riscv64")] {
                riscv::register::scause::read().bits()
            } else {
                unimplemented!()
            }
        }
    }

    /// The thread's extended register save area (x87, SSE, AVX...), as the
    /// CPU laid it out with XSAVE or FXSAVE. See
    /// [`trapframe::FpState::as_bytes`].
    #[cfg(any(target_arch = "x86_64", doc))]
    #[doc(cfg(target_arch = "x86_64"))]
    pub fn extended_state(&self) -> &[u8] {
        self.0.fpstate.as_bytes()
    }

    /// The thread's extended register save area, to write registers into.
    /// See [`trapframe::FpState::as_bytes_mut`].
    #[cfg(any(target_arch = "x86_64", doc))]
    #[doc(cfg(target_arch = "x86_64"))]
    pub fn extended_state_mut(&mut self) -> &mut [u8] {
        self.0.fpstate.as_bytes_mut()
    }

    /// The XSAVE components the kernel saves and restores for a thread; zero
    /// on the FXSAVE path. See [`trapframe::xsave_components`].
    #[cfg(any(target_arch = "x86_64", doc))]
    #[doc(cfg(target_arch = "x86_64"))]
    pub fn xsave_components() -> u32 {
        trapframe::xsave_components()
    }

    /// The thread's vector registers `q0`-`q31` with `fpcr` and `fpsr`, as
    /// the trap path saved them. See [`trapframe::FpRegs`].
    #[cfg(target_arch = "aarch64")]
    pub fn vector_state(&self) -> &FpRegs {
        &self.0.fp
    }

    /// The thread's vector registers, to write registers into: what the
    /// thread runs with next. See [`trapframe::FpRegs`].
    #[cfg(target_arch = "aarch64")]
    pub fn vector_state_mut(&mut self) -> &mut FpRegs {
        &mut self.0.fp
    }

    /// The thread's `f0`-`f31` and `fcsr`, as the trap path saved them.
    /// See [`trapframe::FpRegs`].
    #[cfg(target_arch = "riscv64")]
    pub fn fp_state(&self) -> &FpRegs {
        &self.0.fp
    }

    /// The thread's floating-point registers, to write registers into:
    /// what the thread runs with next.
    #[cfg(target_arch = "riscv64")]
    pub fn fp_state_mut(&mut self) -> &mut FpRegs {
        &mut self.0.fp
    }

    /// Returns the reference of general registers.
    pub fn general(&self) -> &GeneralRegs {
        &self.0.general
    }

    /// Returns the mutable reference of general registers.
    pub fn general_mut(&mut self) -> &mut GeneralRegs {
        &mut self.0.general
    }

    fn field_ref(&mut self, which: UserContextField) -> &mut usize {
        cfg_if! {
            if #[cfg(target_arch = "x86_64")] {
                match which {
                    UserContextField::InstrPointer => &mut self.0.general.rip,
                    UserContextField::StackPointer => &mut self.0.general.rsp,
                    UserContextField::ThreadPointer => &mut self.0.general.fsbase,
                    UserContextField::AbiRegister => &mut self.0.general.r15,
                    UserContextField::ReturnValue => &mut self.0.general.rax,
                    UserContextField::CpuFlags => &mut self.0.general.rflags,
                }
            } else if #[cfg(target_arch = "aarch64")] {
                match which {
                    UserContextField::InstrPointer => &mut self.0.elr,
                    UserContextField::StackPointer => &mut self.0.sp,
                    UserContextField::ThreadPointer => &mut self.0.tpidr,
                    UserContextField::AbiRegister => &mut self.0.general.x18,
                    UserContextField::ReturnValue => &mut self.0.general.x0,
                    UserContextField::CpuFlags => &mut self.0.spsr,
                }
            } else if #[cfg(target_arch = "riscv64")] {
                match which {
                    UserContextField::InstrPointer => &mut self.0.sepc,
                    UserContextField::StackPointer => &mut self.0.general.sp,
                    UserContextField::ThreadPointer => &mut self.0.general.tp,
                    UserContextField::AbiRegister => &mut self.0.general.gp,
                    UserContextField::ReturnValue => &mut self.0.general.a0,
                    UserContextField::CpuFlags => &mut self.0.sstatus,
                }
            } else {
                unimplemented!()
            }
        }
    }

    /// Read a field of the context.
    pub fn get_field(&mut self, which: UserContextField) -> usize {
        *self.field_ref(which)
    }

    /// Write a field of the context.
    pub fn set_field(&mut self, which: UserContextField, value: usize) {
        *self.field_ref(which) = value;
    }

    /// Advance the instruction pointer in trap handler on some architecture.
    pub fn advance_pc(&mut self, reason: TrapReason) {
        cfg_if! {
            if #[cfg(target_arch = "riscv64")] {
                if let TrapReason::Syscall = reason { self.0.sepc += 4 }
            } else {
                let _ = reason;
            }
        }
    }
}

impl Default for UserContext {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for UserContext {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.0.fmt(f)
    }
}

cfg_if! {
    if #[cfg(target_arch = "x86_64")] {
        /// X86 vector registers.
        #[repr(C, align(16))]
        #[derive(Debug, Copy, Clone)]
        pub struct VectorRegs {
            pub fcw: u16,
            pub fsw: u16,
            pub ftw: u8,
            pub _pad0: u8,
            pub fop: u16,
            pub fip: u32,
            pub fcs: u16,
            pub _pad1: u16,

            pub fdp: u32,
            pub fds: u16,
            pub _pad2: u16,
            pub mxcsr: u32,
            pub mxcsr_mask: u32,

            pub mm: [U128; 8],
            pub xmm: [U128; 16],
            pub reserved: [U128; 3],
            pub available: [U128; 3],
        }

        // https://xem.github.io/minix86/manual/intel-x86-and-64-manual-vol1/o_7281d5ea06a5b67a-274.html
        impl Default for VectorRegs {
            fn default() -> Self {
                VectorRegs {
                    fcw: 0x37f,
                    mxcsr: 0x1f80,
                    ..unsafe { core::mem::zeroed() }
                }
            }
        }

        // workaround: libcore has bug on Debug print u128 ??
        #[derive(Default, Clone, Copy)]
        #[repr(C, align(16))]
        pub struct U128(pub [u64; 2]);

        impl fmt::Debug for U128 {
            fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
                write!(f, "{:#016x}_{:016x}", self.0[1], self.0[0])
            }
        }
    }
}

/// Host tests for the trap decoders.
///
/// What a trap *was* is the first thing the kernel decides about it and the
/// last thing anything else can second-guess: a page fault that is read as a
/// fatal fault kills the process, and one read as the wrong kind of access is
/// refused by the permission check that comes after. Until now the decision
/// could only be observed on the machine that produced the trap, and two of
/// the three architectures are ones nobody here has.
///
/// With the registers passed in rather than read, all three decode on any
/// host. The AArch64 and RISC-V halves are the point: the CI runs neither,
/// so every divergence below was one only a real board would ever have
/// reported, by failing.
/// The translation between Linux's `struct user_desc` and a GDT descriptor,
/// which is the whole of what `set_thread_area` has to get right.
///
/// It is worth testing bit by bit because nothing else will catch it. A
/// descriptor with the base in the wrong three places does not fail: it hands
/// the thread a thread pointer that is almost its own, and the first TLS read
/// returns somebody else's memory.
#[cfg(all(test, target_arch = "x86_64"))]
mod compat_tls_tests {
    use super::*;

    /// A thread pointer as musl asks for one: a flat, 4 GiB, 32-bit, writable
    /// data segment whose base IS the thread pointer.
    fn musl_tls(base: u32) -> CompatUserDesc {
        CompatUserDesc {
            entry_number: u32::MAX,
            base_addr: base,
            limit: 0xfffff,
            seg_32bit: true,
            contents: 0,
            read_exec_only: false,
            limit_in_pages: true,
            seg_not_present: false,
            useable: true,
        }
    }

    /// The base is split across THREE fields of a descriptor, 16 bits then 8
    /// then 8, and the limit across two. A base that comes back whole is the
    /// one thing this translation exists to do.
    #[test]
    fn the_base_and_the_limit_survive_being_taken_apart() {
        let desc = musl_tls(0xdead_beef).to_descriptor();
        assert_eq!((desc >> 16) & 0xffff, 0xbeef, "base0 {:#x}", desc);
        assert_eq!((desc >> 32) & 0xff, 0xad, "base1 {:#x}", desc);
        assert_eq!((desc >> 56) & 0xff, 0xde, "base2 {:#x}", desc);
        let back = CompatUserDesc::from_descriptor(0, desc);
        assert_eq!(back.base_addr, 0xdead_beef);
        assert_eq!(back.limit, 0xfffff);
    }

    /// And the whole structure survives the round trip, for every field that
    /// reaches the descriptor at all, `useable` included.
    #[test]
    fn a_descriptor_round_trips_through_both_directions() {
        for base in [0, 1, 0xffff, 0x1_0000, 0xffff_ffff, 0xdead_beef] {
            for limit in [0, 1, 0xffff, 0xf_ffff] {
                for (bits, pages) in [(false, false), (true, false), (true, true)] {
                    let mut info = musl_tls(base);
                    info.limit = limit;
                    info.seg_32bit = bits;
                    info.limit_in_pages = pages;
                    info.entry_number = 2;
                    for useable in [false, true] {
                        info.useable = useable;
                        let back = CompatUserDesc::from_descriptor(2, info.to_descriptor());
                        assert_eq!(back, info, "base {:#x} limit {:#x}", base, limit);
                    }
                }
            }
        }
    }

    /// `useable` lives in `AVL`, bit 52: Linux's `fill_ldt` writes
    /// `desc->avl = info->useable` and `fill_user_desc` reads it back, so
    /// `set_thread_area` then `get_thread_area` keeps it.
    #[test]
    fn the_useable_bit_is_kept_in_avl_as_linux_keeps_it() {
        let mut info = musl_tls(0x1000);
        info.useable = true;
        let desc = info.to_descriptor();
        assert_eq!((desc >> 52) & 1, 1, "AVL is clear: {:#x}", desc);
        assert!(CompatUserDesc::from_descriptor(0, desc).useable);
        info.useable = false;
        assert_eq!((info.to_descriptor() >> 52) & 1, 0);
    }

    /// The two bits the caller does not get to choose. `DPL` is 3 because a
    /// descriptor ring 3 loads is a ring-3 descriptor or it is a hole in the
    /// kernel; `L` is 0 because a thread area is not a 64-bit code segment.
    /// Neither is a field of `user_desc`, so neither can be asserted through
    /// the round trip -- only here, on the bits themselves.
    #[test]
    fn the_privilege_level_is_three_and_the_long_bit_is_clear() {
        let desc = musl_tls(0x1000).to_descriptor();
        assert_eq!((desc >> 45) & 0b11, 3, "DPL is not 3: {:#x}", desc);
        assert_eq!((desc >> 53) & 1, 0, "L is set: {:#x}", desc);
        assert_eq!((desc >> 44) & 1, 1, "S is clear: {:#x}", desc);
        assert_eq!((desc >> 47) & 1, 1, "P is clear: {:#x}", desc);
        // The accessed bit, set here rather than left for the CPU to set on
        // the first load -- which would be a write to the GDT.
        assert_eq!(desc & (1 << 40), 1 << 40, "A is clear: {:#x}", desc);
    }

    /// A data segment has to come out writable, and `read_exec_only` has to
    /// turn that off: the bit is inverted between the two representations, so
    /// a straight copy would hand out a read-only thread area that musl
    /// cannot write its own TLS through.
    #[test]
    fn the_writable_bit_is_inverted_not_copied() {
        let mut info = musl_tls(0x1000);
        assert_eq!(info.to_descriptor() >> 41 & 1, 1, "not writable");
        info.read_exec_only = true;
        assert_eq!(info.to_descriptor() >> 41 & 1, 0, "still writable");
        assert!(CompatUserDesc::from_descriptor(0, info.to_descriptor()).read_exec_only);
    }

    /// `LDT_empty`: all zeroes but for the two negative flags is a thread
    /// giving a slot back, and it has to zero the entry rather than store a
    /// descriptor that merely says "not present".
    #[test]
    fn clearing_a_slot_is_a_zero_descriptor_and_not_a_present_one() {
        let empty = CompatUserDesc::empty(1);
        assert!(empty.is_empty());
        assert_eq!(empty.to_descriptor(), 0);
        // And it is not mistaken for an ordinary not-present descriptor,
        // which keeps its base and limit.
        let mut not_present = musl_tls(0x1000);
        not_present.seg_not_present = true;
        assert!(!not_present.is_empty());
        assert_ne!(not_present.to_descriptor(), 0);
    }

    /// `tls_desc_okay`: only a present 32-bit data segment, or a request to
    /// clear the slot, may become a thread area. A not-present or code
    /// descriptor would make the return path's `mov gs` fault in ring 0.
    #[test]
    fn a_thread_area_is_a_present_32_bit_data_segment_or_nothing() {
        let ok = musl_tls(0x1000);
        assert_eq!(ok.thread_area_descriptor(), Some(ok.to_descriptor()));
        let mut expand_down = ok;
        expand_down.contents = 1;
        assert!(expand_down.thread_area_descriptor().is_some());

        assert_eq!(CompatUserDesc::empty(0).thread_area_descriptor(), Some(0));
        let zero = CompatUserDesc::from_bytes(&[0; 16]);
        assert_eq!(zero.thread_area_descriptor(), Some(0));

        let mut not_present = ok;
        not_present.seg_not_present = true;
        assert_eq!(not_present.thread_area_descriptor(), None);
        for contents in [2, 3] {
            for read_exec_only in [false, true] {
                let mut code = ok;
                code.contents = contents;
                code.read_exec_only = read_exec_only;
                assert_eq!(code.thread_area_descriptor(), None, "{:?}", code);
            }
        }
        let mut sixteen = ok;
        sixteen.seg_32bit = false;
        assert_eq!(sixteen.thread_area_descriptor(), None);
    }

    /// Emptying a slot clears the saved `%gs` only when `%gs` names that
    /// slot; it cleared it whatever slot `%gs` pointed at.
    #[test]
    fn emptying_another_slot_keeps_the_thread_pointer() {
        let desc = musl_tls(0x1000).to_descriptor();
        let mut ctx = UserContext::new();
        let first = ctx.install_compat_tls(0, desc).unwrap();
        let second = ctx.install_compat_tls(1, desc).unwrap();
        assert_eq!(ctx.compat_gs(), second);
        // Back to the first slot, as a thread that reloads %gs itself would
        // be recorded by its next set_thread_area.
        ctx.install_compat_tls(0, desc).unwrap();
        assert_eq!(ctx.compat_gs(), first);
        ctx.install_compat_tls(1, 0).unwrap();
        assert_eq!(ctx.compat_gs(), first, "freeing slot 1 dropped %gs");
        ctx.install_compat_tls(0, 0).unwrap();
        assert_eq!(ctx.compat_gs(), 0, "%gs still names an empty slot");
        assert_eq!(ctx.install_compat_tls(99, desc), None);
    }

    /// The sixteen bytes, as the 32-bit caller laid them out: four little
    /// endian words and then a bitfield whose bit numbering is the part that
    /// has no way of announcing a mistake.
    #[test]
    fn the_sixteen_bytes_are_read_the_way_a_32_bit_caller_wrote_them() {
        let mut bytes = [0u8; 16];
        bytes[0..4].copy_from_slice(&0xffff_ffffu32.to_le_bytes()); // entry -1
        bytes[4..8].copy_from_slice(&0x1234_5678u32.to_le_bytes()); // base
        bytes[8..12].copy_from_slice(&0x000f_ffffu32.to_le_bytes()); // limit
        bytes[12] = 0b0101_0001; // seg_32bit, limit_in_pages, useable
        let info = CompatUserDesc::from_bytes(&bytes);
        assert_eq!(info.entry_number, u32::MAX);
        assert_eq!(info.base_addr, 0x1234_5678);
        assert_eq!(info.limit, 0xf_ffff);
        assert!(info.seg_32bit);
        assert!(info.limit_in_pages);
        assert!(info.useable);
        assert_eq!(info.contents, 0);
        assert!(!info.read_exec_only);
        assert!(!info.seg_not_present);
        // And back out again byte for byte.
        assert_eq!(info.to_bytes(), bytes);
    }

    /// Every slot gets a selector of its own, with RPL 3, and they are in
    /// order. The numbers themselves are not asserted: the GDT index depends
    /// on how many descriptors the firmware left in the table, so it is not
    /// knowable in a hosted test -- see [`compat_tls_selector`].
    #[test]
    fn each_slot_has_its_own_ring_three_selector() {
        let selectors: Vec<u16> = (0..COMPAT_TLS_ENTRIES).map(compat_tls_selector).collect();
        for (at, &selector) in selectors.iter().enumerate() {
            assert_eq!(selector & 0b11, 3, "slot {} is not RPL 3", at);
            assert_eq!(selector & 0b100, 0, "slot {} names the LDT", at);
        }
        for pair in selectors.windows(2) {
            assert_eq!(pair[1] - pair[0], 8, "slots are not consecutive");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Kind, Source};

    /// `zx_thread_start_regs`'s `abi_reg` is the architecture's reserved
    /// register, which the core tests read back from the general registers:
    /// `r15` on x86_64, `x18` on aarch64, `gp` on riscv64
    /// (`Threads.StartRegsSuspended`). It was `r10`/`a7` here.
    #[test]
    fn the_abi_register_is_the_one_the_thread_state_abi_names() {
        let mut ctx = UserContext::new();
        ctx.set_field(UserContextField::AbiRegister, 0xfeed_face_dead_beef);
        cfg_if! {
            if #[cfg(target_arch = "x86_64")] {
                assert_eq!(ctx.general().r15, 0xfeed_face_dead_beef);
            } else if #[cfg(target_arch = "aarch64")] {
                assert_eq!(ctx.general().x18, 0xfeed_face_dead_beef);
            } else if #[cfg(target_arch = "riscv64")] {
                assert_eq!(ctx.general().gp, 0xfeed_face_dead_beef);
            }
        }
    }

    /// A thread enters user mode with IOPL 0: `zx_thread_write_state`
    /// keeps the kernel's `rflags` bits, so a thread started with IOPL 3
    /// read back IOPL 3 whatever was written (`Threads.
    /// WritingGeneralRegisterState`, x86_64 bare metal, 2026-11-07), and
    /// could run `cli`, `sti` and port I/O that Linux reserves for
    /// `iopl(2)`/`ioperm(2)`. Interrupts stay enabled.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn a_user_thread_starts_with_interrupts_on_and_iopl_zero() {
        let mut ctx = UserContext::new();
        ctx.setup_uspace(0x1000, 0x2000, &[1, 2, 3]);
        let rflags = ctx.general().rflags;
        assert_eq!(rflags & 0x3000, 0, "IOPL {:#x}", rflags);
        assert_ne!(rflags & 0x200, 0, "IF {:#x}", rflags);
        assert_eq!(rflags, 0x202);
        assert_eq!((ctx.general().rip, ctx.general().rsp), (0x1000, 0x2000));
        assert_eq!(
            (ctx.general().rdi, ctx.general().rsi, ctx.general().rdx),
            (1, 2, 3)
        );
    }

    // ---- x86 error codes --------------------------------------------------

    fn hint(vec: usize, error_code: usize) -> alloc::string::String {
        alloc::format!("{}", X86TrapErrorCode { vec, error_code })
    }

    /// The reading that would have saved a round trip on the #GP photographed
    /// on 2026-10-03: `error_code: 0x0` under vector 13 is not "no
    /// information". It is also not "no descriptor was involved -- a NULL
    /// selector has none to name, so an `iretq` onto an overwritten CS lands
    /// here too, and saying otherwise would send the next reader away from a
    /// shape this tree actually produces.
    #[test]
    fn a_zero_error_code_on_a_gp_names_no_descriptor_but_rules_none_out() {
        let s = hint(13, 0);
        assert!(s.contains("names no descriptor"), "{}", s);
        assert!(s.contains("NULL selector"), "{}", s);
        assert!(s.contains("iretq"), "{}", s);
        assert!(s.contains("canonical"), "{}", s);
        assert!(s.contains("movaps"), "{}", s);
        // The claim the CPU cannot support: that segmentation is excluded.
        assert!(!s.contains("no descriptor was involved"), "{}", s);
        let s = hint(11, 0);
        assert!(s.contains("not ruled out"), "{}", s);
    }

    /// Only the four vectors whose error code *is* a selector read it as one.
    ///
    /// That list is `SELECTOR_VECTORS`, and it is the manual's: #TS, #NP, #SS
    /// and #GP. A #PF's code is a bitfield of its own and a #DF's is always
    /// zero, so decoding either as a descriptor would invent a GDT entry out
    /// of page-fault flags and send the reader looking for it.
    #[test]
    fn only_the_four_selector_vectors_read_their_code_as_a_descriptor() {
        for vec in [10, 11, 12, 13] {
            let s = hint(vec, 0x50);
            assert!(s.contains("names a descriptor"), "vector {}: {}", vec, s);
        }
        // #DF, #PF, #CP, #CE, #VC and #SX: a code, but not a selector.
        for vec in [8, 14, 17, 21, 29, 30] {
            let s = hint(vec, 0x7);
            assert!(!s.contains("names a descriptor"), "vector {}: {}", vec, s);
            assert!(s.contains("error_code 0x7"), "vector {}: {}", vec, s);
        }
    }

    /// Which table the code names, and that the IDT bit wins over the one
    /// below it.
    ///
    /// bit1 (IDT) and bit2 (TI) are not independent: TI chooses between GDT
    /// and LDT only *while IDT is clear*. A code with both set is an IDT
    /// index, and reading it as an LDT one points at the wrong table.
    #[test]
    fn the_idt_bit_wins_over_the_table_indicator_below_it() {
        let gdt = hint(13, 0x50);
        assert!(gdt.contains("GDT index 10"), "{}", gdt);
        let idt = hint(13, 0x1a);
        assert!(idt.contains("IDT index 3"), "{}", idt);
        // TI set as well: still the IDT, because IDT is read first.
        let both = hint(13, 0x1e);
        assert!(both.contains("IDT index 3"), "{}", both);
        assert!(!both.contains("LDT"), "{}", both);
    }

    /// The index is the code with its three flag bits taken off, and bit 0 is
    /// said out loud only when it is set.
    #[test]
    fn the_index_is_the_code_past_its_flags_and_ext_is_named_when_set() {
        let plain = hint(11, 0x50);
        assert!(plain.contains("GDT index 10"), "{}", plain);
        assert!(!plain.contains("external"), "{}", plain);
        // The same descriptor, this time refused over something outside the
        // instruction stream.
        let ext = hint(11, 0x51);
        assert!(ext.contains("GDT index 10"), "{}", ext);
        assert!(ext.contains("raised by an external event"), "{}", ext);
    }

    /// `0x4c` off the hardware: TI set with IDT clear is not a bad LDT entry,
    /// because this kernel never loads an LDT, so the code itself is the
    /// evidence that what the instruction took for a selector was not one.
    ///
    /// The verdict also has to read as prose. Its line continuations had been
    /// flattened, and `\` is what eats the newline and the indentation after
    /// it: without them the twenty spaces stayed *inside* the literal, so the
    /// one message written to be read off a photograph of a panic screen
    /// arrived with five holes in it. Nothing could notice, because nothing
    /// had ever asked this branch for its text.
    #[test]
    fn a_table_indicator_is_read_as_a_wild_write_and_the_verdict_reads_as_prose() {
        let s = hint(13, 0x4c);
        assert!(s.contains("LDT index 9"), "{}", s);
        assert!(s.contains("never loads an LDT"), "{}", s);
        assert!(s.contains("was not one"), "{}", s);
        assert!(
            !s.contains("  "),
            "a run of spaces where a line continuation belongs: {}",
            s
        );
        // And it joins onto the decode above instead of running into it.
        assert!(s.contains("index 9 -- but"), "{}", s);
    }

    /// A vector that pushes no code at all says so, instead of leaving a
    /// reader to take the zero above for something the CPU supplied.
    #[test]
    fn a_vector_that_pushes_no_code_says_the_zero_is_a_placeholder() {
        for vec in [0, 6, 7, 16, 19] {
            let s = hint(vec, 0);
            assert!(s.contains("pushes no error code"), "vector {}: {}", vec, s);
            assert!(s.contains("placeholder"), "vector {}: {}", vec, s);
        }
    }

    // ---- which register stopped being an address ---------------------------

    fn verdict(regs: &[(&'static str, u64)]) -> alloc::string::String {
        alloc::format!("{}", X86NonCanonical { regs })
    }

    /// The 48-bit boundary, from both sides. Anything with bits 63:48 that are
    /// not a copy of bit 47 raises #GP(0) the moment it is dereferenced.
    #[test]
    fn canonical_is_the_sign_extension_of_bit_47() {
        assert!(is_canonical(0));
        assert!(is_canonical(0x0000_7fff_ffff_ffff));
        assert!(!is_canonical(0x0000_8000_0000_0000));
        assert!(!is_canonical(0xffff_7fff_ffff_ffff));
        assert!(is_canonical(0xffff_8000_0000_0000));
        assert!(is_canonical(u64::MAX));
        // A kernel pointer out of this tree, and the same pointer with its top
        // byte scribbled -- the mangling `unmangle_kernel_text` repairs.
        assert!(is_canonical(0xffff_ff00_0007_024a));
        assert!(!is_canonical(0x0aff_ff00_0007_024a));
    }

    /// The #GP photographed on 2026-10-04: `rsi` held `0x74646977202c7874`,
    /// which is not an address at all -- it is the eight characters
    /// `"tx, widt"`. A register that holds *text* was overwritten by a string
    /// copy or read from the wrong offset beside one, and that reading is the
    /// entire lead. The trap frame printed the number and nothing else, and it
    /// cost a round trip to a machine that is not here.
    #[test]
    fn a_register_holding_text_is_reported_as_text() {
        assert_eq!(&ascii_word(0x7464_6977_202c_7874).unwrap(), b"tx, widt");
        let s = verdict(&[
            ("rdi", 0xffff_ff00_09e7_d76b),
            ("rsi", 0x7464_6977_202c_7874),
        ]);
        assert!(s.contains("rsi"), "{}", s);
        assert!(s.contains("candidate"), "{}", s);
        assert!(s.contains("not a canonical address"), "{}", s);
        assert!(s.contains("tx, widt"), "{}", s);
        // The destination was a perfectly good stack address: naming it too
        // would point the reader at the wrong operand.
        assert!(!s.contains("rdi"), "{}", s);
    }

    /// Not every non-canonical value is text, and claiming one is would be
    /// worse than saying nothing.
    #[test]
    fn a_register_that_is_merely_garbage_is_not_decoded_as_text() {
        assert!(ascii_word(0x7464_6977_202c_7800).is_none());
        assert!(ascii_word(0).is_none());
        let s = verdict(&[("r11", 0x4242_4242_4242_0001)]);
        assert!(s.contains("r11"), "{}", s);
        assert!(!s.contains("its bytes are the text"), "{}", s);
    }

    /// When every register is still an address the fault is one of the #GP
    /// causes that are not pointers at all, and the report has to say so --
    /// otherwise it reads as "no verdict" and the reader goes back to the hex.
    #[test]
    fn all_canonical_sends_the_reader_at_the_other_gp_causes() {
        let s = verdict(&[("rdi", 0xffff_ff00_0000_0000), ("rsi", 0x1000)]);
        assert!(s.contains("movaps"), "{}", s);
        assert!(s.contains("MSR"), "{}", s);
        assert!(!s.contains("candidate"), "{}", s);
        // And it must not claim the fault was no bad address: a canonical base
        // and index can still add up to one.
        assert!(s.contains("does not rule out"), "{}", s);
    }

    /// A #GP inside `memcpy` is never `memcpy`'s bug. Naming the operands is
    /// what turns "the crash is in compiler-builtins" into "the caller passed
    /// this as the source".
    #[test]
    fn the_byte_movers_say_which_register_is_which_argument() {
        let s = mem_routine_operands("memcpy").unwrap();
        assert!(s.contains("rsi = source"), "{}", s);
        assert!(mem_routine_operands("compiler_builtins::mem::memmove").is_some());
        assert!(mem_routine_operands("__memset").unwrap().contains("byte"));
        assert!(mem_routine_operands("set_bytes").is_some());
        assert!(mem_routine_operands("copy_user_generic").is_some());
        // An ordinary kernel function gets no operand legend invented for it.
        assert!(mem_routine_operands("zcore::memory::init").is_none());
    }

    /// The panic handler builds its post-backtrace line from the vector alone,
    /// so a vector that lost its name there would print "Unknown CPU
    /// exception" over a fault the trap frame named perfectly well.
    #[test]
    fn the_vectors_a_panic_reports_keep_their_names() {
        assert_eq!(x86_vector_name(6), "Invalid Opcode (#UD)");
        assert_eq!(x86_vector_name(8), "Double Fault (#DF)");
        assert_eq!(x86_vector_name(13), "General Protection Fault (#GP)");
        assert_eq!(x86_vector_name(0x10e), "Unknown CPU exception");
    }

    #[test]
    fn a_non_zero_error_code_names_the_descriptor() {
        // 0x58 is the kernel code selector in this tree's GDT: index 11, GDT,
        // not external.
        let s = hint(13, 0x58);
        assert!(s.contains("GDT index 11"), "{}", s);
        assert!(!s.contains("external"), "{}", s);
        // bit 1 set: the descriptor is in the IDT, and the TI bit must not be
        // read as LDT once it is.
        let s = hint(11, 0b110);
        assert!(s.contains("IDT index 0"), "{}", s);
        // bit 2 set, bit 1 clear: LDT. bit 0 set: external event.
        let s = hint(12, 0b1101);
        assert!(s.contains("LDT index 1"), "{}", s);
        assert!(s.contains("external event"), "{}", s);
    }

    /// What the buffer exists for: one `Display` that calls `write!` several
    /// times comes out as ONE fragment, so the console lock is taken once.
    #[test]
    fn a_display_that_writes_in_pieces_comes_out_as_one_string() {
        use core::fmt::Write;
        let regs = [
            ("rsi", 0x7464_6977_202c_7874u64),
            ("rdi", 0xffff_ff00_0000_1000),
        ];
        let mut buf = SpinBuf::<2048>::new();
        write!(buf, "\n{}", X86NonCanonical { regs: &regs }).unwrap();
        assert_eq!(buf.dropped(), 0);
        let whole = buf.as_str();
        assert!(whole.starts_with('\n'), "{}", whole);
        assert!(whole.contains("rsi"), "{}", whole);
        assert!(whole.contains("tx, widt"), "{}", whole);
        assert!(
            !whole.contains("rdi = 0xffffff0000001000 is not a canonical"),
            "a canonical register is not a candidate: {}",
            whole
        );
    }

    /// A report that does not fit is cut short and says so, rather than
    /// failing: the one caller is a fault path with nowhere to send an `Err`.
    #[test]
    fn a_buffer_that_fills_up_truncates_and_counts_what_it_lost() {
        use core::fmt::Write;
        let mut buf = SpinBuf::<8>::new();
        write!(buf, "12345678").unwrap();
        assert_eq!(buf.as_str(), "12345678");
        assert_eq!(buf.dropped(), 0);
        write!(buf, "9").unwrap();
        assert_eq!(buf.as_str(), "12345678", "nothing after the cut is kept");
        assert_eq!(buf.dropped(), 1);
    }

    /// Once anything is dropped everything after it is, so a later short
    /// fragment cannot slip into the gap a longer one left and reorder the
    /// report.
    #[test]
    fn a_short_fragment_does_not_jump_the_queue_after_a_cut() {
        use core::fmt::Write;
        let mut buf = SpinBuf::<4>::new();
        write!(buf, "ab").unwrap();
        // Three bytes with two left: dropped, and the two bytes stay unused.
        write!(buf, "\u{20ac}").unwrap();
        assert_eq!(buf.dropped(), 3);
        // One byte, and there is room for it -- but taking it would put it
        // where the euro sign should have been.
        write!(buf, "f").unwrap();
        assert_eq!(buf.as_str(), "ab");
        assert_eq!(buf.dropped(), 4);
    }

    /// Only whole characters are copied in, so a buffer that fills in the
    /// middle of a multi-byte character holds the bytes before it rather than
    /// half an encoding -- `as_str` is unchecked and must never see one.
    #[test]
    fn a_buffer_that_fills_mid_character_stays_valid_utf8() {
        use core::fmt::Write;
        let mut buf = SpinBuf::<4>::new();
        write!(buf, "ab\u{20ac}").unwrap();
        assert_eq!(buf.as_str(), "ab", "the three-byte euro sign did not fit");
        assert_eq!(buf.dropped(), 3);
        assert!(core::str::from_utf8(buf.as_str().as_bytes()).is_ok());
    }

    /// `error_code 0x4c` on a #GP, off a hardware stop screen: index 9, TI
    /// set. The index is not the finding -- the table is. This kernel loads no
    /// LDT at all, so a selector that names one cannot have come from any code
    /// path in it, and the error code is itself evidence that the sixteen bits
    /// the CPU read as a selector were something else.
    #[test]
    fn an_ldt_selector_is_reported_as_impossible_in_this_kernel() {
        let s = hint(13, 0x4c);
        assert!(s.contains("LDT index 9"), "{}", s);
        assert!(s.contains("never loads an LDT"), "{}", s);
        assert!(s.contains("was not one"), "{}", s);
    }

    /// The verdict belongs to the LDT case alone: a GDT selector is ordinary,
    /// and an IDT one is a gate, so neither may carry it.
    #[test]
    fn a_gdt_or_idt_selector_keeps_its_plain_decode() {
        for ec in [0x58, 0b110, 0b1011] {
            let s = hint(13, ec);
            assert!(!s.contains("never loads an LDT"), "{:#x}: {}", ec, s);
        }
    }

    /// Only #TS, #NP, #SS and #GP carry a selector. Reading one out of #DF's
    /// or #AC's always-zero code, or out of the placeholder the entry stub
    /// pushes for a vector with no error code at all, would invent a
    /// descriptor that was never refused.
    #[test]
    fn the_other_vectors_do_not_get_a_selector_read_out_of_them() {
        for (vec, code) in [(8usize, 0usize), (17, 0), (14, 0x2), (21, 0x58)] {
            let s = hint(vec, code);
            assert!(!s.contains("index"), "vector {}: {}", vec, s);
        }
        let s = hint(6, 0);
        assert!(s.contains("pushes no error code"), "{}", s);
        let s = hint(0x10e, 0);
        assert!(s.contains("pushes no error code"), "{}", s);
    }

    // ---- AArch64 ----------------------------------------------------------

    /// EC 0b100100: data abort from a lower exception level.
    const EC_DATA_ABORT_LOWER: u32 = 0b10_0100;
    /// EC 0b100101: data abort taken in the current exception level.
    const EC_DATA_ABORT_CURRENT: u32 = 0b10_0101;
    /// EC 0b100000: instruction abort from a lower exception level.
    const EC_INSN_ABORT_LOWER: u32 = 0b10_0000;
    /// EC 0b010101: `SVC` from AArch64.
    const EC_SVC64: u32 = 0b01_0101;
    /// EC 0b110000: hardware breakpoint from a lower exception level, armed
    /// through the debug registers. This is x86's #DB, not its int3.
    const EC_BREAKPOINT: u32 = 0b11_0000;
    /// EC 0b110001: the same, taken at the current exception level.
    const EC_BREAKPOINT_CURRENT: u32 = 0b11_0001;
    /// EC 0b110010: software step from a lower exception level.
    const EC_SOFTWARE_STEP: u32 = 0b11_0010;
    /// EC 0b110100: watchpoint from a lower exception level.
    const EC_WATCHPOINT: u32 = 0b11_0100;
    /// EC 0b111100: the `brk #imm16` instruction -- aarch64's int3.
    const EC_BRK: u32 = 0b11_1100;
    /// EC 0b000000: "unknown reason", which is what an unallocated
    /// instruction raises.
    const EC_UNKNOWN: u32 = 0b00_0000;
    /// EC 0b001110: illegal execution state.
    const EC_ILLEGAL_STATE: u32 = 0b00_1110;
    /// EC 0b100010: PC alignment fault.
    const EC_PC_ALIGNMENT: u32 = 0b10_0010;
    /// EC 0b100110: SP alignment fault.
    const EC_SP_ALIGNMENT: u32 = 0b10_0110;

    /// DFSC/IFSC 0b0001LL: translation fault, here at level 3. This is what a
    /// page that has not been mapped yet reports -- demand paging.
    const FSC_TRANSLATION_L3: u32 = 0b00_0111;
    /// DFSC/IFSC 0b0011LL: permission fault at level 3.
    const FSC_PERMISSION_L3: u32 = 0b00_1111;
    /// DFSC/IFSC 0b0010LL: access-flag fault at level 3.
    const FSC_ACCESS_FLAG_L3: u32 = 0b00_1011;
    /// DFSC 0b010000: synchronous external abort, not on a table walk. A bus
    /// error, not a question about a mapping.
    const FSC_EXTERNAL_ABORT: u32 = 0b01_0000;
    /// ISS bit 6 of a data abort: the access was a write.
    const WNR: u32 = 1 << 6;

    fn esr(ec: u32, iss: u32) -> u32 {
        (ec << 26) | (iss & 0x1ff_ffff)
    }

    /// The vector-table entry number the trap frame carries: the source in the
    /// low half, the kind in the high half.
    fn vector(source: Source, kind: Kind) -> usize {
        (kind as usize) << 16 | source as usize
    }

    fn from_el0(kind: Kind) -> usize {
        vector(Source::LowerAArch64, kind)
    }

    const FAR: VirtAddr = 0x7fff_dead_b000;

    fn no_irq() -> usize {
        panic!("the interrupt controller was asked about an exception that is not an IRQ")
    }

    #[test]
    fn a_read_of_a_read_only_page_asks_for_read_and_nothing_else() {
        // Every data abort used to ask for READ | WRITE, and the check it ends
        // in is `mapping_flags.contains(access_flags)`. No read-only mapping
        // contains WRITE, so reading a page mapped `PROT_READ` -- a string in
        // `.rodata`, a read-only file mapping -- was a fatal fault instead of
        // a page to map. The architecture says which it was, in ISS bit 6.
        let reason = TrapReason::from_aarch64(
            from_el0(Kind::Synchronous),
            esr(EC_DATA_ABORT_LOWER, FSC_TRANSLATION_L3),
            FAR,
            no_irq,
        );
        assert_eq!(
            reason,
            TrapReason::PageFault(FAR, MMUFlags::READ | MMUFlags::USER)
        );
    }

    #[test]
    fn a_write_asks_for_write_and_nothing_else() {
        let reason = TrapReason::from_aarch64(
            from_el0(Kind::Synchronous),
            esr(EC_DATA_ABORT_LOWER, FSC_PERMISSION_L3 | WNR),
            FAR,
            no_irq,
        );
        assert_eq!(
            reason,
            TrapReason::PageFault(FAR, MMUFlags::WRITE | MMUFlags::USER)
        );
    }

    /// `dc cvac` over a read-only page not mapped yet: `WnR` is set, as for
    /// every cache maintenance abort, but the page only has to be readable
    /// (VmoTestCase.CacheFlush's read-only view, whose zero-frame pages the
    /// first write through its read-write view unmaps).
    #[test]
    fn a_cache_maintenance_abort_asks_for_read() {
        const CM: u32 = 1 << 8;
        let reason = TrapReason::from_aarch64(
            from_el0(Kind::Synchronous),
            esr(EC_DATA_ABORT_LOWER, FSC_TRANSLATION_L3 | WNR | CM),
            FAR,
            no_irq,
        );
        assert_eq!(
            reason,
            TrapReason::PageFault(FAR, MMUFlags::READ | MMUFlags::USER)
        );
    }

    /// The source is the WHOLE low half of the vector-table entry, and only
    /// four numbers name a source.
    ///
    /// Reading a narrower field would make `0x0202` -- whose bottom byte says
    /// "lower AArch64" while the byte above it says the entry is not one this
    /// kernel wrote -- a user fault. USER is what the permission check ends
    /// in, so an entry that means nothing would be trusted to say who was
    /// running, and an unknown source is never a claim that user code was.
    #[test]
    fn a_source_that_names_none_of_the_four_is_not_user_code() {
        let entry = ((Kind::Synchronous as usize) << 16) | 0x0202;
        assert_eq!(
            TrapReason::from_aarch64(
                entry,
                esr(EC_DATA_ABORT_LOWER, FSC_TRANSLATION_L3),
                FAR,
                no_irq,
            ),
            TrapReason::PageFault(FAR, MMUFlags::READ)
        );
        // And the four that do name one still name it, both ways.
        for source in [Source::CurrentSpEl0, Source::CurrentSpElx] {
            assert_eq!(
                TrapReason::from_aarch64(
                    vector(source, Kind::Synchronous),
                    esr(EC_DATA_ABORT_CURRENT, FSC_TRANSLATION_L3),
                    FAR,
                    no_irq,
                ),
                TrapReason::PageFault(FAR, MMUFlags::READ),
                "{:?} es el nucleo",
                source
            );
        }
        for source in [Source::LowerAArch64, Source::LowerAArch32] {
            assert_eq!(
                TrapReason::from_aarch64(
                    vector(source, Kind::Synchronous),
                    esr(EC_DATA_ABORT_LOWER, FSC_TRANSLATION_L3),
                    FAR,
                    no_irq,
                ),
                TrapReason::PageFault(FAR, MMUFlags::READ | MMUFlags::USER),
                "{:?} es codigo de usuario",
                source
            );
        }
    }

    #[test]
    fn a_fault_the_kernel_took_itself_is_not_a_user_access() {
        // USER used to be set on every abort. A kernel-only mapping does not
        // carry USER, so `contains` failed and the kernel's own touch of its
        // own memory was a fatal fault.
        let reason = TrapReason::from_aarch64(
            vector(Source::CurrentSpElx, Kind::Synchronous),
            esr(EC_DATA_ABORT_CURRENT, FSC_TRANSLATION_L3),
            FAR,
            no_irq,
        );
        assert_eq!(reason, TrapReason::PageFault(FAR, MMUFlags::READ));
    }

    #[test]
    fn an_instruction_fetch_from_an_unmapped_page_is_a_page_fault() {
        // Only a *permission* instruction abort was one. A translation fault
        // is what an instruction fetch from a page that is simply not mapped
        // yet reports, which is the ordinary case under demand paging, and it
        // fell through to a fatal kernel fault -- so the page that would have
        // been mapped never was.
        for fsc in [FSC_TRANSLATION_L3, FSC_ACCESS_FLAG_L3, FSC_PERMISSION_L3] {
            let reason = TrapReason::from_aarch64(
                from_el0(Kind::Synchronous),
                esr(EC_INSN_ABORT_LOWER, fsc),
                FAR,
                no_irq,
            );
            assert_eq!(
                reason,
                TrapReason::PageFault(FAR, MMUFlags::EXECUTE | MMUFlags::USER),
                "instruction abort with fault status {fsc:#08b}"
            );
        }
    }

    #[test]
    fn a_bus_error_is_not_a_page_to_map() {
        // An external abort is the hardware saying the access never reached
        // memory. Handing it to the fault handler asks it to map a page that
        // would fault again on the next instruction, for as long as it takes.
        let faulty = esr(EC_DATA_ABORT_LOWER, FSC_EXTERNAL_ABORT);
        assert_eq!(
            TrapReason::from_aarch64(from_el0(Kind::Synchronous), faulty, FAR, no_irq),
            TrapReason::GernelFault(faulty as usize)
        );
    }

    #[test]
    fn a_supervisor_call_is_a_syscall() {
        assert_eq!(
            TrapReason::from_aarch64(from_el0(Kind::Synchronous), esr(EC_SVC64, 0), FAR, no_irq),
            TrapReason::Syscall
        );
    }

    #[test]
    fn breakpoints_and_alignment_faults_keep_their_names() {
        let cases = [
            (EC_BRK, TrapReason::SoftwareBreakpoint),
            (EC_BREAKPOINT, TrapReason::HardwareBreakpoint),
            (EC_PC_ALIGNMENT, TrapReason::UnalignedAccess),
            (EC_SP_ALIGNMENT, TrapReason::UnalignedAccess),
        ];
        for (ec, expected) in cases {
            assert_eq!(
                TrapReason::from_aarch64(from_el0(Kind::Synchronous), esr(ec, 0), FAR, no_irq),
                expected,
                "EC {ec:#08b}"
            );
        }
    }

    #[test]
    fn a_brk_instruction_is_the_software_breakpoint_and_not_a_kernel_fault() {
        // `brk` is aarch64's int3. Reported as `GernelFault` it became
        // SIGSEGV instead of SIGTRAP for a debugged process, `General`
        // instead of `SoftwareBreakpoint` for a Zircon exception channel --
        // so no debugger could claim it -- and, in the kernel, a report that
        // does not advance ELR, i.e. the same `brk` for ever.
        for imm in [0u32, 1, 0xf000, 0xffff] {
            assert_eq!(
                TrapReason::from_aarch64(
                    from_el0(Kind::Synchronous),
                    esr(EC_BRK, imm),
                    FAR,
                    no_irq
                ),
                TrapReason::SoftwareBreakpoint,
                "brk #{imm:#x}"
            );
        }
        // ...and the same instruction executed by the kernel itself.
        assert_eq!(
            TrapReason::from_aarch64(
                vector(Source::CurrentSpElx, Kind::Synchronous),
                esr(EC_BRK, 1),
                FAR,
                no_irq
            ),
            TrapReason::SoftwareBreakpoint
        );
    }

    #[test]
    fn the_debug_exceptions_are_the_hardware_breakpoint() {
        // Everything the debug registers arm. `from_x86` has always told
        // #DB from int3; this told neither, and answered "software
        // breakpoint" for the one exception `brk` never raises.
        for ec in [
            EC_BREAKPOINT,
            EC_BREAKPOINT_CURRENT,
            EC_SOFTWARE_STEP,
            EC_WATCHPOINT,
        ] {
            assert_eq!(
                TrapReason::from_aarch64(from_el0(Kind::Synchronous), esr(ec, 0), FAR, no_irq),
                TrapReason::HardwareBreakpoint,
                "EC {ec:#08b}"
            );
        }
    }

    #[test]
    fn an_unallocated_instruction_is_an_undefined_instruction() {
        // EC 0 is what an instruction the CPU does not know raises, and it
        // is SIGILL on the other two architectures. As a `GernelFault` it
        // was SIGSEGV, which says the program touched memory it may not --
        // and sends whoever reads the log looking for a pointer.
        let faulty = esr(EC_UNKNOWN, 0);
        assert_eq!(
            TrapReason::from_aarch64(from_el0(Kind::Synchronous), faulty, FAR, no_irq),
            TrapReason::UndefinedInstruction
        );
        assert_eq!(
            TrapReason::from_aarch64(
                from_el0(Kind::Synchronous),
                esr(EC_ILLEGAL_STATE, 0),
                FAR,
                no_irq
            ),
            TrapReason::UndefinedInstruction
        );
    }

    #[test]
    fn only_an_irq_asks_the_interrupt_controller() {
        // Answering it means a read of the GIC, so an exception that is not an
        // interrupt must not get there. `no_irq` panics if it does, which is
        // what every other test in here relies on too.
        assert_eq!(
            TrapReason::from_aarch64(from_el0(Kind::Irq), esr(EC_DATA_ABORT_LOWER, 0), FAR, || 42),
            TrapReason::Interrupt(42)
        );
    }

    #[test]
    fn a_vector_that_names_no_kind_is_reported_not_panicked() {
        // `Kind::from` used to `panic!("bad kind")`, from inside the trap
        // handler, where a panic has no handler left to take it.
        let faulty = esr(EC_DATA_ABORT_LOWER, FSC_TRANSLATION_L3);
        let reason = TrapReason::from_aarch64(9 << 16, faulty, FAR, no_irq);
        assert_eq!(reason, TrapReason::GernelFault(faulty as usize));
        assert_eq!(Kind::from_num(4), None);
        assert_eq!(Source::from_num(4), None);
        assert_eq!(Kind::from_num(usize::MAX), None);
    }

    #[test]
    fn the_four_kinds_and_the_four_sources_round_trip() {
        for (n, kind) in [
            (0, Kind::Synchronous),
            (1, Kind::Irq),
            (2, Kind::Fiq),
            (3, Kind::SError),
        ] {
            assert_eq!(Kind::from_num(n), Some(kind));
        }
        for (n, source, is_user) in [
            (0, Source::CurrentSpEl0, false),
            (1, Source::CurrentSpElx, false),
            (2, Source::LowerAArch64, true),
            (3, Source::LowerAArch32, true),
        ] {
            assert_eq!(Source::from_num(n), Some(source));
            assert_eq!(source.is_user(), is_user);
        }
    }

    // ---- RISC-V -----------------------------------------------------------

    const STVAL: VirtAddr = 0x2_0000_1000;

    #[test]
    fn all_three_misaligned_accesses_are_unaligned_accesses() {
        // Instruction (0) and store (6) were named; load (4) was not, so the
        // one of the three a program is likeliest to cause came back as a
        // fault the kernel itself had taken.
        for code in [0usize, 4, 6] {
            assert_eq!(
                TrapReason::from_riscv(false, code, STVAL),
                TrapReason::UnalignedAccess,
                "exception code {code}"
            );
        }
    }

    #[test]
    fn each_page_fault_asks_for_the_access_that_caused_it() {
        let cases = [
            (13usize, MMUFlags::READ),
            (15, MMUFlags::WRITE),
            (12, MMUFlags::EXECUTE),
        ];
        for (code, flags) in cases {
            assert_eq!(
                TrapReason::from_riscv(false, code, STVAL),
                TrapReason::PageFault(STVAL, flags),
                "exception code {code}"
            );
        }
    }

    #[test]
    fn an_environment_call_from_user_mode_is_a_syscall() {
        assert_eq!(TrapReason::from_riscv(false, 8, STVAL), TrapReason::Syscall);
        // From supervisor mode it is not: the kernel does not call itself.
        assert_eq!(
            TrapReason::from_riscv(false, 9, STVAL),
            TrapReason::GernelFault(9)
        );
    }

    #[test]
    fn the_interrupt_bit_is_what_makes_it_an_interrupt() {
        // The codes overlap: 8 is an environment call as an exception and the
        // supervisor software interrupt as an interrupt.
        assert_eq!(
            TrapReason::from_riscv(true, 8, STVAL),
            TrapReason::Interrupt(8)
        );
        assert_eq!(
            TrapReason::from_riscv(true, 5, STVAL),
            TrapReason::Interrupt(5)
        );
    }

    #[test]
    fn a_breakpoint_and_an_illegal_instruction_keep_their_names() {
        assert_eq!(
            TrapReason::from_riscv(false, 3, STVAL),
            TrapReason::SoftwareBreakpoint
        );
        assert_eq!(
            TrapReason::from_riscv(false, 2, STVAL),
            TrapReason::UndefinedInstruction
        );
        // An access fault is not a page fault: there is no mapping to make.
        assert_eq!(
            TrapReason::from_riscv(false, 5, STVAL),
            TrapReason::GernelFault(5)
        );
    }

    // ---- x86_64 -----------------------------------------------------------

    #[cfg(target_arch = "x86_64")]
    mod x86 {
        use super::*;
        use core::cell::Cell;

        const CR2: VirtAddr = 0x7fff_0000_1000;

        fn reads_cr2() -> Option<VirtAddr> {
            Some(CR2)
        }

        fn no_cr2() -> Option<VirtAddr> {
            panic!("CR2 was read for a trap that is not a page fault")
        }

        #[test]
        fn the_syscall_vector_is_not_a_vector() {
            assert_eq!(TrapReason::from_x86(0x100, 0, no_cr2), TrapReason::Syscall);
        }

        #[test]
        fn a_trap_number_above_the_vector_space_is_not_truncated() {
            // `0x10e as u8` is 14, the page-fault vector, which would send the
            // kernel to read CR2 about a fault that never happened.
            assert_eq!(
                TrapReason::from_x86(0x10e, 0, no_cr2),
                TrapReason::GernelFault(0x10e)
            );
            assert_eq!(
                TrapReason::from_x86(usize::MAX, 0, no_cr2),
                TrapReason::GernelFault(usize::MAX)
            );
        }

        #[test]
        fn the_named_vectors_keep_their_names() {
            let cases = [
                (1usize, TrapReason::HardwareBreakpoint),
                (3, TrapReason::SoftwareBreakpoint),
                (6, TrapReason::UndefinedInstruction),
                (17, TrapReason::UnalignedAccess),
                (0, TrapReason::GernelFault(0)),
                (13, TrapReason::GernelFault(13)),
            ];
            for (vec, expected) in cases {
                assert_eq!(
                    TrapReason::from_x86(vec, 0, no_cr2),
                    expected,
                    "vector {vec}"
                );
            }
        }

        #[test]
        fn a_device_vector_is_an_interrupt() {
            assert_eq!(
                TrapReason::from_x86(0x20, 0, no_cr2),
                TrapReason::Interrupt(0x20)
            );
            assert_eq!(
                TrapReason::from_x86(0xff, 0, no_cr2),
                TrapReason::Interrupt(0xff)
            );
            // One below the base is not one: the vectors under 0x20 are the
            // processor's own exceptions.
            assert_eq!(
                TrapReason::from_x86(0x1f, 0, no_cr2),
                TrapReason::GernelFault(0x1f)
            );
        }

        #[test]
        fn a_page_fault_asks_for_the_access_that_caused_it() {
            const PRESENT: usize = 1 << 0;
            const WRITE: usize = 1 << 1;
            const USER: usize = 1 << 2;
            const INST: usize = 1 << 4;
            let cases = [
                (0, MMUFlags::READ),
                (WRITE, MMUFlags::WRITE),
                (INST, MMUFlags::EXECUTE),
                (USER, MMUFlags::READ | MMUFlags::USER),
                (WRITE | USER | PRESENT, MMUFlags::WRITE | MMUFlags::USER),
                (INST | USER, MMUFlags::EXECUTE | MMUFlags::USER),
            ];
            for (code, flags) in cases {
                assert_eq!(
                    TrapReason::from_x86(14, code, reads_cr2),
                    TrapReason::PageFault(CR2, flags),
                    "error code {code:#07b}"
                );
            }
        }

        #[test]
        fn a_fault_address_that_cannot_be_read_is_reported_not_panicked() {
            // `Cr2::read()` answers an error for a value that is not a
            // canonical address. It used to be `expect`ed -- a panic raised
            // from inside the page-fault handler.
            assert_eq!(
                TrapReason::from_x86(14, 0, || None),
                TrapReason::GernelFault(14)
            );
        }

        #[test]
        fn cr2_is_read_once_and_only_for_a_page_fault() {
            // Reading it is a privileged register access on the trap path;
            // every other vector must not pay for it. `no_cr2` panics, which
            // is what the rest of these tests lean on.
            let reads = Cell::new(0);
            let count = || {
                reads.set(reads.get() + 1);
                Some(CR2)
            };
            assert_eq!(
                TrapReason::from_x86(14, 0, count),
                TrapReason::PageFault(CR2, MMUFlags::READ)
            );
            assert_eq!(reads.get(), 1);
        }

        // ---- the trip back to ring 3 --------------------------------------

        /// A context about to go back by `sysretq`, with every register the
        /// check reads set to `value`.
        fn returning_from_a_syscall_with(value: usize) -> UserContext {
            let mut ctx = UserContext::new();
            ctx.0.trap_num = 0x100;
            // What the last page fault left: the syscall path does not
            // clear it, and a #GP(0) has to.
            ctx.0.error_code = 0x6;
            let g = ctx.general_mut();
            g.rip = value;
            g.fsbase = value;
            g.gsbase = value;
            ctx
        }

        #[test]
        fn both_canonical_halves_are_entered_and_the_hole_between_is_not() {
            // Both edges of each half: the CPU takes all four. One in the
            // upper half still faults, but in ring 3, as a page fault the
            // run loop already turns into SIGSEGV.
            for ok in [0, 0x7fff_ffff_ffff, 0xffff_8000_0000_0000, usize::MAX] {
                let g = returning_from_a_syscall_with(ok).0.general;
                assert_eq!(noncanonical_user_register(&g), None, "{ok:#x}");
            }
            for bad in [
                0x0000_8000_0000_0000,
                0x0001_0000_0000_0000,
                0x8000_0000_0000_0000,
                0xffff_7fff_ffff_ffff,
            ] {
                let g = returning_from_a_syscall_with(bad).0.general;
                assert_eq!(noncanonical_user_register(&g), Some(("rip", bad)));
            }
        }

        #[test]
        fn each_of_the_three_registers_is_checked_on_its_own() {
            const BAD: usize = 1 << 63;
            let clean = returning_from_a_syscall_with(0x40_1000).0.general;
            let with = |set: fn(&mut GeneralRegs)| {
                let mut g = clean;
                set(&mut g);
                noncanonical_user_register(&g)
            };
            assert_eq!(with(|g| g.rip = BAD), Some(("rip", BAD)));
            assert_eq!(with(|g| g.fsbase = BAD), Some(("fsbase", BAD)));
            assert_eq!(with(|g| g.gsbase = BAD), Some(("gsbase", BAD)));
            // Nothing else is the CPU's to refuse on the way out: a stack
            // pointer off in the hole faults on the first push, in ring 3.
            assert_eq!(with(|g| g.rsp = BAD), None);
        }

        #[test]
        fn a_refused_entry_comes_back_as_a_general_protection_fault_from_user_mode() {
            let mut ctx = returning_from_a_syscall_with(0x8000_0000_0000_0000);
            let regs = ctx.0.general;
            assert!(ctx.refuse_noncanonical_entry());
            // The raw number first: a wrong one could be the page-fault
            // vector, and decoding that reads `CR2`, which a host cannot.
            assert_eq!(ctx.raw_trap_reason(), 13);
            assert_eq!(ctx.trap_reason(), TrapReason::GernelFault(13));
            assert_eq!(ctx.error_code(), 0);
            // The registers are the evidence in the fault report, and the
            // handler's own frame is built from them: left as they were.
            assert_eq!(ctx.0.general, regs);
        }

        #[test]
        fn a_canonical_context_is_entered_untouched() {
            // Above all `trap_num`: 0x100 is what sends the return through
            // `sysretq`, and every syscall in the system takes that path.
            let mut ctx = returning_from_a_syscall_with(0x40_1000);
            assert!(!ctx.refuse_noncanonical_entry());
            assert_eq!(ctx.trap_reason(), TrapReason::Syscall);
        }
    }
}
