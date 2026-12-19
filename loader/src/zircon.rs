//! Run Zircon user program (userboot) and manage trap/interrupt/syscall.
//!
//! Reference: <https://fuchsia.googlesource.com/fuchsia/+/3c234f79f71/zircon/kernel/lib/userabi/userboot.cc>

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::convert::TryInto;
use core::{future::Future, pin::Pin};

use xmas_elf::ElfFile;

use kernel_hal::context::{TrapReason, UserContext, UserContextField};
use kernel_hal::{MMUFlags, PAGE_SIZE};
use zircon_object::debuglog::DebugLog;
use zircon_object::dev::{Resource, ResourceFlags, ResourceKind, SystemResource};
use zircon_object::ipc::{Channel, MessagePacket};
use zircon_object::kcounter;
use zircon_object::object::{Handle, KernelObject, Rights};
use zircon_object::task::{CurrentThread, ExceptionType, Process, Thread, ThreadState};
use zircon_object::util::elf_loader::{ElfExt, VmarExt};
use zircon_object::vm::{pages, VmObject, VmarFlags};

macro_rules! include_bytes_aligned {
    ($path: expr) => {{
        #[repr(C, align(16))]
        struct Aligned<T>(T);

        static DATA: Aligned<[u8; include_bytes!($path).len()]> = Aligned(*include_bytes!($path));
        &DATA.0
    }};
}

macro_rules! boot_library {
    ($name: expr) => {{
        cfg_if::cfg_if! {
            if #[cfg(target_arch = "x86_64")] {
                boot_library!($name, "../../prebuilt/zircon/x64")
            } else if #[cfg(target_arch = "aarch64")] {
                boot_library!($name, "../../prebuilt/zircon/arm64")
            } else if #[cfg(target_arch = "riscv64")] {
                boot_library!($name, "../../prebuilt/zircon/riscv64")
            } else {
                compile_error!("Unsupported architecture for zircon mode!")
            }
        }
    }};
    ($name: expr, $base_dir: expr) => {{
        include_bytes_aligned!(concat!($base_dir, "/", $name, ".so"))
    }};
}

fn kcounter_vmos() -> (Arc<VmObject>, Arc<VmObject>) {
    let (desc_vmo, arena_vmo) = if cfg!(feature = "libos") {
        // dummy VMOs
        use zircon_object::util::kcounter::DescriptorVmoHeader;
        const HEADER_SIZE: usize = core::mem::size_of::<DescriptorVmoHeader>();
        let desc_vmo = VmObject::new_paged(1);
        let arena_vmo = VmObject::new_paged(1);

        let header = DescriptorVmoHeader::default();
        let header_buf: [u8; HEADER_SIZE] = unsafe { core::mem::transmute(header) };
        desc_vmo.write(0, &header_buf).unwrap();
        (desc_vmo, arena_vmo)
    } else {
        use kernel_hal::vm::{GenericPageTable, PageTable};
        use zircon_object::util::kcounter::AllCounters;
        let pgtable = PageTable::from_current();

        // kcounters names table.
        let desc_vmo_data = AllCounters::raw_desc_vmo_data();
        let paddr = pgtable.query(desc_vmo_data.as_ptr() as usize).unwrap().0;
        let desc_vmo = VmObject::new_physical(paddr, pages(desc_vmo_data.len()))
            .expect("no kernel heap for the kcounters pin at boot");

        // kcounters live data.
        let arena_vmo_data = AllCounters::raw_arena_vmo_data();
        let paddr = pgtable.query(arena_vmo_data.as_ptr() as usize).unwrap().0;
        let arena_vmo = VmObject::new_physical(paddr, pages(arena_vmo_data.len()))
            .expect("no kernel heap for the kcounters pin at boot");
        (desc_vmo, arena_vmo)
    };
    desc_vmo.set_name("counters/desc");
    arena_vmo.set_name("counters/arena");
    (desc_vmo, arena_vmo)
}

/// The stack size userboot asks for in its `PT_GNU_STACK` program header,
/// rounded up to a page. Falls back to Zircon's 256 KiB default.
fn elf_stack_size(elf: &ElfFile) -> usize {
    use xmas_elf::program::Type;
    const DEFAULT_STACK_SIZE: usize = 256 * 1024;
    const PT_GNU_STACK: u32 = 0x6474_e551;
    let size = elf
        .program_iter()
        .find(|ph| ph.get_type() == Ok(Type::OsSpecific(PT_GNU_STACK)))
        .map(|ph| ph.mem_size() as usize)
        .filter(|size| *size != 0)
        .unwrap_or(DEFAULT_STACK_SIZE);
    (size + PAGE_SIZE - 1) & !(PAGE_SIZE - 1)
}

/// ZBI container/item header magic and the item types this loader cares about.
/// See `zircon/system/public/zircon/boot/image.h`.
const ZBI_TYPE_CMDLINE: u32 = 0x4c44_4d43; // 'CMDL'
const ZBI_HEADER_SIZE: usize = 32;

/// Iterate the `CMDLINE` items of a ZBI container and call `f` on each.
fn for_each_zbi_cmdline(zbi: &[u8], mut f: impl FnMut(&str)) {
    if zbi.len() < ZBI_HEADER_SIZE {
        return;
    }
    let word = |off: usize| {
        let b = &zbi[off..off + 4];
        u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize
    };
    // The container header's length covers the items that follow it.
    let end = match word(4).checked_add(ZBI_HEADER_SIZE) {
        Some(end) if end <= zbi.len() => end,
        _ => return,
    };
    let mut off = ZBI_HEADER_SIZE;
    while off + ZBI_HEADER_SIZE <= end {
        let item_type = word(off) as u32;
        let len = word(off + 4);
        let payload = off + ZBI_HEADER_SIZE;
        if payload + len > end {
            return;
        }
        if item_type == ZBI_TYPE_CMDLINE {
            if let Ok(s) = core::str::from_utf8(&zbi[payload..payload + len]) {
                f(s.trim_end_matches('\0'));
            }
        }
        off = payload + ((len + 7) & !7);
    }
}

/// Item header fields an appended item needs, and the two flag bits.
const ZBI_ITEM_MAGIC: u32 = 0xb578_1729;
const ZBI_FLAGS_VERSION: u32 = 0x0001_0000;
const ZBI_FLAGS_CRC32: u32 = 0x0002_0000;

/// CRC-32 (reflected, polynomial `0xEDB88320`), which is the one a ZBI item
/// carries. Spelled out here rather than pulled in as a dependency: it runs
/// once per boot over a few hundred bytes.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= byte as u32;
        for _ in 0..8 {
            let lsb = crc & 1;
            crc >>= 1;
            if lsb != 0 {
                crc ^= 0xedb8_8320;
            }
        }
    }
    !crc
}

/// A copy of `zbi` with one more `CMDLINE` item, carrying `extra`.
///
/// This is how the kernel command line reaches the guest, and nothing else
/// does. Measured, with five different values of `core-tests=` and with
/// `userboot=`/`userboot.shutdown`: **not one option this kernel was given on
/// its command line had any effect**, so every run of
/// `scripts/zircon_core_test.py` ran the whole suite, listing nothing and
/// filtering nothing, and the job could not count. The VMO named
/// `boot-options.txt` that this loader also builds reaches the test process --
/// the process even reads its name while enumerating its handles -- and is
/// then never read; what the guest does read, at the exact offset of the
/// prebuilt's own `CMDLINE` item, is the ZBI. The prebuilt's item is what tells
/// it `kernel.select.userboot=userboot-test-rust` and
/// `userboot.test.next=test/core-tests-standalone`, which is why the test ran
/// at all and why it ran with its defaults.
///
/// Appending rather than rewriting in place: the prebuilt's item is followed
/// immediately by the bootfs, with nothing but its 8-byte padding to spare.
/// A ZBI may carry several `CMDLINE` items and their contents are taken
/// together, which is what [`for_each_zbi_cmdline`] already assumes when it
/// calls `f` once per item.
///
/// Returns `None` when `zbi` is not a container this function can extend, in
/// which case the caller hands the guest the ZBI untouched -- the behaviour
/// before this existed.
fn zbi_with_extra_cmdline(zbi: &[u8], extra: &str) -> Option<Vec<u8>> {
    if extra.is_empty() || zbi.len() < ZBI_HEADER_SIZE {
        return None;
    }
    let word = |off: usize| {
        let b: [u8; 4] = zbi[off..off + 4].try_into().unwrap();
        u32::from_le_bytes(b)
    };
    // The items end where the container header says they do, which need not be
    // the end of the file.
    let payload_len = word(4) as usize;
    let end = payload_len.checked_add(ZBI_HEADER_SIZE)?;
    if end > zbi.len() || end % 8 != 0 {
        return None;
    }
    // NUL-terminated, like the prebuilt's own item.
    let mut item_payload = Vec::with_capacity(extra.len() + 1);
    item_payload.extend_from_slice(extra.as_bytes());
    item_payload.push(0);
    fn put(header: &mut [u8; ZBI_HEADER_SIZE], off: usize, value: u32) {
        header[off..off + 4].copy_from_slice(&value.to_le_bytes());
    }
    let mut header = [0u8; ZBI_HEADER_SIZE];
    put(&mut header, 0, ZBI_TYPE_CMDLINE);
    put(&mut header, 4, item_payload.len() as u32);
    put(&mut header, 12, ZBI_FLAGS_VERSION | ZBI_FLAGS_CRC32);
    put(&mut header, 24, ZBI_ITEM_MAGIC);
    // The checksum covers the header with its own `crc32` field zeroed,
    // followed by the unpadded payload. Verified against the prebuilt's item:
    // over those exact bytes its stored `0x030983f8` comes back out.
    let mut hasher_input = Vec::with_capacity(ZBI_HEADER_SIZE + item_payload.len());
    hasher_input.extend_from_slice(&header);
    hasher_input.extend_from_slice(&item_payload);
    put(&mut header, 28, crc32(&hasher_input));

    let mut out = Vec::with_capacity(end + ZBI_HEADER_SIZE + item_payload.len() + 8);
    out.extend_from_slice(&zbi[..end]);
    out.extend_from_slice(&header);
    out.extend_from_slice(&item_payload);
    while out.len() % 8 != 0 {
        out.push(0);
    }
    let grown = (out.len() - ZBI_HEADER_SIZE) as u32;
    out[4..8].copy_from_slice(&grown.to_le_bytes());
    Some(out)
}

/// Does this ZBI ask for the `userboot-test` build via `kernel.select.userboot=`?
fn zbi_selects_test_userboot(zbi: &[u8]) -> bool {
    let mut selected = false;
    for_each_zbi_cmdline(zbi, |cmdline| {
        for word in cmdline.split_ascii_whitespace() {
            if let Some(value) = word.strip_prefix("kernel.select.userboot=") {
                selected = value.starts_with("userboot-test");
            }
        }
    });
    selected
}

