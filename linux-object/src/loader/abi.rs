//! Process init info

use alloc::collections::btree_map::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::mem::{align_of, size_of_val};
use core::ops::Deref;

/// process init information
pub struct ProcInitInfo {
    /// args strings
    pub args: Vec<String>,
    /// environment strings
    pub envs: Vec<String>,
    /// auxiliary
    pub auxv: BTreeMap<u8, usize>,
}

impl ProcInitInfo {
    /// push process init information into stack, `AT_EXECFN` naming
    /// `argv[0]`: what the tests build; the loader always knows the file
    /// and uses [`Self::push_at_execfn`].
    #[cfg(test)]
    pub fn push_at(&self, stack_top: usize) -> Stack {
        self.push_at_width(stack_top, 8, None)
    }

    /// [`Self::push_at`] with `AT_EXECFN` naming `execfn`, the pathname
    /// `execve` was given (`bprm->filename`), rather than `argv[0]`.
    ///
    /// Linux copies the filename onto the new stack first and points
    /// `AT_EXECFN` at that copy (`bprm->exec`); a `#!` script changes the
    /// interpreter and the arguments but not `bprm->exec`, so a script's
    /// `AT_EXECFN` is the script as the caller named it, never its
    /// interpreter, and a program run with any `argv[0]` still sees the file
    /// it was run from. `getauxval(AT_EXECFN)` is how a program finds itself
    /// without `/proc` (gVisor `ExecTest.ExecFn`).
    pub fn push_at_execfn(&self, stack_top: usize, execfn: &str) -> Stack {
        self.push_at_width(stack_top, 8, Some(execfn))
    }

    /// The same initial stack for a 32-bit (i386) process: every word of
    /// `argc`, `argv`, `envp` and the auxiliary vector is **four** bytes
    /// wide, not eight.
    ///
    /// Nothing else about the layout changes. Linux builds a compat process's
    /// stack with the same `create_elf_tables`, and the only thing
    /// `CONFIG_COMPAT` does to it is make `elf_addr_t` a `u32`: the strings,
    /// the `AT_RANDOM` canary, the order of the lists and the 16-byte
    /// alignment of the final stack pointer are all the same.
    ///
    /// Every address this writes has already been placed below 4 GiB by the
    /// loader, so the truncation to `u32` is a narrowing of the word and not
    /// of the value. The debug assertion in [`Stack::push_u32_slice`] is
    /// there to say so out loud if that ever stops being true.
    ///
    /// `AT_EXECFN` names `execfn`, as in [`Self::push_at_execfn`].
    pub fn push_at_32_execfn(&self, stack_top: usize, execfn: &str) -> Stack {
        self.push_at_width(stack_top, 4, Some(execfn))
    }

    /// [`Self::push_at`] and [`Self::push_at_32_execfn`]: `word` is the width of one
    /// word of the pointer table, in bytes.
    fn push_at_width(&self, stack_top: usize, word: usize, execfn: Option<&str>) -> Stack {
        // We will build the stack from top to bottom.
        // The strings and random bytes go first (highest addresses).
        //
        // Size the buffer to the exact image up front (upper bound on every
        // push below). A fixed 0x4000 overran and asserted -> kernel panic on a
        // big argv/envp; total argv+envp is separately capped to E2BIG in
        // sys_execve, so this bound stays modest.
        // `argv[0]` is what `AT_EXECFN` points at. `sys_execve` refuses an
        // empty argv before it ever gets here, but this is a `pub fn` and
        // indexing `args[0]` on an empty vector is a kernel panic, not an
        // error -- so name the empty case rather than rely on the caller.
        let execfn: &str =
            execfn.unwrap_or_else(|| self.args.first().map(|s| s.as_str()).unwrap_or(""));
        let platform = elf_platform(word);
        let table_entries =
            1 + self.args.len() + 1 + self.envs.len() + 1 + self.auxv.len() * 2 + 6 + 4;
        let strings: usize = execfn.len()
            + 1
            + platform.map_or(0, |p| p.len() + 1)
            + self.args.iter().map(|s| s.len() + 1).sum::<usize>()
            + self.envs.iter().map(|s| s.len() + 1).sum::<usize>();
        let needed = 16 + strings + table_entries * 8 + 32;
        let mut writer = Stack::new(stack_top, needed.max(0x4000));

        // 1. Random bytes for AT_RANDOM (16 bytes).
        //
        // These were sixteen zeros and a `// TODO: use real random`. They are
        // not decoration: glibc's `_dl_setup_stack_chk_guard` and
        // `_dl_setup_pointer_guard` read them straight through this pointer at
        // start-up and that IS the process's **stack canary** and **pointer
        // guard** (musl's `__init_tls` does the same). Sixteen zeros make both
        // a compile-time constant, the same in every process and on every
        // boot: a stack overflow that reaches the canary only has to write
        // zeros over it to pass the check, so `-fstack-protector` stops being
        // a check at all, and `PTR_MANGLE` stops protecting the `setjmp` and
        // `atexit` pointers it exists for.
        //
        // `kernel_hal::rand::fill_random` is the tree's only source of random
        // bytes, and its own module documentation already names this as what it
        // feeds -- "the one that decides whether a bug is a crash or an
        // exploit". It was the last of the consumers it lists that did not
        // call it. The FreeBSD stack builder below always did, for the same
        // canary.
        let mut random_bytes = [0u8; 16];
        kernel_hal::rand::fill_random(&mut random_bytes);
        writer.push_slice(&random_bytes);
        let random_ptr = writer.sp;

        // 2. Program name for AT_EXECFN
        writer.push_str(execfn);
        let execfn_ptr = writer.sp;

        // 2b. `AT_PLATFORM`, Linux's `ELF_PLATFORM` string, which glibc's
        // loader expands as `$PLATFORM` in library search paths.
        let platform_ptr = platform.map(|p| {
            writer.push_str(p);
            writer.sp
        });

        // 3. Environment strings, then 4. argv strings, each list pushed in
        // reverse so that it reads upwards in order, as Linux lays them out:
        // `argv[0]` lowest, every string right after the one before it, and
        // the environment right after the last argument. That block is what
        // `/proc/<pid>/cmdline` and `environ` read back out of the process
        // ([`ArgArea`]), and what `setproctitle` writes a title over.
        let env_end = writer.sp;
        let mut env_ptrs: Vec<_> = self
            .envs
            .iter()
            .rev()
            .map(|arg| {
                writer.push_str(arg.as_str());
                writer.sp
            })
            .collect();
        env_ptrs.reverse();
        let env_start = writer.sp;
        let mut arg_ptrs: Vec<_> = self
            .args
            .iter()
            .rev()
            .map(|arg| {
                writer.push_str(arg.as_str());
                writer.sp
            })
            .collect();
        arg_ptrs.reverse();
        writer.arg_area = Some(ArgArea {
            arg_start: writer.sp,
            arg_end: env_start,
            env_start,
            env_end,
        });

        // Now we prepare the pointer arrays (auxv, envp, argv, argc).
        // These must be contiguous and the final sp (at argc) must be 16-byte aligned.
        let mut table = Vec::new();

        // Argc
        table.push(self.args.len());
        // Argv
        for ptr in arg_ptrs {
            table.push(ptr);
        }
        table.push(0); // NULL
                       // Envp
        for ptr in env_ptrs {
            table.push(ptr);
        }
        table.push(0); // NULL

        // Auxv
        let auxv_at = table.len();
        for (&type_, &value) in self.auxv.iter() {
            table.push(type_ as usize);
            table.push(value);
        }
        table.push(AT_RANDOM as usize);
        table.push(random_ptr);
        table.push(AT_EXECFN as usize);
        table.push(execfn_ptr);
        table.push(AT_CLKTCK as usize);
        table.push(USER_HZ);
        if let Some(ptr) = platform_ptr {
            table.push(AT_PLATFORM as usize);
            table.push(ptr);
        }
        table.push(0); // AT_NULL type
        table.push(0); // AT_NULL value

        // To ensure the final sp is 16-byte aligned:
        // Current sp is where strings ended.
        // We will push `table.len()` usize elements.
        // final_sp = sp - table.len() * 8.
        // We want final_sp % 16 == 0.
        let mut sp = writer.sp;
        sp &= !(word - 1); // Ensure word alignment first
        let table_size = table.len() * word;
        // Pad up to the 16-byte alignment the psABI promises at `_start`,
        // which takes up to three words of padding once a word is four bytes
        // wide rather than eight.
        while !(sp - table_size).is_multiple_of(16) {
            sp -= word;
        }
        writer.sp = sp;

        // Push the table. Since the push decrements sp first and then copies
        // the slice, table[0] (argc) will end up at the lowest address (the
        // new sp).
        if word == 4 {
            writer.push_u32_slice(&table);
        } else {
            writer.push_usize_slice(&table);
        }
        writer.auxv = table.split_off(auxv_at);

        writer
    }
}

