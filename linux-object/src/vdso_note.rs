//! The "Linux" ABI note, for every process the real vDSO does not reach.
//!
//! glibc before 2.36 refuses to start on a kernel it thinks is older than 3.2
//! ("FATAL: kernel too old"). It asks the vDSO first, for the note Linux's
//! own vDSO carries (`ELFNOTE(Linux, 0, LINUX_VERSION_CODE)`), and parses
//! `uname -r` only when there is none. `uname -r` here is Eclipse's own
//! version ("0.9.0"), which stays as it is, so the note is what every such
//! glibc must find: Steam's runtimes are glibc 2.31, 64-bit and 32-bit.
//!
//! The clock vDSO (`crate::vdso`) carries the note itself (see `vdso.c`),
//! but it is mapped only into 64-bit x86_64 processes and only when its clock
//! is live. Everything else gets this image instead: a 32-bit process, a
//! machine whose TSC is not invariant (QEMU/TCG), aarch64 and riscv64. It is
//! the smallest ELF glibc's `setup_vdso` and musl's `vdsosym` accept: one
//! `PT_LOAD` at 0, a `PT_DYNAMIC` holding only `DT_NULL` (no symbols, so both
//! fall back to the system calls, as with no vDSO at all) and the `PT_NOTE`;
//! the i386 one also has the `__kernel_vsyscall` its `e_entry` must name.

use alloc::sync::Arc;
use kernel_hal::VirtAddr;
use spin::Once;
use zircon_object::object::KernelObject;
use zircon_object::vm::{MMUFlags, VmAddressRegion, VmObject, PAGE_SIZE};

/// `KERNEL_VERSION(6, 6, 0)`: the Linux ABI this kernel implements (see
/// `crate::uname`). Not a version anybody reads; glibc only compares it
/// with its minimum.
pub const LINUX_ABI: u32 = (6 << 16) | (6 << 8);

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_NOTE: u32 = 4;
const PF_R: u32 = 4;
const PF_X: u32 = 1;

/// `e_machine` of this kernel's native processes.
#[cfg(target_arch = "x86_64")]
const EM_HOST: u16 = 62;
#[cfg(target_arch = "aarch64")]
const EM_HOST: u16 = 183;
#[cfg(target_arch = "riscv64")]
const EM_HOST: u16 = 243;
/// `EM_386`.
const EM_I386: u16 = 3;

/// The note: namesz 6, descsz 4, type 0, "Linux\0" padded to 8, the ABI.
fn put_note(b: &mut [u8], at: usize) {
    b[at..at + 4].copy_from_slice(&6u32.to_le_bytes());
    b[at + 4..at + 8].copy_from_slice(&4u32.to_le_bytes());
    b[at + 12..at + 18].copy_from_slice(b"Linux\0");
    b[at + 20..at + 24].copy_from_slice(&LINUX_ABI.to_le_bytes());
}

fn put16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// `e_ident` up to `EI_OSABI`, the class aside.
fn ident(b: &mut [u8], class: u8) {
    b[..7].copy_from_slice(&[0x7f, b'E', b'L', b'F', class, 1, 1]);
}

/// Length of [`image64`]: header 64, three program headers of 56, a 16-byte
/// `DT_NULL`, the 24-byte note.
pub const IMAGE64_LEN: usize = 64 + 3 * 56 + 16 + 24;
/// Length of [`image32`]: header 52, three program headers of 32, an 8-byte
/// `DT_NULL`, the note, and [`KERNEL_VSYSCALL`] padded to 4.
pub const IMAGE32_LEN: usize = 52 + 3 * 32 + 8 + 24 + 4;

/// `__kernel_vsyscall` in its `int $0x80` form: `int $0x80; ret`.
///
/// i386 glibc, given a vDSO and no `AT_SYSINFO`, makes every system call by
/// calling the vDSO's `e_entry` (`GLRO(dl_sysinfo) = e_entry + l_addr` in
/// `setup_vdso`), which on Linux is this. With `e_entry` 0 it jumped into
/// the ELF header and faulted.
const KERNEL_VSYSCALL: [u8; 3] = [0xcd, 0x80, 0xc3];