/// Run Zircon `userboot` process from the prebuilt path, and load the ZBI file as the bootfs.
pub fn run_userboot(zbi: impl AsRef<[u8]>, cmdline: &str) -> Arc<Process> {
    let zbi = zbi.as_ref();
    // `kernel.select.userboot=` in the ZBI's own command line picks the
    // userboot variant. `core-tests.zbi` asks for `userboot-test-rust`, which
    // is the build that understands `userboot.test.next=` and prints the
    // `*** Exit status N ***` line `scripts/zircon_core_test.py` greps for.
    let userboot: &'static [u8] = if zbi_selects_test_userboot(zbi) {
        boot_library!("userboot-test")
    } else {
        boot_library!("userboot")
    };
    // The vDSO. On x86_64 the libos build boots the same blob baremetal
    // does: its stubs are `mov eax, N; syscall; ret`, and the host turns
    // every `syscall` a guest executes into a trap the fault bridge carries
    // into the kernel (`trap_guest_syscalls`, below). It used to boot
    // `libzircon-libos.so`, a rebuild with every stub routed through a
    // `jmp [entry]` instead -- eleven bytes per stub where the real ones are
    // eight -- and the core tests that reach an *internal* syscall
    // (`zx_channel_call_finish` has no public symbol) find its stub by its
    // distance from `zx_handle_close` in the real layout, so on the rebuilt
    // blob they landed one byte short, inside the previous stub's immediate,
    // and aborted on a SafeStack canary after `add %bh, %bh` had corrupted
    // `rbx`. See `kernel_hal::fault_bridge`.
    //
    // Linux aarch64 does the same with `svc`, through the bridge's aarch64
    // port, and for a stronger reason: there the old way in trusted a
    // register the guest can write (`tpidr_el0`). macOS keeps the rebuilt
    // blob, because a `svc` the host does not trap is a Darwin system call
    // made with the guest's registers. scripts/gen-prebuilt.sh generates
    // `libzircon-libos.so` alone and says so outright -- "Userboot and ZBI
    // artifacts must remain the unmodified upstream builds" -- because the
    // libos patch reworks the syscall entry the vDSO makes, nothing else.
    #[cfg(all(
        feature = "libos",
        not(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))
    ))]
    let vdso = boot_library!("libzircon-libos");
    #[cfg(not(all(
        feature = "libos",
        not(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))
    )))]
    let vdso = boot_library!("libzircon");
    #[cfg(all(
        feature = "libos",
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        let guest = zircon_object::vm::VmAddressRegion::hosted_windows();
        // SAFETY: the bridge's handlers were installed at boot
        // (`kernel_hal::libos::boot`), and no guest has run yet.
        if let Err(err) = unsafe { kernel_hal::fault_bridge::trap_guest_syscalls(guest) } {
            // Without the trap a guest's first `syscall` instruction would be a
            // HOST system call, with the guest's registers: not a kernel that
            // can be reasoned about. Stop here, where the cause is visible.
            panic!(
                "libos: cannot trap the guest's syscall instructions: {}",
                err
            );
        }
    }

    let job = zircon_object::task::ROOT_JOB.clone();
    // The bootstrap protocol identifies handles by object type and name: the
    // job userboot adopts as its own is the JOB handle named "root".
    job.set_name("root");
    let proc = Process::create_with_vmar(
        &job,
        "userboot",
        zircon_object::vm::VmAddressRegion::new_root_zircon(),
        (),
    )
    .unwrap();
    let thread = Thread::create(&proc, "userboot").unwrap();
    let vmar = proc.vmar();

    // userboot
    //
    // The image goes in a child VMAR of its own. userboot's first bootstrap
    // message carries two VMAR handles and tells them apart by size: the
    // bigger one (the root VMAR) must wholly contain the smaller one (the
    // VMAR its own ELF image was loaded into).
    let (entry, userboot_vmar, userboot_size, stack_size) = {
        let elf = ElfFile::new(userboot).unwrap();
        let size = elf.load_segment_size();
        let child = vmar
            .allocate(None, size, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .unwrap();
        child.load_from_elf(&elf).unwrap();
        (
            child.addr() + elf.header.pt2.entry_point() as usize,
            child,
            size,
            elf_stack_size(&elf),
        )
    };

    // vdso
    let (vdso_vmo, vdso_base, vdso_size, vdso_constants_offset) = {
        let elf = ElfFile::new(vdso).unwrap();
        let vdso_vmo = VmObject::new_paged(vdso.len() / PAGE_SIZE + 1);
        vdso_vmo.write(0, vdso).unwrap();
        let size = elf.load_segment_size();
        let vmar = vmar
            .allocate_at(
                userboot_size,
                size,
                VmarFlags::CAN_MAP_RXW | VmarFlags::SPECIFIC,
                PAGE_SIZE,
            )
            .unwrap();
        // userboot needs to be told where this landed: see `proc.start` below.
        let vdso_base = vmar.addr();
        // `DATA_CONSTANTS` is a local hidden symbol, so it is only in .symtab,
        // but every vDSO build in prebuilt/zircon carries it. Its vaddr is
        // also its file offset (this ELF maps p_offset == p_vaddr), which is
        // what the VMO below is indexed by.
        let vdso_constants_offset =
            elf.get_symbol_address("DATA_CONSTANTS")
                .expect("vDSO has no DATA_CONSTANTS symbol") as usize;
        vmar.map_from_elf(&elf, vdso_vmo.clone()).unwrap();
        // The rebuilt libos vDSO jumps through a slot the kernel fills.
        // The real one, which Linux libos boots too now on x86_64 and
        // aarch64, has no such slot.
        #[cfg(all(
            feature = "libos",
            not(all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))
        ))]
        {
            let offset = elf
                .get_symbol_address("zcore_syscall_entry")
                .expect("failed to locate syscall entry") as usize;
            let syscall_entry =
                &(kernel_hal::context::syscall_entry as *const () as usize).to_ne_bytes();
            // fill syscall entry x3
            vdso_vmo.write(offset, syscall_entry).unwrap();
            vdso_vmo.write(offset + 8, syscall_entry).unwrap();
            vdso_vmo.write(offset + 16, syscall_entry).unwrap();
        }
        (vdso_vmo, vdso_base, size, vdso_constants_offset)
    };
    // The loader mapped the vDSO itself, so the mapping hook in
    // `zx_vmar_map` never saw it: record the range by hand. Every later
    // process gets it from the hook, which needs the VMOs' KoIDs.
    proc.set_vdso_code(vdso_base, vdso_size);
    zircon_object::task::register_vdso_vmo(vdso_vmo.id());

    // zbi
    //
    // Handed over with this kernel's own command line appended as one more
    // `CMDLINE` item: see `zbi_with_extra_cmdline` for why that is the only
    // route that reaches the guest. The kernel's separator is `:` and the
    // ZBI's is a space.
    let guest_cmdline = guest_options(cmdline, ' ');
    let extended_zbi = zbi_with_extra_cmdline(zbi, guest_cmdline.trim());
    let zbi_bytes: &[u8] = extended_zbi.as_deref().unwrap_or(zbi);
    let zbi_vmo = {
        let vmo = VmObject::new_paged(zbi_bytes.len() / PAGE_SIZE + 1);
        vmo.write(0, zbi_bytes).unwrap();
        vmo.set_name("zbi");
        vmo
    };

    const VDSO_DATA_CONSTANTS_SIZE: usize = 0x78;
    let constants: [u8; VDSO_DATA_CONSTANTS_SIZE] =
        unsafe { core::mem::transmute(kernel_hal::vdso::vdso_constants()) };
    // Ask the vDSO where its constants live. This used to be hardcoded at
    // 0x4a50, which was right for an older Fuchsia build; in the current one
    // `.rodata` starts at 0x6000 and 0x4a50 lands inside `.dynstr`, so the
    // write silently shredded 120 bytes of the symbol-name table. The one
    // name that fell in the hole was `zx_port_create`, and userboot died
    // linking itself against the vDSO because the entry the hash table found
    // no longer compared equal to the name it was looking for.
    vdso_vmo.write(vdso_constants_offset, &constants).unwrap();
    // `DATA_CONSTANTS` is not the only page the kernel owes the vDSO:
    // `DATA_TIME_VALUES` holds the ticks-to-monotonic transformation that
    // `zx_clock_get_monotonic` applies **in userspace**, without a syscall.
    // The prebuilt blob ships it filled with `0xDEADBEEFDEADBEEF` -- Zircon's
    // "the kernel must write this" marker -- and nothing here ever wrote it,
    // so every program computed its own time from that marker: the clock read
    // `0xDEADBEEFDEADBEEF` plus the elapsed ticks, while the kernel's own
    // `timer_now()` answered correctly. Userspace and kernel were on two
    // different clocks, which is why a futex wait with a deadline could return
    // before its deadline had passed.
    //
    // Every field of the page the blob reads, found by disassembling
    // `prebuilt/zircon/x64/libzircon.so` and grepping the result for each
    // reference to the symbol, so that none is left on the marker:
    //
    // - `+0x08` (u64): the counter's frequency. `_zx_ticks_per_second` is a
    //   single `mov` out of this word and a `ret`, so leaving it unwritten
    //   hands every caller `0xDEADBEEFDEADBEEF` ticks per second.
    // - `+0x10` (u64): added to the raw counter on the **boot** timeline, by
    //   `_zx_ticks_get_boot` and `_zx_clock_get_boot`. Eclipse never
    //   suspends, so the boot and monotonic timelines are the same clock and
    //   this takes the same offset as `+0x18`.
    // - `+0x18` (u64): added to the raw `rdtscp` on the monotonic timeline.
    //   It is also read twice around the `rdtscp`, before and after, and the
    //   sequence retried if it changed, so it doubles as the seqlock guarding
    //   the rest.
    // - `+0x20` (u32): numerator of the ticks-to-nanoseconds scale.
    // - `+0x24` (u32): denominator. The vDSO tests this one and executes
    //   `ud2` when it is zero, which is how a page of zeros here kills
    //   `userboot` with an invalid opcode instead of a wrong time.
    //
    // `vdso.time_values=off` leaves the page as the blob shipped it, which is
    // the behaviour every build before this one had. `vdso.kernel_clock=off`
    // is the narrower hatch: it keeps the page written whenever the TSC can
    // carry it, and only declines the kernel-routed fallback below.
    if !kernel_hal::cmdline::is_off(cmdline, "vdso.time_values") {
        write_vdso_time_values(vdso, &vdso_vmo, cmdline);
    }
    // Any VMO whose name starts with "vdso/" is a vDSO variant; the first one
    // is the one userboot maps into the programs it launches.
    vdso_vmo.set_name("vdso/stable");
    let vdso_test1 = vdso_vmo.create_child(false, 0, vdso_vmo.len()).unwrap();
    vdso_test1.set_name("vdso/test1");
    let vdso_test2 = vdso_vmo.create_child(false, 0, vdso_vmo.len()).unwrap();
    vdso_test2.set_name("vdso/test2");
    zircon_object::task::register_vdso_vmo(vdso_test1.id());
    zircon_object::task::register_vdso_vmo(vdso_test2.id());

    // TODO: use correct CrashLogVmo handle
    let crash_log_vmo = VmObject::new_paged(1);
    crash_log_vmo.set_name("crashlog");

    // The boot options, as the file Fuchsia's own standalone test runtime
    // reads them from.
    //
    // The kernel command line does not travel down the bootstrap channel --
    // `_zx_startup_get_arguments` returns nothing -- and userboot hands the
    // program it starts no environment at all, so neither route carries an
    // option to the core tests. `src/zircon/testing/standalone-test/
    // standalone-options.cc` takes a third one: it looks for a kernel file
    // VMO named `boot-options.txt` and parses that. Without it the
    // core-tests binary ran every case it contains whatever was asked for,
    // so `scripts/zircon_core_test.py` could neither list the tests nor
    // select a batch of them.
    //
    // The line format is the boot options' own, one `key=value` per line;
    // this kernel's command line is the same pairs separated by colons.
    //
    // The content size goes on BEFORE the text: a fresh VMO's content size
    // is zero, and `set_content_size` zeroes the bytes between the old size
    // and the new one, so the other order left the file full of zeros and
    // every option in it unread.
    let boot_options_text = reserve_test_ram(&guest_options(cmdline, '\n'));
    let boot_options_vmo = VmObject::new_paged(pages(boot_options_text.len().max(1)));
    boot_options_vmo
        .set_content_size(boot_options_text.len())
        .unwrap();
    if !boot_options_text.is_empty() {
        boot_options_vmo
            .write(0, boot_options_text.as_bytes())
            .unwrap();
    }
    boot_options_vmo.set_name("boot-options.txt");

    // kcounter
    let (desc_vmo, arena_vmo) = kcounter_vmos();

    // Resources. Only the name matters to userboot: it looks each one up by
    // name ("system", "vmex", "mmio", "irq", "io_port"/"smc", "power"), takes
    // the one called "vmex" as its own VMEX capability (used to make bootfs
    // VMOs executable) and hands the rest on to the programs it starts.
    //
    // The root of the SYSTEM kind. Without it `zx_take_startup_handle`
    // returns nothing for `PA_SYSTEM_RESOURCE` in the program userboot
    // starts, and Fuchsia's standalone test runtime asserts in
    // `standalone-init.cc` ("standalone test didn't receive system
    // resource") the moment it sets itself up. That assertion never gets
    // printed, either: it fires from inside the initializer of the very
    // singleton that `__assert_fail`'s printf path needs, so
    // `__cxa_guard_acquire` blocks on the guard its own caller holds and the
    // process wedges in `futex.wait ... deadline=Forever` with nobody left to
    // wake it. That was `Zircon Core Test Baremetal (x86_64)` timing out
    // before it could list a single test.
    //
    // The range covers every subrange this kernel knows about (see
    // `SystemResource`), which is what makes it the parent capability the
    // named ones are carved out of.
    let system_resource = Resource::create(
        "system",
        ResourceKind::SYSTEM,
        0,
        zircon_object::dev::SYSTEM_RESOURCE_SUBRANGES,
        ResourceFlags::empty(),
    );
    let vmex_resource = Resource::create(
        "vmex",
        ResourceKind::SYSTEM,
        SystemResource::Vmex as usize,
        1,
        ResourceFlags::empty(),
    );
    let mmio_resource = Resource::create(
        "mmio",
        ResourceKind::MMIO,
        0,
        0x1_0000_0000,
        ResourceFlags::empty(),
    );
    let irq_resource = Resource::create(
        "irq",
        ResourceKind::IRQ,
        0,
        0x1_0000_0000,
        ResourceFlags::empty(),
    );
    #[cfg(target_arch = "x86_64")]
    let arch_resource = Resource::create(
        "io_port",
        ResourceKind::IOPORT,
        0,
        0x1_0000_0000,
        ResourceFlags::empty(),
    );
    #[cfg(not(target_arch = "x86_64"))]
    let arch_resource = Resource::create(
        "smc",
        ResourceKind::SMC,
        0,
        0x1_0000_0000,
        ResourceFlags::empty(),
    );
    // No "power" resource is handed over, and none is needed: userboot carves
    // its own out of the system resource above with `zx_resource_create(..,
    // base = SystemResource::Power, size = 1, "power")` and passes that to
    // `zx_system_powerctl`.

    // stack
    //
    // The size comes from userboot's own `PT_GNU_STACK`: the Rust userboot
    // asks for 2 MiB, and the 32 KiB this used to hand out is nowhere near
    // enough for it.
    let stack_vmo = VmObject::new_paged(stack_size / PAGE_SIZE);
    stack_vmo.set_name("userboot-initial-stack");
    let flags = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER;
    let stack_bottom = vmar
        .map(None, stack_vmo.clone(), 0, stack_vmo.len(), flags)
        .unwrap();
    let sp = if cfg!(target_arch = "x86_64") {
        // WARN: align stack to 16B, then emulate a 'call' (push rip)
        stack_bottom + stack_vmo.len() - 8
    } else {
        stack_bottom + stack_vmo.len()
    };

    // The kernel log userboot writes its own diagnostics to.
    let debuglog = DebugLog::create(0);

    // channel
    let (user_channel, kernel_channel) = Channel::create();
    let handle = Handle::new(user_channel, Rights::DEFAULT_CHANNEL);

    // Handles describing the userboot process itself. The first bootstrap
    // message carries exactly these, and no data bytes at all; anything else
    // makes `_zx_startup_get_handles` panic.
    let process_capabilities = || {
        alloc::vec![
            Handle::new(debuglog.clone(), Rights::DEFAULT_DEBUGLOG),
            Handle::new(proc.clone(), Rights::DEFAULT_PROCESS),
            Handle::new(vmar.clone(), Rights::DEFAULT_VMAR | Rights::IO),
            Handle::new(thread.clone(), Rights::DEFAULT_THREAD),
            Handle::new(userboot_vmar.clone(), Rights::DEFAULT_VMAR | Rights::IO),
        ]
    };

    // Message 1: the process capability message.
    kernel_channel
        .write(MessagePacket {
            data: Vec::new(),
            handles: process_capabilities(),
        })
        .unwrap();

    // Message 2: the system capability message. Also handles only. userboot
    // sorts these out by object type and name, so the order is immaterial --
    // except that the first VMO named "vdso/..." is the one it adopts.
    let mut handles = alloc::vec![
        Handle::new(zbi_vmo, Rights::DEFAULT_VMO),
        Handle::new(vdso_vmo, Rights::DEFAULT_VMO | Rights::EXECUTE),
        Handle::new(vdso_test1, Rights::DEFAULT_VMO | Rights::EXECUTE),
        Handle::new(vdso_test2, Rights::DEFAULT_VMO | Rights::EXECUTE),
        Handle::new(crash_log_vmo, Rights::DEFAULT_VMO),
        Handle::new(boot_options_vmo, Rights::DEFAULT_VMO),
        Handle::new(desc_vmo, Rights::DEFAULT_VMO),
        Handle::new(arena_vmo, Rights::DEFAULT_VMO),
    ];
    handles.extend(process_capabilities());
    handles.extend(alloc::vec![
        Handle::new(job, Rights::DEFAULT_JOB),
        Handle::new(system_resource, Rights::DEFAULT_RESOURCE),
        Handle::new(vmex_resource, Rights::DEFAULT_RESOURCE),
        Handle::new(mmio_resource, Rights::DEFAULT_RESOURCE),
        Handle::new(irq_resource, Rights::DEFAULT_RESOURCE),
        Handle::new(arch_resource, Rights::DEFAULT_RESOURCE),
    ]);
    kernel_channel
        .write(MessagePacket {
            data: Vec::new(),
            handles,
        })
        .unwrap();

    proc.start(&thread, entry, sp, Some(handle), vdso_base, thread_fn)
        .expect("failed to start main thread");
    proc
}