/// Where a new image's argument and environment strings sit in its memory:
/// `mm->arg_start`, `arg_end`, `env_start` and `env_end`.
///
/// `/proc/<pid>/cmdline` and `environ` are read from these addresses, not
/// from a copy kept at `execve`: a program that writes over its own `argv`
/// (`setproctitle`, a daemon that hides a password it was given) is shown as
/// it is now, and a `#!` script as the interpreter's argument vector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ArgArea {
    /// The first byte of `argv[0]`.
    pub arg_start: usize,
    /// One past the NUL of the last argument.
    pub arg_end: usize,
    /// The first byte of the first environment string.
    pub env_start: usize,
    /// One past the NUL of the last environment string.
    pub env_end: usize,
}

/// program stack
pub struct Stack {
    /// stack pointer
    sp: usize,
    /// stack top
    stack_top: usize,
    /// stack data buffer
    data: Vec<u8>,
    /// Where `push_at` put the argument and environment strings.
    arg_area: Option<ArgArea>,
    /// The auxiliary vector `push_at` wrote, word by word and with its
    /// `AT_NULL` pair: `mm->saved_auxv`, what `/proc/<pid>/auxv` reads.
    /// `push_at_freebsd` leaves it empty; the file is Linux's.
    auxv: Vec<usize>,
}

impl Stack {
    /// Create a stack image buffer of `capacity` bytes.
    ///
    /// `capacity` MUST be an upper bound on everything the caller will push
    /// (strings + pointer table + alignment): the copy in `push_slice_aligned`
    /// indexes `data` from its END, so an undersized buffer trips the assert
    /// there. It used to be a fixed 0x4000 (16 KiB), which a large argv/envp
    /// (a glob like `rm dir/*` expanding to thousands of paths) overran --
    /// panicking the whole kernel from an ordinary userspace command. Callers
    /// now size it to the actual image.
    #[allow(clippy::uninit_vec, unsafe_code)]
    fn new(sp: usize, capacity: usize) -> Self {
        let mut data = Vec::with_capacity(capacity);
        unsafe { data.set_len(capacity) };
        Stack {
            sp,
            stack_top: sp,
            data,
            arg_area: None,
            auxv: Vec::new(),
        }
    }

    /// Where the argument and environment strings are, when this image is
    /// one `push_at` built.
    pub fn arg_area(&self) -> Option<ArgArea> {
        self.arg_area
    }

    /// The auxiliary vector this image was handed, as it is on its stack.
    pub fn auxv(&self) -> &[usize] {
        &self.auxv
    }
    /// push slice into stack
    #[allow(unsafe_code)]
    fn push_slice<T: Copy>(&mut self, vs: &[T]) {
        self.push_slice_aligned(vs, align_of::<T>());
    }

    #[allow(unsafe_code)]
    fn push_slice_aligned<T: Copy>(&mut self, vs: &[T], align: usize) {
        self.sp -= size_of_val(vs);
        self.sp -= self.sp % align;
        assert!(self.stack_top - self.sp <= self.data.len());
        let offset = self.data.len() - (self.stack_top - self.sp);
        // Copy as bytes, which has no alignment requirement.
        //
        // The `align` above is about the address the NEW PROCESS will see --
        // `sp` -- and says nothing about where that byte lands inside `data`.
        // This buffer is addressed from its END (`data.len() - (stack_top -
        // sp)`), so the alignment of the destination is the alignment of
        // `data.len()` plus whatever the allocator chose for a `Vec<u8>`,
        // which has alignment 1. Building a `&mut [usize]` over that address
        // is undefined behaviour whenever it does not happen to be 8-aligned,
        // and it does not happen to be as soon as the buffer is sized to its
        // contents rather than rounded to 16 KiB -- which is to say, on a
        // large argv. On x86 the store merely runs slower; on the aarch64 and
        // riscv64 targets a misaligned store faults.
        #[allow(unsafe_code)]
        unsafe {
            core::ptr::copy_nonoverlapping(
                vs.as_ptr() as *const u8,
                self.data.as_mut_ptr().add(offset),
                size_of_val(vs),
            );
        }
    }

    fn push_usize_slice(&mut self, vs: &[usize]) {
        self.push_slice_aligned(vs, align_of::<usize>());
    }

    /// The same table as [`Self::push_usize_slice`], as the 4-byte words a
    /// 32-bit process reads: see [`ProcInitInfo::push_at_32_execfn`].
    fn push_u32_slice(&mut self, vs: &[usize]) {
        let words: Vec<u32> = vs
            .iter()
            .map(|&v| {
                debug_assert!(
                    v <= u32::MAX as usize,
                    "a 32-bit process's initial stack cannot carry {:#x}: \
                     the loader must place every address below 4 GiB",
                    v
                );
                v as u32
            })
            .collect();
        self.push_slice_aligned(&words, align_of::<u32>());
    }

    /// push str into stack
    ///
    /// As the bytes it stands for (`path_to_bytes`): an argument or an
    /// environment string that was not UTF-8 is carried in the kernel with
    /// `user_path`'s escapes, and the new program finds the bytes its parent
    /// passed, as Linux's `copy_strings` puts them. `/proc/<pid>/cmdline`
    /// and `environ` read this memory, so they show the same bytes. The
    /// sizes above count the `str`, which is never shorter than its bytes.
    fn push_str(&mut self, s: &str) {
        self.push_slice(b"\0");
        self.push_slice(&kernel_hal::user_path::path_to_bytes(s));
    }

    /// Overwrite already-pushed bytes at absolute user address `addr`.
    ///
    /// Used by the FreeBSD stack builder to back-patch the `ps_strings` block
    /// (pushed high, before the argv/envp arrays exist) once the addresses of
    /// those arrays are known. `addr` must lie within the region already
    /// written (`[sp, stack_top)`).
    #[allow(dead_code)]
    fn write_at(&mut self, addr: usize, bytes: &[u8]) {
        debug_assert!(addr >= self.sp && addr + bytes.len() <= self.stack_top);
        let off = self.data.len() - (self.stack_top - addr);
        self.data[off..off + bytes.len()].copy_from_slice(bytes);
    }
}

/// FreeBSD auxiliary-vector types (`sys/sys/elf_common.h`). Only the entries a
/// FreeBSD `crt1`/libc reads to reach `main` are defined; the low ones
/// (`AT_PHDR`..`AT_ENTRY`) share their numbers with Linux, the rest are
/// FreeBSD-specific.
#[cfg(target_arch = "x86_64")]
mod fbsd_at {
    pub const AT_PHDR: usize = 3;
    pub const AT_PHENT: usize = 4;
    pub const AT_PHNUM: usize = 5;
    pub const AT_PAGESZ: usize = 6;
    pub const AT_BASE: usize = 7;
    pub const AT_ENTRY: usize = 9;
    pub const AT_EXECPATH: usize = 15;
    pub const AT_CANARY: usize = 16;
    pub const AT_CANARYLEN: usize = 17;
    pub const AT_OSRELDATE: usize = 18;
    pub const AT_NCPUS: usize = 19;
    pub const AT_PAGESIZES: usize = 20;
    pub const AT_PAGESIZESLEN: usize = 21;
    pub const AT_STACKPROT: usize = 23;
    pub const AT_EHDRFLAGS: usize = 24;
    pub const AT_HWCAP: usize = 25;
    pub const AT_PS_STRINGS: usize = 32;
    pub const AT_USRSTACKBASE: usize = 35;
    pub const AT_USRSTACKLIM: usize = 36;
    pub const AT_NULL: usize = 0;
}

/// The machine/process values the FreeBSD auxiliary vector carries that the ELF
/// loader computes per image (program headers, entry, interpreter base) plus
/// the few static ones (`__FreeBSD_version`, CPU count).
#[cfg(target_arch = "x86_64")]
pub struct FreebsdAuxv {
    /// `AT_PHDR`: user address of the program-header table.
    pub phdr: usize,
    /// `AT_PHENT`: size of one program-header entry.
    pub phent: usize,
    /// `AT_PHNUM`: number of program-header entries.
    pub phnum: usize,
    /// `AT_BASE`: interpreter load base (0 for a static binary).
    pub base: usize,
    /// `AT_ENTRY`: the program's own entry point.
    pub entry: usize,
    /// `AT_PAGESZ`: page size in bytes.
    pub pagesz: usize,
    /// `AT_EHDRFLAGS`: `e_flags` from the ELF header.
    pub ehdrflags: usize,
    /// `AT_OSRELDATE`: `__FreeBSD_version` we advertise.
    pub osreldate: usize,
    /// `AT_NCPUS`: number of CPUs.
    pub ncpus: usize,
    /// `AT_EXECPATH`: path the program was executed as.
    pub execpath: String,
}