/// The ELF64 image for `machine`.
pub fn image64(machine: u16) -> [u8; IMAGE64_LEN] {
    let mut b = [0u8; IMAGE64_LEN];
    let (dynamic, note) = (64 + 3 * 56, 64 + 3 * 56 + 16);
    ident(&mut b, 2);
    put16(&mut b, 16, 3); // ET_DYN
    put16(&mut b, 18, machine);
    put32(&mut b, 20, 1);
    put64(&mut b, 32, 64); // e_phoff
    put16(&mut b, 52, 64); // e_ehsize
    put16(&mut b, 54, 56); // e_phentsize
    put16(&mut b, 56, 3); // e_phnum
    let segs = [
        (PT_LOAD, PF_R | PF_X, 0, IMAGE64_LEN, PAGE_SIZE),
        (PT_DYNAMIC, PF_R, dynamic, 16, 8),
        (PT_NOTE, PF_R, note, 24, 4),
    ];
    for (i, &(ty, flags, off, len, align)) in segs.iter().enumerate() {
        let ph = 64 + i * 56;
        put32(&mut b, ph, ty);
        put32(&mut b, ph + 4, flags);
        put64(&mut b, ph + 8, off as u64); // p_offset
        put64(&mut b, ph + 16, off as u64); // p_vaddr
        put64(&mut b, ph + 24, off as u64); // p_paddr
        put64(&mut b, ph + 32, len as u64); // p_filesz
        put64(&mut b, ph + 40, len as u64); // p_memsz
        put64(&mut b, ph + 48, align as u64);
    }
    put_note(&mut b, note);
    b
}

/// The ELF32 image for an i386 process.
pub fn image32() -> [u8; IMAGE32_LEN] {
    let mut b = [0u8; IMAGE32_LEN];
    let (dynamic, note) = (52 + 3 * 32, 52 + 3 * 32 + 8);
    let entry = note + 24;
    ident(&mut b, 1);
    put16(&mut b, 16, 3); // ET_DYN
    put16(&mut b, 18, EM_I386);
    put32(&mut b, 20, 1);
    put32(&mut b, 24, entry as u32); // e_entry: __kernel_vsyscall
    b[entry..entry + KERNEL_VSYSCALL.len()].copy_from_slice(&KERNEL_VSYSCALL);
    put32(&mut b, 28, 52); // e_phoff
    put16(&mut b, 40, 52); // e_ehsize
    put16(&mut b, 42, 32); // e_phentsize
    put16(&mut b, 44, 3); // e_phnum
    let segs = [
        (PT_LOAD, PF_R | PF_X, 0, IMAGE32_LEN, PAGE_SIZE),
        (PT_DYNAMIC, PF_R, dynamic, 8, 4),
        (PT_NOTE, PF_R, note, 24, 4),
    ];
    for (i, &(ty, flags, off, len, align)) in segs.iter().enumerate() {
        let ph = 52 + i * 32;
        put32(&mut b, ph, ty);
        put32(&mut b, ph + 4, off as u32); // p_offset
        put32(&mut b, ph + 8, off as u32); // p_vaddr
        put32(&mut b, ph + 12, off as u32); // p_paddr
        put32(&mut b, ph + 16, len as u32); // p_filesz
        put32(&mut b, ph + 20, len as u32); // p_memsz
        put32(&mut b, ph + 24, flags);
        put32(&mut b, ph + 28, align as u32);
    }
    put_note(&mut b, note);
    b
}

fn page_of(image: &[u8]) -> Option<Arc<VmObject>> {
    let vmo = VmObject::new_paged(1);
    vmo.write(0, image).ok()?;
    vmo.set_name("[vdso]");
    Some(vmo)
}

static WIDE: Once<Option<Arc<VmObject>>> = Once::new();
static NARROW: Once<Option<Arc<VmObject>>> = Once::new();

/// Map the image for a process of this width just below `stack_bottom`, as
/// the vDSO would be, and return the address for `AT_SYSINFO_EHDR`.
pub fn map_into(
    vmar: &Arc<VmAddressRegion>,
    stack_bottom: VirtAddr,
    narrow: bool,
) -> Option<VirtAddr> {
    let vmo = if narrow {
        NARROW.call_once(|| page_of(&image32())).as_ref()?
    } else {
        WIDE.call_once(|| page_of(&image64(EM_HOST))).as_ref()?
    };
    let (_, offset) = crate::vdso::placement(stack_bottom, vmar.addr(), PAGE_SIZE)?;
    let flags = MMUFlags::READ | MMUFlags::EXECUTE | MMUFlags::USER;
    vmar.map_ext(
        Some(offset),
        vmo.clone(),
        0,
        PAGE_SIZE,
        flags,
        flags,
        false,
        true,
        false,
    )
    .map_err(|e| warn!("vdso: no se pudo mapear la nota Linux: {:?}", e))
    .ok()
}

#[cfg(test)]
mod tests;