kcounter!(EXCEPTIONS_USER, "exceptions.user");
kcounter!(EXCEPTIONS_IRQ, "exceptions.irq");
kcounter!(EXCEPTIONS_PGFAULT, "exceptions.pgfault");

fn thread_fn(thread: CurrentThread) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
    Box::pin(run_user(thread))
}

async fn run_user(thread: CurrentThread) {
    kernel_hal::thread::set_current_thread(Some(thread.inner()));
    if thread.is_first_thread() {
        thread
            .handle_exception(ExceptionType::ProcessStarting)
            .await;
    };
    thread.handle_exception(ExceptionType::ThreadStarting).await;

    loop {
        // wait
        let mut ctx = thread.wait_for_run().await;
        if thread.state() == ThreadState::Dying {
            break;
        }

        // run
        trace!("go to user: {:#x?}", ctx);
        debug!("switch to {}|{}", thread.proc().name(), thread.name());
        let tmp_time = kernel_hal::timer::timer_now().as_nanos();

        // * Attention
        // The code will enter a magic zone from here.
        // `enter_uspace` will be executed into a wrapped library where context switching takes place.
        // The details are available in the `trapframe` crate on crates.io.
        kernel_hal::thread::entering_user();
        ctx.enter_uspace();
        kernel_hal::thread::left_user();

        // Back from the userspace
        let time = kernel_hal::timer::timer_now().as_nanos() - tmp_time;
        thread.time_add(time);
        trace!("back from user: {:#x?}", ctx);
        EXCEPTIONS_USER.add(1);

        // handle trap/interrupt/syscall
        if let Err(e) = handler_user_trap(&thread, ctx).await {
            if let ExceptionType::ThreadExiting = e {
                break;
            }
            thread.handle_exception(e).await;
        }
    }
    thread.handle_exception(ExceptionType::ThreadExiting).await;
}

async fn handler_user_trap(
    thread: &CurrentThread,
    mut ctx: Box<UserContext>,
) -> Result<(), ExceptionType> {
    let reason = ctx.trap_reason();

    if let TrapReason::Syscall = reason {
        let num = syscall_num(&ctx);
        let args = syscall_args(&ctx);
        let from_vdso = thread
            .proc()
            .syscall_may_come_from(ctx.get_field(UserContextField::InstrPointer));
        ctx.advance_pc(reason);
        #[cfg(target_arch = "aarch64")]
        if from_vdso {
            skip_sysret_barrier(thread, &mut ctx);
        }
        thread.put_context(ctx);
        let mut syscall = zircon_syscall::Syscall { thread, thread_fn };
        if !from_vdso {
            // Zircon takes syscalls from the vDSO only: a `syscall`
            // instruction elsewhere is `ZX_EXCP_POLICY_ERROR` with
            // `ZX_EXCP_POLICY_CODE_BAD_SYSCALL`, never dispatched
            // (`Threads.BadSyscallCaller`). Without this, such a syscall ran
            // -- and `BadSyscallCaller`'s number 1 (`zx_bti_pin` here)
            // hung the guest.
            syscall.bad_syscall(num as u32).await;
            return Ok(());
        }
        let ret = syscall.syscall(num as u32, args).await as usize;
        thread
            .with_context(|ctx| ctx.set_field(UserContextField::ReturnValue, ret))
            .map_err(|_| ExceptionType::ThreadExiting)?;
        return Ok(());
    }

    thread.put_context(ctx);
    match reason {
        TrapReason::Interrupt(vector) => {
            EXCEPTIONS_IRQ.add(1); // FIXME
            kernel_hal::interrupt::handle_irq(vector);
            // Involuntary, like the Linux personality's trap path: the thread
            // asked for nothing, an interrupt landed on it. `yield_now` would
            // file it in the voluntary-yield lane, which only drains once no
            // urgent notify is left on the CPU's queue.
            kernel_hal::thread::preempt_now().await;
            Ok(())
        }
        TrapReason::PageFault(vaddr, flags) => {
            EXCEPTIONS_PGFAULT.add(1);
            info!("page fault from user mode @ {:#x}({:?})", vaddr, flags);
            let vmar = thread.proc().vmar();
            vmar.handle_page_fault(vaddr, flags).map_err(|err| {
                error!(
                    "failed to handle page fault from user mode @ {:#x}({:?}): {:?}\n{:#x?}",
                    vaddr,
                    flags,
                    err,
                    thread.context_cloned()
                );
                ExceptionType::FatalPageFault
            })
        }
        TrapReason::UndefinedInstruction => Err(ExceptionType::UndefinedInstruction),
        TrapReason::SoftwareBreakpoint => Err(ExceptionType::SoftwareBreakpoint),
        TrapReason::HardwareBreakpoint => Err(ExceptionType::HardwareBreakpoint),
        TrapReason::UnalignedAccess => Err(ExceptionType::UnalignedAccess),
        TrapReason::GernelFault(_) => Err(ExceptionType::General),
        _ => unreachable!(),
    }
}