#[cfg(target_arch = "x86_64")]
impl ProcInitInfo {
    /// Build a FreeBSD/amd64 initial stack and return the [`Stack`] image.
    ///
    /// The layout mirrors what FreeBSD's `exec_copyout_strings` produces
    /// (`sys/kern/kern_exec.c`): from the top down — the `ps_strings` block, the
    /// SSP canary, the `execpath` string, the page-size array, the environment
    /// and argument strings, then the `argc / argv[] / NULL / envp[] / NULL /
    /// auxv[]` table. `argc` ends up at the lowest written address, which is the
    /// value the caller loads into both `%rdi` and (aligned) `%rsp`.
    ///
    /// `ps_strings` is pushed first (highest address) but its `argv`/`envp`
    /// pointers are only known after the table is laid out, so it is back-patched
    /// via [`Stack::write_at`].
    pub fn push_at_freebsd(&self, stack_top: usize, aux: &FreebsdAuxv) -> Stack {
        use fbsd_at::*;
        // Size the buffer to the exact image (see push_at). ps_strings(32) +
        // canary(16) + pagesizes(8) + strings + a 19-entry auxv + tables.
        let table_entries = 1 + self.args.len() + 1 + self.envs.len() + 1 + 19 * 2 + 2;
        let strings: usize = aux.execpath.len()
            + 1
            + self.args.iter().map(|s| s.len() + 1).sum::<usize>()
            + self.envs.iter().map(|s| s.len() + 1).sum::<usize>();
        let needed = 32 + 16 + 8 + strings + table_entries * 8 + 32;
        let mut w = Stack::new(stack_top, needed.max(0x4000));

        // 1. ps_strings placeholder (32 bytes: argvstr, nargv, envstr, nenv).
        w.push_slice(&[0u8; 32]);
        let ps_strings_ptr = w.sp;

        // 2. SSP canary (16 random bytes).
        let mut canary = [0u8; 16];
        kernel_hal::rand::fill_random(&mut canary);
        w.push_slice(&canary);
        let canary_ptr = w.sp;

        // 3. execpath string.
        w.push_str(&aux.execpath);
        let execpath_ptr = w.sp;

        // 4. page-size array (a single entry: the base page size).
        w.push_slice(&[aux.pagesz as u64]);
        let pagesizes_ptr = w.sp;

        // 5. environment strings, then argument strings.
        let env_ptrs: Vec<usize> = self
            .envs
            .iter()
            .map(|e| {
                w.push_str(e);
                w.sp
            })
            .collect();
        let arg_ptrs: Vec<usize> = self
            .args
            .iter()
            .map(|a| {
                w.push_str(a);
                w.sp
            })
            .collect();

        // 6. The pointer/aux table. AT_PS_STRINGS is already known; AT_ARGV /
        //    AT_ENVV are deliberately omitted (FreeBSD csu reads argc/argv/envp
        //    straight off the stack), which avoids needing post-table addresses
        //    here.
        let mut table: Vec<usize> = Vec::new();
        table.push(self.args.len()); // argc
        table.extend_from_slice(&arg_ptrs);
        table.push(0); // argv NULL
        table.extend_from_slice(&env_ptrs);
        table.push(0); // envp NULL

        let auxv: [(usize, usize); 19] = [
            (AT_EXECPATH, execpath_ptr),
            (AT_PHDR, aux.phdr),
            (AT_PHENT, aux.phent),
            (AT_PHNUM, aux.phnum),
            (AT_BASE, aux.base),
            (AT_ENTRY, aux.entry),
            (AT_PAGESZ, aux.pagesz),
            (AT_OSRELDATE, aux.osreldate),
            (AT_NCPUS, aux.ncpus),
            (AT_CANARY, canary_ptr),
            (AT_CANARYLEN, canary.len()),
            (AT_PAGESIZES, pagesizes_ptr),
            (AT_PAGESIZESLEN, core::mem::size_of::<u64>()),
            (AT_STACKPROT, 0b11), // PROT_READ | PROT_WRITE
            (AT_EHDRFLAGS, aux.ehdrflags),
            (AT_HWCAP, 0),
            (AT_PS_STRINGS, ps_strings_ptr),
            (AT_USRSTACKBASE, stack_top),
            (AT_USRSTACKLIM, 8 * 1024 * 1024),
        ];
        for (ty, val) in auxv {
            table.push(ty);
            table.push(val);
        }
        table.push(AT_NULL);
        table.push(0);

        // 16-byte-align the final argc address, matching push_at().
        let mut sp = w.sp & !0x7;
        let table_size = table.len() * 8;
        if !(sp - table_size).is_multiple_of(16) {
            sp -= 8;
        }
        w.sp = sp;
        w.push_usize_slice(&table);
        let argc_addr = w.sp;

        // 7. Back-patch ps_strings now that the argv/envp arrays have addresses.
        let argv_addr = (argc_addr + 8) as u64;
        // argc(1) + argv[argc] + argv NULL(1), each 8 bytes, lands at envp[0].
        let envp_addr = (argc_addr + 8 * (1 + self.args.len() + 1)) as u64;
        let mut ps = [0u8; 32];
        ps[0..8].copy_from_slice(&argv_addr.to_le_bytes());
        ps[8..12].copy_from_slice(&(self.args.len() as u32).to_le_bytes());
        ps[16..24].copy_from_slice(&envp_addr.to_le_bytes());
        ps[24..28].copy_from_slice(&(self.envs.len() as u32).to_le_bytes());
        w.write_at(ps_strings_ptr, &ps);

        w
    }
}

impl Deref for Stack {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        let offset = self.data.len() - (self.stack_top - self.sp);
        &self.data[offset..]
    }
}

pub const AT_PHDR: u8 = 3;
pub const AT_PHENT: u8 = 4;
pub const AT_PHNUM: u8 = 5;
pub const AT_PAGESZ: u8 = 6;
pub const AT_BASE: u8 = 7;
pub const AT_ENTRY: u8 = 9;
pub const AT_UID: u8 = 11;
pub const AT_EUID: u8 = 12;
pub const AT_GID: u8 = 13;
pub const AT_EGID: u8 = 14;
pub const AT_SECURE: u8 = 23;
pub const AT_PLATFORM: u8 = 15;
pub const AT_CLKTCK: u8 = 17;
pub const AT_RANDOM: u8 = 25;
/// The tick `times(2)` and `/proc` count in (`AT_CLKTCK`, `sysconf(_SC_CLK_TCK)`).
pub const USER_HZ: usize = 100;

/// Linux's `ELF_PLATFORM` for a process whose words are `word` bytes wide:
/// what `AT_PLATFORM` points at, or `None` where Linux passes no such entry.
pub fn elf_platform(word: usize) -> Option<&'static str> {
    if cfg!(target_arch = "x86_64") {
        Some(if word == 4 { "i686" } else { "x86_64" })
    } else if cfg!(target_arch = "aarch64") {
        Some(if word == 4 { "v8l" } else { "aarch64" })
    } else {
        None
    }
}
pub const AT_EXECFN: u8 = 31;
/// The smallest signal frame this kernel delivers, in bytes: what
/// `sysconf(_SC_MINSIGSTKSZ)` reports and four times of which is
/// `sysconf(_SC_SIGSTKSZ)`.
///
/// Linux has supplied it on x86 since 5.14, and glibc (2.34 and later) on x86
/// cannot do without it: there `CONSTANT_MINSIGSTKSZ` is 0, ld.so has already
/// worked out its own estimate from `CPUID` while relocating itself, and
/// `_dl_parse_auxv` then overwrites that estimate with whatever the aux vector
/// says -- 0 when the entry is missing. The first `sysconf(_SC_SIGSTKSZ)`
/// after that, which a `SIGSTKSZ` compiled with `_DYNAMIC_STACK_SIZE_SOURCE`
/// is, dies with `Fatal glibc error: ... sysconf_sigstksz: assertion failed:
/// minsigstacksize != 0`. That is how `cargo build` lost the `stylo` build
/// script; gVisor and WSL1 hit the same assertion before they passed it.
///
/// The value is [`crate::signal::MIN_SIGSTACK_SIZE`], the size `sigaltstack`
/// itself insists on, so the two answers to "how small may a signal stack
/// be" agree, and it is larger than the frame we push (no FPU state goes in
/// it, see `ucontext::MachineContext::fpstate`).
///
/// Only x86 passes it, which is where glibc needs it, so the two
/// `map.insert` sites in [`crate::loader`] are `cfg(target_arch =
/// "x86_64")` --- and on every other architecture nothing reads this, which
/// `deny(warnings)` turns into a build failure. The number itself is not
/// architecture-specific (it is 51 in `uapi/linux/auxvec.h` for everyone), so
/// the constant stays and says so, the way `write_at` above does.
#[allow(dead_code)]
pub const AT_MINSIGSTKSZ: u8 = 51;

