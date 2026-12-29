//! Linux ELF Program Loader
#![deny(missing_docs)]

use {
    crate::error::{LxError, LxResult},
    crate::fs::INodeExt,
    crate::process::Abi,
    alloc::{collections::BTreeMap, string::String, sync::Arc, vec::Vec},
    core::convert::TryFrom,
    rcore_fs::vfs::INode,
    xmas_elf::ElfFile,
    zircon_object::{util::elf_loader::*, vm::*, ZxError},
};

/// `__FreeBSD_version` advertised through `AT_OSRELDATE` (FreeBSD 14.0). Kept in
/// step with the value the syscall layer reports via `sysctl`.
#[cfg(target_arch = "x86_64")]
const FREEBSD_OSRELDATE: usize = 1_400_097;

/// `e_ident[EI_OSABI]`: the eighth byte of the file -- `EI_MAG0..3`,
/// `EI_CLASS`, `EI_DATA`, `EI_VERSION`, then this one -- and the value
/// FreeBSD's toolchain stamps there, both from `sys/elf_common.h`.
#[cfg(target_arch = "x86_64")]
const EI_OSABI: usize = 7;
#[cfg(target_arch = "x86_64")]
const ELFOSABI_FREEBSD: u8 = 9;

/// The vendor name a FreeBSD `PT_NOTE` carries: the fallback signal, for the
/// binaries that leave `EI_OSABI` at `SYSV`.
#[cfg(target_arch = "x86_64")]
const FREEBSD_NOTE_NAME: &[u8] = b"FreeBSD";

/// Whether the identification bytes say FreeBSD.
///
/// `data` is the head of the file `execve` was handed, which can be shorter
/// than `EI_OSABI + 1`: indexing it rather than `get`ting it would panic the
/// kernel from an unprivileged process.
#[cfg(target_arch = "x86_64")]
fn header_osabi_is_freebsd(data: &[u8]) -> bool {
    data.get(EI_OSABI) == Some(&ELFOSABI_FREEBSD)
}

/// `e_ident[EI_CLASS]`, and the value that means a 32-bit image.
const EI_CLASS: usize = 4;
const ELFCLASS32: u8 = 1;

/// `e_machine`, a `u16` at a fixed offset in every class of ELF header, and
/// the value i386 stamps there (`EM_386`).
#[cfg(target_arch = "x86_64")]
const E_MACHINE: usize = 18;
#[cfg(target_arch = "x86_64")]
const EM_386: u16 = 3;

/// Whether the identification bytes say i386: a 32-bit image for this
/// machine's own 32-bit mode, which runs in compatibility mode as
/// [`Abi::Linux32`].
///
/// Read straight out of the file rather than through the parser because these
/// two fields are at the same offsets in both classes of header, while every
/// accessor that would reach them is class-dependent. `data` is whatever file
/// `execve` was handed and can be shorter than the header, so each field is
/// `get`-ed: indexing it would panic the kernel from an unprivileged process.
#[cfg(target_arch = "x86_64")]
fn header_is_i386(data: &[u8]) -> bool {
    let machine = match data.get(E_MACHINE..E_MACHINE + 2) {
        Some(bytes) => u16::from_le_bytes([bytes[0], bytes[1]]),
        None => return false,
    };
    data.get(EI_CLASS) == Some(&ELFCLASS32) && machine == EM_386
}

/// Whether one `PT_NOTE` segment's bytes carry the FreeBSD vendor name.
#[cfg(target_arch = "x86_64")]
fn segment_names_freebsd(seg: &[u8]) -> bool {
    seg.windows(FREEBSD_NOTE_NAME.len())
        .any(|w| w == FREEBSD_NOTE_NAME)
}

/// Where a PIE image's lowest mapping goes. The range below it is reserved
/// with a guard sub-VMAR so the null page stays unmapped -- see the guard in
/// [`LinuxElfLoader::load_impl`] for why that matters. The value is where
/// `ld` puts a non-PIE x86-64 image, so PIE and non-PIE land at the same
/// base.
const PIE_LOAD_BASE: usize = 0x40_0000;