/// The three words the arm64 vDSO lays after every `svc`, at the
/// `CODE_SYSRET_*` return site the kernel lands on: `dsb nsh`, `isb` and
/// `brk #0`, then the stub's `ret`.
#[cfg(target_arch = "aarch64")]
const SYSRET_BARRIER: [u32; 3] = [0xd503_379f, 0xd503_3fdf, 0xd420_0000];

/// Resume a vDSO syscall past its return-site barrier.
///
/// The arm64 vDSO's stubs are `mov x16, #N; svc #0; dsb nsh; isb; brk #0;
/// ret` (every one of them: `llvm-objdump -d prebuilt/zircon/arm64/libzircon.so`).
/// Resumed at the word after the `svc`, as the hardware's `ELR` says, the
/// thread runs the two barriers and then the `brk`, which is a software
/// breakpoint: with no debugger attached that kills the process after its
/// first syscall. Measured on the hosted aarch64 build in an arm64 VM, on
/// userboot's first `zx_object_wait_one`. Nothing architectural happens
/// between the `svc` and the `ret` -- the barriers order speculation, the
/// `brk` is never meant to run -- so the kernel resumes at the `ret`, which
/// is what the guest observes of a syscall that returned: `x0` and control
/// back at the caller. Only for a pc that carries exactly those three
/// words, read through the address space, so a `brk` anywhere else is still
/// the breakpoint it is.
#[cfg(target_arch = "aarch64")]
fn skip_sysret_barrier(thread: &CurrentThread, ctx: &mut UserContext) {
    let pc = ctx.get_field(UserContextField::InstrPointer);
    let mut words = [0u8; 12];
    if thread.proc().vmar().read_memory(pc, &mut words) != Ok(words.len()) {
        return;
    }
    let read = |at: usize| u32::from_le_bytes(words[at..at + 4].try_into().unwrap());
    if [read(0), read(4), read(8)] == SYSRET_BARRIER {
        ctx.set_field(UserContextField::InstrPointer, pc + words.len());
    }
}

fn syscall_num(ctx: &UserContext) -> usize {
    let regs = ctx.general();
    cfg_if! {
        if #[cfg(target_arch = "x86_64")] {
            regs.rax
        } else if #[cfg(target_arch = "aarch64")] {
            regs.x16
        } else if #[cfg(target_arch = "riscv64")] {
            // `t0`, not `a7`. Fuchsia's riscv64 syscall ABI keeps the number
            // out of the argument registers, exactly as aarch64 keeps it in
            // `x16`: `a0`-`a7` are the eight arguments and `t0` is the
            // number. Reading `a7` read the EIGHTH ARGUMENT as the syscall
            // number, so every call with fewer than eight arguments
            // dispatched on whatever junk `a7` happened to hold.
            //
            // Measured, not remembered -- the stubs in the prebuilt
            // `libzircon.so` for riscv64 say so themselves:
            //
            // ```text
            // 0000000000000cde4 <zx_channel_read>:
            //     cde4: li   t0, 0x8      # CHANNEL_READ = 8
            //     cde6: ecall
            // 000000000000d12e <zx_process_exit>:
            //     d12e: li   t0, 0x61     # PROCESS_EXIT = 97
            //     d132: ecall
            // ```
            regs.t0
        } else {
            unimplemented!()
        }
    }
}

fn syscall_args(ctx: &UserContext) -> [usize; 8] {
    let regs = ctx.general();
    cfg_if! {
        if #[cfg(target_arch = "x86_64")] {
            if cfg!(feature = "libos") {
                x86_64_libos_args(regs, ctx.error_code() == SYSCALL_INSTRUCTION)
            } else {
                [regs.rdi, regs.rsi, regs.rdx, regs.r10, regs.r8, regs.r9, regs.r12, regs.r13]
            }
        } else if #[cfg(target_arch = "aarch64")] {
            [regs.x0, regs.x1, regs.x2, regs.x3, regs.x4, regs.x5, regs.x6, regs.x7]
        } else if #[cfg(target_arch = "riscv64")] {
            [regs.a0, regs.a1, regs.a2, regs.a3, regs.a4, regs.a5, regs.a6, regs.a7]
        } else {
            unimplemented!()
        }
    }
}

/// The error code the libos fault bridge writes for a syscall that arrived
/// through a `syscall` instruction, which is every syscall of a guest that
/// boots the real vDSO. Zero for one that jumped into the fncall entry from
/// a `call`ed stub, which is what the Linux personality's patched musl and
/// aarch64's rebuilt vDSO do.
#[cfg(all(target_arch = "x86_64", target_os = "linux", feature = "libos"))]
const SYSCALL_INSTRUCTION: usize = kernel_hal::fault_bridge::SYSCALL_INSTRUCTION;
#[cfg(all(
    target_arch = "x86_64",
    not(all(target_os = "linux", feature = "libos"))
))]
const SYSCALL_INSTRUCTION: usize = usize::MAX;

/// Where a libos guest's eight arguments are, which depends on how it came in.
///
/// Through a `syscall` instruction (the real vDSO, trapped by the host), the
/// stub has already followed Zircon's x86-64 syscall ABI: the fourth argument
/// moved to `r10` (the instruction overwrites `rcx`), the seventh and eighth
/// into `r12` and `r13`. Through a `call`ed stub that jumped into the fncall
/// entry, the C calling convention still holds: the fourth in `rcx`, the
/// last two on the stack, which the entry has already popped the return
/// address off.
#[cfg(target_arch = "x86_64")]
fn x86_64_libos_args(
    regs: &kernel_hal::context::GeneralRegs,
    from_syscall_instruction: bool,
) -> [usize; 8] {
    if from_syscall_instruction {
        return [
            regs.rdi, regs.rsi, regs.rdx, regs.r10, regs.r8, regs.r9, regs.r12, regs.r13,
        ];
    }
    let arg7 = unsafe { (regs.rsp as *const usize).read() };
    let arg8 = unsafe { (regs.rsp as *const usize).add(1).read() };
    [
        regs.rdi, regs.rsi, regs.rdx, regs.rcx, regs.r8, regs.r9, arg7, arg8,
    ]
}

/// The seven vDSO entry points that build a time out of `DATA_TIME_VALUES`
/// and the raw tick counter, each paired with the kernel-routed stub the same
/// blob already ships for it.
///
/// The list is not a guess: it is every function in
/// `prebuilt/zircon/x64/libzircon.so` whose disassembly references
/// `DATA_TIME_VALUES`, minus `_zx_ticks_per_second` (which reads only the
/// frequency word, and for which the blob ships no kernel-routed variant),
/// plus `zx_deadline_after`, which reads nothing itself but `call`s
/// `_zx_clock_get_monotonic` by address -- an internal call no amount of
/// symbol rewriting would catch, which is exactly why the blob carries a
/// `_via_kernel_mono` stub for it.
///
/// Each target was read instruction by instruction to confirm it reaches the
/// kernel without touching the page: the two `_via_kernel_ticks` variants are
/// deliberately NOT in this list, because they get the ticks from the kernel
/// and then still scale them with the page's numerator and denominator -- and
/// a zero denominator is the one value the blob answers with `ud2`.
///
/// This is Fuchsia's own mechanism under Fuchsia's own condition: its
/// `VDso::Create` redirects these names when the platform's tick counter
/// cannot be read from userspace. The stubs are the blob's; all we choose is
/// which variant each public name resolves to.
#[cfg(any(
    test,
    target_arch = "x86_64",
    target_arch = "riscv64",
    target_arch = "aarch64"
))]
const VDSO_KERNEL_CLOCK_REDIRECTS: [(&str, &str); 7] = [
    (
        "zx_clock_get_monotonic",
        "CODE_SYSCALL_zx_clock_get_monotonic_via_kernel",
    ),
    (
        "zx_clock_get_boot",
        "CODE_SYSCALL_zx_clock_get_boot_via_kernel",
    ),
    ("zx_ticks_get", "CODE_SYSCALL_zx_ticks_get_via_kernel"),
    (
        "zx_ticks_get_boot",
        "CODE_SYSCALL_zx_ticks_get_boot_via_kernel",
    ),
    ("zx_deadline_after", "CODE_deadline_after_via_kernel_mono"),
    ("zx_clock_read_mapped", "CODE_clock_read_mapped_via_kernel"),
    (
        "zx_clock_get_details_mapped",
        "CODE_clock_get_details_mapped_via_kernel",
    ),
];

/// Where to write, and what, to point every entry point of
/// [`VDSO_KERNEL_CLOCK_REDIRECTS`] at its kernel-routed stub: the file offset
/// of the `st_value` of its `.dynsym` entry, and the stub's address.
///
/// Userboot resolves the vDSO's exports through `.dynsym`, so this is the
/// whole of the redirect: the bytes of the functions are untouched and both
/// the public `zx_` alias and the `_zx_` one move together, since a program
/// can link either.
///
/// All or nothing, which is why the offsets are collected before any of them
/// is used. A stub `resolve` cannot find, a `.dynsym` whose file offset is not
/// its mapped address, an entry point the table does not carry twice: any of
/// them answers `None`, so the caller keeps the old behaviour rather than a
/// half-redirected vDSO where `zx_deadline_after` and
/// `zx_clock_get_monotonic` disagree about which clock they are on.
#[cfg(any(
    test,
    target_arch = "x86_64",
    target_arch = "riscv64",
    target_arch = "aarch64"
))]
fn vdso_time_redirect_writes(
    vdso: &[u8],
    resolve: impl Fn(&str) -> Option<u64>,
) -> Option<Vec<(usize, u64)>> {
    /// `Elf64_Sym` and the offset of `st_value` inside one.
    const SYM_SIZE: usize = 24;
    const SYM_VALUE_OFFSET: usize = 8;

    let elf = ElfFile::new(vdso).ok()?;
    let dynsym = elf.find_section_by_name(".dynsym")?;
    let dynstr = elf.find_section_by_name(".dynstr")?;
    // The VMO holds the file image and the mapping is by virtual address, so a
    // write at the file offset is only visible to the guest while the two
    // agree. They do in every vDSO in `prebuilt/` (the first `LOAD` segment
    // starts at offset 0 and address 0), and this is the check that keeps a
    // future blob that relaid them out from being silently half-patched.
    if dynsym.offset() != dynsym.address() {
        return None;
    }
    let (table_offset, table_size) = (dynsym.offset() as usize, dynsym.size() as usize);
    let (names_offset, names_size) = (dynstr.offset() as usize, dynstr.size() as usize);
    if table_offset.checked_add(table_size)? > vdso.len()
        || names_offset.checked_add(names_size)? > vdso.len()
    {
        return None;
    }
    let names = &vdso[names_offset..names_offset + names_size];
    let name_at = |index: usize| -> Option<&str> {
        let rest = names.get(index..)?;
        let end = rest.iter().position(|&b| b == 0)?;
        core::str::from_utf8(&rest[..end]).ok()
    };

    let mut writes: Vec<(usize, u64)> = Vec::new();
    for (public, target) in VDSO_KERNEL_CLOCK_REDIRECTS {
        // The stubs are `LOCAL HIDDEN`, so they live in `.symtab` and not in
        // `.dynsym`; the caller's `resolve` reads the former.
        let address = match resolve(target) {
            Some(address) => address,
            None => {
                warn!("vdso: no {} in the blob", target);
                return None;
            }
        };
        let mut found = 0;
        for index in 0..table_size / SYM_SIZE {
            let entry = table_offset + index * SYM_SIZE;
            let name_index =
                u32::from_ne_bytes(vdso[entry..entry + 4].try_into().unwrap()) as usize;
            let Some(name) = name_at(name_index) else {
                continue;
            };
            // Both aliases: the weak `zx_foo` and the strong `_zx_foo`.
            if name == public || (name.starts_with('_') && &name[1..] == public) {
                writes.push((entry + SYM_VALUE_OFFSET, address));
                found += 1;
            }
        }
        if found != 2 {
            warn!("vdso: {} has {} dynsym entries, expected 2", public, found);
            return None;
        }
    }
    Some(writes)
}