/// The identity block of the aux vector: who the kernel says this process is,
/// and whether the `execve` that started it raised its privileges.
///
/// Every C library reads these five before `main` and decides from them
/// whether the environment it was handed can be trusted. glibc sets
/// `__libc_enable_secure` from `AT_SECURE` alone; musl computes `libc.secure`
/// as "the four identity entries are not all there, **or** `AT_UID != AT_EUID`,
/// **or** `AT_GID != AT_EGID`, **or** `AT_SECURE != 0`"; GLib's
/// `g_check_setuid()` follows glibc. Secure mode is what makes the dynamic
/// loader drop `LD_PRELOAD`, `LD_LIBRARY_PATH`, `LD_AUDIT`, `GCONV_PATH` and
/// the `MALLOC_*` hooks -- every knob that names a file the caller chose and
/// the privileged image then runs.
///
/// So the block has to be the truth in both directions. Claiming privilege
/// that was not granted puts every ordinary process in secure mode (which is
/// how `waybar` died: GLib refuses to autolaunch a D-Bus session bus under
/// `AT_SECURE`). Claiming safety that is not there hands a set-user-ID image
/// the caller's `LD_PRELOAD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AuxIdentity {
    /// Real user id (`AT_UID`).
    pub uid: u32,
    /// Effective user id (`AT_EUID`), after any set-user-ID bit on the image.
    pub euid: u32,
    /// Real group id (`AT_GID`).
    pub gid: u32,
    /// Effective group id (`AT_EGID`), after any set-group-ID bit.
    pub egid: u32,
    /// Linux's `bprm->secureexec` (`AT_SECURE`), as computed by
    /// `cap_bprm_creds_from_file()` once the ids above are final.
    pub secure: bool,
}

impl AuxIdentity {
    /// Write the five entries into an aux vector under construction.
    ///
    /// One rule, asked by every path that builds a stack, because the answer
    /// has to agree with itself: a C library that finds `AT_EUID == AT_UID`
    /// next to `AT_SECURE == 1` believes the second, and one that finds them
    /// different next to `AT_SECURE == 0` believes the first.
    pub fn insert_into(&self, auxv: &mut BTreeMap<u8, usize>) {
        auxv.insert(AT_UID, self.uid as usize);
        auxv.insert(AT_EUID, self.euid as usize);
        auxv.insert(AT_GID, self.gid as usize);
        auxv.insert(AT_EGID, self.egid as usize);
        auxv.insert(AT_SECURE, self.secure as usize);
    }
}

#[cfg(test)]
mod initial_stack_tests {
    //! The image `push_at` builds is the very first thing a new process sees:
    //! `_start` reads `argc` off the stack pointer it was given and walks
    //! forward from there. Everything here is arithmetic over one buffer, so
    //! it can be checked exactly -- and it has to be, because the failure mode
    //! is a program that dies in libc before `main`, with nothing in the log
    //! pointing back here.

    use super::*;
    use alloc::string::ToString;
    use alloc::vec;

    /// Somewhere plausible and 16-byte aligned, like the real stack top.
    const TOP: usize = 0x7fff_ffff_f000;

    /// A decoded initial stack, addressed the way the new process will.
    struct Image {
        bytes: Vec<u8>,
        sp: usize,
    }

    impl Image {
        fn of(args: &[&str], envs: &[&str], auxv: BTreeMap<u8, usize>) -> Image {
            let info = ProcInitInfo {
                args: args.iter().map(|s| s.to_string()).collect(),
                envs: envs.iter().map(|s| s.to_string()).collect(),
                auxv,
            };
            let stack = info.push_at(TOP);
            let bytes = stack.to_vec();
            Image {
                sp: TOP - bytes.len(),
                bytes,
            }
        }

        /// The machine word at address `addr`.
        fn word(&self, addr: usize) -> usize {
            let off = addr - self.sp;
            let mut w = [0u8; 8];
            w.copy_from_slice(&self.bytes[off..off + 8]);
            usize::from_ne_bytes(w)
        }

        /// The NUL-terminated string at address `addr`.
        fn cstr(&self, addr: usize) -> String {
            let off = addr - self.sp;
            let end = self.bytes[off..]
                .iter()
                .position(|&b| b == 0)
                .expect("a string on the stack must be NUL-terminated")
                + off;
            String::from_utf8_lossy(&self.bytes[off..end]).into_owned()
        }

        fn in_bounds(&self, addr: usize, len: usize) -> bool {
            addr >= self.sp && addr + len <= TOP
        }

        /// The `len` raw bytes at address `addr`, which is how a C library
        /// reads `AT_RANDOM`.
        fn bytes_at(&self, addr: usize, len: usize) -> Vec<u8> {
            let off = addr - self.sp;
            self.bytes[off..off + len].to_vec()
        }

        /// `argc`, then the argv strings, the envp strings, and the auxv pairs
        /// -- read exactly as `_start` walks them.
        fn decode(&self) -> (usize, Vec<String>, Vec<String>, Vec<(usize, usize)>) {
            let argc = self.word(self.sp);
            let mut at = self.sp + 8;
            let mut args = Vec::new();
            for _ in 0..argc {
                args.push(self.cstr(self.word(at)));
                at += 8;
            }
            assert_eq!(self.word(at), 0, "argv is not NULL-terminated");
            at += 8;
            let mut envs = Vec::new();
            while self.word(at) != 0 {
                envs.push(self.cstr(self.word(at)));
                at += 8;
            }
            at += 8;
            let mut auxv = Vec::new();
            loop {
                let (k, v) = (self.word(at), self.word(at + 8));
                at += 16;
                if k == 0 {
                    break;
                }
                auxv.push((k, v));
            }
            (argc, args, envs, auxv)
        }
    }

    fn auxv_of(pairs: &[(u8, usize)]) -> BTreeMap<u8, usize> {
        pairs.iter().copied().collect()
    }

    #[test]
    fn the_auxiliary_vector_is_kept_as_it_was_written() {
        // `/proc/<pid>/auxv` reads the kernel's copy, `mm->saved_auxv`:
        // the very words on the stack, the `AT_NULL` pair included.
        let info = ProcInitInfo {
            args: vec!["/bin/true".to_string()],
            envs: vec!["A=1".to_string()],
            auxv: auxv_of(&[(AT_PAGESZ as u8, 4096), (AT_UID as u8, 1000)]),
        };
        let stack = info.push_at(TOP);
        let img = Image {
            sp: TOP - stack.len(),
            bytes: stack.to_vec(),
        };
        let (_, _, _, pairs) = img.decode();
        let mut words: Vec<usize> = pairs.iter().flat_map(|&(k, v)| [k, v]).collect();
        words.extend([0, 0]);
        assert_eq!(
            words.len(),
            2 * (5 + elf_platform(8).is_some() as usize) + 2,
            "two handed in, AT_RANDOM, AT_EXECFN, AT_CLKTCK, AT_PLATFORM"
        );
        assert_eq!(stack.auxv(), &words[..]);
    }

    #[test]
    fn a_process_reads_back_its_own_arguments_and_environment() {
        let img = Image::of(
            &["/bin/sh", "-c", "echo hola"],
            &["PATH=/usr/bin", "HOME=/root"],
            auxv_of(&[(AT_PAGESZ as u8, 4096)]),
        );
        let (argc, args, envs, _) = img.decode();
        assert_eq!(argc, 3);
        assert_eq!(args, vec!["/bin/sh", "-c", "echo hola"]);
        assert_eq!(envs, vec!["PATH=/usr/bin", "HOME=/root"]);
    }

    /// An argument that was not UTF-8 reaches the new program as the bytes
    /// its parent passed (`copy_strings`), not as the escapes the kernel
    /// carried it in, and `/proc/<pid>/cmdline` reads the same bytes.
    #[test]
    fn an_argument_that_is_not_utf8_is_the_bytes_it_was() {
        let arg = kernel_hal::user_path::bytes_to_path(b"caf\xe9").into_owned();
        let env = kernel_hal::user_path::bytes_to_path(b"X=\xff").into_owned();
        let info = ProcInitInfo {
            args: vec!["/bin/true".to_string(), arg],
            envs: vec![env],
            auxv: auxv_of(&[(AT_PAGESZ as u8, 4096)]),
        };
        let stack = info.push_at(TOP);
        let img = Image {
            sp: TOP - stack.len(),
            bytes: stack.to_vec(),
        };
        let area = stack.arg_area().unwrap();
        assert_eq!(
            img.bytes_at(area.arg_start, area.arg_end - area.arg_start),
            b"/bin/true\0caf\xe9\0"
        );
        assert_eq!(
            img.bytes_at(area.env_start, area.env_end - area.env_start),
            b"X=\xff\0"
        );
    }

    #[test]
    fn the_strings_read_upwards_in_order_and_the_area_says_where() {
        // Linux's layout, which `/proc/<pid>/cmdline` and `setproctitle`
        // both count on: `argv[0]` lowest, each string right after the one
        // before, and the environment right after the last argument.
        let info = ProcInitInfo {
            args: vec!["/bin/sh".to_string(), "-c".to_string(), "ls".to_string()],
            envs: vec!["A=1".to_string(), "BB=22".to_string()],
            auxv: auxv_of(&[(AT_PAGESZ as u8, 4096)]),
        };
        let stack = info.push_at(TOP);
        let img = Image {
            sp: TOP - stack.len(),
            bytes: stack.to_vec(),
        };
        let area = stack
            .arg_area()
            .expect("push_at says where the strings are");
        assert_eq!(
            img.bytes_at(area.arg_start, area.arg_end - area.arg_start),
            b"/bin/sh\0-c\0ls\0"
        );
        assert_eq!(area.env_start, area.arg_end);
        assert_eq!(
            img.bytes_at(area.env_start, area.env_end - area.env_start),
            b"A=1\0BB=22\0"
        );
        let argv = img.sp + 8;
        let envp = argv + 4 * 8;
        assert_eq!(
            [img.word(argv), img.word(argv + 8), img.word(argv + 16)],
            [area.arg_start, area.arg_start + 8, area.arg_start + 11]
        );
        assert_eq!(
            [img.word(envp), img.word(envp + 8)],
            [area.env_start, area.env_start + 4]
        );
        assert!(area.env_end <= TOP);
    }