/// The sub-VMAR of `size` bytes that `elf`'s segments are loaded into, the
/// first free one in `vmar`.
///
/// A position-independent image (`ET_DYN`) bases its segments at vaddr 0, so
/// in an empty address space the first free range is address 0: its first
/// page, and the whole low range with the null page in it, would be mapped.
/// That breaks the invariant that a null pointer faults, which libc and
/// allocators such as Firefox's mozjemalloc rely on -- and every bug that
/// reads through one reads the ELF header instead. So the range below
/// [`PIE_LOAD_BASE`] is reserved first with a guard sub-VMAR, and the image,
/// its interpreter, `mmap` and the stack all land above it, as above Linux's
/// non-zero `ET_DYN` load base. An `ET_EXEC` image carries absolute vaddrs
/// (0x400000 and up on x86-64), and gets no guard and no bias.
///
/// Only the program with a `PT_INTERP` used to get the guard. A static-pie,
/// or a dynamic linker run as a program, loaded at 0.
fn allocate_image_vmar(
    vmar: &Arc<VmAddressRegion>,
    elf: &ElfFile,
    size: usize,
) -> LxResult<Arc<VmAddressRegion>> {
    if elf.header.pt2.type_().as_type() == xmas_elf::header::Type::SharedObject {
        vmar.allocate_at(0, PIE_LOAD_BASE, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .inspect_err(|&e| {
                error!("elf: reserve PIE low-address guard failed: {:?}", e);
            })?;
    }
    Ok(vmar
        .allocate(None, size, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
        .inspect_err(|&e| {
            error!("elf: allocate vmar for size {:#x} failed: {:?}", size, e);
        })?)
}

/// Detect the ABI personality of an ELF image from its header and notes.
///
/// The primary signal is `EI_OSABI == ELFOSABI_FREEBSD` (9), which FreeBSD's
/// toolchain stamps on static executables. As a fallback — some FreeBSD
/// binaries leave `EI_OSABI` at `SYSV` and instead carry a `PT_NOTE` whose
/// vendor name is "FreeBSD" — the note segments are scanned for that name.
/// Non-x86_64 targets always report [`Abi::Linux`]: the ABI this kernel
/// implements is FreeBSD/amd64.
fn detect_abi(data: &[u8], _elf: &ElfFile) -> Abi {
    #[cfg(target_arch = "x86_64")]
    {
        // An `ELFCLASS32` / `EM_386` image is a 32-bit program, and that
        // outranks every other signal: it decides how the CPU decodes its
        // instructions, not merely which system calls it expects.
        // `parse_checked_elf` has already established that the header is whole
        // and of a class this parser knows, so `EI_CLASS` and `e_machine` are
        // both there to read.
        if header_is_i386(data) {
            return Abi::Linux32;
        }
        if header_osabi_is_freebsd(data) {
            return Abi::Freebsd;
        }
        for ph in _elf.program_iter() {
            if ph.get_type() == Ok(xmas_elf::program::Type::Note) {
                let off = ph.offset() as usize;
                let end = off.saturating_add(ph.file_size() as usize);
                if let Some(seg) = data.get(off..end.min(data.len())) {
                    if segment_names_freebsd(seg) {
                        return Abi::Freebsd;
                    }
                }
            }
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = data;
    }
    Abi::Linux
}

/// The protection of a new process's main stack, from its `PT_GNU_STACK`.
///
/// A program whose `PT_GNU_STACK` asks for `PF_X` gets an executable stack,
/// as Linux gives it (`EXSTACK_ENABLE_X` in `fs/binfmt_elf.c`). GCC marks a
/// binary that way when it builds a trampoline on the stack -- a nested
/// function whose address is taken, as in `pthread_create(.., nested, ..)`
/// or `signal(SIGUSR1, nested)` -- and the trampoline is code on the stack.
/// With a read/write stack such a program died with SIGSEGV on its first
/// call through the pointer (an EXECUTE fault at an address in the stack).
/// A missing header, or one without `PF_X`, keeps the stack non-executable,
/// which on x86_64 is also what Linux does for a 64-bit image.
fn stack_mmu_flags(elf: &ElfFile) -> MMUFlags {
    /// `PT_GNU_STACK`, from `elf.h`; xmas-elf files it under `OsSpecific`.
    const PT_GNU_STACK: u32 = 0x6474_e551;
    let exec = elf.program_iter().any(|ph| {
        ph.get_type() == Ok(xmas_elf::program::Type::OsSpecific(PT_GNU_STACK))
            && ph.flags().is_execute()
    });
    let rw = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER;
    if exec {
        rw | MMUFlags::EXECUTE
    } else {
        rw
    }
}

/// `BINPRM_BUF_SIZE`: how much of the head of a file `load_script`
/// (fs/binfmt_script.c) sees. This used to be 512.
const BINPRM_BUF_SIZE: usize = 256;

/// The interpreter and the optional argument of the `#!` line at the head of
/// `data`, as bytes, read the way `load_script` reads `bprm->buf`; `None` is
/// its ENOEXEC (not a script, no name, or a name the buffer cut short).
///
/// The rules, all `load_script`'s: the buffer is the first 256 bytes, with
/// zeroes past the end of a shorter file. The line ends at the first `\n`
/// before a NUL (`strnchr`). Without one, a buffer of nothing but blanks is
/// ENOEXEC, and so is a name with no blank or NUL after it before the last
/// byte -- the path is taken as truncated -- and otherwise the buffer's last
/// byte ends the line. Trailing spaces and tabs (and only those: a CR is
/// part of the line) come off, leading ones are skipped, and an empty name
/// is ENOEXEC. The name runs to the first space, tab or NUL, and if that
/// was a blank, everything after the blanks that follow is ONE argument, to
/// the end of the line or a NUL.
///
/// Bytes, not a `str`: Linux never asks about an encoding, and taking the
/// line as UTF-8 refused a script with one Latin-1 byte anywhere on it,
/// even in a comment after the argument.
fn parse_shebang(data: &[u8]) -> Option<(&[u8], Option<&[u8]>)> {
    if !data.starts_with(b"#!") {
        return None;
    }
    let byte = |i: usize| data.get(i).copied().unwrap_or(0);
    let spacetab = |b: u8| b == b' ' || b == b'\t';
    // `buf_end`, the last byte, inclusive as `load_script` uses it.
    let last = BINPRM_BUF_SIZE - 1;
    let newline = (0..BINPRM_BUF_SIZE)
        .take_while(|&i| byte(i) != 0)
        .find(|&i| byte(i) == b'\n');
    let mut end = match newline {
        Some(i) => i,
        None => {
            // "Entire buf is spaces/tabs".
            let first = (2..=last).find(|&i| !spacetab(byte(i)))?;
            // "If there is no later space/tab/NUL we must assume the
            // interpreter path is truncated."
            (first..=last).find(|&i| spacetab(byte(i)) || byte(i) == 0)?;
            last
        }
    };
    // `buf[1]` is the `!`, which is no blank, so this stops by itself.
    while spacetab(byte(end - 1)) {
        end -= 1;
    }
    // From here on `end` is the NUL `load_script` writes there.
    let at = |i: usize| if i == end { 0 } else { byte(i) };
    let name = (2..=end).find(|&i| !spacetab(at(i)))?;
    if name == end {
        // "No interpreter name found".
        return None;
    }
    let sep = (name..=end).find(|&i| spacetab(at(i)) || at(i) == 0)?;
    let arg = if at(sep) != 0 {
        let from = (sep..=end).find(|&i| !spacetab(at(i)))?;
        let to = (from..=end).find(|&i| at(i) == 0)?;
        Some(&data[from..to])
    } else {
        None
    };
    Some((&data[name..sep], arg))
}

/// The interpreter named by a `#!` line at the head of `data`: ENOEXEC for
/// what [`parse_shebang`] refuses, ENOENT for a name that is not UTF-8.
///
/// No file in this VFS has a name that is not UTF-8, so such a name is one
/// `open_exec` cannot find, which is Linux's answer for it too (measured on
/// 6.18: `#!\xff\xfe` is ENOENT) and the answer the preflight gives a
/// `PT_INTERP` that is not UTF-8.
fn shebang_interp(data: &[u8]) -> LxResult<&str> {
    let (name, _) = parse_shebang(data).ok_or(LxError::ENOEXEC)?;
    core::str::from_utf8(name).map_err(|_| LxError::ENOENT)
}

/// The argument of a `#!` line as the `String` the new program's `argv`
/// carries.
///
/// Every argument in this kernel is a `String` (`execve` reads `argv` as
/// UTF-8), so bytes that are not UTF-8 are replaced with U+FFFD here: the
/// script runs, where Linux runs it with the bytes as they are. Refusing
/// the line, which this used to do, refused the script altogether.
fn shebang_arg(arg: &[u8]) -> String {
    String::from_utf8_lossy(arg).into_owned()
}

/// Where an image's entry point lands once it is loaded at `base`.
///
/// `e_entry` is a `u64` the file chose freely, and the sum used to be an
/// unchecked `usize` add: an entry point near the top of the range wrapped
/// round to a small address, and the process was started on whatever happened
/// to be mapped there instead of being rejected. Linux rejects the same
/// binaries, `BAD_ADDR(elf_entry)` in `load_elf_binary`.
fn entry_address(base: usize, entry_point: u64, abi: Abi) -> LxResult<usize> {
    let entry = usize::try_from(entry_point)
        .ok()
        .and_then(|entry| base.checked_add(entry))
        .ok_or(ZxError::INVALID_ARGS)?;
    if entry >= task_top_for(abi) {
        warn!(
            "elf: entry point {:#x} is outside the user address space",
            entry
        );
        return Err(ZxError::INVALID_ARGS.into());
    }
    Ok(entry)
}

/// Stack top: place the user stack at the very top of the user address space so
/// that the heap (at `initial_brk` just after the loaded image) never collides
/// with the stack.  Linux uses a similar high-address default for the stack.
const STACK_TOP: usize = USER_ASPACE_BASE as usize + USER_ASPACE_SIZE as usize;

/// `TASK_SIZE` of a 32-bit process: the highest address an i386 program can
/// name at all.
///
/// Linux's compat `TASK_SIZE` is `IA32_PAGE_OFFSET - PAGE_SIZE`
/// (`arch/x86/include/asm/page_32_types.h` through `TASK_SIZE_MAX`). That
/// leaves the top **two** pages out, not one, and the number is measured
/// rather than remembered: an i386 program on a real Linux gets
/// `mmap2(MAP_FIXED)` accepted at `0xffffc000` and `0xffffd000` and `ENOMEM`
/// at `0xffffe000` and `0xfffff000`, so the last page it may hold runs
/// `0xffffd000..0xffffe000`.
///
/// Two pages rather than one is what keeps a valid address out of the errno
/// band for good: every libc reads a return in `[-4096, -1]` ---
/// `[0xfffff000, 0xffffffff]` --- as a failure, so a page handed out there
/// would be a success the ABI cannot express, and `addr + len` stays a
/// 32-bit number the program can compute.
///
/// Everything the loader places for such a process -- the image, its stack,
/// the break -- goes below this, and the pointer table on its initial stack is
/// four bytes per word, so an address above it could not be written down.
#[cfg(target_arch = "x86_64")]
pub const TASK_SIZE_32: usize = 0xffff_e000;

/// The top of the address space a process of `abi` may use: [`STACK_TOP`] for
/// a 64-bit one, [`TASK_SIZE_32`] for a 32-bit one.
pub fn task_top_for(abi: Abi) -> usize {
    #[cfg(target_arch = "x86_64")]
    if abi.is_32bit() {
        return TASK_SIZE_32;
    }
    let _ = abi;
    STACK_TOP
}

/// `RLIMIT_STACK` has to report the size the loader actually maps.
///
/// Programs believe it. A C library sizes its own guards by it, and
/// `-fstack-clash-protection` makes a compiler emit a probe loop that walks a
/// large frame a page at a time on the way down, writing to each page because
/// it is entitled to assume the stack reaches that far. Advertising more than
/// is mapped turns an ordinary frame into a `SIGSEGV` on the guard page -- see
/// [`USER_STACK_PAGES`], which carries the `halloy`/`libvulkan` crash this
/// assertion exists to stop coming back.
const _: () = assert!(
    USER_STACK_PAGES * PAGE_SIZE == crate::process::USER_STACK_SIZE as usize,
    "RLIMIT_STACK must report the stack size the loader maps"
);

/// Where a new process's main stack goes, as `(bottom, top)`.
///
/// The stack sits at the top of the process VMAR -- which is the top of the
/// user address space on bare metal and a smaller window in
/// aspace-separate/libos builds -- so the heap, which grows up from
/// `initial_brk`, never collides with it. `pages` is [`USER_STACK_PAGES`] for
/// every caller in this tree.
fn stack_placement(vmar_end: usize, pages: usize, abi: Abi) -> (usize, usize) {
    let top = vmar_end.min(task_top_for(abi));
    (top - pages * PAGE_SIZE, top)
}

/// Base of the program break, well away from the mmap arena.
///
/// The heap used to start immediately after the loaded image, which reads
/// naturally but does not survive contact with the allocator: sub-VMARs and
/// anonymous `mmap`s are placed bottom-up by first fit, so the very first
/// `mmap` the dynamic linker makes takes the range the heap was about to grow
/// into. Every later `brk` growth then fails -- glibc's first heap extension
/// on Firefox failed exactly this way (INVALID_ARGS at 0x438000) -- and malloc
/// silently falls back to mmap for everything.
///
/// Linux keeps the two apart by construction: the heap grows up from the image
/// and the mmap arena grows DOWN from just below the stack. This tree's
/// allocator is bottom-up, so the equivalent is to start the heap high above
/// where mmap will be working: a quarter of the way up leaves the mmap arena
/// the whole bottom of the address space and the heap the other three
/// quarters to grow into, so neither can reach the other in any realistic
/// program. On x86_64 and aarch64 that is the same 32 TiB this used to spell
/// out, with a 128 TiB space below the stack.
///
/// A fraction of the process's own root VMAR rather than a literal, and
/// measured at runtime rather than compiled in, because neither half of that
/// is the same everywhere. riscv64 runs Sv39, whose user half is 256 GiB: 32
/// TiB is not an address there at all, so `brk` could never place the heap and
/// every growth failed with `brk: failed to map 0x2000 bytes at
/// 0x200000000000: INVALID_ARGS` — on `/bin/busybox ls` as much as on anything
/// else, which is what `Linux Other Test Baremetal (riscv64)` was failing
/// cases on even when the program itself printed the right answer. And a libos
/// build gives each process a window carved out of the host address space
/// (`base=0x2_0000_0000, len=0x100_0000_0000`), which `USER_ASPACE_SIZE` does
/// not describe either, so the same line came back on x86_64 for the whole
/// `Linux Libc Test Libos` suite. There musl falls back to `mmap` and the
/// program still gets its memory, but the line is an `ERROR` and the harness
/// fails any case whose log contains one.
pub fn heap_base(vmar: &VmAddressRegion) -> usize {
    heap_base_for(vmar, Abi::Linux)
}

/// [`heap_base`] for a process of `abi`.
///
/// A 32-bit process's whole address space is [`TASK_SIZE_32`], so a quarter of
/// the way up is 1 GiB rather than 32 TiB -- which is both the same rule and
/// the only answer that is an address at all for such a process. Its `brk`
/// return value is four bytes wide, so a heap above 4 GiB would come back
/// truncated and malloc would hand out pointers into the middle of the image.
pub fn heap_base_for(vmar: &VmAddressRegion, abi: Abi) -> usize {
    let top = vmar.end_addr().min(task_top_for(abi));
    let len = top - vmar.addr();
    vmar.addr() + len.next_power_of_two() / 4
}

// The image sub-VMARs below are placed with `allocate(None, ..)`, i.e. at the
// root VMAR's base, and PT_LOAD segments are then mapped at their `p_vaddr`
// relative to that sub-VMAR. Non-PIE (ET_EXEC) binaries carry absolute vaddrs,
// so this only works when the root VMAR starts at address 0. Fail the build,
// not every process at runtime, if that constant ever moves again.
const _: () = assert!(
    USER_ASPACE_BASE == 0,
    "USER_ASPACE_BASE must be 0: the ELF loader maps non-PIE images at their absolute vaddrs"
);

mod abi;
mod exec_image;
pub mod exec_stats;
mod layout;
mod preflight;

pub use abi::{ArgArea, AuxIdentity};
pub use exec_image::{lazy_exec, set_lazy_exec, ExecImage};
pub use layout::{rename_images, ImageLayout};
pub use preflight::ExecChain;

/// What [`LinuxElfLoader::load`] hands back: the entry point, the stack
/// pointer, the initial break, the path of the image that runs, its ABI,
/// where its argument and environment strings are, where its parts are, and
/// the auxiliary vector on its stack.
pub type Loaded = (
    VirtAddr,
    VirtAddr,
    usize,
    String,
    Abi,
    Option<ArgArea>,
    ImageLayout,
    Arc<[usize]>,
    // Where this image's `rt_sigreturn` trampoline was mapped, 0 when it has
    // none. See `crate::signal::sigpage`.
    VirtAddr,
);

/// How many symbolic links an interpreter's path may go through, a `#!`
/// one's or a `PT_INTERP`'s: as many as any other path, since `open_exec`
/// looks it up like one. Shared by [`LinuxElfLoader::preflight`] and the
/// loader, because the preflight is only worth anything while it finds
/// exactly the file the loader is going to open.
///
/// It was 1 for a `#!` interpreter and 4 for a `PT_INTERP`, so a script
/// whose interpreter is a link to a link (`/usr/bin/vi` through
/// `/etc/alternatives`) was `ELOOP` where Linux runs it.
const INTERP_FOLLOW: usize = crate::fs::FOLLOW_MAX_DEPTH;

/// How an interpreter's path is turned into a file, and where the walk found
/// it from the root, through no link (`d_path`): see
/// [`LinuxElfLoader::interp_lookup`]. The second half is what the `noexec`
/// and `nosuid` of the file are asked of, since it is the mount the file was
/// found on that answers them, and not whatever its name leads to later.
pub type InterpLookup = Arc<dyn Fn(&str) -> LxResult<(Arc<dyn INode>, String)> + Send + Sync>;

/// The [`InterpLookup`] of a process: `open_exec`, which is
/// `do_open_execat(AT_FDCWD, name, 0)` -- a relative interpreter starts at
/// the working directory, as any relative path does, and every directory on
/// the way is asked for search permission by `walker`.
///
/// Linux 6.18 runs `#!as-interp` and a `PT_INTERP` of `as-interp` from a
/// working directory that holds `as-interp`, and refuses an interpreter in a
/// directory the caller may not search with `EACCES` (`interp-survey`,
/// measured there with glibc and musl). Both were looked up from the root
/// here, asking nothing: `ENOENT` for the first, and the interpreter ran for
/// the second.
pub fn interp_lookup_of(
    proc: &Arc<zircon_object::task::Process>,
    walker: crate::fs::Walker,
) -> InterpLookup {
    use crate::process::ProcessExt;
    let proc = proc.clone();
    Arc::new(move |path: &str| {
        let (file, walked) =
            proc.linux()
                .lookup_inode_walked_by(crate::fs::FileDesc::CWD, path, true, walker)?;
        Ok((file, walked.path()))
    })
}

/// A VMO mapped into the kernel's address space for the loader to read, and
/// unmapped again when this is dropped.
///
/// The PT_INTERP path mapped its interpreter, then had six `?`s before the
/// `unmap` at the bottom -- a `parse_checked_elf` of a corrupt `ld.so`, a
/// `vmar.allocate` that ran out of room, a failed segment load -- and each of
/// them left the mapping in `KERNEL_ASPACE` for good, with the reference to
/// the VMO it holds. A loop of `fork` + `execve` of such a program leaked one
/// per round. As a guard there is no exit that forgets it.
struct KernelView {
    addr: usize,
    size: usize,
    len: usize,
}

impl KernelView {
    /// Map `vmo`, read-only as far as the loader is concerned.
    fn of(vmo: &Arc<VmObject>) -> LxResult<Self> {
        let size = zircon_object::vm::roundup_pages(vmo.len());
        let addr =
            KERNEL_ASPACE.map(None, vmo.clone(), 0, size, MMUFlags::READ | MMUFlags::WRITE)?;
        Ok(Self {
            addr,
            size,
            len: vmo.len(),
        })
    }

    /// The VMO's bytes, for as long as the mapping lives.
    fn bytes(&self) -> &[u8] {
        // SAFETY: `addr .. addr + len` is mapped readable by `of` and stays
        // mapped until `self` is dropped, and the slice cannot outlive `self`.
        unsafe { core::slice::from_raw_parts(self.addr as *const u8, self.len) }
    }
}

impl Drop for KernelView {
    fn drop(&mut self) {
        if let Err(e) = KERNEL_ASPACE.unmap(self.addr, self.size) {
            error!(
                "loader: unmapping {:#x} from the kernel failed: {:?}",
                self.addr, e
            );
        }
    }
}

/// Linux ELF Program Loader.
pub struct LinuxElfLoader {
    /// syscall entry
    pub syscall_entry: usize,
    /// stack page number
    pub stack_pages: usize,
    /// root inode of LinuxElfLoader
    pub root_inode: Arc<dyn INode>,
    /// How an interpreter (`#!` or `PT_INTERP`) is looked up, by the
    /// preflight and by the load alike: [`interp_lookup_of`] for a process.
    /// `None` looks it up from `root_inode` and asks nothing, which is all a
    /// loader with no calling process (the first one) has.
    pub interp_lookup: Option<InterpLookup>,
    /// Who the new image runs as, and whether this exec raised privileges.
    ///
    /// The caller computes it, because only the caller knows: the identity
    /// the C library must be told is the one the process has *after* the
    /// set-user-ID bits of the image have been honoured, and that transition
    /// belongs to `execve`, not to the loader. See [`abi::AuxIdentity`].
    pub identity: abi::AuxIdentity,
}

impl LinuxElfLoader {
    /// load a Linux ElfFile and return a tuple of (entry, sp, brk)
    ///
    /// `brk` is the initial program break (end of the loaded image, page-aligned).
    /// Callers should store it on the process with `proc.linux().set_brk(brk)`.
    /// load a Linux ElfFile and return a tuple of (entry, sp, brk)
    ///
    /// `brk` is the initial program break (end of the loaded image, page-aligned).
    /// Callers should store it on the process with `proc.linux().set_brk(brk)`.
    pub fn load(
        &self,
        vmar: &Arc<VmAddressRegion>,
        vmo: &Arc<VmObject>,
        args: Vec<String>,
        envs: Vec<String>,
        path: String,
    ) -> LxResult<Loaded> {
        let view = KernelView::of(vmo)?;
        let execfn = path.clone();
        self.load_impl(
            vmar,
            view.bytes(),
            args,
            envs,
            path,
            &execfn,
            0,
            Some(vmo),
            None,
            None,
        )
    }

    /// [`Self::load`] of the image `execve` took: from the page cache, only
    /// its headers are read here, and its pages when the program touches
    /// them (see [`ExecImage`]).
    pub fn load_image(
        &self,
        vmar: &Arc<VmAddressRegion>,
        image: &ExecImage,
        args: Vec<String>,
        envs: Vec<String>,
        path: String,
    ) -> LxResult<Loaded> {
        let execfn = path.clone();
        match &image.head {
            Some(head) => self.load_impl(
                vmar,
                head.bytes(),
                args,
                envs,
                path,
                &execfn,
                0,
                Some(&image.vmo),
                Some(image.len),
                head.relocs(),
            ),
            None => self.load(vmar, &image.vmo, args, envs, path),
        }
    }

    /// The file an interpreter's path names, and where it was found: see
    /// [`Self::interp_lookup`].
    fn lookup_interp_found(&self, interp: &str) -> LxResult<(Arc<dyn INode>, String)> {
        match &self.interp_lookup {
            Some(lookup) => lookup(interp),
            None => {
                let relative = interp.trim_start_matches('/');
                let file = self.root_inode.lookup_follow(relative, INTERP_FOLLOW)?;
                Ok((file, String::from("/") + relative))
            }
        }
    }

    /// The file an interpreter's path names: see [`Self::interp_lookup`].
    fn lookup_interp(&self, interp: &str) -> LxResult<Arc<dyn INode>> {
        Ok(self.lookup_interp_found(interp)?.0)
    }

    /// How deep a `#!` chain may go: the file at depth `d` is the one the
    /// `d`-th script names, and one deeper than this is `ELOOP`.
    ///
    /// `exec_binprm`'s `if (depth > 5)`: a script may name a script five
    /// times over, and the sixth file must be the ELF. A `PT_INTERP` does not
    /// count: it is not a rewrite of the image, and the dynamic linker's own
    /// `PT_INTERP` is never read. This was 4, which refused a five-script
    /// chain Linux runs.
    const MAX_INTERP_DEPTH: usize = 5;

    /// Internal recursive loader that tracks interpreter depth.
    // Nine arguments, two over clippy's limit: every one of them is part of
    // what `execve` has to carry down through an interpreter chain, and
    // bundling them into a struct would only move the same list one line up.
    // `file_len` is `Some` when `data` is only the head of the file `image`
    // holds whole (see [`ExecImage`]).
    #[allow(clippy::too_many_arguments)]
    fn load_impl(
        &self,
        vmar: &Arc<VmAddressRegion>,
        data: &[u8],
        args: Vec<String>,
        envs: Vec<String>,
        path: String,
        // What `AT_EXECFN` names: the file `execve` was given, the same at
        // every level of a `#!` chain (see `ProcInitInfo::push_at_execfn`).
        execfn: &str,
        recursion: u8,
        image: Option<&Arc<VmObject>>,
        file_len: Option<usize>,
        relocs: Option<&[u8]>,
    ) -> LxResult<Loaded> {
        debug!(
            "elf: load_impl recursion={} len={:#x} path={:?}",
            recursion,
            data.len(),
            path
        );
        debug!(
            "load: vmar.addr & size: {:#x?}, data {:#x?}, args: {:?}, envs: {:?}",
            vmar.get_info(),
            data.as_ptr(),
            args,
            envs
        );

        if recursion as usize > Self::MAX_INTERP_DEPTH {
            error!("load: interpreter chain too deep (depth={})", recursion);
            return Err(ZxError::INVALID_ARGS.into());
        }

        // Handle shebang scripts (#!), read as `load_script` reads them: see
        // `parse_shebang`.
        if data.starts_with(b"\x7fELF") {
            debug!("elf: detected ELF for {:?}", path);
            // An ELF header is 64 bytes for a 64-bit image and 52 for a
            // 32-bit one, and `EI_CLASS` -- the fifth byte -- says which.
            // Demanding 64 of both refused every i386 image small enough to
            // have nothing after its header. `parse_checked_elf` checks the
            // same thing properly, per class, a few lines down; this is the
            // early, cheap half of it and must not be stricter.
            let header_size = if data.get(EI_CLASS) == Some(&ELFCLASS32) {
                52
            } else {
                64
            };
            if data.len() < header_size {
                error!("elf: truncated header for {:?}", path);
                return Err(ZxError::INVALID_ARGS.into());
            }
        } else if data.starts_with(b"#!") {
            debug!("elf: detected shebang for {:?}", path);
            let interp = match shebang_interp(data) {
                Ok(interp) => interp,
                Err(LxError::ENOEXEC) => return Err(ZxError::INVALID_ARGS.into()),
                Err(e) => return Err(e),
            };
            let interp_arg = parse_shebang(data)
                .and_then(|(_, arg)| arg)
                .map(shebang_arg);
            debug!(
                "shebang: interp={:?}, arg={:?}, script={:?}",
                interp, interp_arg, path
            );
            // hunter P7: audit the shebang interpreter through the exec-path
            // policy so `#!/tmp/evil` is recorded (or blocked in Enforce). Use
            // the path-only check — the interpreter may itself be a script, for
            // which ELF-magic validation would be inappropriate.
            let interp_from = exec_stats::now();
            if !hunter::check_exec_path(interp) {
                return Err(ZxError::ACCESS_DENIED.into());
            }
            let inode = self.lookup_interp(interp).inspect_err(|e| {
                error!("shebang: lookup interp {:?} failed: {:?}", interp, e);
            })?;
            let interp_vmo = inode.read_as_vmo_cached().map_err(|e| {
                error!("shebang: read interp {:?} failed: {:?}", interp, e);
                e
            })?;
            // hunter: the interpreter runs too, so its bytes are appraised
            // like the script's would be if it were a binary.
            if !crate::fs::hunter_config::appraise(&[interp], &interp_vmo) {
                return Err(ZxError::ACCESS_DENIED.into());
            }
            // Trusted only once both gates agreed, never before.
            hunter::learn_exec(interp);
            let interp_view = KernelView::of(&interp_vmo)?;
            // The script's interpreter found, read and appraised; loading it
            // is the recursion below, timed as a program's segments.
            exec_stats::note(exec_stats::Stage::Interp, exec_stats::since(interp_from));

            let interp_path: String = interp.into();
            let mut new_args = vec![interp_path.clone()];
            if let Some(arg) = interp_arg {
                new_args.push(arg);
            }
            new_args.push(path);
            new_args.extend_from_slice(args.get(1..).unwrap_or_default());
            return self.load_impl(
                vmar,
                interp_view.bytes(),
                new_args,
                envs,
                interp_path,
                execfn,
                recursion + 1,
                Some(&interp_vmo),
                None,
                None,
            );
        }

        // `xmas_elf` slices the header, the two header tables and every
        // segment out of `data` without checking any of them against its
        // length, so a malformed image panics the parser -- and `data` here is
        // whatever file the calling process named.
        let elf = parse_checked_elf_in(data, file_len.unwrap_or(data.len())).inspect_err(|&e| {
            error!("elf: cannot parse {:?}: {:?}", path, e);
        })?;

        debug!("elf info:  {:#x?}", elf.header.pt2);

        // Which OS ABI does this image speak? Consulted below to build the right
        // initial stack, and returned so the caller can set the process's
        // syscall personality.
        let abi = detect_abi(data, &elf);
        if abi == Abi::Freebsd {
            info!("elf: detected FreeBSD ABI for {:?}", path);
        }

        if let Ok(interp) = elf.get_interpreter() {
            info!("interp: {:?}, path: {:?}", interp, path);

            let app_size = elf.load_segment_size();
            let app_vmar = allocate_image_vmar(vmar, &elf, app_size)?;
            let app_base = app_vmar.addr();
            let segments_from = exec_stats::now();
            let _app_vmo = match image {
                Some(img) => app_vmar.load_from_elf_image_ext(&elf, img, file_len.is_some()),
                None => app_vmar.load_from_elf(&elf),
            }
            .inspect_err(|&e| {
                error!("elf: load app from elf failed: {:?}", e);
            })?;
            exec_stats::note(
                exec_stats::Stage::Segments,
                exec_stats::since(segments_from),
            );
            layout::name_segments(vmar, &elf, app_base, &path);
            let app_entry = entry_address(app_base, elf.header.pt2.entry_point(), abi)?;

            // Patch any in-binary syscall-entry trampoline present in the main program.
            // Write through the VMAR (which resolves the per-segment VMO): the symbol
            // usually lives in .data/.rodata, NOT in the first LOAD segment's VMO.
            if let Some(offset) = elf.get_symbol_address("rcore_syscall_entry") {
                app_vmar.write_memory(
                    app_base + offset as usize,
                    &self.syscall_entry.to_ne_bytes(),
                )?;
            }

            // Load the interpreter (ld.so) into a second sub-VMAR placed right after the
            // main program.  Because app_vmar occupies [0, app_size), the allocator places
            // interp_vmar at interp_base = app_size (> 0).
            //
            // A non-zero AT_BASE tells musl/glibc it is running as a PT_INTERP interpreter
            // rather than in standalone mode.  In interpreter mode the dynamic linker uses
            // the already-kernel-mapped binary via AT_PHDR / AT_ENTRY instead of calling
            // mmap() from user space to re-load it – which is the path that breaks in the
            // fork+execve case and causes a page fault at the raw e_entry (e.g. 0x423a7).
            // hunter P7: audit the dynamic linker (PT_INTERP) through the
            // exec-path policy so a `/tmp/ld.so` interpreter is recorded (or
            // blocked in Enforce) before it is mapped and executed.
            let interp_from = exec_stats::now();
            if !hunter::check_exec_path(interp) {
                return Err(ZxError::ACCESS_DENIED.into());
            }
            let inode = self.lookup_interp(interp).inspect_err(|e| {
                error!(
                    "elf: lookup PT_INTERP {:?} failed: {:?} (check if file exists in rootfs)",
                    interp, e
                );
            })?;
            let interp_vmo = inode.read_as_vmo_cached().map_err(|e| {
                error!("elf: read interp {:?} failed: {:?}", interp, e);
                e
            })?;
            // hunter: the dynamic linker runs inside every dynamically linked
            // program, so a swapped `ld.so` is a swapped everything. Appraised
            // on the image about to be mapped.
            if !crate::fs::hunter_config::appraise(&[interp], &interp_vmo) {
                return Err(ZxError::ACCESS_DENIED.into());
            }
            // Trusted only once both gates agreed, never before.
            hunter::learn_exec(interp);
            // Every `?` from here to the end of the interpreter's load leaves
            // by this guard, which gives the mapping back; see `KernelView`.
            let interp_view = KernelView::of(&interp_vmo)?;

            let interp_elf = parse_checked_elf(interp_view.bytes()).inspect_err(|&e| {
                error!("elf: cannot parse interp {:?}: {:?}", interp, e);
            })?;
            let interp_size = interp_elf.load_segment_size();
            // An `ET_EXEC` interpreter carries absolute vaddrs, exactly as an
            // `ET_EXEC` program does, and Linux honours them: `load_elf_interp`
            // maps each of its segments `MAP_FIXED` at its own `p_vaddr` and
            // leaves `interp_load_addr` -- the `AT_BASE` the program is handed
            // -- at zero. Measured on a Linux 6.18 host with an `ET_EXEC`
            // `PT_INTERP`: `AT_BASE` comes through as 0.
            //
            // Biasing one is no smaller a mistake than biasing an `ET_EXEC`
            // program would be. Every absolute reference in it -- a string, a
            // global, a jump table -- still names the address the linker gave
            // it, and only the code moved, so the first such reference reads an
            // unmapped page. A hand-written 32-bit `PT_INTERP` probe died that
            // way here: placed 0x8048000 above where it asked to be, it took
            // SIGSEGV reading its own `argv[0]` string at 0xa001001, before a
            // line of it ran.
            //
            // So an `ET_EXEC` interpreter is mapped into the process VMAR
            // itself, whose base is `USER_ASPACE_BASE` (0, asserted below),
            // which is what makes an absolute vaddr land where it says. Only an
            // `ET_DYN` one -- every real `ld.so` -- gets a sub-VMAR of its own
            // and the non-zero `AT_BASE` that tells it so.
            //
            // Those two are the whole list, so the match is exhaustive on
            // purpose rather than an `if` with an `else`. `load_elf_binary`
            // asks `elf_ex->e_type != ET_EXEC && != ET_DYN` of an interpreter
            // and gives ELIBBAD, and here the `else` of an `if` would hand a
            // `ET_REL` or a `ET_CORE` to the `ET_DYN` path and let it fail
            // further down, saying something else. The preflight already
            // refuses one on `execve` -- `image_phdrs` bounds `e_type` to the
            // two -- but the process this kernel starts itself
            // (`loader/src/linux.rs`) loads with no preflight at all, so this
            // path is reachable with any `e_type` on disk.
            let (interp_vmar, interp_base) = match interp_elf.header.pt2.type_().as_type() {
                xmas_elf::header::Type::Executable => (vmar.clone(), 0),
                xmas_elf::header::Type::SharedObject => {
                    let interp_vmar = vmar
                        .allocate(None, interp_size, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
                        .inspect_err(|&e| {
                            error!(
                                "elf: allocate vmar for interp {:?} size {:#x} failed: {:?}",
                                interp, interp_size, e
                            );
                        })?;
                    let interp_base = interp_vmar.addr();
                    (interp_vmar, interp_base)
                }
                other => {
                    error!(
                        "elf: PT_INTERP {:?} is e_type {:?}, neither ET_EXEC nor ET_DYN",
                        interp, other
                    );
                    return Err(LxError::ELIBBAD);
                }
            };
            let _interp_vmo = interp_vmar
                .load_from_elf_image(&interp_elf, &interp_vmo)
                .inspect_err(|&e| {
                    error!("elf: load interp {:?} from elf failed: {:?}", interp, e);
                })?;
            layout::name_segments(vmar, &interp_elf, interp_base, interp);
            let interp_entry =
                entry_address(interp_base, interp_elf.header.pt2.entry_point(), abi)?;

            match interp_elf.relocate(interp_vmar.clone(), vmar) {
                Ok(()) => info!("interp relocate passed!"),
                Err(e) => {
                    debug!(
                        "interp relocate Err: {:?}, keeping base {:#x}",
                        e, interp_base
                    )
                }
            }

            // The interpreter needs the same patch the main program got above,
            // and in a dynamically linked program it is the only one that
            // matters: `rcore_syscall_entry` lives in musl -- which *is* the
            // interpreter here -- and not in the executable at all, so the
            // patch above finds no symbol to write. On libos the guest reaches
            // the kernel by jumping through that pointer instead of executing
            // `syscall`, and it ships initialised to 0xdead_beaf, so the very
            // first call made through it (`__init_tp` -> `__set_thread_area`,
            // before `main`) jumped to that address and took the host process
            // down with it. Every one of the 302 cases of `Linux Libc Test
            // Libos` died there, with no output at all to say so.
            //
            // After the relocation pass, not before: an interpreter whose
            // relocations cover this slot would otherwise put 0xdead_beaf back.
            if let Some(offset) = interp_elf.get_symbol_address("rcore_syscall_entry") {
                interp_vmar
                    .write_memory(
                        interp_base + offset as usize,
                        &self.syscall_entry.to_ne_bytes(),
                    )
                    .inspect_err(|&e| {
                        error!(
                            "elf: patching the interpreter's syscall entry failed: {:?}",
                            e
                        )
                    })?;
            }

            drop(interp_view);
            exec_stats::note(exec_stats::Stage::Interp, exec_stats::since(interp_from));

            let stack_vmo = VmObject::new_paged(self.stack_pages);
            let stack_flags = stack_mmu_flags(&elf);
            let (stack_bottom, stack_top) = stack_placement(vmar.end_addr(), self.stack_pages, abi);
            // map_range=false: don't commit the stack eagerly on every exec —
            // the argv/env/auxv tail is committed by the `stack_vmo.write`
            // below and the rest demand-zeroes on first touch like any anon
            // mmap. Eager commit cost a zero-fill and a PTE install per page
            // per spawn, and every later fork re-walked those committed pages.
            // It is also what makes an 8 MiB stack free: a program that uses a
            // few pages of it pays for a few pages.
            vmar.map_ext(
                Some(stack_bottom - vmar.addr()),
                stack_vmo.clone(),
                0,
                stack_vmo.len(),
                MMUFlags::RXW,
                stack_flags,
                false,
                false,
                false,
            )?;
            // No mapping the kernel places goes just under it (stack clash).
            vmar.set_stack_gap(stack_bottom);
            let mut sp = stack_top;
            // The vDSO is a Linux ABI object. A FreeBSD binary gets a
            // FreeBSD-shaped stack that never carries `AT_SYSINFO_EHDR`, so
            // mapping it there would leave an executable region in the address
            // space that nothing can ever reach.
            let vdso_base = (abi == Abi::Linux)
                .then(|| crate::vdso::map_into(vmar, stack_bottom))
                .flatten();
            // Under the vDSO when there is one, under the stack when there is
            // not: both leave the sigpage out of the way of `brk` and of a
            // kernel-chosen `mmap`.
            let sigreturn = (abi == Abi::Linux)
                .then(|| crate::signal::sigpage::map_into(vmar, vdso_base.unwrap_or(stack_bottom)))
                .flatten()
                .unwrap_or(0);

            let info = abi::ProcInitInfo {
                args,
                envs,
                auxv: {
                    let mut map = BTreeMap::new();
                    // AT_SYSINFO_EHDR: where the C library looks for the vDSO.
                    // Absent when this kernel has none, which is how musl is
                    // told to keep issuing the syscall.
                    if let Some(base) = vdso_base {
                        map.insert(crate::vdso::AT_SYSINFO_EHDR, base);
                    }
                    #[cfg(target_arch = "x86_64")]
                    {
                        // AT_BASE: interpreter load address; non-zero triggers interpreter
                        // mode in musl/glibc. Zero for an `ET_EXEC`
                        // interpreter, which was loaded at its own absolute
                        // vaddrs and so has no bias to report -- Linux's
                        // `interp_load_addr`, measured.
                        map.insert(abi::AT_BASE, interp_base);
                        // AT_PHDR: virtual address of the main program's program-header
                        // table in memory.  Use get_phdr_vaddr() which handles both PIE
                        // (vaddr relative to load base) and non-PIE (absolute vaddr)
                        // correctly, unlike the raw ph_offset() file field.
                        let phdr_vaddr =
                            elf.get_phdr_vaddr().unwrap_or(elf.header.pt2.ph_offset()) as usize;
                        map.insert(abi::AT_PHDR, app_base + phdr_vaddr);
                        // AT_ENTRY: main program's entry point.
                        map.insert(abi::AT_ENTRY, app_entry);
                    }
                    #[cfg(target_arch = "riscv64")]
                    {
                        map.insert(abi::AT_BASE, interp_base);
                        map.insert(abi::AT_ENTRY, app_entry);
                        if let Some(phdr_vaddr) = elf.get_phdr_vaddr() {
                            map.insert(abi::AT_PHDR, app_base + phdr_vaddr as usize);
                        }
                    }
                    #[cfg(target_arch = "aarch64")]
                    {
                        map.insert(abi::AT_BASE, interp_base);
                        map.insert(abi::AT_ENTRY, app_entry);
                        if let Some(phdr_vaddr) = elf.get_phdr_vaddr() {
                            map.insert(abi::AT_PHDR, app_base + phdr_vaddr as usize);
                        }
                    }
                    map.insert(abi::AT_PHENT, elf.header.pt2.ph_entry_size() as usize);
                    map.insert(abi::AT_PHNUM, elf.header.pt2.ph_count() as usize);
                    map.insert(abi::AT_PAGESZ, PAGE_SIZE);
                    // AT_MINSIGSTKSZ: Linux has passed it on x86 since 5.14 and
                    // glibc depends on it -- see [`abi::AT_MINSIGSTKSZ`].
                    #[cfg(target_arch = "x86_64")]
                    map.insert(abi::AT_MINSIGSTKSZ, crate::signal::MIN_SIGSTACK_SIZE);
                    // Identity + AT_SECURE block: who this process is and
                    // whether the exec that is loading it raised privileges.
                    // These five must be present -- a missing block is itself
                    // secure mode to musl and to GLib's g_check_setuid(),
                    // which is what once dropped LD_PRELOAD everywhere and
                    // made GLib refuse to autolaunch a D-Bus session bus
                    // ("Cannot spawn a message bus when AT_SECURE is set",
                    // which killed waybar) -- and they must be true, which is
                    // why they come from the caller and not from a constant.
                    self.identity.insert_into(&mut map);
                    map
                },
            };
            let init_stack = if abi.is_32bit() {
                info.push_at_32_execfn(sp, execfn)
            } else {
                info.push_at_execfn(sp, execfn)
            };
            stack_vmo.write(self.stack_pages * PAGE_SIZE - init_stack.len(), &init_stack)?;
            sp -= init_stack.len();

            // Initial brk: the dedicated heap base, not the end of the
            // interpreter -- see [`heap_base`].
            //
            // NOTE: dynamically-linked FreeBSD binaries reach here and are built
            // with the Linux-style stack above; running them additionally needs
            // the FreeBSD dynamic linker (`/libexec/ld-elf.so.1`), which this
            // tree does not ship — so in practice only *static* FreeBSD binaries
            // (handled in the no-interpreter path below) get a FreeBSD stack.
            let initial_brk = heap_base_for(vmar, abi);
            let layout = ImageLayout::of_elf(&elf, app_base, initial_brk, sp);
            return Ok((
                interp_entry,
                sp,
                initial_brk,
                path,
                abi,
                init_stack.arg_area(),
                layout,
                init_stack.auxv().into(),
                sigreturn,
            ));
        }

        // No interpreter, and still possibly position-independent: a
        // static-pie (what musl's `gcc -static` builds by default) or a
        // dynamic linker run as a program (`ldd` is `ld-musl` under a name).
        let size = elf.load_segment_size();
        let image_vmar = allocate_image_vmar(vmar, &elf, size)?;
        let base = image_vmar.addr();
        let segments_from = exec_stats::now();
        let _vmo = match image {
            Some(img) => image_vmar.load_from_elf_image_ext(&elf, img, file_len.is_some()),
            None => image_vmar.load_from_elf(&elf),
        }
        .inspect_err(|&e| {
            error!("elf: load_from_elf failed: {:?}", e);
        })?;
        exec_stats::note(
            exec_stats::Stage::Segments,
            exec_stats::since(segments_from),
        );
        layout::name_segments(vmar, &elf, base, &path);
        let entry = entry_address(base, elf.header.pt2.entry_point(), abi)?;

        debug!(
            "load: vmar.addr & size: {:#x?}, base: {:#x?}, entry: {:#x?}",
            vmar.get_info(),
            base,
            entry
        );

        // fill syscall entry
        // Write through the VMAR (which resolves the per-segment VMO): the symbol
        // usually lives in .data/.rodata, NOT in the first LOAD segment's VMO.
        if let Some(offset) = elf.get_symbol_address("rcore_syscall_entry") {
            image_vmar.write_memory(base + offset as usize, &self.syscall_entry.to_ne_bytes())?;
        }

        // From the page cache, `elf` is the headers alone, and the sections
        // to relocate from are an ELF of their own (`Head::relocs`).
        let reloc_elf = match relocs {
            Some(bytes) => Some(
                parse_checked_elf_in(bytes, file_len.unwrap_or(0).max(bytes.len())).inspect_err(
                    |&e| error!("elf: cannot parse the relocations of {:?}: {:?}", path, e),
                )?,
            ),
            None => None,
        };
        match reloc_elf
            .as_ref()
            .unwrap_or(&elf)
            .relocate(image_vmar, vmar)
        {
            Ok(()) => info!("elf relocate passed !"),
            Err(error) => {
                // Segments stay mapped under `image_vmar.addr()`; do not clobber `base` with the
                // first program header vaddr (often not PT_LOAD). Wrong AT_BASE breaks PIE/musl
                // (e.g. user PC stuck at raw e_entry like 0x423a7 -> page fault NOT_FOUND).
                // A missing `.rela.dyn` is the normal case for non-PIE static
                // binaries, so this is a debug note, not a warning (it fired on
                // every program load at the default LOG=warn).
                debug!(
                    "elf relocate Err:{:?}, keeping load base {:#x}",
                    error, base
                );
            }
        }

        let stack_vmo = VmObject::new_paged(self.stack_pages);
        let flags = stack_mmu_flags(&elf);
        let (stack_bottom, stack_top) = stack_placement(vmar.end_addr(), self.stack_pages, abi);
        // map_range=false: lazy stack, same rationale as the interpreter path
        // above — the init_stack tail is committed by `stack_vmo.write` below,
        // everything else demand-zeroes on first touch.
        vmar.map_ext(
            Some(stack_bottom - vmar.addr()),
            stack_vmo.clone(),
            0,
            stack_vmo.len(),
            MMUFlags::RXW,
            flags,
            false,
            false,
            false,
        )?;
        // See the interpreter path above.
        vmar.set_stack_gap(stack_bottom);
        let mut sp = stack_top;
        debug!("load stack bottom: {:#x}", stack_bottom);
        let vdso_base = (abi == Abi::Linux)
            .then(|| crate::vdso::map_into(vmar, stack_bottom))
            .flatten();
        // See the interpreter path above.
        let sigreturn = (abi == Abi::Linux)
            .then(|| crate::signal::sigpage::map_into(vmar, vdso_base.unwrap_or(stack_bottom)))
            .flatten()
            .unwrap_or(0);

        let info = abi::ProcInitInfo {
            args,
            envs,
            auxv: {
                let mut map = BTreeMap::new();
                // AT_SYSINFO_EHDR — see the interpreter path above. Static
                // binaries need it just as much: musl resolves
                // `__vdso_clock_gettime` lazily on the first `clock_gettime`,
                // out of the aux vector it saved at startup, and how the
                // program was linked never enters into it.
                if let Some(base) = vdso_base {
                    map.insert(crate::vdso::AT_SYSINFO_EHDR, base);
                }
                #[cfg(target_arch = "x86_64")]
                {
                    // AT_BASE: interpreter load address; 0 means no interpreter (static binary).
                    map.insert(abi::AT_BASE, 0usize);
                    // AT_PHDR: virtual address of program headers in memory.
                    // Use get_phdr_vaddr() which handles both PIE and non-PIE correctly.
                    // If None, the ELF has no loadable segment covering the program headers
                    // (degenerate case warned about inside get_phdr_vaddr()); fall back to
                    // ph_offset() as a best-effort value — AT_PHDR is optional for static
                    // binaries and musl only uses it for TLS initialisation.
                    let phdr_vaddr =
                        elf.get_phdr_vaddr().unwrap_or(elf.header.pt2.ph_offset()) as usize;
                    map.insert(abi::AT_PHDR, base + phdr_vaddr);
                    map.insert(abi::AT_ENTRY, entry);
                }
                #[cfg(target_arch = "riscv64")]
                if let Some(phdr_vaddr) = elf.get_phdr_vaddr() {
                    map.insert(abi::AT_PHDR, base + phdr_vaddr as usize);
                }
                #[cfg(target_arch = "aarch64")]
                {
                    // AT_BASE: 0 means no interpreter (static binary).
                    map.insert(abi::AT_BASE, 0usize);
                    map.insert(abi::AT_ENTRY, entry);
                    if let Some(phdr_vaddr) = elf.get_phdr_vaddr() {
                        map.insert(abi::AT_PHDR, base + phdr_vaddr as usize);
                    }
                }
                map.insert(abi::AT_PHENT, elf.header.pt2.ph_entry_size() as usize);
                map.insert(abi::AT_PHNUM, elf.header.pt2.ph_count() as usize);
                map.insert(abi::AT_PAGESZ, PAGE_SIZE);
                // AT_MINSIGSTKSZ: Linux has passed it on x86 since 5.14 and
                // glibc depends on it -- see [`abi::AT_MINSIGSTKSZ`].
                #[cfg(target_arch = "x86_64")]
                map.insert(abi::AT_MINSIGSTKSZ, crate::signal::MIN_SIGSTACK_SIZE);
                // Identity + AT_SECURE block — the same rule as the
                // interpreter path above, asked once, so the two stacks a
                // process can be given cannot disagree about who it is.
                self.identity.insert_into(&mut map);
                map
            },
        };
        // A FreeBSD static binary needs a FreeBSD-shaped stack (different auxv
        // types, an SSP canary, a `ps_strings` block); everything else keeps the
        // Linux layout untouched.
        let init_stack = match abi {
            #[cfg(target_arch = "x86_64")]
            Abi::Freebsd => {
                let phdr_vaddr =
                    elf.get_phdr_vaddr().unwrap_or(elf.header.pt2.ph_offset()) as usize;
                let fbsd = abi::FreebsdAuxv {
                    phdr: base + phdr_vaddr,
                    phent: elf.header.pt2.ph_entry_size() as usize,
                    phnum: elf.header.pt2.ph_count() as usize,
                    base: 0, // static binary: no interpreter
                    entry,
                    pagesz: PAGE_SIZE,
                    ehdrflags: 0,
                    osreldate: FREEBSD_OSRELDATE,
                    ncpus: kernel_hal::vdso::vdso_constants().max_num_cpus.max(1) as usize,
                    execpath: path.clone(),
                };
                info.push_at_freebsd(sp, &fbsd)
            }
            // A 32-bit program reads the same table in 4-byte words.
            _ if abi.is_32bit() => info.push_at_32_execfn(sp, execfn),
            _ => info.push_at_execfn(sp, execfn),
        };
        stack_vmo.write(self.stack_pages * PAGE_SIZE - init_stack.len(), &init_stack)?;
        sp -= init_stack.len();

        debug!(
            "ProcInitInfo auxv: {:#x?}\nentry:{:#x}, sp:{:#x}",
            info.auxv, entry, sp
        );

        // Initial brk: the same dedicated heap base as the dynamic case. A
        // static binary has no interpreter mapping its own libraries, but it
        // still mmaps, and the collision is the same one.
        let initial_brk = heap_base_for(vmar, abi);
        let layout = ImageLayout::of_elf(&elf, base, initial_brk, sp);
        Ok((
            entry,
            sp,
            initial_brk,
            path,
            abi,
            init_stack.arg_area(),
            layout,
            init_stack.auxv().into(),
            sigreturn,
        ))
    }
}

#[cfg(test)]
mod shebang_tests {
    use super::*;

    fn parse(line: &[u8]) -> Option<(&[u8], Option<&[u8]>)> {
        parse_shebang(line)
    }

    /// The interpreter is everything up to the first space or tab, and the
    /// rest of the line is ONE argument however many spaces it holds -- that
    /// is what makes `#!/usr/bin/env python3` work at all.
    #[test]
    fn a_shebang_splits_into_interpreter_and_one_argument() {
        assert_eq!(parse(b"#!/bin/sh\n"), Some((&b"/bin/sh"[..], None)));
        assert_eq!(
            parse(b"#!/usr/bin/env python3\n"),
            Some((&b"/usr/bin/env"[..], Some(&b"python3"[..])))
        );
        // Everything after the first separator is a single argument.
        assert_eq!(
            parse(b"#!/usr/bin/awk -f -v x=1\n"),
            Some((&b"/usr/bin/awk"[..], Some(&b"-f -v x=1"[..])))
        );
        assert_eq!(
            parse(b"#!/bin/sh\t-e  \n"),
            Some((&b"/bin/sh"[..], Some(&b"-e"[..])))
        );
    }

    /// `shebang_interp` must say "not a script" for anything that is not a
    /// `#!` file: the preflight runs it on EVERY exec, and an ELF read as a
    /// script would be looked for an interpreter it does not have.
    #[test]
    fn only_a_hash_bang_file_names_an_interpreter() {
        assert_eq!(shebang_interp(b"#!/bin/sh\necho hi\n"), Ok("/bin/sh"));
        assert_eq!(shebang_interp(b"#!/usr/bin/env bash\n"), Ok("/usr/bin/env"));
        // A trailing CR (a script written on Windows) IS part of the path:
        // `load_script` trims only spaces and tabs, so Linux looks for
        // `/bin/sh\r` and the exec fails with ENOENT.
        assert_eq!(shebang_interp(b"#!/bin/sh\r\n"), Ok("/bin/sh\r"));
        assert_eq!(
            parse(b"#!/bin/sh -e\r\n"),
            Some((&b"/bin/sh"[..], Some(&b"-e\r"[..])))
        );
        // Leading blanks after the `#!` are allowed and skipped.
        assert_eq!(shebang_interp(b"#!  /bin/sh\n"), Ok("/bin/sh"));
        assert_eq!(
            shebang_interp(b"\x7fELF\x02\x01\x01"),
            Err(LxError::ENOEXEC)
        );
        assert_eq!(
            shebang_interp(b"echo not a script\n"),
            Err(LxError::ENOEXEC)
        );
        assert_eq!(shebang_interp(b""), Err(LxError::ENOEXEC));
        // No newline at all: the end of the file ends the line.
        assert_eq!(shebang_interp(b"#!/bin/sh"), Ok("/bin/sh"));
    }

    /// Bytes that are not UTF-8 in the ARGUMENT do not stop the line from
    /// being read: `load_script` never looks at an encoding. Measured on
    /// Linux 6.18: `#!/bin/true \xe9` runs. In the interpreter's NAME they
    /// name a file no directory here can hold, so the answer is ENOENT, as
    /// Linux gives for `#!\xff\xfe` and this loader for a `PT_INTERP` that
    /// is not UTF-8.
    #[test]
    fn a_byte_that_is_not_utf8_is_only_a_problem_in_the_name() {
        assert_eq!(
            parse(b"#!/bin/sh -e # caf\xe9\n"),
            Some((&b"/bin/sh"[..], Some(&b"-e # caf\xe9"[..])))
        );
        assert_eq!(shebang_interp(b"#!/bin/sh caf\xe9\n"), Ok("/bin/sh"));
        assert_eq!(shebang_interp(b"#!\xff\xfe\n"), Err(LxError::ENOENT));
    }

    /// `load_script` sees `BINPRM_BUF_SIZE` (256) bytes of the file. A line
    /// longer than that keeps its name when the name ends inside the buffer
    /// and loses the end of its argument; a name that runs to the end of the
    /// buffer is taken as truncated, ENOEXEC. A NUL ends the name, and the
    /// argument, as it ends a C string. All measured on Linux 6.18.
    #[test]
    fn the_line_is_read_out_of_the_first_256_bytes() {
        let mut long_arg = b"#!/bin/echo ".to_vec();
        long_arg.extend_from_slice(&[b'a'; 300]);
        long_arg.push(b'\n');
        let (name, arg) = parse(&long_arg).unwrap();
        assert_eq!(name, b"/bin/echo");
        assert_eq!(
            arg.unwrap().len(),
            BINPRM_BUF_SIZE - 1 - b"#!/bin/echo ".len()
        );

        let mut long_name = b"#!".to_vec();
        long_name.extend_from_slice(&[b'/'; 300]);
        long_name.extend_from_slice(b"bin/true\n");
        assert_eq!(parse(&long_name), None);

        let mut blanks = b"#!/bin/true".to_vec();
        blanks.extend_from_slice(&[b' '; 300]);
        blanks.push(b'\n');
        assert_eq!(parse(&blanks), Some((&b"/bin/true"[..], None)));

        assert_eq!(
            parse(b"#!/bin/true\0junk\n"),
            Some((&b"/bin/true"[..], None))
        );
        assert_eq!(
            parse(b"#!/bin/echo x\0y\n"),
            Some((&b"/bin/echo"[..], Some(&b"x"[..])))
        );
    }

    /// No name: an empty line or one of blanks is ENOEXEC. A file that is
    /// `#!` and nothing else, newline included, is not: the zeroes past its
    /// end end a name that is empty, and Linux opens `""` (measured: EACCES,
    /// the directory it resolves to).
    #[test]
    fn a_line_with_no_name_is_enoexec() {
        assert_eq!(parse(b"#!\n"), None);
        assert_eq!(parse(b"#!   \t\n"), None);
        assert_eq!(parse(b"#!"), Some((&b""[..], None)));
        assert_eq!(parse(b"#!   "), Some((&b""[..], None)));
    }
}

#[cfg(test)]
mod elf_bounds_tests {
    use super::*;
    use core::sync::atomic::{AtomicUsize, Ordering};

    mod lazy_exec;

    /// A base address in the host's address space that no other test in this
    /// binary will map at.
    ///
    /// Under libos a mapping is a real host `mmap` AT THE ADDRESS ASKED FOR,
    /// `MAP_FIXED`, over a mock page table that is one table for the whole test
    /// binary. So a root VMAR of one's own is not an address space of one's
    /// own: two tests that name the same address map over each other's pages,
    /// and the loser dies inside the mock --
    /// `mprotect(EXECUTE) right after mmap found no mapping at 0x400000` --
    /// which is what `a_stripped_binary_still_loads` did about once in ten runs
    /// of the whole suite, whenever it landed beside
    /// `a_segments_page_permissions_are_the_ones_its_header_asked_for`. The
    /// relocation tests shared 0x10_0000 the same way, three of them at once
    /// inside a single test, and got away with it only because none of them
    /// reads back a word another had written.
    ///
    /// Windows are 256 KiB, more than anything here maps, and start at 1 MiB:
    /// above the host's `vm.mmap_min_addr` -- 64 KiB on an ordinary runner,
    /// which answers EPERM below it -- and below where a PIE test binary or the
    /// mock's own direct map (`PMEM_MAP_VADDR`, 32 GiB) sit. **A new test that
    /// maps anything asks for its window here rather than naming an address.**
    fn own_window() -> usize {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        const WINDOW: usize = 0x4_0000;
        0x10_0000 + NEXT.fetch_add(1, Ordering::Relaxed) * WINDOW
    }

    /// `EI_CLASS` = 64-bit, `EI_DATA` = little-endian.
    const CLASS64: u8 = 2;
    const DATA_LSB: u8 = 1;
    /// Size of an ELF64 header and of one ELF64 program header entry.
    const EHDR_SIZE: usize = 64;
    const PHDR_SIZE: usize = 56;
    const SHDR_SIZE: usize = 64;

    /// One program header entry, in the fields this loader reads.
    #[derive(Clone, Copy, Default)]
    struct Phdr {
        p_type: u32,
        /// `p_flags`: the R/W/X bits the mapper turns into page permissions.
        flags: u32,
        offset: u64,
        virtual_addr: u64,
        physical_addr: u64,
        file_size: u64,
        mem_size: u64,
    }

    /// One section header entry, likewise.
    #[derive(Clone, Copy, Default)]
    struct Shdr {
        sh_type: u32,
        /// Offset of this section's name in the name table.
        name: u32,
        offset: u64,
        size: u64,
        /// Set instead of `offset` to place the section in the payload area,
        /// whose position depends on how many headers there turn out to be.
        at_payload: Option<u64>,
    }

    /// An ELF64 image built field by field, so a test can put one value out of
    /// range and leave everything else well formed.
    #[derive(Default)]
    struct Elf {
        class: u8,
        data_encoding: u8,
        entry_point: u64,
        ph_offset: Option<u64>,
        ph_entry_size: u16,
        sh_offset: Option<u64>,
        sh_entry_size: u16,
        sh_str_index: u16,
        phdrs: Vec<Phdr>,
        shdrs: Vec<Shdr>,
        /// Bytes appended after both tables, so a segment has somewhere to
        /// point at.
        payload: Vec<u8>,
        /// Length to cut the finished image down to.
        truncate_to: Option<usize>,
    }

    impl Elf {
        fn new() -> Self {
            Self {
                class: CLASS64,
                data_encoding: DATA_LSB,
                ph_entry_size: PHDR_SIZE as u16,
                sh_entry_size: SHDR_SIZE as u16,
                ..Default::default()
            }
        }

        fn phdr(mut self, ph: Phdr) -> Self {
            self.phdrs.push(ph);
            self
        }

        fn shdr(mut self, sh: Shdr) -> Self {
            self.shdrs.push(sh);
            self
        }

        /// Append `bytes` to the payload and return where they start, as an
        /// offset within it.
        fn blob(&mut self, bytes: &[u8]) -> u64 {
            let at = self.payload.len() as u64;
            self.payload.extend_from_slice(bytes);
            at
        }

        fn build(&self) -> Vec<u8> {
            let ph_table = EHDR_SIZE;
            let sh_table = ph_table + self.phdrs.len() * PHDR_SIZE;
            let payload_at = sh_table + self.shdrs.len() * SHDR_SIZE;
            let mut v = vec![0u8; payload_at];
            v[..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
            v[4] = self.class;
            v[5] = self.data_encoding;
            v[6] = 1;
            v[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
            v[18..20].copy_from_slice(&0x3eu16.to_le_bytes()); // EM_X86_64
            v[24..32].copy_from_slice(&self.entry_point.to_le_bytes());
            let ph_offset = self.ph_offset.unwrap_or(ph_table as u64);
            let sh_offset = self.sh_offset.unwrap_or(sh_table as u64);
            v[32..40].copy_from_slice(&ph_offset.to_le_bytes());
            v[40..48].copy_from_slice(&sh_offset.to_le_bytes());
            v[52..54].copy_from_slice(&(EHDR_SIZE as u16).to_le_bytes());
            v[54..56].copy_from_slice(&self.ph_entry_size.to_le_bytes());
            v[56..58].copy_from_slice(&(self.phdrs.len() as u16).to_le_bytes());
            v[58..60].copy_from_slice(&self.sh_entry_size.to_le_bytes());
            v[60..62].copy_from_slice(&(self.shdrs.len() as u16).to_le_bytes());
            v[62..64].copy_from_slice(&self.sh_str_index.to_le_bytes());

            for (i, ph) in self.phdrs.iter().enumerate() {
                let at = ph_table + i * PHDR_SIZE;
                v[at..at + 4].copy_from_slice(&ph.p_type.to_le_bytes());
                v[at + 4..at + 8].copy_from_slice(&ph.flags.to_le_bytes());
                v[at + 8..at + 16].copy_from_slice(&ph.offset.to_le_bytes());
                v[at + 16..at + 24].copy_from_slice(&ph.virtual_addr.to_le_bytes());
                v[at + 24..at + 32].copy_from_slice(&ph.physical_addr.to_le_bytes());
                v[at + 32..at + 40].copy_from_slice(&ph.file_size.to_le_bytes());
                v[at + 40..at + 48].copy_from_slice(&ph.mem_size.to_le_bytes());
            }
            for (i, sh) in self.shdrs.iter().enumerate() {
                let at = sh_table + i * SHDR_SIZE;
                let offset = match sh.at_payload {
                    Some(within) => payload_at as u64 + within,
                    None => sh.offset,
                };
                v[at..at + 4].copy_from_slice(&sh.name.to_le_bytes());
                v[at + 4..at + 8].copy_from_slice(&sh.sh_type.to_le_bytes());
                v[at + 24..at + 32].copy_from_slice(&offset.to_le_bytes());
                v[at + 32..at + 40].copy_from_slice(&sh.size.to_le_bytes());
            }
            v.extend_from_slice(&self.payload);
            if let Some(len) = self.truncate_to {
                v.truncate(len);
            }
            v
        }
    }

    /// Offset of the payload area of an image with `phdrs` program headers and
    /// no section headers.
    fn payload_at(phdrs: usize) -> u64 {
        (EHDR_SIZE + phdrs * PHDR_SIZE) as u64
    }

    /// A FreeBSD binary that does not say so in its `EI_OSABI` byte says so
    /// in a `PT_NOTE` segment, and that is the only place it counts: the
    /// vendor name is looked for inside the note's OWN bytes, in a segment
    /// whose type is `PT_NOTE`. Reading past the note would make any file
    /// with the word in it FreeBSD, and reading another kind of segment
    /// would make one with it in its data FreeBSD too -- a Linux program
    /// that mentions the name in a string would then get FreeBSD syscall
    /// numbers.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn the_vendor_name_counts_in_a_note_segment_and_within_its_own_bytes() {
        const PT_LOAD: u32 = 1;
        const PT_NOTE: u32 = 4;
        // The four bytes before the name stand for a note's `n_namesz`, so
        // a segment can be pointed at them alone.
        let payload: &[u8] = b"\0\0\0\0FreeBSD\0";

        let abi_of = |p_type: u32, file_size: u64| {
            let mut elf = Elf::new();
            let at = elf.blob(payload);
            let data = elf
                .phdr(Phdr {
                    p_type,
                    offset: payload_at(1) + at,
                    file_size,
                    ..Default::default()
                })
                .build();
            let parsed = ElfFile::new(&data).expect("the image parses");
            detect_abi(&data, &parsed)
        };

        assert_eq!(abi_of(PT_NOTE, payload.len() as u64), Abi::Freebsd);
        assert_eq!(
            abi_of(PT_NOTE, 4),
            Abi::Linux,
            "the name is past the end of the note"
        );
        assert_eq!(
            abi_of(PT_LOAD, payload.len() as u64),
            Abi::Linux,
            "the name is in a segment that is not a note"
        );
    }

    /// The whole point: `execve` hands the parser a file the calling process
    /// chose, and `xmas_elf` slices `data[16..64]` out of it the moment the
    /// first sixteen bytes look like an ELF. A twenty-byte file used to be
    /// enough to panic the kernel from an unprivileged process.
    #[test]
    fn a_file_too_short_to_hold_its_own_header_is_rejected() {
        let full = Elf::new().build();
        assert_eq!(full.len(), EHDR_SIZE);
        assert_eq!(check_elf_bounds(&full), Ok(()));
        for len in 0..EHDR_SIZE {
            assert_eq!(
                check_elf_bounds(&full[..len]),
                Err(ZxError::INVALID_ARGS),
                "a {}-byte image passed the bounds check",
                len
            );
        }
    }

    /// `parse_program_header` indexes the file at `e_phoff` with no bounds
    /// check of any kind, so a header table said to live past the end of the
    /// file panicked the parser on the first entry.
    #[test]
    fn a_header_table_outside_the_file_is_rejected() {
        let phdr = Phdr {
            p_type: 1, // PT_LOAD
            ..Default::default()
        };
        // Well formed: the table follows the ELF header.
        assert_eq!(check_elf_bounds(&Elf::new().phdr(phdr).build()), Ok(()));

        // Past the end of the file.
        let mut elf = Elf::new().phdr(phdr);
        elf.ph_offset = Some(0x1000);
        assert_eq!(check_elf_bounds(&elf.build()), Err(ZxError::INVALID_ARGS));

        // Starting inside the file but running off the end of it.
        let mut elf = Elf::new().phdr(phdr);
        elf.ph_offset = Some(EHDR_SIZE as u64 + 8);
        assert_eq!(check_elf_bounds(&elf.build()), Err(ZxError::INVALID_ARGS));

        // Far enough out that `e_phoff + e_phnum * e_phentsize` wraps.
        let mut elf = Elf::new().phdr(phdr);
        elf.ph_offset = Some(u64::MAX - 8);
        assert_eq!(check_elf_bounds(&elf.build()), Err(ZxError::INVALID_ARGS));

        // The same for the section header table, which `get_symbol_address`
        // walks on every exec.
        let mut elf = Elf::new().shdr(Shdr::default());
        elf.sh_offset = Some(0x1000);
        assert_eq!(check_elf_bounds(&elf.build()), Err(ZxError::INVALID_ARGS));
    }

    /// An entry smaller than the struct the parser reads out of it makes
    /// `zero::read` assert, which is the same kernel panic by another route.
    #[test]
    fn a_header_entry_smaller_than_its_struct_is_rejected() {
        let mut elf = Elf::new().phdr(Phdr::default());
        elf.ph_entry_size = PHDR_SIZE as u16 - 1;
        assert_eq!(check_elf_bounds(&elf.build()), Err(ZxError::INVALID_ARGS));

        let mut elf = Elf::new().shdr(Shdr::default());
        elf.sh_entry_size = SHDR_SIZE as u16 - 1;
        assert_eq!(check_elf_bounds(&elf.build()), Err(ZxError::INVALID_ARGS));

        // A count of zero means there is no table at all, so an entry size of
        // zero is not a problem and a real linker does emit one.
        let mut elf = Elf::new();
        elf.ph_entry_size = 0;
        elf.sh_entry_size = 0;
        assert_eq!(check_elf_bounds(&elf.build()), Ok(()));
    }

    /// `ProgramHeader::raw_data` slices `p_offset .. p_offset + p_filesz`, so
    /// any truncated binary -- a copy interrupted half way -- panicked the
    /// kernel rather than failing the exec.
    #[test]
    fn a_segment_whose_contents_run_past_the_end_of_the_file_is_rejected() {
        let load = Phdr {
            p_type: 1,
            offset: payload_at(1),
            file_size: 16,
            mem_size: 16,
            ..Default::default()
        };
        let mut elf = Elf::new().phdr(load);
        elf.payload = vec![0u8; 16];
        assert_eq!(check_elf_bounds(&elf.build()), Ok(()));

        // The same image with the last byte missing.
        let image = elf.build();
        assert_eq!(
            check_elf_bounds(&image[..image.len() - 1]),
            Err(ZxError::INVALID_ARGS)
        );

        // A file size that wraps when added to the offset.
        let mut elf = Elf::new().phdr(Phdr {
            file_size: u64::MAX,
            ..load
        });
        elf.payload = vec![0u8; 16];
        assert_eq!(check_elf_bounds(&elf.build()), Err(ZxError::INVALID_ARGS));
    }

    /// Section contents are sliced the same way by `get_symbol_address` and
    /// `dynsym`, with one exception: `.bss` declares a size but stores no
    /// bytes, so its `sh_offset` says nothing about the file.
    #[test]
    fn a_section_outside_the_file_is_rejected_unless_it_holds_no_bytes() {
        const SHT_PROGBITS: u32 = 1;
        const SHT_NOBITS: u32 = 8;
        let mut elf = Elf::new().shdr(Shdr {
            sh_type: SHT_PROGBITS,
            offset: payload_at(0) + SHDR_SIZE as u64,
            size: 8,
            ..Default::default()
        });
        elf.payload = vec![0u8; 8];
        assert_eq!(check_elf_bounds(&elf.build()), Ok(()));

        let image = elf.build();
        assert_eq!(
            check_elf_bounds(&image[..image.len() - 1]),
            Err(ZxError::INVALID_ARGS)
        );

        // `.bss`: a size far larger than the file, and legitimate.
        let elf = Elf::new().shdr(Shdr {
            sh_type: SHT_NOBITS,
            offset: payload_at(0) + SHDR_SIZE as u64,
            size: 0x10000,
            ..Default::default()
        });
        assert_eq!(check_elf_bounds(&elf.build()), Ok(()));

        // And its offset may sit past the end of the file, which is what the
        // Go linker emits for `.noptrbss` in every static binary: a section
        // with no bytes in the file has no bytes to locate in it, and `execve`
        // on Linux never reads the section table at all.
        let elf = Elf::new().shdr(Shdr {
            sh_type: SHT_NOBITS,
            offset: 0x1000,
            size: 0,
            ..Default::default()
        });
        assert_eq!(check_elf_bounds(&elf.build()), Ok(()));
    }

    /// `e_shstrndx` names the section holding every other section's name, and
    /// `ElfFile::section_header` reads it without consulting the table's
    /// length: it slices `e_shoff + index * e_shentsize` out of the file
    /// whatever `e_shnum` says, and `assert!`s outright at `SHN_LORESERVE`,
    /// where section indices stop and the format's escape values begin.
    /// `get_symbol_address` reaches it on every exec, looking for the syscall
    /// trampoline, and `dynsym` on every dynamically linked program.
    ///
    /// Linux never reads `e_shstrndx` at all -- `binfmt_elf` works from the
    /// program headers -- so an index naming no section is not a reason to
    /// refuse the exec. The lookup finds nothing, which is the answer a
    /// stripped binary gets too.
    #[test]
    fn a_name_table_index_the_table_does_not_contain_names_no_section() {
        // Three sections: the two asked for and the name table they are named
        // from, which `with_sections` puts last and points `e_shstrndx` at.
        let good = with_sections(&[
            (".symtab", SHT_SYMTAB, &symbol(1, 0x1234)),
            (".strtab", SHT_STRTAB, b"\0entry\0"),
        ]);
        let found = |image: &[u8]| {
            assert_eq!(check_elf_bounds(image), Ok(()));
            parse_checked_elf(image)
                .unwrap()
                .get_symbol_address("entry")
        };
        assert_eq!(found(&good), Some(0x1234));
        // The last index the table holds is the name table itself, and a bound
        // one too tight would lose it -- along with every well-formed binary's.
        assert_eq!(found(&with_name_table_index(good.clone(), 2)), Some(0x1234));

        // One past the end of the table, and the reserved index above which
        // the parser asserts rather than answering.
        for index in [3u16, 4, 0xff00, u16::MAX] {
            assert_eq!(
                found(&with_name_table_index(good.clone(), index)),
                None,
                "e_shstrndx = {:#x} named a section the table does not hold",
                index
            );
        }

        // The off-by-one on its own, with nothing at all after the table, so
        // an index one past the end is read from outside the file or not at
        // all -- there is no third answer to mistake for the right one.
        let mut elf = Elf::new().shdr(Shdr::default()).shdr(Shdr::default());
        elf.sh_str_index = 1; // the last entry there is
        assert_eq!(found(&elf.build()), None);
        elf.sh_str_index = 2; // one past it
        assert_eq!(found(&elf.build()), None);
    }

    /// The file that panicked is the one with no section table at all.
    /// `check_elf_bounds` measures a table by walking its entries, so with
    /// `e_shnum == 0` there is nothing to measure `e_shoff` and `e_shentsize`
    /// against -- and `e_shstrndx` is read outside that walk, so it reached
    /// `section_header` with all three numbers unchecked. Sixty-four bytes was
    /// enough to panic the kernel from `execve`, four different ways.
    #[test]
    fn a_file_with_no_section_table_reads_no_section_header() {
        let mut shapes: Vec<(&str, Elf)> = Vec::new();

        let mut elf = Elf::new();
        elf.sh_str_index = 7;
        shapes.push(("e_shstrndx past the end of a table that is not there", elf));

        let mut elf = Elf::new();
        elf.sh_str_index = 0xff00; // SHN_LORESERVE: the parser asserts on it
        shapes.push(("e_shstrndx is a reserved index", elf));

        // The last two leave `e_shstrndx` at 0, which is what a stripped
        // binary carries: the bound that matters is on `e_shnum`, and an
        // index of zero reaches `section_header` exactly like any other.
        let mut elf = Elf::new();
        elf.sh_entry_size = u16::MAX;
        shapes.push(("e_shentsize far larger than the file", elf));

        let mut elf = Elf::new();
        elf.sh_offset = Some(0x1_0000);
        shapes.push(("e_shoff past the end of the file", elf));

        for (what, elf) in shapes {
            let image = elf.build();
            assert_eq!(image.len(), EHDR_SIZE, "{}", what);
            assert_eq!(check_elf_bounds(&image), Ok(()), "{}", what);
            let parsed = parse_checked_elf(&image).unwrap();
            // The three section reads an exec makes.
            assert_eq!(
                parsed.get_symbol_address("rcore_syscall_entry"),
                None,
                "{}",
                what
            );
            assert!(parsed.dynsym().is_err(), "{}", what);
            let (root, image) = image_vmar();
            assert_eq!(
                parsed.relocate(image, &root),
                Err(".rela.dyn not found"),
                "{}",
                what
            );
        }
    }

    /// The point of answering instead of rejecting: a binary with its sections
    /// stripped is an ordinary thing to run, and it has to load. `e_shnum` of
    /// zero is what `strip` leaves behind, and the loader's three section reads
    /// are all optional -- the syscall trampoline is a patch this tree's own
    /// binaries carry, and relocations belong to dynamically linked ones.
    #[test]
    fn a_stripped_binary_still_loads() {
        let mut elf = Elf::new().phdr(Phdr {
            p_type: 1,    // PT_LOAD
            flags: 0b101, // R+X
            offset: payload_at(1),
            // This one really does `mmap` at the address the header names, so
            // it asks for a window of its own -- see `own_window`.
            virtual_addr: own_window() as u64,
            file_size: 4,
            mem_size: 0x1000,
            ..Default::default()
        });
        elf.payload = vec![0x90u8; 4];
        // No section table at all, and an `e_shstrndx` left pointing at a
        // section that was stripped away with the rest.
        elf.sh_str_index = 3;
        let image = elf.build();
        let parsed = parse_checked_elf(&image).unwrap();
        let vmar = VmAddressRegion::new_root();
        assert!(vmar.load_from_elf(&parsed).is_ok());
    }

    /// `PT_GNU_STACK` with `PF_X` is the one thing that makes the main stack
    /// executable: GCC asks for it when a nested function's trampoline lives
    /// on the stack, and the call through that trampoline faulted.
    #[test]
    fn the_stack_is_executable_only_when_pt_gnu_stack_asks_for_it() {
        const PT_GNU_STACK: u32 = 0x6474_e551;
        let with = |flags: Option<u32>| {
            let mut elf = Elf::new().phdr(Phdr {
                p_type: 1,
                flags: 5,
                offset: payload_at(if flags.is_some() { 2 } else { 1 }),
                file_size: 4,
                mem_size: 0x1000,
                ..Default::default()
            });
            if let Some(flags) = flags {
                elf = elf.phdr(Phdr {
                    p_type: PT_GNU_STACK,
                    flags,
                    ..Default::default()
                });
            }
            elf.payload = vec![0x90u8; 4];
            let image = elf.build();
            let parsed = parse_checked_elf(&image).unwrap();
            stack_mmu_flags(&parsed)
        };
        assert!(with(Some(7)).contains(MMUFlags::EXECUTE));
        assert!(!with(Some(6)).contains(MMUFlags::EXECUTE));
        assert!(!with(None).contains(MMUFlags::EXECUTE));
        for flags in [with(Some(7)), with(Some(6)), with(None)] {
            assert!(flags.contains(MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER));
        }
    }

    /// A one-page image of type `e_type`, its segment at vaddr 0 as a
    /// position-independent image has it.
    fn an_image_of_type(e_type: u16) -> Vec<u8> {
        let mut elf = Elf::new().phdr(Phdr {
            p_type: 1,    // PT_LOAD
            flags: 0b101, // R+X
            offset: payload_at(1),
            file_size: 4,
            mem_size: 0x1000,
            ..Default::default()
        });
        elf.payload = vec![0x90u8; 4];
        let mut image = elf.build();
        image[16..18].copy_from_slice(&e_type.to_le_bytes());
        image
    }

    /// A static-pie -- what musl's `gcc -static` builds -- and a dynamic
    /// linker run as a program have no `PT_INTERP`, and went into the first
    /// free range of the address space, which is address 0: a null pointer
    /// read the ELF header.
    #[test]
    fn a_position_independent_image_never_lands_on_the_null_page() {
        let image = an_image_of_type(3); // ET_DYN
        let elf = parse_checked_elf(&image).unwrap();
        let root = VmAddressRegion::new_root();

        let at = allocate_image_vmar(&root, &elf, 0x1000).unwrap();

        assert_eq!(at.addr() - root.addr(), PIE_LOAD_BASE);
        let next = root
            .allocate(None, PAGE_SIZE, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .unwrap();
        assert!(
            next.addr() - root.addr() >= PIE_LOAD_BASE,
            "what is placed after the image went under the guard, at {:#x}",
            next.addr()
        );
    }

    /// An `ET_EXEC` image names its own addresses, and a guard would move it.
    #[test]
    fn an_image_at_absolute_addresses_gets_no_guard() {
        let image = an_image_of_type(2); // ET_EXEC
        let elf = parse_checked_elf(&image).unwrap();
        let root = VmAddressRegion::new_root();

        let at = allocate_image_vmar(&root, &elf, 0x1000).unwrap();

        assert_eq!(at.addr(), root.addr());
    }

    /// A 32-bit image reaches `section_header` through the same door and is
    /// sliced with 32-bit entries, so the bound has to hold for it too -- and
    /// nothing in the loader's own 64-bit-only section handling gets that far.
    #[test]
    fn a_32_bit_image_with_no_section_table_reads_no_section_header() {
        // An ELF32 header and nothing else: `e_shnum` is zero, so `e_shoff`,
        // `e_shentsize` and `e_shstrndx` are all unmeasured.
        let mut v = vec![0u8; 52];
        v[..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        v[4] = 1; // ELFCLASS32
        v[5] = DATA_LSB;
        v[6] = 1;
        v[32..36].copy_from_slice(&0x1_0000u32.to_le_bytes()); // e_shoff
        v[46..48].copy_from_slice(&u16::MAX.to_le_bytes()); // e_shentsize
        v[50..52].copy_from_slice(&9u16.to_le_bytes()); // e_shstrndx
        assert_eq!(check_elf_bounds(&v), Ok(()));
        let parsed = parse_checked_elf(&v).unwrap();
        assert_eq!(parsed.get_symbol_address("rcore_syscall_entry"), None);
        assert!(parsed.dynsym().is_err());
    }

    /// `e_shnum` is a `u16`, but section indices stop at `SHN_LORESERVE`:
    /// everything from there up is an escape value, and the parser `assert!`s
    /// rather than answering for one. A count above that describes a table
    /// that cannot be walked to the end -- and `get_symbol_address` walks the
    /// whole table on every exec, so it used to panic part way through.
    #[test]
    fn a_section_table_longer_than_the_index_space_stops_where_indices_do() {
        const RESERVED: usize = 0xff00;
        // Entries of nothing: the only question this asks is whether the walk
        // reaches the end of the table it was given.
        let empty_table = |count: usize| {
            let mut v = vec![0u8; EHDR_SIZE + count * SHDR_SIZE];
            v[..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
            v[4] = CLASS64;
            v[5] = DATA_LSB;
            v[6] = 1;
            v[40..48].copy_from_slice(&(EHDR_SIZE as u64).to_le_bytes()); // e_shoff
            v[58..60].copy_from_slice(&(SHDR_SIZE as u16).to_le_bytes()); // e_shentsize
            v[60..62].copy_from_slice(&(count as u16).to_le_bytes()); // e_shnum
            v
        };
        // The largest table the index space holds, and one entry more. Both
        // fit in the file, so the bounds check has nothing to say about them.
        // The third puts `e_shstrndx` in the reserved range as well, which a
        // table this long is the only way to reach: the point read is bounded
        // by the same rule as the walk, not merely by `e_shnum`.
        for (count, name_table) in [
            (RESERVED, 0u16),
            (RESERVED + 1, 0),
            (RESERVED + 1, RESERVED as u16),
        ] {
            let mut image = empty_table(count);
            image[62..64].copy_from_slice(&name_table.to_le_bytes());
            let what = alloc::format!("{} sections, e_shstrndx {:#x}", count, name_table);
            assert_eq!(check_elf_bounds(&image), Ok(()), "{}", what);
            assert_eq!(
                parse_checked_elf(&image).unwrap().get_symbol_address("x"),
                None,
                "{}",
                what
            );
        }
    }

    /// And the walk has to reach the last entry of the table. Section order is
    /// the linker's to choose, so the `.symtab` that `get_symbol_address`
    /// looks for on every exec can be the one sitting there -- a bound one
    /// entry short would find nothing and quietly leave the syscall
    /// trampoline unpatched.
    #[test]
    fn the_last_entry_of_the_section_table_is_walked() {
        let image = symbol_table_last(0);
        assert_eq!(check_elf_bounds(&image), Ok(()));
        assert_eq!(
            parse_checked_elf(&image)
                .unwrap()
                .get_symbol_address("entry"),
            Some(0x77)
        );
    }

    /// An image whose three sections are the name table, a `.strtab` and a
    /// `.symtab`, in that order, with the symbol table `skew` bytes off its
    /// natural eight-byte alignment.
    fn symbol_table_last(skew: usize) -> Vec<u8> {
        let mut elf = Elf::new();
        // `\0.shstrtab\0.strtab\0.symtab\0`: names at 1, 11 and 19.
        let names = b"\0.shstrtab\0.strtab\0.symtab\0";
        let names_at = elf.blob(names);
        let strtab = b"\0entry\0";
        let strtab_at = elf.blob(strtab);
        // A real linker gives `.symtab` an `sh_addralign` of 8 and places it
        // accordingly; the payload of an image with no program headers starts
        // on an eight-byte boundary, so pad to one here the same way.
        let payload_start = EHDR_SIZE + 3 * SHDR_SIZE;
        assert_eq!(payload_start % 8, 0);
        let pad = (8 - elf.payload.len() % 8) % 8 + skew;
        elf.blob(&vec![0u8; pad]);
        let symtab = symbol(1, 0x77);
        let symtab_at = elf.blob(&symtab);
        assert_eq!((payload_start + symtab_at as usize) % 8, skew % 8);
        for (name, sh_type, at, size) in [
            (1u32, SHT_STRTAB, names_at, names.len()),
            (11, SHT_STRTAB, strtab_at, strtab.len()),
            (19, SHT_SYMTAB, symtab_at, symtab.len()),
        ] {
            elf.shdrs.push(Shdr {
                name,
                sh_type,
                at_payload: Some(at),
                size: size as u64,
                offset: 0,
            });
        }
        elf.sh_str_index = 0; // the name table first, the symbol table last
        elf.build()
    }

    /// `zero::read_array` turns a section's bytes into a `&[Entry64]` with
    /// `slice::from_raw_parts`, which needs the section to be aligned for the
    /// type as well as a whole number of entries. Only the second was
    /// checked, and `sh_offset` is a number the file chooses: a `.symtab` at
    /// an odd offset built a misaligned slice, which is undefined behaviour.
    ///
    /// It is worse than the panic it sits beside. The debug build's
    /// precondition check for it does NOT unwind -- `thread caused
    /// non-unwinding panic. aborting.` -- so there is nothing for a kernel to
    /// report or recover from, and `get_symbol_address` runs on every exec.
    #[test]
    fn a_symbol_table_at_an_odd_offset_is_not_read() {
        // The same image, one byte over and back on the boundary.
        for skew in 1..8 {
            let image = symbol_table_last(skew);
            assert_eq!(check_elf_bounds(&image), Ok(()), "skew {}", skew);
            assert_eq!(
                parse_checked_elf(&image)
                    .unwrap()
                    .get_symbol_address("entry"),
                None,
                "a .symtab {} bytes off its alignment was read anyway",
                skew
            );
        }
        assert_eq!(
            parse_checked_elf(&symbol_table_last(8))
                .unwrap()
                .get_symbol_address("entry"),
            Some(0x77)
        );
    }

    /// The identification bytes decide how everything after them is read. The
    /// parser maps its structs straight onto the file, so it reads every field
    /// in the host's byte order and a big-endian image would be read as
    /// garbage, lengths included.
    #[test]
    fn only_a_little_endian_image_of_a_known_class_is_accepted() {
        let mut elf = Elf::new();
        elf.data_encoding = 2; // ELFDATA2MSB
        assert_eq!(check_elf_bounds(&elf.build()), Err(ZxError::INVALID_ARGS));

        let mut elf = Elf::new();
        elf.class = 0; // ELFCLASSNONE
        assert_eq!(check_elf_bounds(&elf.build()), Err(ZxError::INVALID_ARGS));

        // Not an ELF at all: the same error the parser itself would give, so a
        // shell script still fails the way it always did.
        assert_eq!(check_elf_bounds(b"#!/bin/sh\n"), Err(ZxError::INVALID_ARGS));
        assert_eq!(check_elf_bounds(b""), Err(ZxError::INVALID_ARGS));
    }

    /// A 32-bit image has a smaller header and smaller entries, and the check
    /// has to know both or it rejects every one of them.
    #[test]
    fn a_32_bit_image_is_measured_with_32_bit_offsets() {
        // An ELF32 header is 52 bytes, and its program headers are 32.
        let mut v = vec![0u8; 52 + 32];
        v[..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        v[4] = 1; // ELFCLASS32
        v[5] = DATA_LSB;
        v[28..32].copy_from_slice(&52u32.to_le_bytes()); // e_phoff
        v[42..44].copy_from_slice(&32u16.to_le_bytes()); // e_phentsize
        v[44..46].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
        assert_eq!(check_elf_bounds(&v), Ok(()));

        // The same image one byte short of its program header.
        assert_eq!(
            check_elf_bounds(&v[..v.len() - 1]),
            Err(ZxError::INVALID_ARGS)
        );

        // With no tables at all, the header's own 52 bytes are the only thing
        // that has to be there -- and the parser slices all 52 of them.
        let mut bare = v[..52].to_vec();
        bare[44..46].copy_from_slice(&0u16.to_le_bytes()); // e_phnum
        assert_eq!(check_elf_bounds(&bare), Ok(()));
        for len in 0..52 {
            assert_eq!(
                check_elf_bounds(&bare[..len]),
                Err(ZxError::INVALID_ARGS),
                "a {}-byte 32-bit image passed the bounds check",
                len
            );
        }

        // A segment past the end of the file, read through 32-bit fields:
        // `p_offset` sits four bytes into the entry and `p_filesz` sixteen.
        v[56..60].copy_from_slice(&64u32.to_le_bytes()); // p_offset
        v[68..72].copy_from_slice(&64u32.to_le_bytes()); // p_filesz
        assert_eq!(check_elf_bounds(&v), Err(ZxError::INVALID_ARGS));
    }

    /// `p_type` is a `u32` the file chooses, and `xmas_elf` knows only a
    /// handful of values. Unwrapping the `Err` panicked the kernel on a
    /// one-byte edit; Linux's loader switches on `p_type` and ignores what it
    /// does not recognise.
    #[test]
    fn a_program_header_of_an_unknown_type_is_skipped_not_unwrapped() {
        let elf = Elf::new().phdr(Phdr {
            p_type: 8, // between PT_TLS and PT_GNU_RELRO: no name at all
            virtual_addr: 0x1000,
            mem_size: 0x1000,
            ..Default::default()
        });
        let image = elf.build();
        assert_eq!(check_elf_bounds(&image), Ok(()));
        let parsed = ElfFile::new(&image).unwrap();
        assert!(parsed.program_iter().next().unwrap().get_type().is_err());
        // No LOAD segment, so nothing to size -- and no panic getting there.
        assert_eq!(parsed.load_segment_size(), 0);
    }

    /// `p_vaddr + p_memsz` was an unchecked `u64` add fed into a `pages()`
    /// that rounds up with a `wrapping_add`, so a segment at the top of the
    /// address space came back as a handful of pages and the image was mapped
    /// into a region far too small for it.
    #[test]
    fn a_segment_at_the_top_of_the_address_space_does_not_wrap_to_nothing() {
        let build = |virtual_addr, mem_size| {
            let image = Elf::new()
                .phdr(Phdr {
                    p_type: 1,
                    virtual_addr,
                    mem_size,
                    ..Default::default()
                })
                .build();
            assert_eq!(check_elf_bounds(&image), Ok(()));
            ElfFile::new(&image).unwrap().load_segment_size()
        };

        // An ordinary segment still measures the way it always did.
        assert_eq!(build(0x1000, 0x2000), 0x3000);
        assert_eq!(build(0x1100, 0x1), 0x2000);

        // Measured on its own as well, for the same reason.
        assert_eq!(segment_end_pages(0x1000, 0x2000), 3);
        assert_eq!(segment_end_pages(0x1100, 1), 2);
        assert_eq!(segment_end_pages(0, 0), 0);
        assert_eq!(segment_end_pages(u64::MAX, 1), usize::MAX / PAGE_SIZE);
        assert_eq!(segment_end_pages(1, u64::MAX), usize::MAX / PAGE_SIZE);

        // These used to wrap round to a size of zero, or to one page.
        assert_eq!(build(u64::MAX, 1), usize::MAX / PAGE_SIZE * PAGE_SIZE);
        assert_eq!(
            build(u64::MAX - 0xfff, 0x1000),
            usize::MAX / PAGE_SIZE * PAGE_SIZE
        );
        assert_eq!(build(1, u64::MAX), usize::MAX / PAGE_SIZE * PAGE_SIZE);
    }

    /// The interpreter path is read by scanning a segment for a nul byte. The
    /// scan had no end, so a `PT_INTERP` whose contents are not terminated ran
    /// off the segment and panicked the kernel.
    #[test]
    fn an_interpreter_path_without_a_terminator_is_an_error_not_a_panic() {
        let interp = |bytes: &[u8]| {
            let mut elf = Elf::new().phdr(Phdr {
                p_type: 3, // PT_INTERP
                offset: payload_at(1),
                file_size: bytes.len() as u64,
                mem_size: bytes.len() as u64,
                ..Default::default()
            });
            elf.payload = bytes.to_vec();
            let image = elf.build();
            assert_eq!(check_elf_bounds(&image), Ok(()));
            ElfFile::new(&image)
                .unwrap()
                .get_interpreter()
                .map(String::from)
                .map_err(String::from)
        };

        assert_eq!(
            interp(b"/lib/ld-musl-x86_64.so.1\0").as_deref(),
            Ok("/lib/ld-musl-x86_64.so.1")
        );
        // Every byte of the segment is path: there is no terminator to find.
        assert!(interp(b"/lib/ld.so").is_err());
        assert!(interp(b"").is_err());
    }

    /// `e_entry` is a `u64` the file chooses, and it used to be added to the
    /// load base with no check: an entry point near the top of the range
    /// wrapped round to a small address and the process was started on
    /// whatever happened to be mapped there.
    #[test]
    fn an_entry_point_that_does_not_fit_is_rejected() {
        assert_eq!(entry_address(0x40_0000, 0x1000, Abi::Linux), Ok(0x40_1000));
        assert_eq!(entry_address(0, 0, Abi::Linux), Ok(0));

        assert!(entry_address(0x40_0000, u64::MAX, Abi::Linux).is_err());
        assert!(entry_address(usize::MAX, 1, Abi::Linux).is_err());
        // In range as a number, outside the user address space.
        assert!(entry_address(0, STACK_TOP as u64, Abi::Linux).is_err());
        assert_eq!(
            entry_address(0, STACK_TOP as u64 - 1, Abi::Linux),
            Ok(STACK_TOP - 1)
        );
    }

    /// `sh_type` values this tree's loader meets.
    const SHT_PROGBITS_: u32 = 1;
    const SHT_SYMTAB: u32 = 2;
    const SHT_STRTAB: u32 = 3;
    const SHT_RELA: u32 = 4;
    const SHT_DYNSYM: u32 = 11;
    const SHT_GROUP: u32 = 17;

    /// An image with a section table: a name table, and the sections the
    /// caller asks for as `(name, sh_type, contents)`, named from it.
    fn with_sections(sections: &[(&str, u32, &[u8])]) -> Vec<u8> {
        with_named_sections(sections, None)
    }

    /// The same, but the name table's own contents can be supplied whole --
    /// which is how a table with no terminator gets built.
    fn with_named_sections(sections: &[(&str, u32, &[u8])], names: Option<&[u8]>) -> Vec<u8> {
        let mut table = vec![0u8];
        let mut offsets = Vec::new();
        for (name, _, _) in sections {
            offsets.push(table.len() as u32);
            table.extend_from_slice(name.as_bytes());
            table.push(0);
        }
        let table_name = table.len() as u32;
        table.extend_from_slice(b".shstrtab\0");
        let table = names.map(<[u8]>::to_vec).unwrap_or(table);

        let mut elf = Elf::new();
        let mut placed = Vec::new();
        for (i, (_, sh_type, data)) in sections.iter().enumerate() {
            let at = elf.blob(data);
            placed.push(Shdr {
                name: offsets[i],
                sh_type: *sh_type,
                at_payload: Some(at),
                size: data.len() as u64,
                offset: 0,
            });
        }
        let table_at = elf.blob(&table);
        elf.shdrs.extend(placed);
        elf.shdrs.push(Shdr {
            name: table_name,
            sh_type: SHT_STRTAB,
            at_payload: Some(table_at),
            size: table.len() as u64,
            offset: 0,
        });
        elf.sh_str_index = sections.len() as u16;
        elf.build()
    }

    /// The same image with `e_shstrndx` pointed somewhere else.
    fn with_name_table_index(mut image: Vec<u8>, index: u16) -> Vec<u8> {
        image[62..64].copy_from_slice(&index.to_le_bytes());
        image
    }

    /// One `Elf64_Sym`: name offset at 0, value at 8.
    fn symbol(name: u32, value: u64) -> [u8; 24] {
        let mut sym = [0u8; 24];
        sym[..4].copy_from_slice(&name.to_le_bytes());
        // `st_shndx` of 1: a defined symbol, so `relocate` does not skip it.
        sym[6..8].copy_from_slice(&1u16.to_le_bytes());
        sym[8..16].copy_from_slice(&value.to_le_bytes());
        sym
    }

    /// Every name in an ELF is an offset into a table of nul-terminated
    /// strings, and both the offset and the bytes come from the file.
    /// `zero::read_str`, which every name lookup in the parser goes through,
    /// panics on a table that does not terminate and again on bytes that are
    /// not UTF-8.
    #[test]
    fn a_name_read_from_a_string_table_is_bounded_at_both_ends() {
        let table = b"\0first\0second\0";
        assert_eq!(str_at(table, 1), Some("first"));
        assert_eq!(str_at(table, 7), Some("second"));
        assert_eq!(str_at(table, 0), Some(""));
        // A name may start part way through another, which is how a linker
        // shares the tail of a string.
        assert_eq!(str_at(table, 10), Some("ond"));

        // Past the end of the table.
        assert_eq!(str_at(table, table.len() as u32 + 1), None);
        assert_eq!(str_at(table, u32::MAX), None);
        // No terminator: the scan used to run off the end of the table.
        assert_eq!(str_at(b"no terminator", 0), None);
        // Not UTF-8.
        assert_eq!(str_at(b"\xff\xfe\0", 0), None);
        assert_eq!(str_at(b"", 0), None);
    }

    /// `get_data` hands back a symbol table as a slice with
    /// `zero::read_array`, which ASSERTS that the section divides exactly into
    /// entries. A `.symtab` one byte long panicked the kernel, and
    /// `get_symbol_address` runs on every exec looking for the syscall
    /// trampoline.
    #[test]
    fn a_symbol_table_that_does_not_divide_into_symbols_is_not_read() {
        let names = b"\0entry\0";
        let good = with_sections(&[
            (".symtab", SHT_SYMTAB, &symbol(1, 0x1234)),
            (".strtab", SHT_STRTAB, names),
        ]);
        let elf = parse_checked_elf(&good).unwrap();
        assert_eq!(elf.get_symbol_address("entry"), Some(0x1234));
        assert_eq!(elf.get_symbol_address("missing"), None);

        // The same table with one byte too many.
        let mut ragged = symbol(1, 0x1234).to_vec();
        ragged.push(0);
        let bad = with_sections(&[
            (".symtab", SHT_SYMTAB, &ragged),
            (".strtab", SHT_STRTAB, names),
        ]);
        let elf = parse_checked_elf(&bad).unwrap();
        assert_eq!(elf.get_symbol_address("entry"), None);
    }

    /// The same for `.dynsym`, which `relocate` reads on every dynamically
    /// linked program.
    #[test]
    fn a_ragged_dynsym_is_an_error_not_a_panic() {
        let good = with_sections(&[(".dynsym", SHT_DYNSYM, &symbol(1, 0x20))]);
        assert_eq!(
            parse_checked_elf(&good).unwrap().dynsym().map(<[_]>::len),
            Ok(1)
        );

        let bad = with_sections(&[(".dynsym", SHT_DYNSYM, &symbol(1, 0x20)[..23])]);
        assert!(parse_checked_elf(&bad).unwrap().dynsym().is_err());

        // And an image with no `.dynsym` at all, which is most of them.
        let none = with_sections(&[(".text", 1, b"\x90")]);
        assert!(parse_checked_elf(&none).unwrap().dynsym().is_err());
    }

    /// `get_symbol_address` asked every section for its contents whatever its
    /// type, so the parser's whole dispatch ran on file-chosen bytes: an empty
    /// group section indexed `data[0]`, and a 32-bit note reached an
    /// `unimplemented!()`. Only symbol tables are of any interest here, and
    /// the search has to carry on past the rest.
    #[test]
    fn a_section_type_the_parser_cannot_handle_is_skipped() {
        let image = with_sections(&[
            (".group", SHT_GROUP, b""),
            (".symtab", SHT_SYMTAB, &symbol(1, 0x5678)),
            (".strtab", SHT_STRTAB, b"\0entry\0"),
        ]);
        let elf = parse_checked_elf(&image).unwrap();
        assert_eq!(elf.get_symbol_address("entry"), Some(0x5678));
    }

    /// A section may declare a size and store nothing (`.bss` is the usual
    /// one), and that size is the one the bounds check cannot bound: it
    /// describes memory, not the file. So a string table declared that way
    /// holds no names, whatever bytes happen to sit where it points.
    #[test]
    fn a_string_table_that_stores_no_bytes_holds_no_names() {
        const SHT_NOBITS: u32 = 8;
        let names = b"\0entry\0";
        // The very same image, with `.strtab` the one way and the other.
        let real = with_sections(&[
            (".symtab", SHT_SYMTAB, &symbol(1, 0x4321)),
            (".strtab", SHT_STRTAB, names),
        ]);
        assert_eq!(
            parse_checked_elf(&real)
                .unwrap()
                .get_symbol_address("entry"),
            Some(0x4321)
        );

        let nobits = with_sections(&[
            (".symtab", SHT_SYMTAB, &symbol(1, 0x4321)),
            (".strtab", SHT_NOBITS, names),
        ]);
        assert_eq!(
            parse_checked_elf(&nobits)
                .unwrap()
                .get_symbol_address("entry"),
            None
        );
    }

    /// The section names themselves live in a table the file chose, so a
    /// lookup by name is a string read like any other. With nothing readable
    /// there, no section is found -- which is the answer for a stripped
    /// binary too, and not a panic.
    #[test]
    fn a_name_table_that_does_not_terminate_finds_no_sections() {
        let image = with_named_sections(
            &[(".dynsym", SHT_DYNSYM, &symbol(1, 0x20))],
            Some(b"\0.dynsym"),
        );
        let elf = parse_checked_elf(&image).unwrap();
        assert!(elf.dynsym().is_err());
        assert_eq!(elf.get_symbol_address("entry"), None);
    }

    /// A relocation names its symbol by index into `.dynsym`, and the index is
    /// a `u32` from the file: indexing the slice with it panicked the kernel
    /// on any entry pointing past the end of the table.
    #[test]
    fn a_relocation_naming_a_symbol_outside_dynsym_is_skipped() {
        // One `Elf64_Rela`: r_offset, then r_info as (symbol index << 32) |
        // type, then r_addend. Type 6 is R_X86_64_GLOB_DAT, which resolves a
        // symbol and so reaches the table.
        let mut rela = [0u8; 24];
        rela[..8].copy_from_slice(&0x1000u64.to_le_bytes());
        rela[8..16].copy_from_slice(&(((0xffff_u64) << 32) | 6).to_le_bytes());
        let image = with_sections(&[
            (".rela.dyn", SHT_RELA, &rela),
            (".dynsym", SHT_DYNSYM, &symbol(1, 0x20)),
            (".dynstr", SHT_STRTAB, b"\0entry\0"),
        ]);
        let elf = parse_checked_elf(&image).unwrap();
        let vmar = VmAddressRegion::new_root();
        assert_eq!(elf.relocate(vmar.clone(), &vmar), Ok(()));
    }

    /// Every check here rejects something, and a check that rejects too much
    /// is worse than the panic it replaced: nothing on the system would run.
    /// So: a real ELF, produced by a real linker, with a full section table,
    /// a `.bss`, a section name table and program headers of half a dozen
    /// types. The test binary itself is one.
    #[test]
    fn a_real_binary_still_passes_every_check() {
        extern crate std;
        let image = match std::fs::read("/proc/self/exe") {
            Ok(image) => image,
            // Not Linux, or /proc is not mounted: nothing to say either way.
            Err(_) => return,
        };
        assert_eq!(check_elf_bounds(&image), Ok(()));
        let elf = parse_checked_elf(&image).expect("the test binary is an ELF");
        assert!(elf.load_segment_size() > 0);
        // And the section-name path, which is what `dynsym` walks.
        assert!(elf.find_section_by_name(".text").is_some());
    }

    /// `parse_checked_elf` is the only way an image from userspace becomes an
    /// `ElfFile`, so the bounds check cannot be left out of a call site by
    /// forgetting it. Every file that used to panic the parser comes back as
    /// an error from here.
    #[test]
    fn the_checked_parser_rejects_what_the_parser_would_have_panicked_on() {
        let full = Elf::new().build();
        // Twenty bytes: `parse_header` would have sliced `data[16..64]`.
        assert_eq!(
            parse_checked_elf(&full[..20]).err(),
            Some(ZxError::INVALID_ARGS)
        );
        // A program header table outside the file.
        let mut elf = Elf::new().phdr(Phdr {
            p_type: 1,
            ..Default::default()
        });
        elf.ph_offset = Some(0x1000);
        assert_eq!(
            parse_checked_elf(&elf.build()).err(),
            Some(ZxError::INVALID_ARGS)
        );
        // A well-formed image still parses.
        assert!(parse_checked_elf(&full).is_ok());
    }

    /// An ELF with no LOAD segment at all maps nothing, so there is no first
    /// VMO to hand back. Unwrapping the `None` panicked the kernel; an image
    /// with only a `PT_NOTE` is enough to reach it.
    #[test]
    fn an_image_with_nothing_to_load_is_rejected_by_the_mapper() {
        let image = Elf::new()
            .phdr(Phdr {
                p_type: 4, // PT_NOTE
                ..Default::default()
            })
            .build();
        let parsed = ElfFile::new(&image).unwrap();
        let vmar = VmAddressRegion::new_root();
        assert_eq!(
            vmar.load_from_elf(&parsed).err(),
            Some(ZxError::INVALID_ARGS)
        );
    }

    /// `make_vmo` sized its VMO with `pages(mem_size + page_offset)`, and
    /// `pages()` rounds up with a `wrapping_add`: a segment whose `p_memsz`
    /// sits at the top of the range asked for a handful of pages, and the
    /// segment's own contents were then written past the end of them.
    #[test]
    fn a_segment_too_large_to_measure_is_rejected_by_the_mapper() {
        let load = |virtual_addr, mem_size| {
            let image = Elf::new()
                .phdr(Phdr {
                    p_type: 1, // PT_LOAD
                    virtual_addr,
                    mem_size,
                    ..Default::default()
                })
                .build();
            let parsed = ElfFile::new(&image).unwrap();
            VmAddressRegion::new_root().load_from_elf(&parsed).err()
        };

        // Measured on its own, because through `load_from_elf` every way of
        // getting this wrong comes back as the same error from a later step.
        assert_eq!(segment_pages(0x1000, 0), Ok(1));
        assert_eq!(segment_pages(0x1001, 0), Ok(2));
        assert_eq!(segment_pages(0, 0), Ok(0));
        assert_eq!(segment_pages(1, PAGE_SIZE - 1), Ok(1));
        assert_eq!(segment_pages(2, PAGE_SIZE - 1), Ok(2));
        // A segment larger than the whole user address space could not be
        // mapped whatever else is in the way, and sizing a VMO for it is what
        // used to wrap round to a handful of pages.
        assert_eq!(segment_pages(u64::MAX, 0), Err(ZxError::INVALID_ARGS));
        assert_eq!(
            segment_pages(USER_ASPACE_SIZE, 0),
            Ok(USER_ASPACE_SIZE as usize / PAGE_SIZE)
        );
        assert_eq!(
            segment_pages(USER_ASPACE_SIZE, 1),
            Err(ZxError::INVALID_ARGS)
        );
        assert_eq!(
            segment_pages(USER_ASPACE_SIZE + 1, 0),
            Err(ZxError::INVALID_ARGS)
        );
        // And the sum itself does not fit.
        assert_eq!(
            segment_pages(u64::MAX - 0x100, 0x200),
            Err(ZxError::INVALID_ARGS)
        );

        assert_eq!(load(0x1000, u64::MAX), Some(ZxError::INVALID_ARGS));
        // The size alone fits; it is the part of the first page below
        // `p_vaddr` that tips it over, and that sum used to wrap to 0xff --
        // one page for a segment claiming the whole address space.
        assert_eq!(load(0x1200, u64::MAX - 0x100), Some(ZxError::INVALID_ARGS));
        // An ordinary segment still loads.
        assert_eq!(load(0x1000, 0x2000), None);
    }

    /// One `Elf64_Rela`: `r_offset`, then `r_info` as `(symbol index << 32) |
    /// type`, then the signed `r_addend`.
    fn rela(offset: u64, sym: u32, ty: u32, addend: i64) -> [u8; 24] {
        let mut e = [0u8; 24];
        e[..8].copy_from_slice(&offset.to_le_bytes());
        e[8..16].copy_from_slice(&(((sym as u64) << 32) | ty as u64).to_le_bytes());
        e[16..24].copy_from_slice(&addend.to_le_bytes());
        e
    }

    /// R_X86_64_RELATIVE and R_X86_64_GLOB_DAT: one relocation that writes
    /// `B + A` and one that writes `S + A`.
    const R_RELATIVE: u32 = 8;
    const R_GLOB_DAT: u32 = 6;

    /// An image mapped somewhere other than zero, which is where the ELF
    /// interpreter of every dynamically linked program ends up: it is loaded
    /// after the main image, so its base is not zero, and that is what it
    /// takes for the relocation arithmetic to go past the end.
    fn image_vmar() -> (Arc<VmAddressRegion>, Arc<VmAddressRegion>) {
        let root = VmAddressRegion::new_root();
        let image = root
            .allocate_at(own_window(), 0x4000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .unwrap();
        image
            .map_at(0, VmObject::new_paged(1), 0, PAGE_SIZE, MMUFlags::RXW)
            .unwrap();
        (root, image)
    }

    /// The word a relocation left at `image.addr() + offset`.
    fn word_at(image: &Arc<VmAddressRegion>, offset: usize) -> usize {
        let mut buf = [0u8; core::mem::size_of::<usize>()];
        image.read_memory(image.addr() + offset, &mut buf).unwrap();
        usize::from_ne_bytes(buf)
    }

    /// `base + r_offset` says WHERE a relocation writes, and both halves come
    /// from outside: `r_offset` is a `u64` the file chose and `base` is
    /// wherever the image was mapped. It was an unchecked add, reached once
    /// per entry by every dynamically linked program, and a `u64` near the top
    /// of the range panicked the kernel from `execve` on. In release it
    /// wrapped instead, and a wrapped address can still land inside another of
    /// the process's own mappings, which is a word written somewhere nobody
    /// asked for.
    #[test]
    fn a_relocation_target_that_does_not_fit_is_an_error_not_a_panic() {
        let (root, image) = image_vmar();
        for entry in [
            rela(u64::MAX, 0, R_RELATIVE, 0),
            rela(u64::MAX, 0, R_GLOB_DAT, 0),
        ] {
            let bytes = with_sections(&[
                (".rela.dyn", SHT_RELA, &entry),
                (".dynsym", SHT_DYNSYM, &symbol(1, 0x20)),
                (".dynstr", SHT_STRTAB, b"\0entry\0"),
            ]);
            let elf = parse_checked_elf(&bytes).unwrap();
            assert_eq!(
                elf.relocate(image.clone(), &root),
                Err("relocation target outside the address space")
            );
        }
        // And one that does fit still lands.
        let bytes = with_sections(&[(".rela.dyn", SHT_RELA, &rela(0x10, 0, R_RELATIVE, 0x20))]);
        let elf = parse_checked_elf(&bytes).unwrap();
        assert_eq!(elf.relocate(image.clone(), &root), Ok(()));
        assert_eq!(word_at(&image, 0x10), image.addr() + 0x20);
    }

    /// The VALUE a relocation writes is ABI arithmetic, not an address, and it
    /// is allowed to wrap: `r_addend` is SIGNED, a negative one is ordinary in
    /// a real object, and the dynamic linkers this loader stands in for
    /// compute `B + A` in plain C. Bounding it like the target would reject
    /// objects that work everywhere else -- so the two are checked
    /// differently, on purpose.
    #[test]
    fn a_negative_addend_is_ordinary_arithmetic_not_an_error() {
        let (root, image) = image_vmar();
        let bytes = with_sections(&[(".rela.dyn", SHT_RELA, &rela(0x10, 0, R_RELATIVE, -8))]);
        let elf = parse_checked_elf(&bytes).unwrap();
        assert_eq!(elf.relocate(image.clone(), &root), Ok(()));
        assert_eq!(word_at(&image, 0x10), image.addr().wrapping_sub(8));

        // Same for the symbol-resolving form: `S + A` with the symbol at 0x20.
        let bytes = with_sections(&[
            (".rela.dyn", SHT_RELA, &rela(0x18, 0, R_GLOB_DAT, -8)),
            (".dynsym", SHT_DYNSYM, &symbol(1, 0x20)),
            (".dynstr", SHT_STRTAB, b"\0entry\0"),
        ]);
        let elf = parse_checked_elf(&bytes).unwrap();
        assert_eq!(elf.relocate(image.clone(), &root), Ok(()));
        assert_eq!(word_at(&image, 0x18), image.addr() + 0x20 - 8);
    }

    /// `st_value` is a `u64` from the file too, and it is added to the base
    /// the same way. It is a value, so it wraps rather than being rejected --
    /// but it used to panic the kernel before it could do either.
    #[test]
    fn a_symbol_value_that_does_not_fit_wraps_instead_of_panicking() {
        let (root, image) = image_vmar();
        let bytes = with_sections(&[
            (".rela.dyn", SHT_RELA, &rela(0x10, 0, R_GLOB_DAT, 0)),
            (".dynsym", SHT_DYNSYM, &symbol(1, u64::MAX)),
            (".dynstr", SHT_STRTAB, b"\0entry\0"),
        ]);
        let elf = parse_checked_elf(&bytes).unwrap();
        assert_eq!(elf.relocate(image.clone(), &root), Ok(()));
        assert_eq!(word_at(&image, 0x10), image.addr().wrapping_sub(1));
    }

    /// `get_phdr_vaddr` answers the `AT_PHDR` the dynamic linker reads its own
    /// program headers from. When the image carries no `PT_PHDR` it is
    /// inferred as `p_vaddr + e_phoff` of the segment at file offset 0 -- two
    /// more numbers from the file, added without a check. A `PT_LOAD` at
    /// offset 0 with a `p_vaddr` near the top panicked the kernel; not having
    /// an address to give is a case this already handles.
    #[test]
    fn an_inferred_phdr_address_that_does_not_fit_is_no_phdr() {
        let inferred = |virtual_addr| {
            let image = Elf::new()
                .phdr(Phdr {
                    p_type: 1, // PT_LOAD
                    offset: 0,
                    virtual_addr,
                    ..Default::default()
                })
                .build();
            ElfFile::new(&image).unwrap().get_phdr_vaddr()
        };
        // `e_phoff` is the header size, since the table follows the header.
        assert_eq!(inferred(0x40_0000), Some(0x40_0000 + EHDR_SIZE as u64));
        assert_eq!(inferred(u64::MAX), None);
        assert_eq!(inferred(u64::MAX - EHDR_SIZE as u64 + 1), None);
        assert_eq!(
            inferred(u64::MAX - EHDR_SIZE as u64),
            Some(u64::MAX - EHDR_SIZE as u64 + EHDR_SIZE as u64)
        );

        // A declared `PT_PHDR` is used as it stands, with no arithmetic at all.
        let image = Elf::new()
            .phdr(Phdr {
                p_type: 6, // PT_PHDR
                virtual_addr: 0x1234,
                ..Default::default()
            })
            .phdr(Phdr {
                p_type: 1,
                offset: 0,
                virtual_addr: 0x40_0000,
                ..Default::default()
            })
            .build();
        assert_eq!(ElfFile::new(&image).unwrap().get_phdr_vaddr(), Some(0x1234));

        // And an image with neither has no phdr to name.
        let image = Elf::new()
            .phdr(Phdr {
                p_type: 1,
                offset: 0x40,
                virtual_addr: 0x40_0000,
                ..Default::default()
            })
            .build();
        assert_eq!(ElfFile::new(&image).unwrap().get_phdr_vaddr(), None);
    }

    /// A symbol the file declares but does not define (`st_shndx == 0`): the
    /// dynamic linker resolves it in user space, so the kernel leaves it.
    fn undefined_symbol(name: u32) -> [u8; 24] {
        let mut sym = symbol(name, 0x20);
        sym[6..8].copy_from_slice(&0u16.to_le_bytes());
        sym
    }

    /// `.rela.plt` holds the JUMP_SLOT entries behind the procedure linkage
    /// table. Walking only `.rela.dyn` leaves every call going through an
    /// unrelocated stub, which showed up as a jump to a low address and an
    /// Invalid Opcode fault.
    #[test]
    fn the_plt_relocations_are_applied_as_well_as_the_dynamic_ones() {
        let (root, image) = image_vmar();
        let bytes = with_sections(&[
            (".rela.dyn", SHT_RELA, &rela(0x10, 0, R_RELATIVE, 0x11)),
            (".rela.plt", SHT_RELA, &rela(0x20, 0, R_RELATIVE, 0x22)),
        ]);
        let elf = parse_checked_elf(&bytes).unwrap();
        assert_eq!(elf.relocate(image.clone(), &root), Ok(()));
        assert_eq!(word_at(&image, 0x10), image.addr() + 0x11);
        assert_eq!(word_at(&image, 0x20), image.addr() + 0x22);
    }

    /// Everything this loop can be handed and does not act on. None of it is
    /// fatal: a relocation type it does not implement (a TLS one, say) used to
    /// be `unimplemented!()`, which panicked the whole kernel over one user
    /// program, and a symbol relocation in an object with no `.dynsym` has
    /// nothing to resolve against.
    #[test]
    fn what_the_relocation_loop_cannot_act_on_is_skipped_not_fatal() {
        let (root, image) = image_vmar();

        // An unsupported type, next to one that works.
        let mut entries = rela(0x10, 0, 99, 0x11).to_vec();
        entries.extend_from_slice(&rela(0x20, 0, R_RELATIVE, 0x22));
        let bytes = with_sections(&[(".rela.dyn", SHT_RELA, &entries)]);
        let elf = parse_checked_elf(&bytes).unwrap();
        assert_eq!(elf.relocate(image.clone(), &root), Ok(()));
        assert_eq!(word_at(&image, 0x10), 0);
        assert_eq!(word_at(&image, 0x20), image.addr() + 0x22);

        // A symbol relocation with no `.dynsym` to resolve against. The
        // base-relative entry beside it still lands: an object that carries
        // only those is the ordinary case for a PIE with no imports.
        let (root, image) = image_vmar();
        let mut entries = rela(0x10, 0, R_GLOB_DAT, 0x11).to_vec();
        entries.extend_from_slice(&rela(0x20, 0, R_RELATIVE, 0x22));
        let bytes = with_sections(&[(".rela.dyn", SHT_RELA, &entries)]);
        let elf = parse_checked_elf(&bytes).unwrap();
        assert_eq!(elf.relocate(image.clone(), &root), Ok(()));
        assert_eq!(word_at(&image, 0x10), 0);
        assert_eq!(word_at(&image, 0x20), image.addr() + 0x22);

        // A symbol the object declares but does not define is user space's to
        // resolve, not this loader's.
        let (root, image) = image_vmar();
        let bytes = with_sections(&[
            (".rela.dyn", SHT_RELA, &rela(0x10, 0, R_GLOB_DAT, 0)),
            (".dynsym", SHT_DYNSYM, &undefined_symbol(1)),
            (".dynstr", SHT_STRTAB, b"\0memcpy\0"),
        ]);
        let elf = parse_checked_elf(&bytes).unwrap();
        assert_eq!(elf.relocate(image.clone(), &root), Ok(()));
        assert_eq!(word_at(&image, 0x10), 0);
    }

    /// What the caller is told when there was nothing to do, and when there
    /// was something it could not read. The difference matters: a missing
    /// `.rela.dyn` is the normal case for a non-PIE static binary, and the
    /// caller logs it and carries on.
    #[test]
    fn an_object_with_no_relocations_is_told_apart_from_a_corrupted_one() {
        let (root, image) = image_vmar();

        // Nothing to relocate at all.
        let bytes = with_sections(&[(".text", SHT_PROGBITS_, b"\x90")]);
        let elf = parse_checked_elf(&bytes).unwrap();
        assert_eq!(
            elf.relocate(image.clone(), &root),
            Err(".rela.dyn not found")
        );

        // A `.rela.dyn` that does not divide into whole entries: the parser
        // asserts on that, so it never gets to.
        let ragged = &rela(0x10, 0, R_RELATIVE, 0x11)[..23];
        let bytes = with_sections(&[(".rela.dyn", SHT_RELA, ragged)]);
        let elf = parse_checked_elf(&bytes).unwrap();
        assert_eq!(
            elf.relocate(image.clone(), &root),
            Err("corrupted relocation section")
        );

        // An empty one is not corrupt, it is empty.
        let bytes = with_sections(&[(".rela.dyn", SHT_RELA, &[])]);
        let elf = parse_checked_elf(&bytes).unwrap();
        assert_eq!(elf.relocate(image.clone(), &root), Ok(()));
    }

    /// Relocation targets cluster in one or two mappings, so the loop keeps
    /// the last mapping it wrote through instead of re-scanning the VMAR for
    /// every entry. The cache has to be asked whether it still contains the
    /// address, not assumed: a stale hit would write a word into a mapping
    /// that the relocation had nothing to do with.
    #[test]
    fn the_mapping_cache_never_writes_through_the_wrong_mapping() {
        let root = VmAddressRegion::new_root();
        let image = root
            .allocate_at(own_window(), 0x4000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .unwrap();
        // Two separate mappings, a page apart, with a hole between them.
        image
            .map_at(0, VmObject::new_paged(1), 0, PAGE_SIZE, MMUFlags::RXW)
            .unwrap();
        image
            .map_at(0x2000, VmObject::new_paged(1), 0, PAGE_SIZE, MMUFlags::RXW)
            .unwrap();

        // Alternate between them so a cache that never re-checks gets it wrong
        // on the second entry, and finish in the hole, which belongs to
        // neither.
        let mut entries = rela(0x0010, 0, R_RELATIVE, 0xa1).to_vec();
        entries.extend_from_slice(&rela(0x2010, 0, R_RELATIVE, 0xb2));
        entries.extend_from_slice(&rela(0x0020, 0, R_RELATIVE, 0xc3));
        entries.extend_from_slice(&rela(0x2020, 0, R_RELATIVE, 0xd4));
        let bytes = with_sections(&[(".rela.dyn", SHT_RELA, &entries)]);
        let elf = parse_checked_elf(&bytes).unwrap();
        assert_eq!(elf.relocate(image.clone(), &root), Ok(()));
        assert_eq!(word_at(&image, 0x0010), image.addr() + 0xa1);
        assert_eq!(word_at(&image, 0x2010), image.addr() + 0xb2);
        assert_eq!(word_at(&image, 0x0020), image.addr() + 0xc3);
        assert_eq!(word_at(&image, 0x2020), image.addr() + 0xd4);

        // An address in the hole is in no mapping at all, cache or not.
        let bytes = with_sections(&[(".rela.dyn", SHT_RELA, &rela(0x1010, 0, R_RELATIVE, 0))]);
        let elf = parse_checked_elf(&bytes).unwrap();
        assert_eq!(elf.relocate(image.clone(), &root), Err("Invalid Vmar"));
    }

    /// `p_flags` is what the file asks for and `to_mmu_flags` is the whole
    /// translation: a segment mapped writable that asked to be read-only is a
    /// W^X hole, and one mapped without `USER` is a segment the program cannot
    /// reach at all.
    #[test]
    fn a_segments_page_permissions_are_the_ones_its_header_asked_for() {
        // PF_X = 1, PF_W = 2, PF_R = 4.
        //
        // Under libos this really does `mmap` at the address the header
        // names, so it asks for a window of its own -- see `own_window`. The
        // six mappings below are sequential and each drops its VMAR, so one
        // window serves them all.
        let base = own_window();
        let flags_of = |p_flags: u32| {
            let image = Elf::new()
                .phdr(Phdr {
                    p_type: 1, // PT_LOAD
                    flags: p_flags,
                    virtual_addr: base as u64,
                    mem_size: 0x1000,
                    ..Default::default()
                })
                .build();
            let elf = ElfFile::new(&image).unwrap();
            let vmar = VmAddressRegion::new_root();
            vmar.load_from_elf(&elf).unwrap();
            // `load_from_elf` maps at `p_vaddr` as an OFFSET INTO the VMAR
            // (`map_at`), while `find_mapping`/`get_flags` take an absolute
            // address. The two agree only while the root VMAR starts at 0,
            // which is the build without `aspace-separate`; with it every
            // root gets a window of its own and this looked up an address
            // nothing was ever mapped at.
            let at = vmar.addr() + base;
            vmar.find_mapping(at).unwrap().get_flags(at).unwrap()
        };
        let user = MMUFlags::USER;
        assert_eq!(flags_of(4), user | MMUFlags::READ);
        assert_eq!(flags_of(6), user | MMUFlags::READ | MMUFlags::WRITE);
        assert_eq!(flags_of(5), user | MMUFlags::READ | MMUFlags::EXECUTE);
        assert_eq!(
            flags_of(7),
            user | MMUFlags::READ | MMUFlags::WRITE | MMUFlags::EXECUTE
        );
        // Read-only means read-only: no write bit arrives from anywhere else.
        assert!(!flags_of(4).contains(MMUFlags::WRITE));
        assert!(!flags_of(4).contains(MMUFlags::EXECUTE));
        // Every segment belongs to the program, whatever else it asked for.
        assert!(flags_of(0).contains(MMUFlags::USER));
        // A segment that asked for nothing gets nothing but that.
        assert_eq!(flags_of(0), user);
    }

    /// `maps` names each row of an image by its file and says where in the
    /// file the row starts; the loader named none of them. A segment with
    /// no file bytes is anonymous memory in Linux and keeps no name.
    #[test]
    fn each_segment_is_named_after_its_file_at_its_offset() {
        let base = own_window();
        let mut elf = Elf::new()
            .phdr(Phdr {
                p_type: 1,    // PT_LOAD
                flags: 0b101, // R+X
                offset: 0x2010,
                virtual_addr: (base + 0x1010) as u64,
                file_size: 0x40,
                mem_size: 0x40,
                ..Default::default()
            })
            .phdr(Phdr {
                p_type: 1,    // PT_LOAD
                flags: 0b110, // R+W
                virtual_addr: (base + 0x8000) as u64,
                mem_size: 0x1000,
                ..Default::default()
            });
        elf.payload = vec![0x90u8; 0x2100];
        let image = elf.build();
        let elf = ElfFile::new(&image).unwrap();
        let vmar = VmAddressRegion::new_root();
        vmar.load_from_elf(&elf).unwrap();

        layout::name_segments(&vmar, &elf, vmar.addr(), "/bin/survey");

        let rows = vmar.mappings_dump();
        let row = |at: usize| rows.iter().find(|m| m.start == vmar.addr() + at).unwrap();
        assert_eq!(row(base + 0x1000).name, "/bin/survey");
        assert_eq!(row(base + 0x1000).file_offset, 0x2000);
        assert_eq!(row(base + 0x8000).name, "");
    }

    /// A relocation whose word straddles the end of its mapping. The fast path
    /// refuses it (it writes all or nothing), so the loop falls back to the
    /// VMAR, which clamps and writes the part that fits -- half a relocated
    /// word, reported as success. Pinned rather than changed: it is the
    /// behaviour every caller has had, and a straddling relocation is a
    /// malformed object either way.
    #[test]
    fn a_relocation_straddling_the_end_of_its_mapping_is_written_in_part() {
        let root = VmAddressRegion::new_root();
        let image = root
            .allocate_at(own_window(), 0x4000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .unwrap();
        image
            .map_at(0, VmObject::new_paged(1), 0, PAGE_SIZE, MMUFlags::RXW)
            .unwrap();
        // Four bytes from the end of the only page, so a `usize` runs over.
        let at = PAGE_SIZE - 4;
        let bytes = with_sections(&[(".rela.dyn", SHT_RELA, &rela(at as u64, 0, R_RELATIVE, 0))]);
        let elf = parse_checked_elf(&bytes).unwrap();
        assert_eq!(elf.relocate(image.clone(), &root), Ok(()));
        // The low half of the value landed; the high half went nowhere.
        let mut buf = [0u8; 4];
        image.read_memory(image.addr() + at, &mut buf).unwrap();
        assert_eq!(buf, image.addr().to_ne_bytes()[..4]);
    }

    /// A program whose `PT_INTERP` names `/ld`, in a file system whose `/ld`
    /// is `ld`, loaded with no preflight (as the first process is): what the
    /// kernel's own address space holds afterwards, against before.
    fn kernel_mappings_after_loading_with(ld: &[u8]) -> (usize, usize, bool) {
        use rcore_fs::vfs::{FileSystem, FileType};
        let fs = rcore_fs_ramfs::RamFS::new();
        let file = fs.root_inode().create("ld", FileType::File, 0o755).unwrap();
        file.write_at(0, ld).unwrap();
        let mut elf = Elf::new();
        let interp = elf.blob(b"/ld\0");
        let code = elf.blob(&[0x90; 4]);
        let elf = elf
            .phdr(Phdr {
                p_type: 1,    // PT_LOAD
                flags: 0b101, // R+X
                offset: payload_at(2) + code,
                virtual_addr: own_window() as u64,
                file_size: 4,
                mem_size: 0x1000,
                ..Default::default()
            })
            .phdr(Phdr {
                p_type: 3, // PT_INTERP
                offset: payload_at(2) + interp,
                file_size: 4,
                mem_size: 4,
                ..Default::default()
            });
        let image = elf.build();
        let vmo = VmObject::new_paged(pages(image.len()));
        vmo.write(0, &image).unwrap();
        let loader = LinuxElfLoader {
            syscall_entry: 0,
            stack_pages: 1,
            root_inode: fs.root_inode(),
            interp_lookup: None,
            identity: Default::default(),
        };
        let before = KERNEL_ASPACE.mappings_dump().len();
        let loaded = loader.load(
            &VmAddressRegion::new_root(),
            &vmo,
            vec!["p".into()],
            Vec::new(),
            "/p".into(),
        );
        (before, KERNEL_ASPACE.mappings_dump().len(), loaded.is_ok())
    }

    /// The interpreter is mapped into the kernel's own address space to be
    /// read. An `ld.so` the parser then refuses left by a `?` that skipped
    /// the `unmap`, so every such exec kept one mapping of it there for good,
    /// and the reference to its VMO with it.
    #[test]
    fn a_refused_interpreter_leaves_nothing_mapped_in_the_kernel() {
        // An ELF header that ends where its program headers should start.
        let mut ld = vec![0u8; 64];
        ld[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        ld[32..40].copy_from_slice(&0x1000u64.to_le_bytes()); // e_phoff
        ld[54..56].copy_from_slice(&(PHDR_SIZE as u16).to_le_bytes());
        ld[56..58].copy_from_slice(&1u16.to_le_bytes());
        let (before, after, loaded) = kernel_mappings_after_loading_with(&ld);
        assert!(!loaded);
        assert_eq!(after, before, "the interpreter's kernel mapping leaked");
    }
}

#[cfg(test)]
mod stack_tests {
    use super::*;
    use crate::process::USER_STACK_SIZE;

    /// The stack of a 32-bit process stops at ITS top, not at the top of the
    /// window the process was given: in a 64-bit window the stack would
    /// otherwise land at an address its four-byte pointers cannot say.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn a_32_bit_stack_stops_at_the_top_a_32_bit_pointer_can_say() {
        let pages = USER_STACK_PAGES;
        let (bottom, top) = stack_placement(STACK_TOP, pages, Abi::Linux32);
        assert_eq!(top, TASK_SIZE_32);
        assert_eq!(bottom, TASK_SIZE_32 - pages * PAGE_SIZE);
        assert!(top <= u32::MAX as usize);

        // A window of its own that is lower still wins over both.
        let narrow = TASK_SIZE_32 - 0x10_0000;
        assert_eq!(stack_placement(narrow, pages, Abi::Linux32).1, narrow);

        // A 64-bit process is not held down to it.
        assert_eq!(stack_placement(STACK_TOP, pages, Abi::Linux).1, STACK_TOP);
    }

    /// What the dmesg of 2026-10-01 recorded, as distances below the top of the
    /// stack rather than the absolute addresses of that boot (which are
    /// `STACK_TOP`-relative and so differ per architecture).
    ///
    /// `halloy` had 453 KiB of stack live -- `rbp = 0x7ffffff8da60` against a
    /// stack top of `0x7ffffffff000` -- and `libvulkan.so.1+0x52ecf` was
    /// claiming a 90 KiB frame with the probe loop
    /// `orq $0,0xff8(%rsp)` / `cmp %rdx,%rsp` / `jne`, walking down to
    /// `rdx = 0x7ffffff77030`.
    const HALLOY_LIVE: usize = 464_288;
    /// The frame the probe loop was claiming, `rbp - rdx`.
    const HALLOY_FRAME: usize = 92_720;

    /// The one thing that has to hold: a process gets the stack its
    /// `RLIMIT_STACK` promises. Advertising 8 MiB and mapping 512 KiB is what
    /// killed `halloy`, and the `const` assert beside [`stack_placement`]
    /// fails the build if the two constants ever drift again -- this names the
    /// same fact as a test so a reader of the loader meets it here too.
    #[test]
    fn the_stack_is_as_big_as_rlimit_stack_promises() {
        let (bottom, top) = stack_placement(STACK_TOP, USER_STACK_PAGES, Abi::Linux);
        assert_eq!(top, STACK_TOP);
        assert_eq!(top - bottom, USER_STACK_SIZE as usize);
    }

    /// The crash itself. The deepest address the probe loop would write has to
    /// land inside the stack mapping; with the 128 pages this used to map it
    /// landed a page BELOW the bottom, in the guard page the vDSO placement
    /// leaves there, and the write became an undeliverable `SIGSEGV`.
    #[test]
    fn halloys_vulkan_frame_fits_in_the_stack() {
        let deepest = STACK_TOP - HALLOY_LIVE - HALLOY_FRAME;

        let (bottom, top) = stack_placement(STACK_TOP, USER_STACK_PAGES, Abi::Linux);
        assert!(
            (bottom..top).contains(&deepest),
            "the frame reaches {:#x}, below a stack that starts at {:#x}",
            deepest,
            bottom
        );

        // And the regression it is: 544 KiB of stack over a 512 KiB mapping.
        let (old_bottom, _) = stack_placement(STACK_TOP, 128, Abi::Linux);
        assert!(
            deepest < old_bottom,
            "this is the crash being reproduced: it must not fit in 128 pages"
        );
        // And it crossed the bottom from above, which is what the reported
        // fault address says: the probe loop started inside the stack and the
        // first probe to land outside it hit the guard page immediately below
        // (`0x7ffffff7e028`, one page under a bottom of `0x7ffffff7f000`),
        // which is the page `vdso::placement` keeps clear.
        assert!(STACK_TOP - HALLOY_LIVE > old_bottom);
        assert_eq!((old_bottom - 1 - deepest) / PAGE_SIZE, 7);
    }

    /// `aspace-separate` and libos builds hand out a window, not the whole
    /// user address space, so the stack goes at the top of the window. The
    /// clamp is the reason this is `vmar.end_addr().min(STACK_TOP)` and not
    /// `STACK_TOP`.
    #[test]
    fn a_smaller_window_puts_the_stack_at_its_own_top() {
        let window_end = STACK_TOP - 0x1_0000_0000;
        let (bottom, top) = stack_placement(window_end, USER_STACK_PAGES, Abi::Linux);
        assert_eq!(top, window_end);
        assert_eq!(top - bottom, USER_STACK_SIZE as usize);
    }
}

#[cfg(test)]
mod abi_and_limits_tests {
    //! The three numbers the loader reads out of a file or imposes on one,
    //! and that nothing named: the byte that says "FreeBSD", how deep an
    //! interpreter chain may go, and where a PIE image's lowest mapping
    //! lands.
    //!
    //! All three lived inside a function body -- two as `const` declarations
    //! in `detect_abi` and `load_impl`, one as an associated constant reached
    //! through `Self` -- so no test could name them. A mutation run
    //! renumbered every one and the crate's 2863 tests stayed green:
    //! `ELFOSABI_FREEBSD` to 10, the `EI_OSABI` index to 8, the depth to 1
    //! and the load base to 1 MiB.

    use super::*;

    /// A whole ELF32 header (52 bytes) for `EM_386`, with `EI_OSABI` as the
    /// caller asks and no tables of its own, so `ElfFile` parses it.
    #[cfg(target_arch = "x86_64")]
    fn elf32_image(osabi: u8) -> Vec<u8> {
        let mut v = vec![0u8; 52];
        v[..8].copy_from_slice(&[0x7f, b'E', b'L', b'F', ELFCLASS32, 1, 1, osabi]);
        v[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        v[E_MACHINE..E_MACHINE + 2].copy_from_slice(&EM_386.to_le_bytes());
        v[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
        v[40..42].copy_from_slice(&52u16.to_le_bytes()); // e_ehsize
        v[42..44].copy_from_slice(&32u16.to_le_bytes()); // e_phentsize
        v[46..48].copy_from_slice(&40u16.to_le_bytes()); // e_shentsize
        v
    }

    /// A 32-bit image is a 32-bit image whatever else its header says: the
    /// class decides how the CPU decodes its instructions, so it outranks
    /// the `EI_OSABI` byte. The other way round, a FreeBSD-stamped i386
    /// binary would be given 64-bit FreeBSD personality.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn the_32_bit_class_outranks_the_osabi_byte() {
        for osabi in [0u8, 3, 9] {
            let data = elf32_image(osabi);
            let elf = ElfFile::new(&data).expect("a whole ELF32 header parses");
            assert_eq!(detect_abi(&data, &elf), Abi::Linux32, "osabi {}", osabi);
        }
    }

    /// The twenty bytes of header that say which machine an image is for:
    /// the eight identification bytes, with `EI_CLASS` as asked, and
    /// `e_machine`.
    #[cfg(target_arch = "x86_64")]
    fn machine_header(class: u8, machine: u16) -> [u8; 20] {
        let mut h = [0u8; 20];
        h[..8].copy_from_slice(&[0x7f, b'E', b'L', b'F', class, 1, 1, 0]);
        h[E_MACHINE..E_MACHINE + 2].copy_from_slice(&machine.to_le_bytes());
        h
    }

    /// An i386 image is the 32-bit CLASS and `EM_386` TOGETHER, each read at
    /// the offset the header puts it at. Either one alone names something
    /// else -- a 32-bit image for another machine, or a 64-bit x86 one --
    /// and loading one of those as i386 would decode its instructions in the
    /// wrong mode.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn an_i386_image_is_the_32_bit_class_and_em_386_together() {
        // The offsets and the values, which nothing else names: `EI_CLASS` is
        // the fifth byte and `e_machine` a little-endian `u16` at 18.
        assert_eq!(EI_CLASS, 4);
        assert_eq!(ELFCLASS32, 1);
        assert_eq!(E_MACHINE, 18);
        assert_eq!(EM_386, 3);

        assert!(header_is_i386(&machine_header(ELFCLASS32, EM_386)));
        assert!(
            !header_is_i386(&machine_header(2, EM_386)),
            "the 64-bit class"
        );
        assert!(
            !header_is_i386(&machine_header(ELFCLASS32, 0x3e)),
            "EM_X86_64"
        );
        assert!(
            !header_is_i386(&machine_header(ELFCLASS32, 0x0300)),
            "EM_386 with its bytes the other way round"
        );

        // `execve` hands over whatever file it was given: a header too short
        // to hold either field names no machine, and reading it must not
        // panic the kernel.
        let whole = machine_header(ELFCLASS32, EM_386);
        for len in 0..whole.len() {
            assert!(!header_is_i386(&whole[..len]), "{} bytes", len);
        }
    }

    /// The top of the address space a process may name: the whole user half
    /// for a 64-bit one, and `TASK_SIZE_32` for a 32-bit one -- which leaves
    /// the top TWO pages out, so that no valid address can land in the errno
    /// band a libc reads as a failure.
    #[test]
    fn a_32_bit_process_tops_out_two_pages_below_four_gibibytes() {
        #[cfg(target_arch = "x86_64")]
        {
            assert_eq!(TASK_SIZE_32, 0x1_0000_0000 - 2 * PAGE_SIZE);
            assert_eq!(task_top_for(Abi::Linux32), TASK_SIZE_32);
            assert_eq!(task_top_for(Abi::Freebsd), STACK_TOP);
        }
        assert_eq!(task_top_for(Abi::Linux), STACK_TOP);
    }

    /// The heap starts a quarter of the way up the space the process may
    /// name, rounded up to a power of two, so the mmap arena has the whole
    /// bottom and neither can reach the other. For a 32-bit process that is
    /// a quarter of `TASK_SIZE_32`, not a quarter of the 64-bit space: a
    /// heap above 4 GiB would come back from `brk` truncated.
    #[test]
    fn the_heap_of_a_32_bit_process_is_a_quarter_of_its_own_space() {
        let vmar = VmAddressRegion::new_root();
        let base = vmar.addr();
        let top = vmar.end_addr();

        let quarter = |top: usize| base + (top - base).next_power_of_two() / 4;
        assert_eq!(heap_base_for(&vmar, Abi::Linux), quarter(top));
        assert_eq!(heap_base(&vmar), heap_base_for(&vmar, Abi::Linux));

        #[cfg(target_arch = "x86_64")]
        {
            let top32 = top.min(TASK_SIZE_32);
            assert_eq!(heap_base_for(&vmar, Abi::Linux32), quarter(top32));
            if top > TASK_SIZE_32 {
                assert!(
                    heap_base_for(&vmar, Abi::Linux32) < TASK_SIZE_32,
                    "a 32-bit heap must be an address a 32-bit brk can say"
                );
                assert_ne!(
                    heap_base_for(&vmar, Abi::Linux32),
                    heap_base_for(&vmar, Abi::Linux)
                );
            }
        }
    }

    /// Eight identification bytes, with `EI_OSABI` as the caller asks.
    #[cfg(target_arch = "x86_64")]
    fn ident(osabi: u8) -> [u8; 8] {
        [0x7f, b'E', b'L', b'F', 2, 1, 1, osabi]
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn the_osabi_byte_is_the_eighth_and_freebsd_stamps_a_nine() {
        // `sys/elf_common.h`: SYSV 0, HPUX 1, NETBSD 2, LINUX 3, ...,
        // FREEBSD 9. A wrong number here loads a FreeBSD binary with the
        // Linux personality, which means Linux syscall numbers for its
        // syscalls.
        assert!(header_osabi_is_freebsd(&ident(9)));
        for other in [0u8, 1, 2, 3, 8, 10, 255] {
            assert!(
                !header_osabi_is_freebsd(&ident(other)),
                "EI_OSABI {} read as FreeBSD",
                other
            );
        }
        // And it is that byte, not the one after it: `e_ident[8]` is
        // EI_ABIVERSION, where a nine means something else entirely.
        let mut at_abiversion = [0x7f, b'E', b'L', b'F', 2, 1, 1, 0, 9];
        assert!(!header_osabi_is_freebsd(&at_abiversion));
        at_abiversion[7] = 9;
        assert!(header_osabi_is_freebsd(&at_abiversion));
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn a_file_too_short_to_hold_the_osabi_byte_is_not_freebsd() {
        // `execve` hands the loader whatever the calling process chose.
        // Indexing a seven-byte file at 7 is a kernel panic reachable by
        // anyone, which is why the check `get`s the byte instead.
        let full = ident(9);
        for len in 0..full.len() {
            assert!(
                !header_osabi_is_freebsd(&full[..len]),
                "{} bytes answered FreeBSD",
                len
            );
        }
        assert!(header_osabi_is_freebsd(&full));
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn the_note_vendor_name_is_the_seven_bytes_of_freebsd() {
        // The fallback signal: a static binary whose EI_OSABI stayed SYSV but
        // whose PT_NOTE names its vendor. The name is looked for anywhere in
        // the segment because the note header's own fields come first.
        assert_eq!(FREEBSD_NOTE_NAME, &b"FreeBSD"[..]);
        assert!(segment_names_freebsd(b"FreeBSD"));
        assert!(segment_names_freebsd(b"\x08\x00\x00\x00FreeBSD\x00"));
        assert!(!segment_names_freebsd(b"NetBSD\x00"));
        assert!(!segment_names_freebsd(b"GNU\x00"));
        // A prefix of the name is not the name, and a segment shorter than it
        // has no window to match at all.
        assert!(!segment_names_freebsd(b"FreeBS"));
        assert!(!segment_names_freebsd(b""));
    }

    #[test]
    fn the_interpreter_chain_stops_at_the_depth_linux_stops_at() {
        // `exec_binprm`'s `depth > 5`, and measured on a Linux host: a chain
        // of five scripts ending at `/bin/sh` runs, a chain of six is ELOOP.
        // The preflight refuses past it with ELOOP; `load_impl`'s own check
        // is the backstop, and must not refuse anything the preflight lets by.
        assert_eq!(LinuxElfLoader::MAX_INTERP_DEPTH, 5);
    }

    #[test]
    fn the_pie_load_base_leaves_the_null_page_out_and_is_page_aligned() {
        // The guard is `allocate_at(0, PIE_LOAD_BASE, .., PAGE_SIZE)`: a base
        // of zero reserves nothing and the image lands on the null page, and
        // a base that is not a whole number of pages is refused outright.
        assert_ne!(PIE_LOAD_BASE, 0);
        assert_eq!(PIE_LOAD_BASE % PAGE_SIZE, 0);
        // Above the 64 KiB a Linux host keeps unmappable by default
        // (`vm.mmap_min_addr`), and at the base `ld` gives a non-PIE x86-64
        // image, so a PIE and a non-PIE binary load at the same address.
        assert!(PIE_LOAD_BASE >= 0x1_0000);
        assert_eq!(PIE_LOAD_BASE, 0x40_0000);
    }
}