/// Apply [`vdso_time_redirect_writes`] to the vDSO's image. `false` means
/// nothing was written and the caller must keep the old behaviour.
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "riscv64",
    target_arch = "aarch64"
))]
fn redirect_vdso_time_to_kernel(vdso: &[u8], vdso_vmo: &Arc<VmObject>) -> bool {
    let Ok(elf) = ElfFile::new(vdso) else {
        return false;
    };
    let Some(writes) = vdso_time_redirect_writes(vdso, |name| elf.get_symbol_address(name)) else {
        return false;
    };
    for (offset, address) in writes {
        // A failed write on a VMO this function created a moment ago means the
        // object is unusable; there is no half-redirected vDSO to recover to
        // and the boot is over either way.
        vdso_vmo
            .write(offset, &address.to_ne_bytes())
            .expect("vdso: cannot rewrite the dynamic symbol table");
    }
    true
}

/// Fill the vDSO's `DATA_TIME_VALUES` page so userspace computes the same
/// monotonic clock the kernel does. See the call site for the layout and for
/// what shipping it unwritten did.
///
/// Two regimes, and the page is honest in both:
///
/// - The TSC is fit for userspace to read directly. The page gets this boot's
///   base and scale and the entry points are left as they are, so a clock read
///   costs no syscall. This is the only case there used to be.
/// - It is not (QEMU under TCG, where CPUID declines to call the TSC
///   invariant). Then no scale can be published that stays true, so the time
///   entry points are redirected to the stubs that ask the kernel -- and the
///   tick becomes the nanosecond, which is the unit the kernel answers those
///   syscalls in, so the page gets `1_000_000_000` ticks per second and the
///   identity scale. Every field is then true of the clock the guest actually
///   reads, instead of the `0xDEADBEEFDEADBEEF` marker the blob ships, which
///   read as a NEGATIVE monotonic time and put every deadline in the past.
///
/// `vdso.kernel_clock=off` keeps the second case as it was before this change:
/// the page stays on the blob's marker. It is the escape hatch for a machine
/// where going through the kernel costs more than a wrong clock, and it is the
/// only way back to that behaviour.
///
/// Writing nothing is always the safe outcome: the page then keeps the blob's
/// own contents, so a missing symbol costs the old behaviour rather than a
/// wrong clock.
#[allow(unused_variables)]
fn write_vdso_time_values(vdso: &[u8], vdso_vmo: &Arc<VmObject>, cmdline: &str) {
    // riscv64 as well as x86_64: its vDSO reads `rdtime` through the same
    // page, with the same layout (checked instruction by instruction in
    // `prebuilt/zircon/riscv64/libzircon.so`: `zx_clock_get_monotonic` is
    // `ld +0x18; rdtime; ld +0x18; bne; lw +0x24; lw +0x20; add; j Scale`,
    // and `zx_ticks_per_second` a single `ld +0x08`). While this was x86_64
    // only, every riscv64 program read the marker: `get_monotonic` answered
    // `-2401053088661560045`, so the futex and clock tests failed and every
    // wait with a deadline hung the suite.
    #[cfg(any(
        target_arch = "x86_64",
        target_arch = "riscv64",
        target_arch = "aarch64"
    ))]
    {
        /// Offsets within `DATA_TIME_VALUES`. See the call site for what each
        /// one is and which vDSO entry point reads it.
        const OFF_TICKS_PER_SECOND: usize = 0x08;
        const OFF_BOOT_OFFSET: usize = 0x10;
        const OFF_TICKS_OFFSET: usize = 0x18;
        const OFF_NUMERATOR: usize = 0x20;
        const OFF_DENOMINATOR: usize = 0x24;

        let (numerator, denominator, ticks_per_second, offset) =
            match kernel_hal::timer::vdso_tsc_ratio() {
                // The kernel's own monotonic time is `(tsc - base) * num / den`;
                // the vDSO adds instead of subtracting, so what goes on the page
                // is the negation. Wrapping is the point, not an accident: the
                // vDSO adds the two as machine words and the sum is the small
                // positive tick count.
                Some((numerator, denominator, ticks_per_second)) => (
                    numerator,
                    denominator,
                    ticks_per_second,
                    0u64.wrapping_sub(kernel_hal::timer::vdso_tsc_base()),
                ),
                None if kernel_hal::cmdline::is_off(cmdline, "vdso.kernel_clock") => {
                    warn!(
                        "vdso: no usable TSC ratio and vdso.kernel_clock=off; \
                         leaving DATA_TIME_VALUES as shipped"
                    );
                    return;
                }
                None => {
                    if !redirect_vdso_time_to_kernel(vdso, vdso_vmo) {
                        warn!(
                            "vdso: no usable TSC ratio and no kernel-routed stubs; \
                             leaving DATA_TIME_VALUES as shipped"
                        );
                        return;
                    }
                    info!("vdso: no usable TSC ratio; time calls routed through the kernel");
                    // The redirected stubs answer in nanoseconds, so that is
                    // what a tick is now: rate 1e9, identity scale, no offset.
                    // The identity also means the one reader left on the page,
                    // `_zx_ticks_per_second`, agrees with `zx_ticks_get`, and
                    // that a denominator of zero -- the blob's `ud2` -- can no
                    // longer reach a guest from here.
                    (1, 1, 1_000_000_000, 0)
                }
            };
        let elf = ElfFile::new(vdso).unwrap();
        let Some(base) = elf.get_symbol_address("DATA_TIME_VALUES") else {
            warn!("vdso: no DATA_TIME_VALUES symbol; leaving the clock as shipped");
            return;
        };
        let base = base as usize;
        // The monotonic offset goes down last of all: it is the seqlock, so
        // publishing it is what tells the vDSO the rest is already in place.
        vdso_vmo
            .write(base + OFF_TICKS_PER_SECOND, &ticks_per_second.to_ne_bytes())
            .unwrap();
        vdso_vmo
            .write(base + OFF_DENOMINATOR, &denominator.to_ne_bytes())
            .unwrap();
        vdso_vmo
            .write(base + OFF_NUMERATOR, &numerator.to_ne_bytes())
            .unwrap();
        vdso_vmo
            .write(base + OFF_BOOT_OFFSET, &offset.to_ne_bytes())
            .unwrap();
        vdso_vmo
            .write(base + OFF_TICKS_OFFSET, &offset.to_ne_bytes())
            .unwrap();
        info!(
            "vdso: time values set (offset={:#x}, {}/{} ns per tick, {} ticks/s)",
            offset, numerator, denominator, ticks_per_second
        );
    }
}

/// The boot option that asks for a chunk of RAM to be set aside for the
/// physical-VMO tests: `kernel.test.ram.reserve=SIZE`.
const TEST_RAM_RESERVE: &str = "kernel.test.ram.reserve=";

/// Serve `kernel.test.ram.reserve=SIZE` the way Zircon does: take `SIZE`
/// bytes of contiguous RAM out of the allocator for good and publish where
/// they are as `kernel.test.ram.reserve=SIZE,PADDR`, which is what the
/// core tests read back out of `boot-options.txt`.
///
/// `GetTestPhysVmo` in the core tests' helpers is all-or-nothing: with the
/// mmio resource in hand -- which the standalone test always has -- it
/// `EXPECT`s the reservation to be there and then dereferences it anyway, so
/// `VmoClone2TestCase.NoPhysical` did not fail, it took the whole test
/// process down with `#UD` and every case shuffled after it with it. A line
/// that already names a `PADDR` is left alone, and so is one whose `SIZE`
/// cannot be read; if the RAM is not there, the line stays as asked and the
/// test dies as before, with a warning saying why.
fn reserve_test_ram(boot_options: &str) -> alloc::string::String {
    let mut out = alloc::string::String::with_capacity(boot_options.len() + 24);
    for (n, line) in boot_options.split('\n').enumerate() {
        if n > 0 {
            out.push('\n');
        }
        let Some(size) = line
            .strip_prefix(TEST_RAM_RESERVE)
            .filter(|value| !value.contains(','))
            .and_then(parse_boot_int)
        else {
            out.push_str(line);
            continue;
        };
        let frames = kernel_hal::mem::PhysFrame::new_contiguous(pages(size as usize), 0);
        let Some(first) = frames.first() else {
            warn!(
                "kernel.test.ram.reserve: no {:#x} contiguous bytes to set aside",
                size
            );
            out.push_str(line);
            continue;
        };
        let paddr = first.paddr();
        // For the life of the kernel: the test process maps it as physical
        // memory whenever it likes, and nothing else may ever be handed it.
        core::mem::forget(frames);
        use core::fmt::Write;
        let _ = write!(out, "{}{:#x},{:#x}", TEST_RAM_RESERVE, size, paddr);
    }
    out
}

/// An integer the way Zircon's boot options read one: decimal, or hex with
/// a `0x` prefix, with an optional sign.
fn parse_boot_int(value: &str) -> Option<u64> {
    let value = value.strip_prefix('+').unwrap_or(value);
    match value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => value.parse().ok(),
    }
}

/// This kernel's command line (options separated by `:`) as the guest reads
/// it, with `separator` between the options.
///
/// A `--gtest_filter=` carries one exception. gtest separates patterns with
/// `:` too -- `Suite.*:-Suite.A:Suite.B` runs a suite minus two cases -- and
/// that colon cannot travel through this kernel's own separator. A comma
/// stands in for it: a comma is no part of any gtest pattern (gtest gives it
/// no meaning, and a test name cannot contain one), so inside that one option
/// it is turned back into the colon gtest wants. What the harness gets out of
/// it is a way to keep a case that never finishes OUT of the guest while the
/// rest of its suite runs; before, one such case ate the suite's whole run.
fn guest_options(cmdline: &str, separator: char) -> alloc::string::String {
    let mut out = alloc::string::String::with_capacity(cmdline.len());
    for (i, option) in cmdline.split(':').enumerate() {
        if i > 0 {
            out.push(separator);
        }
        if option.starts_with("--gtest_filter=") {
            out.push_str(&option.replace(',', ":"));
        } else {
            out.push_str(option);
        }
    }
    out
}