    #[test]
    fn the_stack_pointer_is_sixteen_byte_aligned_whatever_is_on_it() {
        // The x86-64 ABI requires `rsp % 16 == 0` at `_start`, and libc's
        // early code uses SSE: a misaligned stack is a #GP inside the dynamic
        // loader before a single line of the program runs. The padding that
        // guarantees it depends on how many pointers and how many string
        // bytes there are, so walk both parities of each.
        for nargs in 0..6usize {
            for nenvs in 0..6usize {
                for pad in 0..3usize {
                    let args: Vec<String> = (0..nargs).map(|i| "a".repeat(i + pad + 1)).collect();
                    let envs: Vec<String> = (0..nenvs)
                        .map(|i| "E=".to_string() + &"e".repeat(i))
                        .collect();
                    let info = ProcInitInfo {
                        args: args.clone(),
                        envs,
                        auxv: auxv_of(&[(AT_PAGESZ as u8, 4096), (AT_BASE as u8, 0x1000)]),
                    };
                    let stack = info.push_at(TOP);
                    let sp = TOP - stack.len();
                    assert!(
                        sp.is_multiple_of(16),
                        "sp {:#x} is not 16-byte aligned for {} args and {} envs",
                        sp,
                        nargs,
                        nenvs
                    );
                }
            }
        }
    }

    #[test]
    fn the_pointers_point_inside_the_image_at_the_strings_themselves() {
        // A pointer past the end of what was copied into the stack VMO reads
        // as zero in the new process, so `argv[0]` becomes the empty string
        // and everything that logs a program name goes blank.
        let img = Image::of(
            &["/usr/bin/env", "sh"],
            &["LANG=C"],
            auxv_of(&[(AT_ENTRY as u8, 0x400000)]),
        );
        let argc = img.word(img.sp);
        for i in 0..argc {
            let p = img.word(img.sp + 8 + i * 8);
            assert!(img.in_bounds(p, 1), "argv[{}] points outside the image", i);
        }
        let (_, args, envs, _) = img.decode();
        assert_eq!(args[0], "/usr/bin/env");
        assert_eq!(envs[0], "LANG=C");
    }

    #[test]
    fn the_auxiliary_vector_carries_what_the_loader_put_there_and_ends_in_at_null() {
        // libc reads AT_PHDR/AT_PHNUM to find the program headers and
        // AT_PAGESZ for every mmap it rounds; a missing entry reads as zero
        // and the process divides by it.
        let img = Image::of(
            &["/bin/true"],
            &[],
            auxv_of(&[
                (AT_PHDR as u8, 0x400040),
                (AT_PHNUM as u8, 11),
                (AT_PAGESZ as u8, 4096),
                (AT_ENTRY as u8, 0x401000),
            ]),
        );
        let (_, _, _, auxv) = img.decode();
        for (key, want) in [
            (AT_PHDR, 0x400040usize),
            (AT_PHNUM, 11),
            (AT_PAGESZ, 4096),
            (AT_ENTRY, 0x401000),
        ] {
            let got = auxv.iter().find(|(k, _)| *k == key as usize);
            assert_eq!(got.map(|(_, v)| *v), Some(want), "auxv[{}] is wrong", key);
        }
    }

    #[test]
    fn at_random_points_at_sixteen_readable_bytes() {
        // Every glibc and musl start-up reads 16 bytes through this pointer
        // to seed the stack canary. Pointing it anywhere else is a read of
        // whatever happens to be there, or a fault.
        let img = Image::of(&["/bin/true"], &[], BTreeMap::new());
        let (_, _, _, auxv) = img.decode();
        let random = auxv
            .iter()
            .find(|(k, _)| *k == AT_RANDOM as usize)
            .expect("AT_RANDOM must always be supplied")
            .1;
        assert!(
            img.in_bounds(random, 16),
            "AT_RANDOM points at {:#x}, outside the image",
            random
        );
    }

    /// The bytes themselves, which are the canary.
    ///
    /// They were `[0u8; 16]` with a `// TODO: use real random`, so glibc's
    /// `_dl_setup_stack_chk_guard` derived the same canary and the same pointer
    /// guard in every process and on every boot. A stack overflow only had to
    /// write zeros over the canary to pass the check.
    #[test]
    fn at_random_is_not_sixteen_zeros() {
        let img = Image::of(&["/bin/true"], &[], BTreeMap::new());
        let (_, _, _, auxv) = img.decode();
        let at = auxv
            .iter()
            .find(|(k, _)| *k == AT_RANDOM as usize)
            .expect("AT_RANDOM must always be supplied")
            .1;
        let bytes = img.bytes_at(at, 16);
        assert_ne!(
            bytes,
            alloc::vec![0u8; 16],
            "the stack canary is a compile-time constant"
        );
    }

    /// And a different one per process, which is the other half of the point:
    /// a canary shared between two processes is a canary one of them can read
    /// out of its own stack and use against the other.
    #[test]
    fn two_processes_do_not_get_the_same_canary() {
        let at_random_of = |img: &Image| {
            let (_, _, _, auxv) = img.decode();
            let at = auxv
                .iter()
                .find(|(k, _)| *k == AT_RANDOM as usize)
                .unwrap()
                .1;
            img.bytes_at(at, 16)
        };
        let first = Image::of(&["/bin/true"], &[], BTreeMap::new());
        let second = Image::of(&["/bin/true"], &[], BTreeMap::new());
        assert_ne!(at_random_of(&first), at_random_of(&second));
    }

    #[test]
    fn at_execfn_names_the_program() {
        // `AT_EXECFN` is what `/proc/self/comm` and every crash reporter
        // falls back to, and it is a separate copy from `argv[0]` -- a
        // program is free to rewrite its own `argv`.
        let img = Image::of(
            &["/usr/bin/gzdoom", "-iwad", "freedoom1.wad"],
            &[],
            BTreeMap::new(),
        );
        let (_, _, _, auxv) = img.decode();
        let execfn = auxv
            .iter()
            .find(|(k, _)| *k == AT_EXECFN as usize)
            .expect("AT_EXECFN must always be supplied")
            .1;
        assert_eq!(img.cstr(execfn), "/usr/bin/gzdoom");
    }