#[cfg(test)]
mod guest_options_tests {
    use super::guest_options;

    #[test]
    fn the_kernel_s_colons_become_the_guest_s_separator() {
        assert_eq!(
            guest_options("LOG=warn:userboot.shutdown:k=v", ' '),
            "LOG=warn userboot.shutdown k=v"
        );
        assert_eq!(guest_options("LOG=warn:k=v", '\n'), "LOG=warn\nk=v");
        assert_eq!(guest_options("", ' '), "");
        assert_eq!(guest_options("single", '\n'), "single");
    }

    #[test]
    fn a_comma_in_the_gtest_filter_is_gtest_s_colon_and_nowhere_else() {
        assert_eq!(
            guest_options(
                "LOG=warn:--gtest_filter=Threads.*,-Threads.A,Threads.B:k=a,b",
                '\n'
            ),
            "LOG=warn\n--gtest_filter=Threads.*:-Threads.A:Threads.B\nk=a,b"
        );
        // A reservation keeps its `size,address` pair whole.
        assert_eq!(
            guest_options(
                "kernel.test.ram.reserve=0x1000,0x5000:--gtest_filter=A.*",
                ' '
            ),
            "kernel.test.ram.reserve=0x1000,0x5000 --gtest_filter=A.*"
        );
    }
}

#[cfg(test)]
mod test_ram_reserve_tests {
    use super::*;

    #[test]
    fn the_size_is_read_as_the_boot_options_read_it() {
        assert_eq!(parse_boot_int("0x200000"), Some(0x20_0000));
        assert_eq!(parse_boot_int("0X10"), Some(16));
        assert_eq!(parse_boot_int("4096"), Some(4096));
        assert_eq!(parse_boot_int("+8"), Some(8));
        assert_eq!(parse_boot_int("lots"), None);
        assert_eq!(parse_boot_int(""), None);
    }

    /// The option gets its RAM and its address; every other line, and a
    /// line that already carries an address, goes through untouched.
    #[test]
    fn the_reservation_is_made_once_and_published_with_its_address() {
        let out = reserve_test_ram(
            "LOG=warn\nkernel.test.ram.reserve=0x4000\nkernel.test.ram.reserve=0x1000,0x5000\n--gtest_filter=A.*",
        );
        let mut lines = out.split('\n');
        assert_eq!(lines.next(), Some("LOG=warn"));
        let reserved = lines.next().unwrap();
        let (size, paddr) = reserved
            .strip_prefix(TEST_RAM_RESERVE)
            .and_then(|v| v.split_once(','))
            .expect("the reservation names its size and its address");
        assert_eq!(size, "0x4000");
        let paddr = parse_boot_int(paddr).expect("an address");
        assert_eq!(paddr % PAGE_SIZE as u64, 0, "page aligned");
        assert_eq!(lines.next(), Some("kernel.test.ram.reserve=0x1000,0x5000"));
        assert_eq!(lines.next(), Some("--gtest_filter=A.*"));
        assert_eq!(lines.next(), None);
        // The RAM stays taken: a second reservation lands elsewhere.
        let again = reserve_test_ram("kernel.test.ram.reserve=0x4000");
        assert_ne!(again, reserved, "the same frames were handed out twice");
    }
}

#[cfg(test)]
mod zbi_cmdline_tests {
    use super::*;
    use alloc::string::String;

    /// The standard check value for CRC-32: `crc32("123456789")`.
    #[test]
    fn the_checksum_is_the_crc32_everyone_elses_is() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(b""), 0);
    }

    /// A one-item container, built the way the prebuilt's own header is.
    fn container(items: &[(u32, &[u8])]) -> Vec<u8> {
        let mut out = alloc::vec![0u8; ZBI_HEADER_SIZE];
        let put = |buf: &mut [u8], off: usize, value: u32| {
            buf[off..off + 4].copy_from_slice(&value.to_le_bytes());
        };
        put(&mut out, 0, 0x544f_4f42); // 'BOOT'
        put(&mut out, 8, 0x868c_f7e6);
        put(&mut out, 12, ZBI_FLAGS_VERSION);
        put(&mut out, 24, ZBI_ITEM_MAGIC);
        put(&mut out, 28, 0x4a87_e8d6);
        for &(item_type, payload) in items {
            let mut header = alloc::vec![0u8; ZBI_HEADER_SIZE];
            put(&mut header, 0, item_type);
            put(&mut header, 4, payload.len() as u32);
            put(&mut header, 12, ZBI_FLAGS_VERSION);
            put(&mut header, 24, ZBI_ITEM_MAGIC);
            put(&mut header, 28, 0x4a87_e8d6);
            out.extend_from_slice(&header);
            out.extend_from_slice(payload);
            while out.len() % 8 != 0 {
                out.push(0);
            }
        }
        let len = (out.len() - ZBI_HEADER_SIZE) as u32;
        out[4..8].copy_from_slice(&len.to_le_bytes());
        out
    }

    fn cmdlines(zbi: &[u8]) -> Vec<String> {
        let mut seen = Vec::new();
        for_each_zbi_cmdline(zbi, |line| seen.push(String::from(line)));
        seen
    }

    /// This is the bug: what the kernel was given on its command line has to
    /// come back out of the ZBI the guest reads, next to what the prebuilt
    /// already carried -- not instead of it.
    #[test]
    fn the_appended_line_joins_the_one_already_there() {
        let base = container(&[(ZBI_TYPE_CMDLINE, b"userboot.test.next=test/x\0")]);
        assert_eq!(cmdlines(&base), ["userboot.test.next=test/x"]);
        let grown = zbi_with_extra_cmdline(&base, "core-tests=FutexTest.WaitTimeout").unwrap();
        assert_eq!(
            cmdlines(&grown),
            [
                "userboot.test.next=test/x",
                "core-tests=FutexTest.WaitTimeout"
            ],
            "the guest must see both items"
        );
    }

    /// The appended item has to survive a reader that checks the checksum, and
    /// the span it covers is the header with its own `crc32` field zeroed
    /// followed by the unpadded payload.
    #[test]
    fn the_appended_item_carries_a_checksum_that_checks_out() {
        let base = container(&[]);
        let grown = zbi_with_extra_cmdline(&base, "k=v").unwrap();
        let at = ZBI_HEADER_SIZE;
        let word = |off: usize| u32::from_le_bytes(grown[off..off + 4].try_into().unwrap());
        assert_eq!(word(at + 12) & ZBI_FLAGS_CRC32, ZBI_FLAGS_CRC32);
        let len = word(at + 4) as usize;
        assert_eq!(len, 4, "payload is `k=v` and a NUL");
        let mut span = grown[at..at + ZBI_HEADER_SIZE].to_vec();
        span[28..32].copy_from_slice(&[0; 4]);
        span.extend_from_slice(&grown[at + ZBI_HEADER_SIZE..at + ZBI_HEADER_SIZE + len]);
        assert_eq!(crc32(&span), word(at + 28));
    }

    /// The container's own length has to grow with it, and stay 8-aligned, or
    /// every reader stops before the new item -- which is indistinguishable
    /// from the bug this fixes.
    #[test]
    fn the_container_length_grows_to_cover_the_new_item() {
        let base = container(&[]);
        let grown = zbi_with_extra_cmdline(&base, "k=v").unwrap();
        let len = u32::from_le_bytes(grown[4..8].try_into().unwrap()) as usize;
        assert_eq!(len + ZBI_HEADER_SIZE, grown.len());
        assert_eq!(grown.len() % 8, 0);
    }

    /// Nothing to add, or nothing that can be extended: the caller hands the
    /// guest the ZBI untouched rather than a container it cannot parse.
    #[test]
    fn an_unusable_container_is_declined_instead_of_corrupted() {
        assert!(zbi_with_extra_cmdline(&container(&[]), "").is_none());
        assert!(zbi_with_extra_cmdline(&[], "k=v").is_none());
        assert!(zbi_with_extra_cmdline(&[0u8; 8], "k=v").is_none());
        // A container header whose length runs past the end of the buffer.
        let mut truncated = container(&[(ZBI_TYPE_CMDLINE, b"k=v\0")]);
        truncated[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(zbi_with_extra_cmdline(&truncated, "k=v").is_none());
    }
}

#[cfg(test)]
mod vdso_time_redirect_tests {
    use super::*;
    use alloc::string::String;
    use alloc::vec;

    /// The vDSO the libos build boots carries every symbol the redirect needs.
    ///
    /// This is what the libos build now depends on. `write_vdso_time_values`
    /// was gated `not(feature = "libos")` on the grounds that "libos has no
    /// vDSO -- processes are host threads", which is not true of the Zircon
    /// personality: `main` maps a vDSO and the guest thread
    /// executes its code. With the gate on, `DATA_TIME_VALUES` stayed on the
    /// `0xDEADBEEFDEADBEEF` marker the blob ships, so every deadline
    /// userspace computed was that marker plus the elapsed ticks. Measured in
    /// this container: a `zx_futex_wait` deadline arriving as
    /// `0xdeadd0f66c824c61`, which the kernel reads as a time long past, so
    /// the wait returned `TIMED_OUT` without ever blocking and
    /// `FutexTest.RequeueCycleStressTest` spun for ever (86727 timed-out
    /// waits and not one requeue).
    ///
    /// The redirect declines in silence when a symbol is missing (that is
    /// deliberate -- a half-redirected vDSO is worse), so a blob that lost
    /// one would put the clock back on the marker with nothing but an `info!`
    /// to say so. Hence a test on the real blob, not on a synthetic ELF: this
    /// one checks the bytes that actually ship.
    ///
    /// Checked on both blobs: the real one, which x86_64 libos boots since
    /// its `syscall` instructions are trapped by the host, and the rebuilt
    /// one aarch64 libos still boots.
    #[test]
    fn the_libos_vdso_carries_every_stub_the_redirect_needs() {
        for name in ["libzircon", "libzircon-libos"] {
            the_vdso_carries_every_stub_the_redirect_needs(
                name,
                match name {
                    "libzircon" => boot_library!("libzircon"),
                    _ => boot_library!("libzircon-libos"),
                },
            );
        }
    }

    fn the_vdso_carries_every_stub_the_redirect_needs(name: &str, vdso: &[u8]) {
        // Aligned, like the boot path's: `xmas-elf` reads the section
        // table in place and an unaligned image finds no symbols at all.
        let elf = ElfFile::new(vdso).unwrap_or_else(|e| panic!("{} is not an ELF: {}", name, e));
        assert!(
            elf.get_symbol_address("DATA_TIME_VALUES").is_some(),
            "no DATA_TIME_VALUES: the clock page cannot be written at all"
        );
        for (public, stub) in VDSO_KERNEL_CLOCK_REDIRECTS {
            assert!(
                elf.get_symbol_address(stub).is_some(),
                "no {}, so {} cannot be routed through the kernel",
                stub,
                public
            );
            assert!(
                elf.get_symbol_address(public).is_some(),
                "no {} to redirect",
                public
            );
        }
        assert!(
            vdso_time_redirect_writes(vdso, |name| elf.get_symbol_address(name)).is_some(),
            "the redirect declines on {}",
            name
        );
    }

    /// Offset of `st_value` inside an `Elf64_Sym`, and the entry's size.
    const SYM_VALUE_OFFSET: usize = 8;
    const SYM_SIZE: usize = 24;

    /// The address `resolve` hands back for every stub, so that a write can be
    /// recognised by its value alone.
    const STUB: u64 = 0xc0de_0000;

    /// Build a 64-bit shared object carrying nothing but a `.dynsym` holding
    /// `names` in order, the `.dynstr` for it and a `.shstrtab`.
    ///
    /// `dynsym_address` is what the section header claims as the mapped
    /// address, which the code under test requires to equal the file offset.
    fn elf_with_dynsym(names: &[&str], same_address: bool) -> Vec<u8> {
        const EHDR: usize = 64;
        const SHDR: usize = 64;
        let section_names = b"\0.shstrtab\0.dynstr\0.dynsym\0";
        let (shstrtab_idx, dynstr_idx, dynsym_idx) = (1u32, 11u32, 19u32);

        let mut dynstr = vec![0u8];
        let mut name_offsets = Vec::new();
        for name in names {
            name_offsets.push(dynstr.len() as u32);
            dynstr.extend_from_slice(name.as_bytes());
            dynstr.push(0);
        }
        let mut dynsym = vec![0u8; SYM_SIZE]; // the mandatory null entry
        for offset in &name_offsets {
            let mut entry = [0u8; SYM_SIZE];
            entry[..4].copy_from_slice(&offset.to_le_bytes());
            entry[4] = 0x12; // GLOBAL FUNC
            entry[6..8].copy_from_slice(&9u16.to_le_bytes());
            dynsym.extend_from_slice(&entry);
        }

        // Layout: header, four section headers, then the three section bodies.
        let shoff = EHDR;
        let shstrtab_off = shoff + 4 * SHDR;
        let dynstr_off = shstrtab_off + section_names.len();
        let dynsym_off = dynstr_off + dynstr.len();
        let total = dynsym_off + dynsym.len();

        let mut out = vec![0u8; total];
        out[..4].copy_from_slice(b"\x7fELF");
        out[4] = 2; // ELFCLASS64
        out[5] = 1; // ELFDATA2LSB
        out[6] = 1; // EV_CURRENT
        out[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        out[18..20].copy_from_slice(&0x3eu16.to_le_bytes()); // EM_X86_64
        out[20..24].copy_from_slice(&1u32.to_le_bytes());
        out[40..48].copy_from_slice(&(shoff as u64).to_le_bytes());
        out[54..56].copy_from_slice(&(EHDR as u16).to_le_bytes()); // e_ehsize
        out[58..60].copy_from_slice(&(SHDR as u16).to_le_bytes()); // e_shentsize
        out[60..62].copy_from_slice(&4u16.to_le_bytes()); // e_shnum
        out[62..64].copy_from_slice(&1u16.to_le_bytes()); // e_shstrndx

        let mut put_shdr =
            |index: usize, name: u32, kind: u32, address: u64, offset: usize, size: usize| {
                let base = shoff + index * SHDR;
                out[base..base + 4].copy_from_slice(&name.to_le_bytes());
                out[base + 4..base + 8].copy_from_slice(&kind.to_le_bytes());
                out[base + 16..base + 24].copy_from_slice(&address.to_le_bytes());
                out[base + 24..base + 32].copy_from_slice(&(offset as u64).to_le_bytes());
                out[base + 32..base + 40].copy_from_slice(&(size as u64).to_le_bytes());
            };
        put_shdr(0, 0, 0, 0, 0, 0); // SHT_NULL
        put_shdr(1, shstrtab_idx, 3, 0, shstrtab_off, section_names.len()); // STRTAB
        put_shdr(2, dynstr_idx, 3, 0, dynstr_off, dynstr.len()); // STRTAB
        put_shdr(
            3,
            dynsym_idx,
            11, // SHT_DYNSYM
            if same_address { dynsym_off as u64 } else { 0 },
            dynsym_off,
            dynsym.len(),
        );
        out[shstrtab_off..shstrtab_off + section_names.len()].copy_from_slice(section_names);
        out[dynstr_off..dynstr_off + dynstr.len()].copy_from_slice(&dynstr);
        out[dynsym_off..dynsym_off + dynsym.len()].copy_from_slice(&dynsym);
        out
    }

    /// Both spellings of every entry point the redirect covers.
    fn every_alias() -> Vec<String> {
        let mut names = Vec::new();
        for (public, _) in VDSO_KERNEL_CLOCK_REDIRECTS {
            names.push(String::from(public));
            names.push(String::from("_") + public);
        }
        names
    }

    fn writes_for(names: &[String], same_address: bool) -> Option<Vec<(usize, u64)>> {
        let borrowed: Vec<&str> = names.iter().map(|name| name.as_str()).collect();
        let image = elf_with_dynsym(&borrowed, same_address);
        vdso_time_redirect_writes(&image, |_| Some(STUB))
    }

    /// One write per alias, each landing on that alias's `st_value` and
    /// carrying the stub's address.
    #[test]
    fn every_alias_of_every_entry_point_gets_the_stub() {
        let names = every_alias();
        let writes = writes_for(&names, true).expect("the table has all of them");
        assert_eq!(writes.len(), 14);
        // Every write carries the stub and sits at the same place inside its
        // own entry, which is `st_value` and not some byte next to it.
        let residue = (writes[0].0 - SYM_VALUE_OFFSET) % SYM_SIZE;
        for (offset, address) in &writes {
            assert_eq!(*address, STUB);
            assert_eq!(
                (offset - SYM_VALUE_OFFSET) % SYM_SIZE,
                residue,
                "a write landed mid-entry"
            );
        }
        let mut offsets: Vec<usize> = writes.iter().map(|(offset, _)| *offset).collect();
        offsets.sort_unstable();
        offsets.dedup();
        assert_eq!(offsets.len(), 14, "two writes to the same place");
    }

    /// The whole point of returning a list rather than writing as it goes: one
    /// missing stub and the vDSO is left alone, not half redirected.
    #[test]
    fn a_stub_the_blob_does_not_carry_cancels_the_whole_redirect() {
        let names = every_alias();
        let borrowed: Vec<&str> = names.iter().map(|name| name.as_str()).collect();
        let image = elf_with_dynsym(&borrowed, true);
        let missing = VDSO_KERNEL_CLOCK_REDIRECTS[3].1;
        assert!(
            vdso_time_redirect_writes(&image, |name| (name != missing).then_some(STUB)).is_none()
        );
    }

    /// An entry point present under one spelling only. Redirecting just that
    /// one would leave a program linking the other alias on the broken clock.
    #[test]
    fn an_entry_point_with_only_one_alias_cancels_the_whole_redirect() {
        let mut names = every_alias();
        let dropped = names
            .iter()
            .position(|name| name == "_zx_deadline_after")
            .unwrap();
        names.remove(dropped);
        assert!(writes_for(&names, true).is_none());
    }

    /// A `.dynsym` whose file offset is not its mapped address: the write
    /// would go somewhere the guest never reads.
    #[test]
    fn a_dynsym_mapped_elsewhere_is_declined() {
        let names = every_alias();
        assert!(writes_for(&names, true).is_some());
        assert!(writes_for(&names, false).is_none());
    }

    /// Not an ELF at all.
    #[test]
    fn a_blob_that_is_not_an_elf_is_declined() {
        assert!(vdso_time_redirect_writes(b"not an elf at all", |_| Some(STUB)).is_none());
    }
}

/// Every architecture's Zircon syscall ABI: the register the number arrives
/// in, and the eight the arguments arrive in, spelled as names.
///
/// All three are listed unconditionally, and the test below checks all three,
/// so the x86_64 the CI runs its tests on catches a mistake in the riscv64 or
/// aarch64 rows. A table behind a `cfg` would have checked only the row of
/// the machine running the test, which is exactly how this went unnoticed:
/// `syscall_num` read `a7` on riscv64 while `syscall_args` passed that same
/// `a7` as the eighth argument, so the kernel took **the eighth argument as
/// the syscall number** and any call with fewer than eight arguments
/// dispatched on whatever junk the register held. Measured against the
/// prebuilt `libzircon.so`, whose riscv64 stubs are `li t0, <number>; ecall`.
///
/// This is documentation, and the test over it only proves the rows are
/// self-consistent. What proves the *code* right is
/// `the_syscall_number_is_never_read_from_an_argument_register`, which runs
/// [`syscall_num`] and [`syscall_args`] themselves.
#[cfg(test)]
const SYSCALL_ABIS: [(&str, &str, [&str; 8]); 3] = [
    // libos passes x86_64's last two arguments on the stack; the row below is
    // the bare-metal one, which is what the invariant is about.
    (
        "x86_64",
        "rax",
        ["rdi", "rsi", "rdx", "r10", "r8", "r9", "r12", "r13"],
    ),
    (
        "aarch64",
        "x16",
        ["x0", "x1", "x2", "x3", "x4", "x5", "x6", "x7"],
    ),
    (
        "riscv64",
        "t0",
        ["a0", "a1", "a2", "a3", "a4", "a5", "a6", "a7"],
    ),
];

#[cfg(test)]
mod syscall_abi_tests {
    #[cfg(target_arch = "x86_64")]
    use super::x86_64_libos_args;
    use super::{syscall_args, syscall_num, SYSCALL_ABIS};
    use kernel_hal::context::UserContext;

    /// The value written into general register slot `i`. Far from any real
    /// syscall number, and unique per slot, so the number a register read
    /// yields names the register it came from.
    const MARK: usize = 0x5a5a_0000;

    /// What the x86_64 libos path finds on the user stack. Distinct from
    /// every `MARK`, so a stack-sourced argument cannot be mistaken for a
    /// register-sourced one.
    #[cfg(all(target_arch = "x86_64", feature = "libos"))]
    const STACK_MARK: usize = 0x7b7b_0000;

    /// Run the production accessors against a context whose every general
    /// register holds a value unique to it, and check that the number did not
    /// come out of an argument register.
    ///
    /// This is the test that would have caught the bug. The table above is
    /// only a table: putting `a7` back in its riscv64 row fails
    /// `no_architecture_takes_its_syscall_number_from_an_argument_register`,
    /// but putting `regs.a7` back in `syscall_num` would not have, because
    /// nothing there reads the code. This does.
    #[test]
    fn the_syscall_number_is_never_read_from_an_argument_register() {
        let mut ctx = UserContext::default();
        // Written as slots rather than by field name on purpose: naming them
        // would mean one list per architecture, which is the duplication
        // this test exists to remove. `GeneralRegs` is `#[repr(C)]` and
        // every field is a `usize`, on all three architectures.
        let slots = core::mem::size_of::<kernel_hal::context::GeneralRegs>()
            / core::mem::size_of::<usize>();
        #[allow(unsafe_code)]
        // SAFETY: `GeneralRegs` is `#[repr(C)]` with `slots` fields, all of
        // them `usize`, so it has the layout of `[usize; slots]` and the
        // borrow of `ctx` keeps it alive and exclusive for the slice.
        let regs: &mut [usize] = unsafe {
            core::slice::from_raw_parts_mut(ctx.general_mut() as *mut _ as *mut usize, slots)
        };
        for (i, slot) in regs.iter_mut().enumerate() {
            *slot = MARK + i;
        }

        // x86_64's libos path takes its last two arguments off the user
        // stack, so the stack pointer has to point at memory this test owns.
        #[cfg(all(target_arch = "x86_64", feature = "libos"))]
        let stack = [STACK_MARK, STACK_MARK + 1];
        #[cfg(all(target_arch = "x86_64", feature = "libos"))]
        {
            ctx.general_mut().rsp = stack.as_ptr() as usize;
        }

        let number = syscall_num(&ctx);
        let args = syscall_args(&ctx);
        assert!(
            !args.contains(&number),
            "syscall_num read the same register syscall_args passes as \
             argument {}: the kernel takes an argument as the syscall number",
            args.iter().position(|a| *a == number).unwrap_or(0) + 1,
        );
    }