    /// gVisor `ExecTest.ExecFn`: `AT_EXECFN` is the pathname `execve` was
    /// given (`bprm->exec`), not `argv[0]`. For a `#!` script the loader
    /// hands the interpreter's stack an `argv` that starts with the
    /// interpreter, and the script, as the caller named it, is what
    /// `AT_EXECFN` must still say.
    #[test]
    fn at_execfn_is_the_file_execve_was_given_not_argv0() {
        let info = ProcInitInfo {
            args: ["/tmp/link", "PrintExecFn", "./script"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            envs: Vec::new(),
            auxv: BTreeMap::new(),
        };
        let stack = info.push_at_execfn(TOP, "./script");
        let bytes = stack.to_vec();
        let img = Image {
            sp: TOP - bytes.len(),
            bytes,
        };
        let (_, args, _, auxv) = img.decode();
        let execfn = auxv
            .iter()
            .find(|(k, _)| *k == AT_EXECFN as usize)
            .unwrap()
            .1;
        assert_eq!(img.cstr(execfn), "./script");
        assert_eq!(args[0], "/tmp/link", "argv is left as the loader built it");
    }

    #[test]
    fn a_huge_argument_list_does_not_overrun_the_image_buffer() {
        // `rm dir/*` on a directory with thousands of files expands to
        // thousands of argv entries. The buffer used to be a fixed 16 KiB and
        // the copy asserts on overrun -- so an ordinary shell command panicked
        // the kernel. The size has to be computed from the actual contents.
        let args: Vec<String> = (0..4000)
            .map(|i| alloc::format!("/tmp/dir/file{:06}", i))
            .collect();
        let envs: Vec<String> = (0..200)
            .map(|i| alloc::format!("VAR{}={}", i, "v".repeat(80)))
            .collect();
        let info = ProcInitInfo {
            args: args.clone(),
            envs: envs.clone(),
            auxv: auxv_of(&[(AT_PAGESZ as u8, 4096)]),
        };
        let stack = info.push_at(TOP);
        let img = Image {
            sp: TOP - stack.len(),
            bytes: stack.to_vec(),
        };
        let (argc, got_args, got_envs, _) = img.decode();
        assert_eq!(argc, 4000);
        assert_eq!(got_args.len(), 4000);
        assert_eq!(got_args[0], args[0]);
        assert_eq!(got_args[3999], args[3999]);
        assert_eq!(got_envs.len(), 200);
        assert!(img.sp.is_multiple_of(16));
    }

    #[test]
    fn an_empty_argument_list_builds_a_stack_instead_of_panicking() {
        // `sys_execve` refuses this before it gets here, but `push_at` is a
        // public function and indexing `args[0]` on an empty vector is a
        // kernel panic rather than an error.
        let img = Image::of(&[], &["PATH=/bin"], BTreeMap::new());
        let (argc, args, envs, _) = img.decode();
        assert_eq!(argc, 0);
        assert!(args.is_empty());
        assert_eq!(envs, vec!["PATH=/bin"]);
        assert!(img.sp.is_multiple_of(16));
    }

    #[test]
    fn an_empty_environment_is_still_null_terminated() {
        // `envp` with no entries is just the NULL, and a missing one sends
        // every `getenv` walking off the end of the stack.
        let img = Image::of(&["/bin/true"], &[], BTreeMap::new());
        let (argc, _, envs, auxv) = img.decode();
        assert_eq!(argc, 1);
        assert!(envs.is_empty());
        assert!(!auxv.is_empty(), "the auxv follows the envp NULL");
    }

    #[test]
    fn arguments_holding_spaces_and_empty_strings_survive_intact() {
        // `sh -c "echo a b"` passes one argument with spaces in it, and an
        // empty argument is legal too; both are just NUL-terminated strings.
        let img = Image::of(&["/bin/sh", "-c", "echo a  b", ""], &[], BTreeMap::new());
        let (argc, args, _, _) = img.decode();
        assert_eq!(argc, 4);
        assert_eq!(args[2], "echo a  b");
        assert_eq!(args[3], "", "an empty argument was dropped");
    }

    // --- The identity block -------------------------------------------------
    //
    // Five entries that no program reads on purpose and every C library reads
    // before `main`. They are the kernel's answer to "who am I, and can I
    // trust what I was handed", and a wrong answer is not a crash: it is a
    // privileged image quietly honouring the caller's `LD_PRELOAD`, or an
    // ordinary one quietly refusing to autolaunch a session bus.

    /// The identity block out of a decoded image, as (uid, euid, gid, egid,
    /// secure) -- panicking if any of the five is missing, because absent is
    /// itself an answer to a C library and never the one we mean.
    fn identity_of(img: &Image) -> (usize, usize, usize, usize, usize) {
        let (_, _, _, auxv) = img.decode();
        let get = |key: u8| {
            auxv.iter()
                .find(|(k, _)| *k == key as usize)
                .map(|(_, v)| *v)
                .unwrap_or_else(|| panic!("the aux vector has no entry {}", key))
        };
        (
            get(AT_UID),
            get(AT_EUID),
            get(AT_GID),
            get(AT_EGID),
            get(AT_SECURE),
        )
    }

    fn image_for(id: AuxIdentity) -> Image {
        let mut auxv = auxv_of(&[(AT_PAGESZ, 4096)]);
        id.insert_into(&mut auxv);
        Image::of(&["/bin/sh"], &["PATH=/bin"], auxv)
    }

    #[test]
    fn the_identity_block_reaches_the_new_programs_stack() {
        let img = image_for(AuxIdentity {
            uid: 1000,
            euid: 0,
            gid: 1001,
            egid: 0,
            secure: true,
        });
        assert_eq!(identity_of(&img), (1000, 0, 1001, 0, 1));
    }

    #[test]
    fn at_uid_is_the_real_id_and_at_euid_the_effective_one() {
        // The one mistake that cannot be caught downstream: swap these two
        // and musl's own rule ("ruid != euid means secure") still fires, so
        // the program looks right while being told the opposite of the truth
        // about which id its file accesses will be checked against.
        let img = image_for(AuxIdentity {
            uid: 1000,
            euid: 0,
            gid: 1001,
            egid: 2,
            secure: true,
        });
        let (uid, euid, gid, egid, _) = identity_of(&img);
        assert_eq!(uid, 1000, "AT_UID is the REAL user id");
        assert_eq!(euid, 0, "AT_EUID is the EFFECTIVE user id");
        assert_eq!(gid, 1001, "AT_GID is the REAL group id");
        assert_eq!(egid, 2, "AT_EGID is the EFFECTIVE group id");
    }

    #[test]
    fn at_secure_is_the_zero_or_one_the_c_library_tests() {
        // glibc: `__libc_enable_secure = av->a_un.a_val != 0`. A bool written
        // as anything but 0 and 1 would still work there and still be wrong,
        // so pin the value rather than its truthiness.
        let safe = image_for(AuxIdentity::default());
        assert_eq!(identity_of(&safe).4, 0);
        let secure = image_for(AuxIdentity {
            secure: true,
            ..Default::default()
        });
        assert_eq!(identity_of(&secure).4, 1);
    }

    #[test]
    fn a_default_identity_is_root_and_not_secure() {
        // What a process the kernel starts by itself gets, and what every
        // process on this machine has got until now. Pinned so the change
        // that gives the block real values cannot quietly move the boot case
        // with it.
        let img = image_for(AuxIdentity::default());
        assert_eq!(identity_of(&img), (0, 0, 0, 0, 0));
    }

    #[test]
    fn the_block_replaces_whatever_was_there_before() {
        // The aux vector is built by accumulation, and the identity block is
        // written into a map that other code has already touched. A block
        // that merged instead of replacing would leave a stale AT_SECURE next
        // to fresh ids -- the exact disagreement that makes a C library pick
        // the wrong one of the two.
        let mut auxv = auxv_of(&[(AT_PAGESZ, 4096)]);
        AuxIdentity {
            uid: 7,
            euid: 7,
            gid: 7,
            egid: 7,
            secure: true,
        }
        .insert_into(&mut auxv);
        AuxIdentity::default().insert_into(&mut auxv);
        let img = Image::of(&["/bin/sh"], &[], auxv);
        assert_eq!(identity_of(&img), (0, 0, 0, 0, 0));
    }

    #[test]
    fn the_platform_and_the_clock_tick_are_in_the_aux_vector() {
        // gVisor ProcSelfAuxv.EntryPresence/Platform: glibc's loader reads
        // AT_PLATFORM for `$PLATFORM`, and `sysconf(_SC_CLK_TCK)` is AT_CLKTCK.
        let img = Image::of(&["/bin/sh"], &[], auxv_of(&[(AT_PAGESZ, 4096)]));
        let (_, _, _, auxv) = img.decode();
        let value = |key: u8| auxv.iter().find(|(k, _)| *k == key as usize).map(|e| e.1);
        assert_eq!(value(AT_CLKTCK), Some(100));
        match elf_platform(8) {
            Some(name) => assert_eq!(img.cstr(value(AT_PLATFORM).expect("AT_PLATFORM")), name),
            None => assert_eq!(value(AT_PLATFORM), None),
        }
    }

    #[test]
    fn the_identity_block_does_not_displace_the_rest_of_the_aux_vector() {
        // Five more entries is five more pairs of words between the envp NULL
        // and the AT_NULL terminator, and `push_at` sizes its buffer up
        // front. AT_RANDOM and AT_EXECFN are pushed last, after the caller's
        // map, so they are the ones a miscount would truncate.
        let img = image_for(AuxIdentity {
            uid: 1000,
            euid: 0,
            gid: 1000,
            egid: 0,
            secure: true,
        });
        let (_, _, _, auxv) = img.decode();
        for key in [AT_PAGESZ, AT_RANDOM, AT_EXECFN] {
            assert!(
                auxv.iter().any(|(k, _)| *k == key as usize),
                "entry {} was lost",
                key
            );
        }
        let random = auxv
            .iter()
            .find(|(k, _)| *k == AT_RANDOM as usize)
            .expect("AT_RANDOM")
            .1;
        assert!(
            img.in_bounds(random, 16),
            "AT_RANDOM points at {:#x}, outside the image",
            random
        );
    }

    #[test]
    fn the_five_types_are_the_ones_linux_uses() {
        // Pinned against the literals from `include/uapi/linux/auxvec.h`, not
        // against each other. A program asks for these by number through
        // `getauxval`, so a wrong number is not a missing value: it is a
        // value delivered under someone else's name.
        assert_eq!(AT_UID, 11);
        assert_eq!(AT_EUID, 12);
        assert_eq!(AT_GID, 13);
        assert_eq!(AT_EGID, 14);
        assert_eq!(AT_SECURE, 23);
    }

    /// The image buffer is sized from the contents, and an auxiliary-vector
    /// entry counts TWICE: the table carries a type and a value for each one.
    ///
    /// The test above measures a huge argv with a single entry in the map,
    /// where counting one word per entry instead of two is swallowed by the
    /// 32 bytes of slack. A real `execve` arrives with the whole block --
    /// `AT_PHDR`, `AT_PHENT`, `AT_PHNUM`, `AT_PAGESZ`, `AT_BASE`, `AT_ENTRY`
    /// and the five identity entries -- and then the buffer is short by the
    /// other half of it, which is the assert in `push_slice_aligned`: the
    /// same kernel panic from an ordinary command that sizing the buffer was
    /// meant to end.
    #[test]
    fn a_huge_argument_list_with_a_full_auxiliary_vector_fits_too() {
        let args: Vec<String> = (0..4000)
            .map(|i| alloc::format!("/tmp/dir/file{:06}", i))
            .collect();
        let info = ProcInitInfo {
            args: args.clone(),
            envs: (0..200)
                .map(|i| alloc::format!("VAR{}={}", i, "v".repeat(80)))
                .collect(),
            auxv: auxv_of(&[
                (AT_PHDR, 0x40_0040),
                (AT_PHENT, 56),
                (AT_PHNUM, 11),
                (AT_PAGESZ, 4096),
                (AT_BASE, 0x1000),
                (AT_ENTRY, 0x40_1000),
                (AT_UID, 0),
                (AT_EUID, 0),
                (AT_GID, 0),
                (AT_EGID, 0),
                (AT_SECURE, 0),
            ]),
        };

        let stack = info.push_at(TOP);

        let img = Image {
            sp: TOP - stack.len(),
            bytes: stack.to_vec(),
        };
        let (argc, got_args, got_envs, auxv) = img.decode();
        assert_eq!(argc, args.len());
        assert_eq!(got_args[args.len() - 1], args[args.len() - 1]);
        assert_eq!(got_envs.len(), 200);
        // The eleven handed in, plus the `AT_RANDOM`, `AT_EXECFN`,
        // `AT_CLKTCK` and `AT_PLATFORM` the builder adds itself.
        assert_eq!(auxv.len(), 14 + elf_platform(8).is_some() as usize);
        assert!(img.sp.is_multiple_of(16));
    }
}

/// The FreeBSD/amd64 initial stack; see the module notes.
#[cfg(all(test, target_arch = "x86_64"))]
mod freebsd_stack_tests {
    //! [`ProcInitInfo::push_at_freebsd`] had no test at all, and it is not a
    //! variant of the Linux builder above: different auxiliary-vector numbers,
    //! an SSP canary FreeBSD's csu reads through `AT_CANARY` instead of through
    //! `AT_RANDOM`, a page-size array, and a `ps_strings` block that is pushed
    //! before the pointer arrays exist and back-patched with their addresses
    //! once they do. That back-patch is the only arithmetic in the tree that
    //! has to name an address inside a table it did not push, so it is the one
    //! most able to be quietly off by one pointer -- and `ps_strings` is what
    //! FreeBSD's `setproctitle`, `ps` and `procstat` read, so wrong addresses
    //! there are read as argv and envp by something outside the process.
    //!
    //! Everything here is arithmetic over one buffer, so it is checked exactly,
    //! the way [`initial_stack_tests`] checks the Linux one.