    /// The two ways into a libos kernel leave the arguments in different
    /// places, and the loader reads each where its stub put them: a `syscall`
    /// instruction's in `r10`/`r12`/`r13`, a `call`ed stub's in `rcx` and on
    /// the stack. Reading a trapped `syscall`'s arguments the `call`ed way
    /// hands the kernel the stub's saved `r12`/`r13` as the seventh and
    /// eighth argument -- `zx_channel_read_etc`'s `actual_bytes` pointer --
    /// which is how userboot answered `INVALID_ARGS` to its first read and
    /// died in `memset` on a pointer of `0xaa`s before this split existed.
    #[test]
    #[cfg(target_arch = "x86_64")]
    fn a_libos_guest_s_arguments_are_read_where_its_stub_left_them() {
        let mut regs = kernel_hal::context::GeneralRegs::default();
        regs.rdi = 1;
        regs.rsi = 2;
        regs.rdx = 3;
        regs.rcx = 0x4c;
        regs.r10 = 0x4a;
        regs.r8 = 5;
        regs.r9 = 6;
        regs.r12 = 0x7a;
        regs.r13 = 0x8a;
        let stack = [0x7c_usize, 0x8c];
        regs.rsp = stack.as_ptr() as usize;
        assert_eq!(
            x86_64_libos_args(&regs, true),
            [1, 2, 3, 0x4a, 5, 6, 0x7a, 0x8a],
            "a syscall instruction: Zircon's register ABI"
        );
        assert_eq!(
            x86_64_libos_args(&regs, false),
            [1, 2, 3, 0x4c, 5, 6, 0x7c, 0x8c],
            "a called stub: the C calling convention"
        );
    }

    #[test]
    fn no_architecture_takes_its_syscall_number_from_an_argument_register() {
        for (arch, number, args) in SYSCALL_ABIS {
            assert!(
                !args.contains(&number),
                "on {} the syscall number register {} is also argument {}: \
                 the kernel would read an argument as the number",
                arch,
                number,
                args.iter().position(|a| *a == number).unwrap_or(0) + 1,
            );
        }
    }

    #[test]
    fn no_architecture_passes_one_register_as_two_arguments() {
        for (arch, _, args) in SYSCALL_ABIS {
            for (i, a) in args.iter().enumerate() {
                assert!(
                    !args[..i].contains(a),
                    "on {} the register {} is passed as two different \
                     arguments",
                    arch,
                    a
                );
            }
        }
    }
}

#[cfg(test)]
mod boot_tests {
    //! The pieces of `run_userboot` that decide something before userboot runs:
    //! which userboot the ZBI asks for, how big a stack it gets, and what the
    //! vDSO's clock page says when this machine has no TSC userspace can read
    //! (every host test, and QEMU under TCG). Each on the blobs that ship.

    use super::*;
    use alloc::vec;

    /// A ZBI container of `CMDLINE` items, laid out as `for_each_zbi_cmdline`
    /// reads one: a 32-byte container header, then each item's 32-byte header
    /// and its payload padded to 8.
    fn zbi(cmdlines: &[&str]) -> Vec<u8> {
        let mut out = vec![0u8; ZBI_HEADER_SIZE];
        for line in cmdlines {
            let mut header = [0u8; ZBI_HEADER_SIZE];
            header[0..4].copy_from_slice(&ZBI_TYPE_CMDLINE.to_le_bytes());
            header[4..8].copy_from_slice(&(line.len() as u32).to_le_bytes());
            out.extend_from_slice(&header);
            out.extend_from_slice(line.as_bytes());
            out.resize((out.len() + 7) & !7, 0);
        }
        let len = (out.len() - ZBI_HEADER_SIZE) as u32;
        out[4..8].copy_from_slice(&len.to_le_bytes());
        out
    }

    #[test]
    fn the_test_userboot_is_chosen_only_when_the_zbi_asks_for_it() {
        assert!(zbi_selects_test_userboot(&zbi(&[
            "kernel.select.userboot=userboot-test.so"
        ])));
        assert!(!zbi_selects_test_userboot(&zbi(&[
            "kernel.select.userboot=userboot.so"
        ])));
        assert!(!zbi_selects_test_userboot(&zbi(&["console=ttyS0"])));
        assert!(!zbi_selects_test_userboot(&zbi(&[])));
        // A word that merely ends in the option is not the option.
        assert!(!zbi_selects_test_userboot(&zbi(&[
            "xkernel.select.userboot=userboot-test"
        ])));
        // The last one said wins, across items as across words.
        assert!(!zbi_selects_test_userboot(&zbi(&[
            "kernel.select.userboot=userboot-test",
            "kernel.select.userboot=userboot",
        ])));
        assert!(zbi_selects_test_userboot(&zbi(&[
            "kernel.select.userboot=userboot kernel.select.userboot=userboot-test"
        ])));
        // A container too short to have a header asks for nothing.
        assert!(!zbi_selects_test_userboot(&[0u8; 8]));
    }

    #[test]
    fn a_container_whose_items_run_past_its_end_is_read_no_further() {
        let mut z = zbi(&["kernel.select.userboot=userboot-test"]);
        // The item claims more payload than the container holds.
        z[ZBI_HEADER_SIZE + 4..ZBI_HEADER_SIZE + 8].copy_from_slice(&4096u32.to_le_bytes());
        assert!(!zbi_selects_test_userboot(&z));
        // And a container that claims more than there is.
        let mut z = zbi(&["kernel.select.userboot=userboot-test"]);
        z[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(!zbi_selects_test_userboot(&z));
    }

    #[test]
    fn userboot_gets_the_stack_its_elf_asks_for_in_whole_pages() {
        for (name, blob) in [
            ("userboot", &boot_library!("userboot")[..]),
            ("userboot-test", boot_library!("userboot-test")),
        ] {
            let elf = ElfFile::new(blob).expect(name);
            let size = elf_stack_size(&elf);
            assert_eq!(
                size % PAGE_SIZE,
                0,
                "{}: {:#x} is not whole pages",
                name,
                size
            );
            let asked = elf
                .program_iter()
                .find(|ph| ph.get_type() == Ok(xmas_elf::program::Type::OsSpecific(0x6474_e551)))
                .map(|ph| ph.mem_size() as usize)
                .filter(|s| *s != 0);
            match asked {
                Some(asked) => assert!(
                    size >= asked && size - asked < PAGE_SIZE,
                    "{}: asked {:#x}, given {:#x}",
                    name,
                    asked,
                    size
                ),
                None => assert_eq!(size, 256 * 1024, "{}: Zircon's default", name),
            }
        }
    }

    /// The vDSO as a VMO, the way `run_userboot` makes one.
    fn vdso_vmo(vdso: &[u8]) -> Arc<VmObject> {
        let vmo = VmObject::new_paged(vdso.len() / PAGE_SIZE + 1);
        vmo.write(0, vdso).unwrap();
        vmo
    }

    fn bytes_of(vmo: &VmObject, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        vmo.read(0, &mut out).unwrap();
        out
    }

    fn time_values(vdso: &[u8], vmo: &VmObject) -> (u64, u64, u64, u32, u32) {
        let base = ElfFile::new(vdso)
            .unwrap()
            .get_symbol_address("DATA_TIME_VALUES")
            .expect("the vDSO has its clock page") as usize;
        let mut page = [0u8; 0x28];
        vmo.read(base, &mut page).unwrap();
        let u64_at = |o: usize| u64::from_ne_bytes(page[o..o + 8].try_into().unwrap());
        let u32_at = |o: usize| u32::from_ne_bytes(page[o..o + 4].try_into().unwrap());
        (
            u64_at(0x08),
            u64_at(0x10),
            u64_at(0x18),
            u32_at(0x20),
            u32_at(0x24),
        )
    }

    #[test]
    fn without_a_usable_tsc_the_clock_page_says_nanoseconds_and_the_calls_go_to_the_kernel() {
        assert!(
            kernel_hal::timer::vdso_tsc_ratio().is_none(),
            "the host HAL has no TSC for userspace"
        );
        for (name, vdso) in [
            ("libzircon", &boot_library!("libzircon")[..]),
            ("libzircon-libos", boot_library!("libzircon-libos")),
        ] {
            let vmo = vdso_vmo(vdso);
            write_vdso_time_values(vdso, &vmo, "");
            // One tick is one nanosecond, the unit the kernel answers in, with
            // the identity scale: a denominator of zero (the blob's `ud2`) and
            // the shipped marker are both gone.
            assert_eq!(
                time_values(vdso, &vmo),
                (1_000_000_000, 0, 0, 1, 1),
                "{}: the clock page",
                name
            );
            // And the entry points were pointed at the kernel's stubs: the image
            // changed beyond the page.
            let page = ElfFile::new(vdso)
                .unwrap()
                .get_symbol_address("DATA_TIME_VALUES")
                .unwrap() as usize;
            let after = bytes_of(&vmo, vdso.len());
            let changed: Vec<usize> = (0..vdso.len()).filter(|&i| after[i] != vdso[i]).collect();
            assert!(
                changed.iter().any(|&i| !(page..page + 0x28).contains(&i)),
                "{}: the time entry points were left reading the page",
                name
            );
        }
    }

    #[test]
    fn kernel_clock_off_leaves_the_vdso_exactly_as_it_shipped() {
        let vdso = boot_library!("libzircon");
        let vmo = vdso_vmo(vdso);
        // The kernel command line is `KEY=value` pairs between colons.
        write_vdso_time_values(vdso, &vmo, "LOG=warn:vdso.kernel_clock=off");
        let after = bytes_of(&vmo, vdso.len());
        let first = (0..vdso.len()).find(|&i| after[i] != vdso[i]);
        assert_eq!(first, None, "the hatch wrote to the vDSO");
    }

    #[test]
    fn a_vdso_that_is_not_an_elf_is_not_redirected() {
        let junk = vec![0x5au8; 4096];
        let vmo = vdso_vmo(&junk);
        assert!(!redirect_vdso_time_to_kernel(&junk, &vmo));
        assert!(bytes_of(&vmo, junk.len()) == junk);
    }

    #[test]
    fn the_kernel_counters_reach_userboot_as_named_vmos_with_a_valid_header() {
        let (desc, arena) = kcounter_vmos();
        assert_eq!(desc.name(), "counters/desc");
        assert_eq!(arena.name(), "counters/arena");
        use zircon_object::util::kcounter::DescriptorVmoHeader;
        let mut header = [0u8; core::mem::size_of::<DescriptorVmoHeader>()];
        desc.read(0, &mut header).unwrap();
        let shipped: [u8; core::mem::size_of::<DescriptorVmoHeader>()] =
            unsafe { core::mem::transmute(DescriptorVmoHeader::default()) };
        assert_eq!(header, shipped);
    }
}