    use super::*;
    use alloc::string::ToString;
    use alloc::vec;

    /// Somewhere plausible and 16-byte aligned, like the real stack top.
    const TOP: usize = 0x7fff_ffff_f000;

    /// What the loader computes per image, with the values
    /// `LinuxElfLoader::load` passes for a static FreeBSD binary.
    fn an_auxv(execpath: &str) -> FreebsdAuxv {
        FreebsdAuxv {
            phdr: 0x40_0040,
            phent: 56,
            phnum: 11,
            base: 0, // static binary: no interpreter
            entry: 0x40_1000,
            pagesz: 4096,
            ehdrflags: 0,
            osreldate: 1_400_097,
            ncpus: 4,
            execpath: execpath.to_string(),
        }
    }

    /// A decoded FreeBSD initial stack, addressed the way the new process will.
    struct Image {
        bytes: Vec<u8>,
        sp: usize,
    }

    impl Image {
        fn of(args: &[&str], envs: &[&str]) -> Image {
            Image::with(args, envs, &an_auxv("/bin/sh"))
        }

        fn with(args: &[&str], envs: &[&str], aux: &FreebsdAuxv) -> Image {
            let info = ProcInitInfo {
                args: args.iter().map(|s| s.to_string()).collect(),
                envs: envs.iter().map(|s| s.to_string()).collect(),
                // `push_at_freebsd` builds its own auxiliary vector and never
                // reads this one, which is the Linux-numbered map.
                auxv: BTreeMap::new(),
            };
            let bytes = info.push_at_freebsd(TOP, aux).to_vec();
            Image {
                sp: TOP - bytes.len(),
                bytes,
            }
        }

        /// The machine word at address `addr`.
        fn word(&self, addr: usize) -> usize {
            let off = addr - self.sp;
            let mut w = [0u8; 8];
            w.copy_from_slice(&self.bytes[off..off + 8]);
            usize::from_ne_bytes(w)
        }

        /// The NUL-terminated string at address `addr`.
        fn cstr(&self, addr: usize) -> String {
            let off = addr - self.sp;
            let end = self.bytes[off..]
                .iter()
                .position(|&b| b == 0)
                .expect("a string on the stack must be NUL-terminated")
                + off;
            String::from_utf8_lossy(&self.bytes[off..end]).into_owned()
        }

        fn in_bounds(&self, addr: usize, len: usize) -> bool {
            addr >= self.sp && addr + len <= TOP
        }

        fn bytes_at(&self, addr: usize, len: usize) -> Vec<u8> {
            let off = addr - self.sp;
            self.bytes[off..off + len].to_vec()
        }

        /// `argc`, then the argv strings, the envp strings, and the auxiliary
        /// vector -- read exactly as FreeBSD's `_start` walks them.
        fn decode(&self) -> (usize, Vec<String>, Vec<String>, Vec<(usize, usize)>) {
            let argc = self.word(self.sp);
            let mut at = self.sp + 8;
            let mut args = Vec::new();
            for _ in 0..argc {
                args.push(self.cstr(self.word(at)));
                at += 8;
            }
            assert_eq!(self.word(at), 0, "argv is not NULL-terminated");
            at += 8;
            let mut envs = Vec::new();
            while self.word(at) != 0 {
                envs.push(self.cstr(self.word(at)));
                at += 8;
            }
            at += 8;
            let mut auxv = Vec::new();
            loop {
                let (k, v) = (self.word(at), self.word(at + 8));
                at += 16;
                if k == fbsd_at::AT_NULL {
                    break;
                }
                auxv.push((k, v));
            }
            (argc, args, envs, auxv)
        }

        /// The value of one auxiliary-vector entry, by its FreeBSD type.
        fn aux(&self, key: usize) -> Option<usize> {
            let (_, _, _, auxv) = self.decode();
            auxv.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
        }
    }

    #[test]
    fn a_freebsd_process_reads_back_its_own_arguments_and_environment() {
        let img = Image::of(
            &["/bin/sh", "-c", "echo hola"],
            &["PATH=/usr/bin", "HOME=/root"],
        );

        let (argc, args, envs, _) = img.decode();

        assert_eq!(argc, 3);
        assert_eq!(args, vec!["/bin/sh", "-c", "echo hola"]);
        assert_eq!(envs, vec!["PATH=/usr/bin", "HOME=/root"]);
    }

    #[test]
    fn the_freebsd_stack_pointer_is_sixteen_byte_aligned_whatever_is_on_it() {
        // Same requirement as the Linux stack, and the same reason: the amd64
        // ABI wants `rsp % 16 == 0` at `_start`, and FreeBSD's csu is compiled
        // with SSE. The padding that guarantees it depends on how many
        // pointers and how many string bytes there are, so walk both parities
        // of each. The FreeBSD table is nineteen auxv pairs, not the caller's
        // map, so it has its own parity.
        for nargs in 0..6usize {
            for nenvs in 0..6usize {
                for pad in 0..3usize {
                    let args: Vec<String> = (0..nargs).map(|i| "a".repeat(i + pad + 1)).collect();
                    let envs: Vec<String> = (0..nenvs)
                        .map(|i| "E=".to_string() + &"e".repeat(i))
                        .collect();
                    let info = ProcInitInfo {
                        args,
                        envs,
                        auxv: BTreeMap::new(),
                    };
                    let stack = info.push_at_freebsd(TOP, &an_auxv("/bin/sh"));
                    let sp = TOP - stack.len();
                    assert!(
                        sp.is_multiple_of(16),
                        "sp {:#x} is not 16-byte aligned for {} args and {} envs",
                        sp,
                        nargs,
                        nenvs
                    );
                }
            }
        }
    }

    #[test]
    fn ps_strings_points_at_the_argv_and_envp_arrays_the_table_holds() {
        // `ps_strings` is pushed at the very top, before the pointer arrays
        // have addresses, and back-patched once they do. Its four fields are
        // read from outside the process: `ps` and `procstat` follow `argvstr`
        // for `nargv` words to print a command line, and `setproctitle`
        // rewrites the strings they point at. An `envstr` short by one word
        // lands on the NULL that ends argv, so the environment reads as empty;
        // one long by a word lands on envp[1].
        let img = Image::of(&["/bin/sh", "-c", "echo"], &["PATH=/bin", "HOME=/root"]);
        let ps = img
            .aux(fbsd_at::AT_PS_STRINGS)
            .expect("AT_PS_STRINGS must always be supplied");
        assert!(img.in_bounds(ps, 32), "ps_strings is outside the image");

        let (argvstr, nargv) = (img.word(ps), img.word(ps + 8));
        let (envstr, nenv) = (img.word(ps + 16), img.word(ps + 24));

        assert_eq!((nargv, nenv), (3, 2), "the two counts");
        assert_eq!(
            argvstr,
            img.sp + 8,
            "argv does not start one word above argc"
        );
        assert_eq!(img.cstr(img.word(argvstr)), "/bin/sh");
        assert_eq!(img.cstr(img.word(argvstr + 8 * (nargv - 1))), "echo");
        assert_eq!(
            img.word(argvstr + 8 * nargv),
            0,
            "argv is not NULL-terminated where ps_strings says it ends"
        );
        assert_eq!(
            img.word(envstr - 8),
            0,
            "envp does not start right after the NULL that ends argv"
        );
        assert_eq!(img.cstr(img.word(envstr)), "PATH=/bin");
        assert_eq!(img.cstr(img.word(envstr + 8)), "HOME=/root");
        assert_eq!(
            img.word(envstr + 8 * nenv),
            0,
            "envp is not NULL-terminated where ps_strings says it ends"
        );
    }

    #[test]
    fn at_canary_points_at_sixteen_bytes_that_are_not_zeros() {
        // FreeBSD's csu copies `AT_CANARYLEN` bytes from `AT_CANARY` into
        // `__stack_chk_guard` and then zeroes them. That IS the process's
        // stack canary, so sixteen zeros would make `-fstack-protector` a
        // check an overflow passes by writing zeros, exactly as on the Linux
        // stack above -- and a length that disagrees with the block copies
        // whatever follows it.
        let img = Image::of(&["/bin/true"], &[]);

        let canary = img
            .aux(fbsd_at::AT_CANARY)
            .expect("AT_CANARY must always be supplied");

        assert_eq!(img.aux(fbsd_at::AT_CANARYLEN), Some(16));
        assert!(
            img.in_bounds(canary, 16),
            "AT_CANARY points at {:#x}, outside the image",
            canary
        );
        assert_ne!(
            img.bytes_at(canary, 16),
            vec![0u8; 16],
            "the canary is sixteen zeros, the same in every process"
        );
    }

    #[test]
    fn two_freebsd_processes_do_not_get_the_same_canary() {
        let one = Image::of(&["/bin/true"], &[]);
        let other = Image::of(&["/bin/true"], &[]);

        let bytes = |img: &Image| img.bytes_at(img.aux(fbsd_at::AT_CANARY).unwrap(), 16);

        assert_ne!(bytes(&one), bytes(&other), "one canary for every process");
    }

    #[test]
    fn at_pagesizes_points_at_the_array_and_says_how_long_it_is() {
        // `getpagesizes(3)` reads `AT_PAGESIZESLEN / sizeof(size_t)` entries
        // through this pointer, so a length in entries rather than bytes, or a
        // pointer at the string next to it, is a page size read out of
        // somebody else's bytes.
        let img = Image::of(&["/bin/true"], &[]);

        let array = img
            .aux(fbsd_at::AT_PAGESIZES)
            .expect("AT_PAGESIZES must always be supplied");
        let len = img
            .aux(fbsd_at::AT_PAGESIZESLEN)
            .expect("AT_PAGESIZESLEN must always be supplied");

        assert_eq!(len, 8, "the length is in bytes, one u64");
        assert!(img.in_bounds(array, len));
        assert_eq!(img.word(array), 4096, "the base page size");
    }

    #[test]
    fn the_page_size_array_is_aligned_and_does_not_eat_the_string_above_it() {
        // [`Stack::push_slice`] rounds `sp` DOWN to the alignment of what it
        // pushes, and this one push is the only place in the tree that asks it
        // for more than a byte at an `sp` nobody has aligned first: the Linux
        // builder pushes bytes, and then a table of words at an `sp` it has
        // just masked, so there the rounding can be removed, doubled or turned
        // round and no test moves. Here it decides two things at once.
        // `getpagesizes(3)` dereferences this pointer as a `size_t *`, which
        // faults on the aarch64 and riscv64 targets when it is not 8-aligned;
        // and rounding `sp` the wrong WAY moves it up into the `execpath`
        // string pushed just above, so that string comes back chewed. Walk
        // every residue, because what is left over depends on the length of
        // that string.
        for pad in 0..8usize {
            let path = alloc::format!("/bin/{}", "p".repeat(pad));
            let img = Image::with(&["prog"], &[], &an_auxv(&path));

            let array = img.aux(fbsd_at::AT_PAGESIZES).unwrap();

            assert!(
                array.is_multiple_of(8),
                "AT_PAGESIZES points at {:#x}, which no libc can dereference",
                array
            );
            assert_eq!(img.word(array), 4096);
            assert_eq!(
                img.cstr(img.aux(fbsd_at::AT_EXECPATH).unwrap()),
                path,
                "the page-size array was written over the execpath"
            );
        }
    }

    #[test]
    fn at_execpath_names_the_program() {
        // FreeBSD's rtld reads `AT_EXECPATH` to resolve `$ORIGIN` in a
        // library path, and `getprogname` falls back to it.
        let img = Image::with(
            &["prog", "-v"],
            &[],
            &an_auxv("/usr/local/bin/freebsd-prog"),
        );

        let path = img
            .aux(fbsd_at::AT_EXECPATH)
            .expect("AT_EXECPATH must always be supplied");

        assert_eq!(img.cstr(path), "/usr/local/bin/freebsd-prog");
    }

    #[test]
    fn the_auxiliary_vector_carries_the_loaders_values_and_ends_in_at_null() {
        let img = Image::of(&["/bin/true"], &["TERM=xterm"]);

        let (_, _, _, auxv) = img.decode();

        for (key, want) in [
            (fbsd_at::AT_PHDR, 0x40_0040usize),
            (fbsd_at::AT_PHENT, 56),
            (fbsd_at::AT_PHNUM, 11),
            (fbsd_at::AT_BASE, 0),
            (fbsd_at::AT_ENTRY, 0x40_1000),
            (fbsd_at::AT_PAGESZ, 4096),
            (fbsd_at::AT_EHDRFLAGS, 0),
            (fbsd_at::AT_OSRELDATE, 1_400_097),
            (fbsd_at::AT_NCPUS, 4),
            // PROT_READ | PROT_WRITE: rtld reads this to decide whether the
            // stack it was handed is executable.
            (fbsd_at::AT_STACKPROT, 0b11),
            (fbsd_at::AT_USRSTACKBASE, TOP),
            (fbsd_at::AT_USRSTACKLIM, 8 * 1024 * 1024),
        ] {
            let got = auxv.iter().find(|(k, _)| *k == key);
            assert_eq!(got.map(|(_, v)| *v), Some(want), "auxv[{}] is wrong", key);
        }
        // `decode` walked to `AT_NULL` to build the list at all, so the count
        // is what says nothing else rode along: nineteen entries, the array in
        // `push_at_freebsd`, which is also the number `needed` sizes the
        // buffer for.
        assert_eq!(auxv.len(), 19, "the auxiliary vector grew or lost an entry");
    }

    #[test]
    fn a_huge_freebsd_argument_list_does_not_overrun_the_image_buffer() {
        // The buffer was a fixed 0x4000 on both builders, and an argv that
        // outgrew it tripped the assert in `push_slice_aligned` -- a kernel
        // panic from an ordinary `execve`. The FreeBSD bound has its own
        // terms (the `ps_strings` block, the canary, the page-size array and
        // nineteen auxv pairs), so it has to be measured on its own.
        let args: Vec<String> = (0..4000)
            .map(|i| alloc::format!("/tmp/dir/file{:06}", i))
            .collect();
        let envs: Vec<String> = (0..200)
            .map(|i| alloc::format!("VAR{}={}", i, "v".repeat(80)))
            .collect();
        let info = ProcInitInfo {
            args: args.clone(),
            envs: envs.clone(),
            auxv: BTreeMap::new(),
        };

        let stack = info.push_at_freebsd(TOP, &an_auxv("/bin/sh"));

        let img = Image {
            sp: TOP - stack.len(),
            bytes: stack.to_vec(),
        };
        let (argc, got_args, got_envs, _) = img.decode();
        assert_eq!(argc, args.len());
        assert_eq!(got_args.len(), args.len());
        assert_eq!(got_args[args.len() - 1], args[args.len() - 1]);
        assert_eq!(got_envs.len(), envs.len());
    }

    #[test]
    fn an_empty_freebsd_argument_list_builds_a_stack_instead_of_panicking() {
        // `push_at` indexed `args[0]` for `AT_EXECFN` and panicked the kernel
        // on an empty argv; this builder takes the path from the loader
        // instead, so it never could. Say so, because the next entry somebody
        // adds here is as likely to reach for `args[0]`.
        let img = Image::of(&[], &[]);

        let (argc, args, envs, _) = img.decode();

        assert_eq!((argc, args.len(), envs.len()), (0, 0, 0));
        let ps = img.aux(fbsd_at::AT_PS_STRINGS).unwrap();
        assert_eq!(img.word(ps + 8), 0, "nargv");
        assert_eq!(
            img.word(ps + 16),
            img.sp + 16,
            "envp starts past argc and the argv NULL"
        );
    }
}
