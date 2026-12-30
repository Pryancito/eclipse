//! Run Linux process and manage trap/interrupt/syscall.

use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use core::{future::Future, pin::Pin};
use linux_object::signal::{
    MachineContext, SigInfo, Signal, SignalAction, SignalCode, SignalStack, SignalUserContext,
    Sigset, SIG_DFL, SIG_IGN,
};

use kernel_hal::context::{TrapReason, UserContext, UserContextField};
use kernel_hal::interrupt::intr_on;
use linux_object::fs::{
    vfs::{FileSystem, INode},
    INodeExt,
};
use linux_object::thread::{CurrentThreadExt, LinuxThread, LinuxThreadExt, ThreadExt};
// `Abi` is only consumed by the x86_64-gated FreeBSD-personality paths; the
// unconditional import broke riscv64/aarch64 builds (`deny(warnings)`).
#[cfg(target_arch = "x86_64")]
use linux_object::process::Abi;
use linux_object::process::INIT_PID;
use linux_object::signal::SignalActionFlags;
use linux_object::{loader::LinuxElfLoader, process::ProcessExt};
use zircon_object::task::{CurrentThread, Process, Thread, ThreadState};
use zircon_object::{
    object::{KernelObject, KoID},
    vm::{VmAddressRegion, USER_STACK_PAGES},
    ZxError, ZxResult,
};

fn comm_from_path(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The x86-64 SysV red zone: 128 bytes below `rsp` that a leaf function may be
/// using right now, so a signal frame must start below them. Doubled here for
/// margin, and kept on every architecture because it only costs stack.
const RED_ZONE_MAX_SIZE: usize = 0x100;

/// Where the signal frame goes: the address the first object is pushed below.
///
/// Linux's `get_sigframe()`. `SA_ONSTACK` moves the frame to the top of the
/// alternate signal stack, which is the whole point of `sigaltstack(2)`: a
/// `SIGSEGV` handler for a blown stack cannot run on the stack that just blew.
/// The red zone is skipped only when we stay on the interrupted stack -- the
/// alternate stack has no live frames to preserve -- and `None` means the
/// frame has nowhere to go (`sp` so low that stepping past the red zone would
/// wrap), which Linux answers with a forced `SIGSEGV`.
fn sigframe_top(user_sp: usize, alt: &SignalStack, want_alt_stack: bool) -> Option<usize> {
    if want_alt_stack && alt.usable_from(user_sp) {
        return alt.sp.checked_add(alt.size);
    }
    user_sp.checked_sub(RED_ZONE_MAX_SIZE)
}

/// Fault in, for writing, every page of `[base, end)`: a range the caller has
/// already found inside one writable user mapping, about to be written by
/// the kernel through a raw pointer.
fn prefault_writable(
    vmar: &Arc<zircon_object::vm::VmAddressRegion>,
    base: usize,
    end: usize,
) -> ZxResult {
    const PAGE: usize = 4096;
    let mut page = base & !(PAGE - 1);
    while page < end {
        vmar.handle_page_fault(
            page,
            kernel_hal::MMUFlags::WRITE | kernel_hal::MMUFlags::USER,
        )?;
        page += PAGE;
    }
    Ok(())
}

/// Does `[base, base + len)` lie inside one writable user mapping?
///
/// The kernel writes the signal frame through a raw pointer, so this is the
/// `access_ok()` Linux does before `copy_to_user`: `sp` is whatever the
/// interrupted program left in the stack register, and a program is free to
/// leave anything there. `ranges` is `(start, end, writable)` per mapping.
/// One mapping, not several adjacent ones: a frame split across a boundary is
/// not something a real stack does, and treating it as fine would mean
/// trusting the gap between them.
fn frame_fits_writable(ranges: &[(usize, usize, bool)], base: usize, len: usize) -> bool {
    let end = match base.checked_add(len) {
        Some(end) => end,
        None => return false,
    };
    ranges
        .iter()
        .any(|&(start, stop, writable)| writable && base >= start && end <= stop)
}

/// Create and run a single Linux process as PID 1 on virtual terminal 0.
///
/// Used by the libos example/tests, where one program is the whole system.
pub fn run(args: Vec<String>, envs: Vec<String>, rootfs: Arc<dyn FileSystem>) -> Arc<Process> {
    spawn(args, envs, rootfs, 0, None, INIT_PID, true, true).expect("run: program not found")
}

/// Create and run the configured per-terminal SHELL on virtual terminal `vt`
/// with the fixed Linux `pid` (the reserved 101.. range). Returns `None` when
/// the shell cannot be started so boot can continue with other VTs and INIT.
///
/// `shared_root` lets extra per-VT shells reuse the primary shell's mounted
/// root filesystem (by `Arc`) instead of re-scanning disks. The one-time boot
/// work (network init, fstab mount, console clear) runs only for `vt == 0`.
pub fn run_shell_on_vt(
    args: Vec<String>,
    envs: Vec<String>,
    rootfs: Arc<dyn FileSystem>,
    vt: usize,
    shared_root: Option<Arc<dyn INode>>,
    pid: KoID,
) -> Option<Arc<Process>> {
    spawn(
        args,
        envs,
        rootfs,
        vt,
        shared_root,
        pid,
        /* boot_work */ vt == 0,
        /* foreground */ true,
    )
}

/// Spawn the INIT process as PID 1 if its binary exists, returning `None`
/// otherwise so the machine can boot without a PID 1 init (e.g. when
/// `/bin/busybox` is not installed). Runs on the primary console (vt 0).
///
/// `boot_work` should be set only when no shell has already performed the
/// one-time boot setup (network init, fstab mount).
pub fn run_init_if_present(
    args: Vec<String>,
    envs: Vec<String>,
    rootfs: Arc<dyn FileSystem>,
    shared_root: Option<Arc<dyn INode>>,
    boot_work: bool,
) -> Option<Arc<Process>> {
    if args.is_empty() || args[0].is_empty() {
        return None;
    }
    // A network namespace with a card of its own gets a stack, forked
    // from init.
    #[cfg(feature = "zircon-gateway")]
    linux_object::net::netns::set_stack_starter(netns_stack::start);
    if !program_exists(&args[0], &shared_root, &rootfs) {
        warn!(
            "INIT {:?} not present on root or initramfs; booting WITHOUT a PID 1 init (only the per-terminal shells run). Expected /sbin/init (default INIT=/sbin/init -> eclipse-init, busybox init fallback); rebuild the rootfs or set INIT= in rboot.conf.",
            args[0]
        );
        return None;
    }
    let init = args[0].clone();
    // `foreground = false`: init shares vt 0 with the primary shell and must not
    // seize its foreground process group (that would wedge the shell on SIGTTIN).
    let proc = spawn(
        args,
        envs,
        rootfs,
        0,
        shared_root,
        INIT_PID,
        boot_work,
        false,
    );
    if proc.is_none() {
        // The binary exists but could not be started (unreadable, malformed
        // ELF, or blocked by the hunter exec policy — see the preceding
        // `spawn:`/`hunter:` console line for which). Don't silently end up
        // with no PID 1: make the fallback to the terminal shell explicit.
        warn!(
            "INIT {:?} present but FAILED to start (see the spawn/hunter line above); falling back to the shell as the lifetime process",
            init
        );
    } else {
        info!("INIT {:?} started as PID {}", init, INIT_PID);
    }
    proc
}

/// True if `path` resolves on the primary root (if any) or the initramfs.
/// Symlinks are followed (e.g. `/sbin/init` -> `/bin/busybox`), matching how
/// `spawn` loads the binary.
fn program_exists(
    path: &str,
    primary_root: &Option<Arc<dyn INode>>,
    rootfs: &Arc<dyn FileSystem>,
) -> bool {
    if let Some(root) = primary_root {
        if root.lookup_follow(path, FOLLOW_LINK_DEPTH).is_ok() {
            return true;
        }
    }
    rootfs
        .root_inode()
        .lookup_follow(path, FOLLOW_LINK_DEPTH)
        .is_ok()
}

/// Max symlink hops to follow when resolving an exec target (e.g.
/// `/sbin/init` -> `/bin/busybox`). A small bound prevents loops.
const FOLLOW_LINK_DEPTH: usize = 8;

/// Core process spawn. Returns `None` if `args[0]` cannot be found on the
/// process's root or the initramfs (instead of panicking) so optional
/// processes can be skipped gracefully. `boot_work` runs the one-time boot
/// setup (network init, fstab mount, console clear) and must happen once.
///
/// `foreground` seeds the VT's foreground process group with this process so an
/// interactive shell does not conclude it is backgrounded. It must be `false`
/// for a non-interactive PID 1 init that shares vt 0 with the primary shell —
/// otherwise init would steal vt 0's foreground group and wedge that shell on
/// `SIGTTIN`.
// Process bring-up genuinely needs all of these inputs (identity, filesystem,
// controlling terminal, job-control role); grouping them into a struct would
// only move the argument list, not reduce it.
#[allow(clippy::too_many_arguments)]
fn spawn(
    args: Vec<String>,
    envs: Vec<String>,
    rootfs: Arc<dyn FileSystem>,
    vt: usize,
    shared_root: Option<Arc<dyn INode>>,
    pid: KoID,
    boot_work: bool,
    foreground: bool,
) -> Option<Arc<Process>> {
    // Tell the process which VT it runs on. /etc/profile uses this to run the
    // serial terminal-size probe only where a reply can arrive (the serial
    // mirror follows the ACTIVE VT, i.e. VT 0 at boot) — on VTs 1..N the probe
    // could never be answered and blocked each shell ~0.3 s at boot.
    let mut envs = envs;
    envs.push(alloc::format!("ECLIPSE_VT={}", vt));
    info!(
        "spawn pid={} vt={}: args={:?}, envs={:?}",
        pid, vt, args, envs
    );
    if boot_work {
        linux_object::net::init();
        hunter::init();
    }
    let job = zircon_object::task::ROOT_JOB.clone();
    let proc =
        Process::create_linux(&job, rootfs.clone(), vt, shared_root, pid).expect("create_linux");
    let thread = Thread::create_linux(&proc).expect("create_linux thread");
    // Use the pivoted root (e.g. installed btrfs/ext2), not the initramfs SFS passed in.
    let root_inode = proc.linux().root_inode().clone();
    let loader = LinuxElfLoader {
        syscall_entry: kernel_hal::context::syscall_entry as *const () as usize,
        stack_pages: USER_STACK_PAGES,
        root_inode: root_inode.clone(),
        interp_lookup: None,
        // A process the kernel starts itself was asked for by nobody, so
        // there is no less-privileged caller whose environment it has to
        // distrust: `AT_SECURE` is 0 and the four ids are the ones the
        // freshly created process actually has.
        identity: proc.linux().aux_identity(false),
    };

    // Follow symlinks so a symlinked entry point (e.g. /sbin/init ->
    // /bin/busybox) loads the real ELF instead of the symlink's path text.
    let inode = match root_inode.lookup_follow(&args[0], FOLLOW_LINK_DEPTH) {
        Ok(inode) => inode,
        Err(e) => match rootfs
            .root_inode()
            .lookup_follow(&args[0], FOLLOW_LINK_DEPTH)
        {
            Ok(inode) => inode,
            Err(e2) => {
                warn!(
                    "process {:?} not found on root ({:?}) or initramfs ({:?}); skipping",
                    args[0], e, e2
                );
                return None;
            }
        },
    };
    let vmo = inode
        .read_as_vmo_cached()
        .unwrap_or_else(|e| panic!("failed to read process {:?}: {:?}", args[0], e));
    let path = args[0].clone();

    // hunter P8: verify binary integrity + path policy using a full 64-byte
    // header (e_ident/e_type/e_machine), matching the runtime execve gate
    // rather than the old 4-byte magic-only check.
    let mut header = [0u8; 64];
    let _ = vmo.read(0, &mut header);
    if !hunter::check_elf_binary(&path, &header)
        || !linux_object::fs::hunter_config::appraise(&[path.as_str()], &vmo)
    {
        warn!("spawn: binary {:?} blocked by hunter security policy", path);
        return None;
    }
    // Trusted only once both gates agreed, never before.
    hunter::learn_exec(&path);

    // Boot UX: clear to black right before the first graphic-console output
    // (prompt). No-op when graphic mode is disabled. Only when this process
    // performs the one-time boot setup (the primary terminal).
    if boot_work {
        kernel_hal::console::request_clear_graphic_on_next_write();
    }

    let pg_token = kernel_hal::vm::current_vmtoken();
    debug!("current pgt = {:#x}", pg_token);
    //调用zircon-object/src/task/thread.start设置好要执行的thread
    // Likewise, a malformed/incompatible ELF for the base program must fall
    // back rather than panic the kernel.
    let (entry, sp, initial_brk, execute_path, abi, arg_area, layout, auxv, sigreturn) =
        match loader.load(&proc.vmar(), &vmo, args.clone(), envs, path) {
            Ok(loaded) => loaded,
            Err(e) => {
                warn!("spawn: failed to load {:?}: {:?}; skipping", args[0], e);
                return None;
            }
        };
    // Record the ABI personality the loader detected so the trap handler routes
    // this process's syscalls (and the FreeBSD carry-flag return convention)
    // correctly.
    proc.linux().set_abi(abi);
    proc.linux().set_execute_path(&execute_path);
    proc.linux().set_cmdline(args);
    proc.linux().set_arg_area(arg_area);
    proc.linux().set_image_layout(Some(layout));
    proc.linux().set_auxv(auxv);
    proc.linux().set_sigreturn_trampoline(sigreturn);
    proc.linux().set_brk(initial_brk);
    proc.set_name(comm_from_path(&execute_path));

    // Make this process the foreground process group of its own tty before it
    // ever runs in user mode. `getpgid` reports each process's pgrp as its own
    // pid, so seeding the VT's foreground pgrp to `pid` makes
    // `tcgetpgrp == getpgrp`; otherwise it starts at 0, the shell concludes it
    // is a background job and spins on `kill(0, SIGTTIN)` (a tight, CPU-burning
    // enter_uspace loop that was previously hidden behind the handle_signal
    // self-deadlock). Seed it only here — after every fallible step has
    // succeeded — so a process that fails to load never leaves the VT pointing
    // at a pid that never started. Skipped for a non-interactive init that
    // shares vt 0 with the primary shell (see `foreground` above).
    //
    // And the VT is its CONTROLLING terminal, as a getty's `setsid` + open
    // makes the console a login shell's on Linux: the process leads a
    // session of its own (its sid is unset, which resolves to its pid), and
    // `/dev/tty`, `tcsetpgrp` and `tcgetsid` ask that record
    // (`linux_object::fs::ctty`). A shell without it would have no `/dev/tty`
    // (ENXIO) and every job-control ioctl would be ENOTTY. INIT is not given
    // one, as PID 1 has none on Linux.
    if foreground {
        linux_object::fs::stdio::set_vt_foreground_pgrp(vt, pid as i32);
        linux_object::fs::ctty::attach_console(&proc, vt);
    }

    // Entry register convention differs by ABI. FreeBSD/amd64 passes a pointer
    // to argc in %rdi and starts on an 8-mod-16 stack (`exec_setregs`,
    // sys/amd64/amd64/exec_machdep.c); Linux simply points %rsp at argc and
    // leaves the argument registers zero. `start_with_entry(entry, stack, arg1,
    // ..)` maps `stack` -> %rsp and `arg1` -> %rdi.
    #[cfg(target_arch = "x86_64")]
    let (start_sp, arg1) = if abi == Abi::Freebsd {
        (((sp - 8) & !0xf) + 8, sp)
    } else {
        (sp, 0)
    };
    #[cfg(not(target_arch = "x86_64"))]
    let (start_sp, arg1) = {
        let _ = abi;
        (sp, 0)
    };
    // `start_with` rather than `start_with_entry`, so an `ELFCLASS32` image's
    // first thread is marked for compatibility mode in the same breath as its
    // entry point. A thread cloned or forked from it inherits the flag with
    // the rest of its context; an `execve` sets it again from the new image.
    #[cfg(target_arch = "x86_64")]
    let compat32 = abi.is_32bit();
    thread
        .start_with(
            |ctx| {
                ctx.setup_uspace(entry, start_sp, &[arg1, 0, 0]);
                #[cfg(target_arch = "x86_64")]
                ctx.set_compat32(compat32);
            },
            thread_fn,
        )
        .expect("failed to start main thread");

    // Mount the non-root /etc/fstab entries (/boot/efi vfat, /home, …) as a
    // deferred kernel task, off the synchronous boot path: the blocking
    // block-device I/O would otherwise risk stalling boot before the shell
    // shows. Done once, by whoever performs the boot work.
    if boot_work {
        kernel_hal::thread::spawn(async {
            linux_object::fs::mount_fstab_deferred().await;
        });
        // Periodic load-average sampler (Linux samples from the scheduler
        // tick): keeps /proc/loadavg honest by sampling the run queue at
        // instants uncorrelated with whoever reads it.
        kernel_hal::thread::spawn(linux_object::loadavg::sampler_task());
    }

    Some(proc)
}

/// First syscall number of the Zircon gateway: a Linux-personality process
/// makes Zircon syscall `n` (the `zx-syscall-numbers.h` numbering) as
/// syscall `ZIRCON_GATEWAY_BASE + n`, with the arguments in the Linux
/// registers. Far above every Linux number on all three architectures, and
/// below 2^31 so a 32-bit `int` spells it too. A call with up to six
/// arguments takes them in registers (the rest read as 0); one with more
/// sets [`ZIRCON_GATEWAY_INDIRECT`] and passes a pointer to all eight.
///
/// This is how a userspace server or driver (the microkernel plan) gets at
/// channels, ports, VMOs and interrupts while still being an ordinary Linux
/// program. The handles live in the process's handle table, which its
/// threads share; nothing hands one to another process yet.
#[cfg(feature = "zircon-gateway")]
pub const ZIRCON_GATEWAY_BASE: usize = 0x5a00_0000;

/// Set in a gateway number (`ZIRCON_GATEWAY_BASE + (INDIRECT | n)`) when
/// the call takes more than six arguments: the first register then points
/// at an array of all eight.
#[cfg(feature = "zircon-gateway")]
pub const ZIRCON_GATEWAY_INDIRECT: u32 = 0x8000;

/// How many numbers the gateway reserves.
#[cfg(feature = "zircon-gateway")]
const ZIRCON_GATEWAY_LEN: usize = 0x1_0000;

#[cfg(feature = "zircon-gateway")]
static ZIRCON_GATEWAY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Turn the Zircon gateway on (`zircon.gateway=1`). Off, its numbers are
/// ordinary unknown Linux syscalls (`ENOSYS`).
#[cfg(feature = "zircon-gateway")]
pub fn set_zircon_gateway(enabled: bool) {
    ZIRCON_GATEWAY.store(enabled, core::sync::atomic::Ordering::Relaxed);
}

/// The Zircon syscall number a gateway syscall names, if `num` is one and
/// the gateway is on.
#[cfg(feature = "zircon-gateway")]
fn zircon_gateway_number(num: usize) -> Option<u32> {
    if !ZIRCON_GATEWAY.load(core::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    let n = num.checked_sub(ZIRCON_GATEWAY_BASE)?;
    (n < ZIRCON_GATEWAY_LEN).then_some(n as u32)
}

/// First gateway number past Zircon's own: calls Eclipse adds for Linux
/// processes, which have no Zircon counterpart.
#[cfg(feature = "zircon-gateway")]
pub const ECLIPSE_GATEWAY_EXT: u32 = 0x4000;

/// `eclipse_handle_to_fd(handle, flags) -> fd`: move `handle` (it needs
/// `ZX_RIGHT_TRANSFER`) out of the handle table into a new file descriptor,
/// a [`linux_object::fs::HandleFd`]. `flags` takes `O_CLOEXEC` and
/// `O_NONBLOCK`. The handle is consumed even when the call fails, as with
/// `zx_channel_write`.
#[cfg(feature = "zircon-gateway")]
pub const ECLIPSE_HANDLE_TO_FD: u32 = ECLIPSE_GATEWAY_EXT;

/// `eclipse_fd_to_handle(fd, flags, *handle_out) -> status`: put the handle
/// an fd holds into the handle table. With [`ECLIPSE_FD_TAKE`] the fd gives
/// it up (for every process sharing that open file); without, the handle
/// is duplicated, which needs `ZX_RIGHT_DUPLICATE`.
#[cfg(feature = "zircon-gateway")]
pub const ECLIPSE_FD_TO_HANDLE: u32 = ECLIPSE_GATEWAY_EXT + 1;

/// [`ECLIPSE_FD_TO_HANDLE`] flag: move the handle out of the fd.
#[cfg(feature = "zircon-gateway")]
pub const ECLIPSE_FD_TAKE: usize = 1;

/// `eclipse_redirect_syscalls(channel, *mask) -> status`: from now on, the
/// Linux syscalls whose bits are set in `mask` (`u64[8]`, bit `n` for
/// syscall `n`) become calls on `channel`, answered by whoever holds its
/// peer (see [`linux_object::process::syscall_redirect`] for the messages).
/// The handle needs `READ`, `WRITE` and `TRANSFER` and is consumed: the
/// process can no longer reach that end. Once per process, inherited by
/// `fork`, kept by `execve`; `exit`, `exit_group` and `rt_sigreturn` cannot
/// be redirected.
#[cfg(feature = "zircon-gateway")]
pub const ECLIPSE_REDIRECT_SYSCALLS: u32 = ECLIPSE_GATEWAY_EXT + 2;

/// `eclipse_redirect_memory(server, pid, addr, buf, len, flags) -> copied`:
/// the server of a redirect reaching its client's memory, where a
/// redirected syscall's pointer arguments point. `server` is the server's
/// end of the redirect channel (`READ` and `WRITE`); `pid` is the client
/// process, or one of its threads, as the request names it. Without
/// [`ECLIPSE_MEMORY_TO_CLIENT`] it copies `len` bytes from the client's
/// `addr` into the caller's `buf`; with it, the other way. It stops at the
/// first client page the client could not read (or write) itself and
/// answers how many bytes it copied, or a Zircon status: `NOT_FOUND` for no
/// such live process, `ACCESS_DENIED` for one this server does not serve,
/// `INVALID_ARGS` for a `buf` the caller cannot use.
#[cfg(feature = "zircon-gateway")]
pub const ECLIPSE_REDIRECT_MEMORY: u32 = ECLIPSE_GATEWAY_EXT + 3;

/// [`ECLIPSE_REDIRECT_MEMORY`] flag: copy from the server into the client.
#[cfg(feature = "zircon-gateway")]
pub const ECLIPSE_MEMORY_TO_CLIENT: usize = 1;

/// `eclipse_channel_reply_wait(channel, reply, reply_len, buf, buf_len,
/// *actual) -> status`: a server's whole turn in one syscall, as seL4's
/// `ReplyRecv`. Writes `reply` (bytes only; none when `reply_len` is 0) to
/// `channel`, then waits for the next message and reads it into `buf`,
/// with its length in `*actual`. Without it a server makes four syscalls
/// per request (write, a read that finds nothing, wait, read), and under a
/// syscall redirect each of those is on the client's critical path.
///
/// `channel` needs `READ` and `WRITE`. A message bigger than `buf_len`, or
/// carrying handles, stays queued: `BUFFER_TOO_SMALL`, its length in
/// `*actual`. `PEER_CLOSED` once the queue is empty and the peer gone. A
/// signal during the wait answers `ZX_ERR_INTERNAL_INTR_RETRY` with the
/// reply already sent: retry with `reply_len` 0.
#[cfg(feature = "zircon-gateway")]
pub const ECLIPSE_CHANNEL_REPLY_WAIT: u32 = ECLIPSE_GATEWAY_EXT + 4;

/// `eclipse_device_claim(kind, index, *claim) -> status`: take a device the
/// kernel left to userspace (`udriver=` on the command line, see
/// `zcore_drivers::user`) and get what driving it takes, written to
/// `claim` as eight `u64`s:
///
/// - word 0: the registers' VMO handle (low half) and a BTI handle (high
///   half). The VMO is physical and uncached, covers the pages holding the
///   register window, and maps through `eclipse_handle_to_fd` and `mmap`.
///   The BTI is what `zx_vmo_create_contiguous` and `zx_bti_pin` want for
///   DMA memory and its device addresses.
/// - word 1: the transport (low half: 1 = legacy virtio-mmio, 2 = modern
///   virtio-pci, 3 = plain PCI: `device_claim::ECLIPSE_TRANSPORT_PCI`) and the
///   interrupt line (high half, `u32::MAX` when unknown).
/// - word 2: where the window starts inside the VMO.
/// - word 3: the window's size.
/// - words 4 to 6: what the transport needs besides. Zero for virtio-mmio,
///   which keeps everything in its one window. For modern virtio-pci (2),
///   where the window is the memory BAR holding the four structures: the
///   offsets in the window of the common (low) and notify (high)
///   structures, of the ISR (low) and device (high) ones, then
///   `notify_off_multiplier`. Word 7, on either transport, is a handle to
///   the device's interrupt (0 when there is none to give: no line known,
///   or no controller to take it), for `zx_interrupt_wait` and
///   `zx_interrupt_bind`. A level-triggered line (virtio-mmio) is masked
///   when it fires and unmasked by the next wait or ack, so the driver
///   quiets the device in between; an MSI (virtio-pci) is not masked.
///
/// `kind` 1 is a virtio block device, 2 a virtio network card, 3 an Intel
/// 82574 network card (`e1000e`); 11 a PCI function named by its identity
/// (`udriver=pci-VVVV-DDDD@N`), whose `vendor << 16 | device` is argument 3
/// (`device_claim::ECLIPSE_DEVICE_PCI`). `NOT_FOUND` when no such device was
/// reserved, `ALREADY_BOUND` while a process has it: one driver per device
/// at a time. When that process terminates the kernel resets the device,
/// lets go of what was pinned for it and of its interrupt, and the device
/// can be claimed again -- a moment later, so a driver started on the heels
/// of another may see `ALREADY_BOUND` a few times first.
///
/// What this does not isolate yet: without an IOMMU the BTI hands out
/// physical addresses, so the device can be told to DMA anywhere; and a
/// window smaller than a page shares its page with its neighbours (QEMU
/// `virt` on aarch64 packs eight transports into one). It is for a driver
/// the system trusts, run in a process of its own.
#[cfg(feature = "zircon-gateway")]
pub const ECLIPSE_DEVICE_CLAIM: u32 = ECLIPSE_GATEWAY_EXT + 5;

/// How many `u64`s [`ECLIPSE_DEVICE_CLAIM`] writes.
#[cfg(feature = "zircon-gateway")]
const CLAIM_WORDS: usize = 8;

/// [`ECLIPSE_DEVICE_CLAIM`] kind: a virtio block device.
#[cfg(feature = "zircon-gateway")]
pub const ECLIPSE_DEVICE_VIRTIO_BLK: usize = 1;

/// [`ECLIPSE_DEVICE_CLAIM`] kind: a virtio network card.
#[cfg(feature = "zircon-gateway")]
pub const ECLIPSE_DEVICE_VIRTIO_NET: usize = 2;

/// [`ECLIPSE_DEVICE_CLAIM`] transport: legacy virtio over MMIO.
#[cfg(feature = "zircon-gateway")]
pub const ECLIPSE_TRANSPORT_VIRTIO_MMIO: u64 = 1;

/// [`ECLIPSE_DEVICE_CLAIM`] transport: modern virtio over PCI.
#[cfg(feature = "zircon-gateway")]
pub const ECLIPSE_TRANSPORT_VIRTIO_PCI: u64 = 2;

/// `eclipse_block_serve(fifo, window, sectors)`: give the kernel a disk that
/// this process drives. `fifo` is the end of a FIFO of 32-byte block
/// messages the kernel keeps, `window` a VMO the data passes through, and
/// `sectors` the disk's size in 512-byte sectors. The disk appears under
/// `/dev` (a `vdX`) like any hot-plugged one; the process answers each
/// message on the other end of the FIFO. Both handles go to the kernel.
#[cfg(feature = "zircon-gateway")]
pub const ECLIPSE_BLOCK_SERVE: u32 = ECLIPSE_GATEWAY_EXT + 6;

/// `eclipse_fifo_reply_wait(fifo, elem_size, buf, replies, room, *actual)
/// -> status`: [`ECLIPSE_CHANNEL_REPLY_WAIT`] for a FIFO, the turn of a
/// process that serves a device to the kernel ([`ECLIPSE_BLOCK_SERVE`]).
/// Writes the first `replies` elements of `buf` to
/// `fifo` (none when `replies` is 0), then waits until there is something
/// to read and reads up to `room` elements into the same `buf`, with their
/// count in `*actual` (a `usize`).
///
/// `fifo` needs `READ` and `WRITE`; `elem_size` is the FIFO's and `room` is
/// not zero, or `OUT_OF_RANGE`, which is also the answer to more replies
/// than the FIFO holds. Replies that do not all fit the other side's queue
/// end the call before the wait with `SHOULD_WAIT` and the number that went
/// in `*actual`. `PEER_CLOSED` once the queue is empty and the peer gone. A
/// signal during the wait answers `ZX_ERR_INTERNAL_INTR_RETRY` with the
/// replies already sent: retry with `replies` 0.
#[cfg(feature = "zircon-gateway")]
pub const ECLIPSE_FIFO_REPLY_WAIT: u32 = ECLIPSE_GATEWAY_EXT + 8;

/// `eclipse_interrupt_wait_for(interrupt, timeout_ns, *timestamp)`:
/// `zx_interrupt_wait` that gives up after `timeout_ns` nanoseconds with
/// `ZX_ERR_TIMED_OUT`, leaving the interrupt as if nobody had waited on it.
/// For a driver that must not sleep forever on a device that stopped
/// answering (a hung NVMe controller). The handle needs `WAIT`, as for
/// `zx_interrupt_wait`; a signal during the wait answers
/// `ZX_ERR_INTERNAL_INTR_RETRY`.
#[cfg(feature = "zircon-gateway")]
pub const ECLIPSE_INTERRUPT_WAIT_FOR: u32 = ECLIPSE_GATEWAY_EXT + 30;

/// `eclipse_netstack_serve(channel, max_datagram, address, prefix, gateway,
/// mac)`: this process
/// is a network stack, and `channel` is the end of a channel on which the
/// kernel tells it what the sockets it serves do and takes what arrives for
/// them ([`linux_object::net::user_stack`] has the messages). The handle
/// needs `READ` and `WRITE` and goes to the kernel. `max_datagram` is the
/// longest datagram the stack carries, from 1 to 65507 bytes: a longer one
/// is `EMSGSIZE` to the program that sends it. `address` is the stack's
/// IPv4 address, its four bytes in the order they are written as the bytes
/// of a big-endian number (10.0.9.15 is 0x0a00090f), or 0 for a stack that
/// does not say: what `getsockname` answers for a connection. One stack at
/// a time: `ALREADY_BOUND` while another process serves one. The sockets
/// are the machine's and outlive the process: when it dies the
/// connections it carried are over (`ENETDOWN`), and the next one served
/// is told of the sockets that listen or have a port.
///
/// `prefix`, `gateway` and `mac` say what the stack's card is: the bits of
/// its network's prefix (1 to 32), the gateway as `address` is written (0
/// when there is none) and the MAC as a number, its first byte the highest
/// of six. On a boot where every program's sockets are this stack's
/// (`linux_object::net::user_stack::boot`) the kernel shows that card among
/// the machine's interfaces for as long as the stack serves, to be looked
/// at (`ifconfig`, `ip`, `/proc/net`) and set (`ip addr`, `ip route`,
/// `ifconfig`), which the kernel asks of the stack on the channel; what it
/// has carried is what the stack says there as it goes. An `address` and a
/// `prefix` of 0 are a card with no address yet, shown without one.
///
/// Which sockets: those of every process; the `AF_INET6` ones carry IPv4
/// too. What one of those sockets sends to another at 127.0.0.0/8 or at
/// `address` stays in the kernel, which has both: the stack is not told.
#[cfg(feature = "zircon-gateway")]
pub const ECLIPSE_NETSTACK_SERVE: u32 = ECLIPSE_GATEWAY_EXT + 9;

/// `eclipse_net_borrow(index, window, rx_slots, tx_slots, *out) -> status`:
/// borrow a network card the kernel drives, for this process's network
/// stack. `index` counts the kernel's cards from 0, the loopback left out.
/// `window` is `(rx_slots + tx_slots) * 2048` bytes of this process's
/// memory, a slot each, receive slots first (at most 1024 and 32, or
/// `OUT_OF_RANGE`): the frames pass through it, copied by the kernel
/// during [`ECLIPSE_NET_LENT_TURN`]. `out` takes two `u64`s: the handle
/// of the loan, and the card's address, its first byte in the low byte.
///
/// While the handle lives the card's driver gives the frames it receives
/// to this process and not to the kernel's stack, and the card is not
/// among the kernel's interfaces; closing it, or dying, gives the card
/// back. `ACCESS_DENIED` unless it is a card the boot lends, and while as
/// many are lent as it lends (`linux_object::net::user_stack::boot::lends_cards`),
/// `NOT_FOUND` when the kernel has no such card, `NOT_SUPPORTED` when its
/// driver cannot lend it, `ALREADY_BOUND` when it is lent.
#[cfg(feature = "zircon-gateway")]
pub const ECLIPSE_NET_BORROW: u32 = ECLIPSE_GATEWAY_EXT + 11;

/// `eclipse_net_lent_turn(card, msgs, give, room, flags, *actual) ->
/// status`: a turn on a borrowed card ([`ECLIPSE_NET_BORROW`]). `msgs` is
/// an array of 16-byte messages, `op, slot, len, off`. The first `give` are for the kernel: `OP_RX`
/// (1), receive slot `slot` has been read and can take a frame again;
/// `OP_TX` (2), send the `len` bytes that are `off` bytes into transmit
/// slot `slot`, which the card is given before the call returns unless it
/// has no room. Then up to `room` messages are written to the same array,
/// with their count in `*actual` (a `usize`): `OP_TX`, the card has taken
/// the frame of that slot, which is free again; and with
/// [`ECLIPSE_LENT_FRAMES`] in `flags`, `OP_RX`: a frame of `len` bytes is
/// at the start of receive slot `slot`.
///
/// With [`ECLIPSE_LENT_WAIT`] the call sleeps until it has a message to
/// answer with; a signal ends the sleep with `ZX_ERR_INTERNAL_INTR_RETRY`,
/// the messages already given: retry with `give` 0. `give` and `room` are
/// at most the window's slots, or `OUT_OF_RANGE`.
#[cfg(feature = "zircon-gateway")]
pub const ECLIPSE_NET_LENT_TURN: u32 = ECLIPSE_GATEWAY_EXT + 12;

/// [`ECLIPSE_NET_LENT_TURN`] flag: sleep until there is an answer.
#[cfg(feature = "zircon-gateway")]
pub const ECLIPSE_LENT_WAIT: usize = 1;

/// [`ECLIPSE_NET_LENT_TURN`] flag: answer with received frames too.
#[cfg(feature = "zircon-gateway")]
pub const ECLIPSE_LENT_FRAMES: usize = 2;

/// [`ECLIPSE_NETSTACK_SERVE`]: the channel becomes the kernel's link to the
/// stack, and a task carries what arrives on it to the sockets.
#[cfg(feature = "zircon-gateway")]
fn netstack_serve(proc: &Arc<Process>, args: &[usize; 6]) -> ZxResult {
    use zircon_object::ipc::Channel;
    use zircon_object::object::{KernelObject, Rights, Signal};
    let channel =
        proc.get_object_with_rights::<Channel>(args[0] as u32, Rights::READ | Rights::WRITE)?;
    let _ = proc.remove_handle(args[0] as u32);
    let address = (args[2] as u32).to_be_bytes();
    // The sockets of the network namespace it was started for, or of the
    // caller's: the machine's for the stack init starts.
    let ns = linux_object::net::netns::served_by(proc.id() as usize)
        .unwrap_or_else(linux_object::net::netns::current);
    let serving = ns.link().attach(channel, args[1], address)?;
    let link = serving.link();
    let card = if ns.is_initial() {
        show_stack_card(address, args, link.carried(), link.sixes(), link.more())
    } else {
        ns_card(address, args, link)
    };
    // What the stack says of its first card from here on is that one's.
    let mac = (args[5] as u64).to_be_bytes();
    let said = linux_object::net::user_stack::cards::Said::first(
        [mac[2], mac[3], mac[4], mac[5], mac[6], mac[7]],
        address,
        args[3],
        args[4],
    );
    link.first_card(said, card.clone());
    // A namespace's first card is one a program made, which shows itself:
    // given the stack's word once the stack has its first card, so that
    // the addresses it was given before reach the stack.
    if !ns.is_initial() {
        let mac = (args[5] as u64).to_be_bytes();
        let mac = [mac[2], mac[3], mac[4], mac[5], mac[6], mac[7]];
        if let Some(card) = &card {
            linux_object::net::user_stack::cards::adopt_virtual(mac, card);
        }
    }
    // The stack's interrupt, in effect: sleep on the channel and put what
    // arrives on its sockets, which wake whoever reads them. Until this
    // process is gone: the next one's channel has its own task.
    //
    // And its watch: once a second, whether the stack still reads what it
    // is sent. A stack that has said nothing for [`STACK_PING_AFTER_MS`] is
    // sent a `PING`, which a live one answers at once; one that leaves it,
    // or anything else, unanswered for [`STACK_HUNG_AFTER_MS`] is hung
    // (frozen, deadlocked): it is killed, init starts the next, and the
    // sockets wait for it as when a stack dies. Not what is unread alone: a
    // stack frozen in its read takes the one message it was reading.
    let pid = proc.id() as usize;
    let initial = ns.is_initial();
    kernel_hal::thread::spawn(async move {
        use core::future::Future;
        use core::task::Poll;
        let wire: Arc<dyn KernelObject> = serving.channel().clone();
        let mut quiet = block_serve::Quiet::new(STACK_HUNG_AFTER_MS);
        let mut heard: u32 = 0;
        // What the last tick had heard, since when, and whether a `PING`
        // has gone since.
        let (mut seen, mut since, mut pinged) = (0u32, block_serve::now_ms(), false);
        let mut killed = false;
        // One timer at a time, made again only when it has gone off: not
        // one for every wake of the channel, which is every burst of frames.
        let tick =
            || kernel_hal::thread::sleep_until(kernel_hal::timer::timer_now() + STACK_WATCH_EVERY);
        let mut timer = alloc::boxed::Box::pin(tick());
        while !serving.is_over() {
            let mut said =
                core::pin::pin!(wire.wait_signal(Signal::READABLE | Signal::PEER_CLOSED));
            let woke = core::future::poll_fn(|cx| {
                if said.as_mut().poll(cx).is_ready() {
                    Poll::Ready(true)
                } else if timer.as_mut().poll(cx).is_ready() {
                    Poll::Ready(false)
                } else {
                    Poll::Pending
                }
            })
            .await;
            if woke {
                heard = heard.wrapping_add(1);
                serving.pump();
                continue;
            }
            timer = alloc::boxed::Box::pin(tick());
            let now = block_serve::now_ms();
            if heard != seen {
                (seen, since, pinged) = (heard, now, false);
            } else if !pinged && now >= since + STACK_PING_AFTER_MS {
                pinged = serving.ping();
            }
            let waiting = pinged || serving.channel().peer_pending() > 0;
            if !killed && quiet.look(now, waiting, heard) {
                warn!(
                    "network stack: process {pid} has read nothing it was sent for {} s: \
                     it is killed, and its sockets wait for the next",
                    STACK_HUNG_AFTER_MS / 1000
                );
                if let Err(e) = linux_object::process::kill_hung(pid, "network stack") {
                    warn!("network stack: the hung process {pid} was not killed: {e:?}");
                }
                killed = true;
            }
        }
        // A connection it died while making waits for the next stack, as
        // long as the disks wait for their next driver; then it fails.
        let (link, turn) = (serving.link().clone(), serving.turn());
        kernel_hal::thread::spawn(async move {
            kernel_hal::thread::sleep_until(kernel_hal::timer::timer_now() + STACK_GRACE).await;
            link.give_up_redials(turn);
        });
        // No stack, no card: the next one says its own.
        // A namespace's card is not among the machine's: it shows itself.
        if let Some(card) = card.filter(|_| initial) {
            let gone = kernel_hal::drivers::prelude::Device::Net(card);
            if !kernel_hal::drivers::hotplug::remove(&gone) {
                warn!("stack card: its interface was not registered any more");
            }
        }
    });
    Ok(())
}

/// How long the network stack's process may leave what it was sent unread,
/// saying nothing, before it is taken for hung and killed. A stack reads its
/// channel in the loop that does everything else, so a live one, however
/// busy, reads within milliseconds; ten seconds is what a served device node
/// gives its server too.
#[cfg(feature = "zircon-gateway")]
const STACK_HUNG_AFTER_MS: u64 = 10_000;

/// How long a stack may say nothing before the watch asks it for a `PING`:
/// one small message for each such while on an idle machine, none on a busy
/// one, whose stack is heard from all the time.
#[cfg(feature = "zircon-gateway")]
const STACK_PING_AFTER_MS: u64 = 5_000;

/// How long a connection the stack died while making waits for the next
/// stack: longer than init's longest pause between two starts (8 s).
#[cfg(feature = "zircon-gateway")]
const STACK_GRACE: core::time::Duration = core::time::Duration::from_secs(10);

/// How often the stack's watch looks.
#[cfg(feature = "zircon-gateway")]
const STACK_WATCH_EVERY: core::time::Duration = core::time::Duration::from_secs(1);

/// The name the stack's card is shown under: the first stack's, kept for
/// the ones after it, so a stack that starts again is the same `ethN`.
#[cfg(feature = "zircon-gateway")]
static STACK_CARD_NAME: lock::Mutex<Option<alloc::string::String>> = lock::Mutex::new(None);

/// Put the card of the stack that serves now among the machine's
/// interfaces, on a boot where every program's sockets are that stack's
/// (`linux_object::net::user_stack::boot`): there its card is the
/// machine's, and `ifconfig`, `ip`
/// and whoever waits for a default route see it. Where only the programs
/// that ask have that stack, the kernel's interfaces are what the others
/// use and the list stays theirs. The card, to take away with the stack.
///
/// `carried` is where what the stack says its card has carried is kept
/// (`COUNTS`), and what the interface answers with: the same place for
/// every stack, so the counts of `eth0` do not start over when its stack
/// does. `sixes` is where what it says of its IPv6 addresses is kept
/// (`SIX`), which the interface shows after the address above, and
/// `more` where its other addresses and its routes are (`MORE`).
#[cfg(feature = "zircon-gateway")]
fn show_stack_card(
    address: [u8; 4],
    args: &[usize; 6],
    carried: Arc<kernel_hal::drivers::net::stack_card::Carried>,
    sixes: Arc<kernel_hal::drivers::net::stack_card::Sixes>,
    more: Arc<kernel_hal::drivers::net::stack_card::More>,
) -> Option<Arc<kernel_hal::drivers::net::stack_card::StackCard>> {
    use kernel_hal::drivers::net::stack_card::StackCard;
    let mut name = STACK_CARD_NAME.lock();
    // The name the card had while the kernel drove it, when it is one
    // the kernel lent: a stack with several shows each as it was.
    let mac = (args[5] as u64).to_be_bytes();
    let lent = linux_object::net::user_stack::cards::name_for([
        mac[2], mac[3], mac[4], mac[5], mac[6], mac[7],
    ]);
    let called = lent
        .or_else(|| name.clone())
        .unwrap_or_else(kernel_hal::drivers::net::next_eth_ifname);
    // The name is this card's from now on, shown or not.
    *name = Some(called.clone());
    // `args[3..]`: the prefix, the gateway and the MAC, as the call says.
    let said = StackCard::said(called.clone(), address, args[3], args[4], args[5])?;
    // The way to the stack, so that a frame sent on the card -- an
    // `AF_PACKET` socket's: udhcpc6 sends its SOLICIT that way -- reaches
    // the wire instead of being refused.
    let wire: Arc<dyn kernel_hal::drivers::net::stack_card::Wire> =
        linux_object::net::user_stack::machine();
    let card = Arc::new(
        said.counting(carried)
            .with_sixes(sixes)
            .with_more(more)
            .through(wire),
    );
    // A card a program made (TUN, TAP) shows itself, and asks this one.
    if linux_object::net::user_stack::cards::adopt_virtual(
        [mac[2], mac[3], mac[4], mac[5], mac[6], mac[7]],
        &card,
    ) {
        return Some(card);
    }
    if !kernel_hal::drivers::hotplug::add(kernel_hal::drivers::prelude::Device::Net(card.clone())) {
        return None;
    }
    kernel_hal::klog_info!(
        "stack card: {} is the card of the stack that runs as a process",
        called
    );
    Some(card)
}

/// The first card of the stack of a network namespace that is not the
/// machine's: one that is in it, a virtual one, which shows itself and is
/// given the stack's word of its addresses (by the caller, once the link
/// has it as its first). It is not put among the machine's interfaces:
/// those are not the namespace's.
#[cfg(feature = "zircon-gateway")]
fn ns_card(
    address: [u8; 4],
    args: &[usize; 6],
    link: &Arc<linux_object::net::user_stack::StackLink>,
) -> Option<Arc<kernel_hal::drivers::net::stack_card::StackCard>> {
    use kernel_hal::drivers::net::stack_card::StackCard;
    let mac = (args[5] as u64).to_be_bytes();
    let mac = [mac[2], mac[3], mac[4], mac[5], mac[6], mac[7]];
    let called = linux_object::net::user_stack::cards::name_for(mac)
        .unwrap_or_else(kernel_hal::drivers::net::next_eth_ifname);
    let said = StackCard::said(called, address, args[3], args[4], args[5])?;
    let card = Arc::new(
        said.counting(link.carried())
            .with_sixes(link.sixes())
            .with_more(link.more())
            .through(link.wire()),
    );
    Some(card)
}

/// The largest message [`ECLIPSE_CHANNEL_REPLY_WAIT`] writes, Zircon's
/// `ZX_CHANNEL_MAX_MSG_BYTES`.
#[cfg(feature = "zircon-gateway")]
const CHANNEL_MAX_MSG_BYTES: usize = 65536;

/// [`ECLIPSE_CHANNEL_REPLY_WAIT`] up to the wait: the channel, the reply
/// sent. What it answers is the error that ends the call before the wait.
#[cfg(feature = "zircon-gateway")]
fn reply_then(
    proc: &Arc<Process>,
    args: &[usize; 6],
) -> ZxResult<Arc<zircon_object::ipc::Channel>> {
    use kernel_hal::user::{UserInPtr, UserOutPtr};
    use zircon_object::object::Rights;
    let channel = proc.get_object_with_rights::<zircon_object::ipc::Channel>(
        args[0] as u32,
        Rights::READ | Rights::WRITE,
    )?;
    // Look at `actual` before sending anything: a bad pointer must not cost
    // a reply that then cannot be followed by a read.
    UserOutPtr::<u32>::from(args[5])
        .write(0)
        .map_err(|_| ZxError::INVALID_ARGS)?;
    let len = args[2];
    if len > CHANNEL_MAX_MSG_BYTES {
        return Err(ZxError::OUT_OF_RANGE);
    }
    if len != 0 {
        let data = UserInPtr::<u8>::from(args[1])
            .read_array(len)
            .map_err(|_| ZxError::INVALID_ARGS)?;
        // The gateway caller is a Linux thread with no Zircon exception to
        // raise past the pending limit, so the reply that would take the
        // peer past it is refused instead (`SHOULD_WAIT`), and a client
        // that never reads cannot grow its queue without end. The reply is
        // charged to the caller's kernel memory quota while it is queued.
        channel.write_within(
            zircon_object::ipc::MessagePacket {
                data,
                handles: Vec::new(),
            },
            zircon_object::ipc::MAX_PENDING_MESSAGE_COUNT,
            zircon_object::object::queue_account(proc),
        )?;
    }
    Ok(channel)
}

/// [`ECLIPSE_CHANNEL_REPLY_WAIT`] from the wait on: the next message into
/// the caller's buffer.
#[cfg(feature = "zircon-gateway")]
async fn wait_then_read(channel: Arc<zircon_object::ipc::Channel>, args: [usize; 6]) -> ZxResult {
    use kernel_hal::user::UserOutPtr;
    use zircon_object::object::{KernelObject, Signal};
    let cap = args[4];
    let mut actual = UserOutPtr::<u32>::from(args[5]);
    loop {
        let mut too_big = None;
        match channel.check_and_read(|m| {
            if m.data.len() > cap || !m.handles.is_empty() {
                too_big = Some(m.data.len());
                Err(ZxError::BUFFER_TOO_SMALL)
            } else {
                Ok(())
            }
        }) {
            Ok(msg) => {
                // As `zx_channel_read`: the message is taken, and a buffer
                // that faults loses it.
                UserOutPtr::<u8>::from(args[3])
                    .write_array(&msg.data)
                    .map_err(|_| ZxError::INVALID_ARGS)?;
                return actual
                    .write(msg.data.len() as u32)
                    .map_err(|_| ZxError::INVALID_ARGS);
            }
            Err(ZxError::SHOULD_WAIT) => {
                let object: Arc<dyn KernelObject> = channel.clone();
                object
                    .wait_signal(Signal::READABLE | Signal::PEER_CLOSED)
                    .await;
            }
            Err(ZxError::BUFFER_TOO_SMALL) => {
                let _ = actual.write(too_big.unwrap_or(0) as u32);
                return Err(ZxError::BUFFER_TOO_SMALL);
            }
            Err(e) => return Err(e),
        }
    }
}

/// The copy of [`ECLIPSE_REDIRECT_MEMORY`], a page at a time through the
/// kernel: `Err` only when the caller's own buffer fails.
#[cfg(feature = "zircon-gateway")]
fn copy_client_memory(
    vmar: &zircon_object::vm::VmAddressRegion,
    addr: usize,
    buf: usize,
    len: usize,
    to_client: bool,
) -> ZxResult<usize> {
    use kernel_hal::user::{UserInPtr, UserOutPtr};
    use linux_object::process::remote_memory;
    use zircon_object::vm::PAGE_SIZE;
    let mut page = alloc::vec![0u8; PAGE_SIZE];
    let mut done = 0;
    while done < len {
        let there = addr.checked_add(done).ok_or(ZxError::INVALID_ARGS)?;
        let here = buf.checked_add(done).ok_or(ZxError::INVALID_ARGS)?;
        let n = (len - done).min(PAGE_SIZE - there % PAGE_SIZE);
        let chunk = &mut page[..n];
        let moved = if to_client {
            let bytes = UserInPtr::<u8>::from(here)
                .read_array(n)
                .map_err(|_| ZxError::INVALID_ARGS)?;
            chunk.copy_from_slice(&bytes);
            remote_memory::write(vmar, there, chunk)
        } else {
            let got = remote_memory::read(vmar, there, chunk);
            UserOutPtr::<u8>::from(here)
                .write_array(&chunk[..got])
                .map_err(|_| ZxError::INVALID_ARGS)?;
            got
        };
        done += moved;
        if moved < n {
            break;
        }
    }
    Ok(done)
}

/// The extension calls only a process with `CAP_SYS_ADMIN` may make: the
/// ones that hand out a device (its registers, its interrupt and memory
/// it can do DMA to), put a disk under `/dev`, or stand between every
/// program and the network. The filesystem and device-node ones check for
/// themselves, where they also answer `mount(2)`.
#[cfg(feature = "zircon-gateway")]
fn gateway_call_is_admins(num: u32) -> bool {
    matches!(
        num,
        ECLIPSE_DEVICE_CLAIM
            | ECLIPSE_BLOCK_SERVE
            | ECLIPSE_NETSTACK_SERVE
            | ECLIPSE_NET_BORROW
            | usb_announce::ECLIPSE_USB_ANNOUNCE
    )
}

/// The Eclipse extension calls ([`ECLIPSE_GATEWAY_EXT`] and up), answering
/// a Zircon status or, for `handle_to_fd`, the new fd.
#[cfg(feature = "zircon-gateway")]
fn eclipse_gateway_call(proc: &Arc<Process>, num: u32, args: &[usize; 6]) -> isize {
    use linux_object::fs::{FileDesc, HandleFd, OpenFlags};
    use zircon_object::object::Rights;
    let status = |e: ZxError| e as isize;
    // Taking a device, serving a disk and being the machine's network are
    // the administrator's, as serving a filesystem or a device node is
    // (`linux_object::fs::served::serve`): the gateway is open to every
    // process, and none of these asks who calls.
    if gateway_call_is_admins(num) && !proc.linux().capable(linux_object::process::CAP_SYS_ADMIN) {
        return status(ZxError::ACCESS_DENIED);
    }
    match num {
        ECLIPSE_HANDLE_TO_FD => {
            let allowed = OpenFlags::CLOEXEC | OpenFlags::NON_BLOCK;
            let flags = match OpenFlags::from_bits(args[1]) {
                Some(f) if allowed.contains(f) => f,
                _ => return status(ZxError::INVALID_ARGS),
            };
            let value = args[0] as u32;
            if let Err(e) = proc.get_dyn_object_with_rights(value, Rights::TRANSFER) {
                // Without the right the handle stays where it is; a bad
                // value names nothing to consume.
                return status(e);
            }
            let handle = match proc.remove_handle(value) {
                Ok(h) => h,
                Err(e) => return status(e),
            };
            let cloexec = flags.contains(OpenFlags::CLOEXEC);
            match proc
                .linux()
                .add_file_cloexec(HandleFd::new(handle, flags), cloexec)
            {
                Ok(fd) => i32::from(fd) as isize,
                Err(_) => status(ZxError::NO_RESOURCES),
            }
        }
        ECLIPSE_FD_TO_HANDLE => {
            if args[1] & !ECLIPSE_FD_TAKE != 0 {
                return status(ZxError::INVALID_ARGS);
            }
            let mut out = kernel_hal::user::UserOutPtr::<u32>::from(args[2]);
            // Look before taking anything: a bad pointer must not cost the
            // fd its handle.
            if out.write(0).is_err() {
                return status(ZxError::INVALID_ARGS);
            }
            let file = match proc.linux().get_file_like(FileDesc::from(args[0])) {
                Ok(f) => f,
                Err(_) => return status(ZxError::BAD_HANDLE),
            };
            let holder = match file.downcast_arc::<HandleFd>() {
                Ok(h) => h,
                Err(_) => return status(ZxError::WRONG_TYPE),
            };
            let handle = if args[1] & ECLIPSE_FD_TAKE != 0 {
                holder.take()
            } else {
                holder.duplicate()
            };
            match handle {
                Ok(handle) => match proc.add_handle(handle) {
                    Ok(value) => match out.write(value) {
                        Ok(()) => 0,
                        Err(_) => {
                            let _ = proc.remove_handle(value);
                            status(ZxError::INVALID_ARGS)
                        }
                    },
                    Err(e) => status(e),
                },
                Err(e) => status(e),
            }
        }
        ECLIPSE_REDIRECT_SYSCALLS => {
            use linux_object::process::syscall_redirect::{SyscallRedirect, MAX_REDIRECTED};
            let words = match kernel_hal::user::UserInPtr::<u64>::from(args[1])
                .read_array(MAX_REDIRECTED / 64)
            {
                Ok(v) => v,
                Err(_) => return status(ZxError::INVALID_ARGS),
            };
            let mut mask = [0u64; MAX_REDIRECTED / 64];
            mask.copy_from_slice(&words);
            let kept = (0..MAX_REDIRECTED as u32).any(|n| {
                mask[n as usize / 64] & (1 << (n % 64)) != 0 && linux_syscall::never_redirected(n)
            });
            if kept {
                return status(ZxError::INVALID_ARGS);
            }
            // `seccomp(SECCOMP_SET_MODE_FILTER)`'s rule, and for the same
            // reason: the redirect is inherited by fork and kept across
            // execve, so a process could set one up, exec a setuid binary and
            // have whoever holds the other end answer -- and, through
            // `ECLIPSE_REDIRECT_MEMORY`, write -- the syscalls of a program
            // now running as root. With `no_new_privs` the exec cannot raise
            // anything; without it, only the administrator may redirect.
            if !proc.linux().no_new_privs()
                && !proc.linux().capable(linux_object::process::CAP_SYS_ADMIN)
            {
                return status(ZxError::ACCESS_DENIED);
            }
            let value = args[0] as u32;
            let channel = match proc.get_object_with_rights::<zircon_object::ipc::Channel>(
                value,
                Rights::READ | Rights::WRITE | Rights::TRANSFER,
            ) {
                Ok(c) => c,
                Err(e) => return status(e),
            };
            let slot = proc.linux().syscall_redirect();
            if slot.get().is_some() {
                return status(ZxError::ALREADY_BOUND);
            }
            if let Err(e) = proc.remove_handle(value) {
                return status(e);
            }
            match slot.set(SyscallRedirect::new(channel, mask)) {
                Ok(()) => 0,
                Err(e) => status(e),
            }
        }
        ECLIPSE_REDIRECT_MEMORY => {
            use linux_object::process::syscall_redirect::client_of;
            if args[5] & !ECLIPSE_MEMORY_TO_CLIENT != 0 {
                return status(ZxError::INVALID_ARGS);
            }
            let server = match proc.get_object_with_rights::<zircon_object::ipc::Channel>(
                args[0] as u32,
                Rights::READ | Rights::WRITE,
            ) {
                Ok(c) => c,
                Err(e) => return status(e),
            };
            let client = match client_of(&server, args[1] as u64) {
                Ok(p) => p,
                Err(e) => return status(e),
            };
            let to_client = args[5] & ECLIPSE_MEMORY_TO_CLIENT != 0;
            match copy_client_memory(&client.vmar(), args[2], args[3], args[4], to_client) {
                Ok(n) => n as isize,
                Err(e) => status(e),
            }
        }
        ECLIPSE_DEVICE_CLAIM => match claim_device(proc, args) {
            Ok(()) => 0,
            Err(e) => status(e),
        },
        ECLIPSE_BLOCK_SERVE => match block_serve::block_serve(proc, args) {
            Ok(()) => 0,
            Err(e) => status(e),
        },
        usb_announce::ECLIPSE_USB_ANNOUNCE => match usb_announce::usb_announce(proc, args) {
            Ok(bus) => bus as isize,
            Err(e) => status(e),
        },
        fs_serve::ECLIPSE_FS_SERVE => fs_serve::fs_serve(proc, args),
        mount_help::ECLIPSE_MOUNT_HELP => match mount_help::mount_help(proc, args) {
            Ok(()) => 0,
            Err(e) => status(e),
        },
        dev_serve::ECLIPSE_DEV_SERVE => match dev_serve::dev_serve(proc, args) {
            Ok(()) => 0,
            Err(e) => status(e),
        },
        dev_serve::ECLIPSE_DRM_SERVE => match dev_serve::drm_serve(proc, args) {
            Ok(()) => 0,
            Err(e) => status(e),
        },
        dev_serve::ECLIPSE_NVCTL_SERVE => match dev_serve::nvctl_serve(proc, args) {
            Ok(()) => 0,
            Err(e) => status(e),
        },
        dev_serve::ECLIPSE_NVCTL_RETURN => match dev_serve::nvctl_return(proc, args) {
            Ok(()) => 0,
            Err(e) => status(e),
        },
        dev_serve::ECLIPSE_NVCTL_EVENT => match dev_serve::nvctl_event(proc, args) {
            Ok(()) => 0,
            Err(e) => status(e),
        },
        dev_serve::ECLIPSE_BOOT_DISPLAY => match dev_serve::boot_display(proc, args) {
            Ok(()) => 0,
            Err(e) => status(e),
        },
        dev_serve::ECLIPSE_DRIVER_FLAGS => match dev_serve::driver_flags(proc, args) {
            Ok(n) => n as isize,
            Err(e) => status(e),
        },
        dev_serve::ECLIPSE_HDMI_KICK => match dev_serve::hdmi_kick(proc) {
            Ok(()) => 0,
            Err(e) => status(e),
        },
        display_lend::ECLIPSE_DISPLAY_LEND => match display_lend::display_lend(proc, args) {
            Ok(()) => 0,
            Err(e) => status(e),
        },
        device_port::ECLIPSE_DEVICE_PORT => device_port::device_port(proc, args),
        device_pci::ECLIPSE_DEVICE_PCI_FN => device_pci::device_pci_fn(proc, args),
        gem_serve::ECLIPSE_GEM => gem_serve::gem(proc, args),
        syncobj_serve::ECLIPSE_SYNCOBJ => syncobj_serve::syncobj_call(proc, args),
        dev_serve::ECLIPSE_DEV_MEMORY => {
            let to_client = args[5] & ECLIPSE_MEMORY_TO_CLIENT != 0;
            // The RM may be what the program waits in (`udrv-nvidia`).
            #[cfg(target_arch = "x86_64")]
            let _copying = linux_object::fs::devfs::nvidia_uvm::RmCopy::begin();
            match dev_serve::asker(proc, args) {
                Ok(vmar) => match copy_client_memory(&vmar, args[2], args[3], args[4], to_client) {
                    Ok(n) => n as isize,
                    Err(e) => status(e),
                },
                Err(e) => status(e),
            }
        }
        ECLIPSE_NETSTACK_SERVE => match netstack_serve(proc, args) {
            Ok(()) => 0,
            Err(e) => status(e),
        },
        ECLIPSE_NET_BORROW => match net_lend::net_borrow(proc, args) {
            Ok(name) => {
                // The card the stack shows as its own is the first it
                // borrows, under the name it had: what the machine's
                // settings call it. A stack with a card of its own shows
                // that one, and borrows the kernel's besides.
                if linux_object::net::user_stack::boot::lent().is_some() {
                    STACK_CARD_NAME.lock().get_or_insert(name);
                }
                0
            }
            Err(e) => status(e),
        },
        _ => status(ZxError::NOT_SUPPORTED),
    }
}

/// Whether a Linux process may make Zircon syscall `zx_num` through the
/// gateway: the objects a userspace server needs (channels, ports, events,
/// FIFOs, sockets, timers, VMOs, handles, waits) and nothing else.
///
/// Left out on purpose: thread and process lifecycle (`thread_exit` and the
/// like would skip the Linux teardown: `clear_child_tid`, the exit
/// futex, the parent's `wait`), VMAR mappings (the Linux memory map owns the
/// address space), resources, and making interrupts. Of the DDK only what
/// DMA memory and waiting on an interrupt take is let through, and all of
/// it needs the BTI or the interrupt that [`ECLIPSE_DEVICE_CLAIM`] hands
/// out with a claimed device.
#[cfg(feature = "zircon-gateway")]
fn zircon_gateway_allows(zx_num: u32) -> bool {
    matches!(
        zx_num,
        // channel_call_etc_noretry, channel_call_noretry, channel_create,
        // channel_read, channel_read_etc, channel_write, channel_write_etc
        4 | 6..=11
        // event_create, eventpair_create
        | 30 | 31
        // fifo_create, fifo_read, fifo_write
        | 34..=36
        // handle_close, handle_close_many, handle_duplicate, handle_replace
        | 45..=48
        // object_get_info, object_signal, object_signal_peer,
        // object_wait_async, object_wait_many, object_wait_one
        | 73 | 77..=81
        // port_cancel, port_cancel_key, port_create, port_queue, port_wait
        | 90..=94
        // socket_create, socket_read, socket_set_disposition, socket_write,
        // socket_shutdown
        | 112..=115 | 1001
        // timer_cancel, timer_create, timer_set
        | 174..=176
        // vmo_create, vmo_create_child, vmo_get_size, vmo_read,
        // vmo_set_size, vmo_write
        | 191 | 192 | 195 | 198 | 201 | 204
        // DMA memory for a claimed device (`eclipse_device_claim`): each
        // takes the BTI only that call hands out. bti_pin,
        // bti_release_quarantine, pmt_unpin, vmo_create_contiguous, and
        // vmo_set_cache_policy for that memory to be uncached where the
        // device does not snoop the caches (a GENET's, a GEM's): only on an
        // object of its own, before it is mapped or pinned; vmo_op_range,
        // for the caches of that memory where the device does not snoop
        // them and nothing can make it uncached (an Allwinner D1's GMAC).
        | 1 | 2 | 89 | 193 | 197 | 200
        // Its interrupt: interrupt_ack, interrupt_bind, interrupt_destroy,
        // interrupt_wait
        | 49 | 50 | 52 | 54
    )
}

fn thread_fn(thread: CurrentThread) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
    Box::pin(run_user(thread))
}

/// Runs a syscall future, marking the thread [`ThreadState::Blocked`] for as
/// long as it stays parked.
///
/// The state is what `/proc/<pid>/status` and `ZX_INFO_THREAD` report, and
/// without this every thread looks `Running` — including one asleep in `read`,
/// which makes a deadlock indistinguishable from a spin.
///
/// The fast path costs nothing. A syscall that completes on its first poll —
/// nearly all of them — never touches the thread's lock; only one that
/// genuinely parks pays for the two transitions, and it is about to sleep
/// anyway.
struct MarkBlocked<'a, F> {
    fut: F,
    /// Taken as `&Thread`, not `&CurrentThread`: everything used here is a
    /// `Thread` method, `&CurrentThread` coerces at the call site, and this way
    /// a test can drive the future with a thread it built itself.
    thread: &'a Thread,
    /// Whether we have marked the thread blocked and owe it an unmark.
    marked: bool,
    /// Whether the last poll answered `Pending`, so the executor parked this
    /// thread and the next poll is a resumption.
    ///
    /// Not the same question as `marked`, which is only true when the GENERIC
    /// blocked marker took: a futex or channel wait sets its own state, so
    /// `set_blocked` defers and `marked` stays false while the thread is very
    /// much parked. The timeslice has to see those too.
    parked: bool,
}

impl<'a, F> MarkBlocked<'a, F> {
    fn new(thread: &'a Thread, fut: F) -> Self {
        Self {
            fut,
            thread,
            marked: false,
            parked: false,
        }
    }
}

impl<F: Future> Future for MarkBlocked<'_, F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut core::task::Context<'_>) -> core::task::Poll<F::Output> {
        // SAFETY: structural pinning of `fut`. `self` is pinned, `fut` is
        // never moved out or replaced, and neither `thread` (a shared
        // reference) nor `marked` (a bool) requires pinning.
        let this = unsafe { self.get_unchecked_mut() };
        if this.parked {
            // Resumed. Give the thread a fresh timeslice: the deadline it still
            // carries is the one from before it went to sleep, and without this
            // its first timer tick back would read as "ran out of time" and take
            // the CPU straight back off it.
            //
            // The local bool is not redundant with the thread's own flag even
            // though `sched_note_resumed` checks that one too: it is what keeps
            // the fast path -- a syscall that answers on its first poll, which
            // is nearly all of them -- from doing an atomic read-modify-write
            // for nothing.
            this.parked = false;
            this.thread.sched_note_resumed();
        }
        if this.marked {
            // Woken: running again before the inner future observes anything.
            // A no-op if something more specific (a futex wait, say) owns the
            // state now — `set_blocked` defers to it.
            this.thread.set_blocked(false);
            this.marked = false;
        }
        // SAFETY: as above — `fut` lives in a pinned `Self` and stays put.
        let fut = unsafe { Pin::new_unchecked(&mut this.fut) };
        let out = fut.poll(cx);
        if out.is_pending() {
            // Only own the state if nothing more specific already does.
            this.marked = this.thread.set_blocked(true);
            // The slice, on the other hand, cares about every park, whoever
            // owns the state.
            this.parked = true;
            this.thread.sched_note_parked();
        }
        out
    }
}

impl<F> Drop for MarkBlocked<'_, F> {
    fn drop(&mut self) {
        // Dropped while parked (a kill, say): do not leave the thread marked
        // blocked forever. `set_blocked` refuses to disturb a dying thread.
        if self.marked {
            self.thread.set_blocked(false);
        }
        // `set_blocked` is a no-op unless we still own the generic state, so
        // a thread torn down mid-wait is never dragged back to `Running`.
        if self.parked {
            // Same reasoning for the slice flag, which lives on the thread and
            // outlives this future: a wait cancelled here would otherwise leave
            // it set, and the next syscall to park would find it already true
            // and never be paired with a resume.
            self.parked = false;
            self.thread.sched_note_resumed();
        }
    }
}

/// Where an address lives, for a fault report: the name of the object backing
/// it, the offset *within its mapping*, and the mapping's bounds.
///
/// A bare `pc` says nothing when every library is mapped at a runtime-chosen
/// base -- a fault in a stripped `libxul.so` looked exactly like a fault in
/// the kernel's own idea of nowhere.
///
/// Read the offset for what it is: a file mapping here is backed by a VMO that
/// already starts at the mapped file offset (see `get_vmo` in
/// `linux-object/src/fs/file.rs`), so this counts from the start of THAT
/// mapping, not from the start of the file. A shared library is mapped one
/// PT_LOAD at a time, so for a fault in library code it is an offset into that
/// segment. Turning it into an address `addr2line -e` understands means adding
/// the segment's own base: match the mapping's size against `readelf -lW` to
/// find which PT_LOAD it is, then add that header's page-aligned `VirtAddr`.
/// Claiming otherwise sent a first attempt at this to an address 0x263d000
/// short, where `addr2line` and `readelf -r` both found nothing.
///
/// This is only built on the fatal path, where the process is already being
/// killed, so walking the mapping list costs nothing that matters.
fn describe_addr(vmar: &Arc<VmAddressRegion>, addr: usize) -> String {
    if addr == 0 {
        return String::from("null");
    }
    for m in vmar.mappings_dump() {
        if (m.start..m.end).contains(&addr) {
            let offset = m.file_offset + (addr - m.start);
            let name: &str = if m.name.is_empty() { "anon" } else { &m.name };
            return alloc::format!("{name}+{offset:#x} in map {:#x}-{:#x}", m.start, m.end);
        }
    }
    String::from("unmapped")
}

/// The permissions the kernel has on RECORD for the faulting page, and the
/// ones actually in the hardware page table.
///
/// An `ACCESS_DENIED` page fault has two very different causes and the message
/// could not tell them apart. Either the mapping never carried the access —
/// `perm` is missing the bit, which is a question about the `mmap`/`mprotect`
/// that built it — or the record allows it and the page table does not, which
/// is ours: a fault path that did not install what the record promised. The
/// two have opposite fixes, and guessing between them costs a boot on hardware
/// each time. Printing both settles it in the line that already reports the
/// fault.
///
/// Per PAGE, like `addr_is_executable` and for the same reason: a partial
/// `mprotect` leaves mixed permissions inside one mapping.
fn describe_fault_perms(vmar: &Arc<VmAddressRegion>, addr: usize) -> String {
    let perm = vmar
        .get_mapping_flags(addr)
        .map(|f| alloc::format!("{:?}", f))
        .unwrap_or_else(|e| alloc::format!("{:?}", e));
    let pte = vmar
        .get_vaddr_flags(addr)
        .map(|f| alloc::format!("{:?}", f))
        .unwrap_or_else(|e| alloc::format!("{:?}", e));
    alloc::format!("perm={perm} pte={pte}")
}

/// Whether `addr` lies on a mapped, executable user page.
///
/// Per PAGE, not per mapping row: a partial `mprotect` leaves mixed
/// permissions inside one mapping and `MappingDump` only carries the first
/// page's flags.
fn addr_is_executable(vmar: &Arc<VmAddressRegion>, addr: usize) -> bool {
    vmar.find_mapping(addr)
        .and_then(|m| m.get_flags(addr).ok())
        .is_some_and(|f| f.contains(kernel_hal::MMUFlags::EXECUTE))
}

/// How many stack words [`user_stack_backtrace`] looks at.
const BACKTRACE_SCAN_WORDS: usize = 128;

/// Bytes of stack to look at: [`BACKTRACE_SCAN_WORDS`] words of whatever
/// width this target has.
///
/// Derived rather than spelled out as a byte count, because the scan walks
/// the buffer with `chunks_exact(word)`: a byte count that is not a whole
/// number of words drops its tail silently, and the deepest frames are the
/// ones at the end. It is also a buffer on the kernel stack inside a fault
/// report, so it has to stay small -- a backtrace helper that overflows the
/// stack turns a diagnosable fault into an undiagnosable one.
const BACKTRACE_SCAN_BYTES: usize = BACKTRACE_SCAN_WORDS * core::mem::size_of::<usize>();

/// Cap on rendered frames: a screenful on a serial console.
///
/// It can only bind if it is at or below [`BACKTRACE_SCAN_WORDS`], since a
/// frame has to be a word that was looked at. A cap above that is not a cap.
const BACKTRACE_MAX_FRAMES: usize = 24;

/// Scan the user stack from `sp` upwards for words that point into an
/// executable page and render each as `stack[+off] = addr [lib+offset]`,
/// `offset` being the FILE offset (`MappingDump::file_offset`) so it feeds
/// `addr2line` directly.
///
/// Reads go through the address space's VMOs, so an unmapped `sp` (stack
/// overflow, corrupted register) yields an empty trace instead of a kernel
/// fault. An unaligned `sp` is a legal state on x86-64 (any `sub rsp` before
/// the fault) and is aligned down rather than rejected. Executability is
/// tested on the candidate's own page: a partial `mprotect` leaves mixed
/// per-page permissions inside one mapping, and the dump row only carries
/// the first page's. The scan is bounded both in bytes looked at and in
/// lines printed so a report stays a screenful on the serial console.
fn user_stack_backtrace(vmar: &Arc<VmAddressRegion>, sp: usize) -> Vec<String> {
    let mut out = Vec::new();
    if sp == 0 {
        return out;
    }
    let word = core::mem::size_of::<usize>();
    let sp = sp & !(word - 1);
    let mut buf = [0u8; BACKTRACE_SCAN_BYTES];
    let got = match vmar.read_memory(sp, &mut buf) {
        Ok(n) => n,
        Err(_) => return out,
    };
    let maps = vmar.mappings_dump();
    let executable = |addr: usize| addr_is_executable(vmar, addr);
    for (i, chunk) in buf[..got].chunks_exact(word).enumerate() {
        let mut raw = [0u8; core::mem::size_of::<usize>()];
        raw.copy_from_slice(chunk);
        let addr = usize::from_ne_bytes(raw);
        if addr == 0 {
            continue;
        }
        let Some(m) = maps.iter().find(|m| (m.start..m.end).contains(&addr)) else {
            continue;
        };
        if !executable(addr) {
            continue;
        }
        let offset = m.file_offset + (addr - m.start);
        let name: &str = if m.name.is_empty() { "anon" } else { &m.name };
        out.push(alloc::format!(
            "stack[+{:#x}] = {addr:#x} [{name}+{offset:#x}]",
            i * word
        ));
        if out.len() >= BACKTRACE_MAX_FRAMES {
            break;
        }
    }
    out
}

/// The function of a new thread.
///
/// loop:
/// - wait for the thread to be ready
/// - get user thread context
///
/// Asked two or three times on every trip through the loop below, so on every
/// syscall: `has_exited`, not `exit_code`, which takes the process's big lock
/// and made twenty threads of one process queue on it (see
/// `Process::has_exited`).
#[inline]
fn thread_should_stop(thread: &CurrentThread) -> bool {
    matches!(thread.state(), ThreadState::Dying | ThreadState::Dead) || thread.proc().has_exited()
}

/// - enter user mode
/// - handle trap/interrupt/syscall according to the return value
/// - return the context to the user thread
async fn run_user(thread: CurrentThread) {
    kernel_hal::thread::set_current_thread(Some(thread.inner()));
    // The syscall the last trap answered `EINTR`, while a handler with
    // `SA_RESTART` can still make it again (`Interrupted`): only the delivery
    // that follows it can, and it is dropped on the way into user mode.
    let mut interrupted: Option<Interrupted> = None;
    // The context a system call's return already took back for the way out
    // (`Thread::with_context_then_take`): what `wait_for_run` would have
    // answered at once.
    let mut resume: Option<Box<UserContext>> = None;
    loop {
        // wait
        let mut ctx = match resume.take() {
            Some(ctx) => ctx,
            None => thread.wait_for_run().await,
        };
        if thread_should_stop(&thread) {
            thread.put_context(ctx);
            break;
        }
        if linux_object::process::ptrace::any_traced() {
            ctx = ptrace_stops::owed_stop(&thread, ctx, &mut interrupted).await;
        }
        // A frozen cgroup (`cgroup.freeze`): parked before any signal is taken.
        if linux_object::cgroup::freezer::must_park(thread.proc()) {
            thread.put_context(ctx);
            linux_object::cgroup::freezer::park(&thread).await;
            continue;
        }

        // check the signal and handle
        //
        // Bind the result to a local FIRST so the `lock_linux()` temporary guard
        // is dropped at the end of this statement. Inlining it into the `if let`
        // scrutinee keeps the guard alive for the whole `if let` body (Rust
        // temporary scoping), and `handle_signal` re-locks the same per-thread
        // `LinuxThread` mutex — a self-deadlock on the non-reentrant TicketMutex.
        // It fires whenever a thread has a pending signal (e.g. the job-control
        // SIGTTIN a shell sends itself), wedging that core in an interrupts-off
        // spin forever: the silent multi-core busy/heat (and a hang risk).
        // Process-shared pending bits become per-thread pending once this
        // thread no longer blocks them (or is in sigwait).
        if let Some(lp) = thread.proc().try_linux() {
            lp.pull_shared_pending_into(&thread.inner());
        }
        // `has_deliverable_signal` reads a word published outside the
        // thread's lock, so the overwhelmingly common "nothing pending"
        // return pays a relaxed load instead of a downcast, an integrity
        // check and a mutex (11.3 ns against 0.6; see
        // `linux_object::thread::LinuxThreadExt`). When it says there is
        // something, the lock is taken and `handle_signal` decides, exactly
        // as before -- the word is a filter, never the decision.
        let pending_signal = if thread.inner().has_deliverable_signal() {
            thread.inner().lock_linux().handle_signal()
        } else {
            None
        };
        if let Some((signal, mut sigmask, info)) = pending_signal {
            // A traced thread stops first, and its tracer says what is
            // delivered (`ptrace_signal`).
            let (back, taken) = if linux_object::process::ptrace::any_traced() {
                ptrace_stops::signal_stop(&thread, ctx, signal, info, &mut sigmask).await
            } else {
                (ctx, Some((signal, info)))
            };
            ctx = back;
            match taken {
                Some((signal, info)) => {
                    // `rseq_signal_deliver`: a signal ends a critical
                    // section, and the frame saves the abort handler as
                    // where it was.
                    if let Some(ext) = thread.inner().linux_ext() {
                        ext.rseq_kick();
                    }
                    if !rseq_resume(&thread, &mut ctx) {
                        thread.put_context(ctx);
                        continue;
                    }
                    ctx = if coredump::takes(&thread, signal) {
                        coredump::dump(&thread, ctx, signal, info).await
                    } else {
                        handle_signal(&thread, ctx, signal, sigmask, info, &mut interrupted)
                    }
                }
                None => {
                    taken_without_handler(&thread, sigmask, &mut interrupted);
                    // The tracer took the signal away, and may have changed
                    // the mask in the stop: what is deliverable now is
                    // looked at again before the thread runs.
                    if linux_object::process::ptrace::any_traced() {
                        resume = Some(ctx);
                        continue;
                    }
                }
            }
        }
        if thread_should_stop(&thread) {
            thread.put_context(ctx);
            break;
        }
        // Job-control stop: do not re-enter uspace until SIGCONT (or death).
        if thread
            .proc()
            .try_linux()
            .map(|lp| lp.is_job_stopped())
            .unwrap_or(false)
            && !(linux_object::process::ptrace::any_traced()
                && ptrace_stops::runs_through_job_stop(&thread))
        {
            // Park the context back on the thread BEFORE stopping. This path is
            // the only one that goes round the loop to `wait_for_run` again
            // without entering user mode, and `wait_for_run` took the context
            // away at the top of the iteration: dropping `ctx` here loses the
            // thread's whole register state, and the next `wait_for_run` finds
            // `context == None` and panics on the `unwrap` -- with the thread's
            // inner lock held, so the panic cannot be contained and the machine
            // halts. Parking it is also what makes the stopped thread
            // observable: `/proc/<pid>/stat`, a debugger and `zx_task_suspend`
            // all read the saved context, and a thread stopped by SIGTSTP/
            // SIGTTIN/SIGTTOU can sit here for as long as the job is stopped.
            // A traced thread stops for its tracer instead, which can let
            // it go on while the job stays stopped.
            let ctx = if linux_object::process::ptrace::any_traced() {
                match ptrace_stops::group_stop(&thread, ctx).await {
                    Ok(ctx) => {
                        if thread_should_stop(&thread) {
                            break;
                        }
                        resume = Some(ctx);
                        continue;
                    }
                    Err(ctx) => ctx,
                }
            } else {
                ctx
            };
            thread.put_context(ctx);
            linux_object::process::wait_while_job_stopped_as(thread.proc(), Some(thread.id()))
                .await;
            if thread_should_stop(&thread) {
                break;
            }
            // Drop into the next loop iteration so a pending SIGCONT handler
            // (or another signal) is considered before enter_uspace.
            continue;
        }

        // run
        //
        // A syscall a stop cut short is made again now, if no handler has
        // taken it in the meantime (`Interrupted::leave`); anything else left
        // in the slot goes back to the program as the `EINTR` it is.
        Interrupted::leave(&mut interrupted, &mut ctx);
        // `rseq_handle_notify_resume`, last: the CPU it is written for is
        // the one the thread enters user mode on.
        if !rseq_resume(&thread, &mut ctx) {
            thread.put_context(ctx);
            continue;
        }
        trace!(
            "go to user: tid = {} pc = {:x} sp = {:x}",
            thread.id(),
            ctx.get_field(UserContextField::InstrPointer),
            ctx.get_field(UserContextField::StackPointer)
        );
        trace!("ctx before enter: {:#x?}", ctx);
        // Time the user-mode slice and attribute it to the thread: this is what
        // getrusage(2)/times(2) report as utime (kernel-side time is accounted
        // separately, per syscall, by linux_object::perf). checked_sub because a
        // cross-CPU migration over the entry can see unsynchronised TSCs.
        let uspace_start = kernel_hal::timer::timer_now();
        // User mode is a quiescent state for the scheduler's retired stacks:
        // see `executor::CPUS_IN_USER`.
        kernel_hal::thread::entering_user();
        ctx.enter_uspace();
        kernel_hal::thread::left_user();
        // An interrupt taken in user mode is dispatched from here on; noted
        // so that one whose dispatch never comes shows up (`irq_inflight`).
        // The raw number: see below for why not `trap_reason()`.
        #[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
        if (0x20..=0xff).contains(&ctx.raw_trap_reason()) {
            kernel_hal::irq_inflight::note_taken(
                ctx.raw_trap_reason(),
                true,
                ctx.get_field(UserContextField::InstrPointer) as u64,
            );
        }
        let user_ns = kernel_hal::timer::timer_now()
            .checked_sub(uspace_start)
            .unwrap_or_default()
            .as_nanos();
        thread.time_add(user_ns);
        // ITIMER_VIRTUAL, ITIMER_PROF, RLIMIT_CPU and the POSIX timers on a
        // CPU clock count this CPU time; a signal one of them sends is taken
        // before the thread goes back.
        linux_syscall::run_cpu_timers(&thread);
        // The raw number, never `trap_reason()`: on aarch64 that reads
        // GICC_IAR, which ACKNOWLEDGES the interrupt, and `handle_user_trap`
        // reads it again. With `LOG=debug` the second read found nothing
        // (1023), the EOI went to the spurious id, and the first interrupt
        // stayed active for good: a CPU that took no further interrupt of
        // that priority -- no tick, no TLB-shootdown SGI -- ever again.
        debug!(
            "back from user: tid = {} pc = {:x} trap = {:#x}",
            thread.id(),
            ctx.get_field(UserContextField::InstrPointer),
            ctx.raw_trap_reason(),
        );
        trace!("ctx = {:#x?}", ctx);
        // handle trap/interrupt/syscall
        match MarkBlocked::new(&thread, handle_user_trap(&thread, ctx, &mut resume)).await {
            Ok(cut_short) => interrupted = cut_short,
            Err(err) => thread.exit_linux(err as i32),
        }
        if thread_should_stop(&thread) {
            // Where the long way would have left it.
            if let Some(ctx) = resume.take() {
                thread.put_context(ctx);
            }
            break;
        }
    }
    // Every way out of the loop above is this thread dying, and only one of
    // those ways is its own `exit(2)`: `exit_group`, a fatal signal, an
    // `execve` in a sibling and a kill from outside all end here without
    // passing through `exit_linux`. Linux releases a dead task's robust locks
    // on every one of them (`do_exit` -> `futex_exit_release`), and a process
    // killed while holding a `PTHREAD_PROCESS_SHARED` robust mutex is the case
    // those locks exist for: the waiter in the other process is owed
    // `EOWNERDEAD`, not a lock nobody will ever unlock. The address space is
    // still whole here -- `Process::terminate` clears it only once the last
    // thread is gone, and `execve` waits for every sibling to be gone before
    // it clears it -- and after an `exit(2)` the list is already taken, so
    // this is a no-op.
    // A sibling of a thread that dumps core waits for the dump, registers
    // and all (`coredump_wait`).
    coredump::park(&thread).await;
    thread.release_robust_locks();
    // And its seccomp filters: a supervisor whose filter nobody has any more
    // hears `POLLHUP` now, not when the zombie is reaped.
    if let Some(ext) = thread.linux_ext() {
        ext.release_seccomp();
    }
    // Its tracer, if it has one, hears of the death: first the exit stop it
    // asked for, then the death itself.
    if linux_object::process::ptrace::any_traced() {
        ptrace_stops::exit_event(&thread).await;
    }
    ptrace_stops::exited(&thread);
    // The returns its uretprobes were waiting for will not come.
    if linux_object::uprobe::any() {
        linux_object::uprobe::thread_exited(&thread.proc().vmar(), thread.id());
    }
    // And the children it forked are told, as `exit_linux` tells them: a
    // thread killed by a sibling's `execve` (`de_thread`) never passes
    // through `exit_linux`, and its children's `PR_SET_PDEATHSIG` was lost.
    // A no-op after `exit_linux`, and when every thread is dying.
    linux_object::process::forget_forking_thread(thread.proc(), thread.id());
    // And what was pending on it dies with it, each entry given back to the
    // user it was counted against (`flush_sigqueue(&tsk->pending)` in
    // `__exit_signal`): left to the `Thread` being dropped, a thread object
    // something still held kept its user's `RLIMIT_SIGPENDING` spent.
    thread.inner().lock_linux().flush_pending();
    kernel_hal::thread::set_current_thread(None);
}

/// What a thread with an `rseq` registration needs before it resumes at
/// `ctx` (see [`linux_syscall::rseq_before_user`]): `false` when it gets
/// `SIGSEGV` for a broken registration or critical section instead
/// (`force_sigsegv`), which the next pass of the run loop delivers.
fn rseq_resume(thread: &CurrentThread, ctx: &mut UserContext) -> bool {
    let ip = ctx.get_field(UserContextField::InstrPointer);
    match linux_syscall::rseq_before_user(&thread.inner(), ip) {
        linux_syscall::RseqResume::Continue => true,
        linux_syscall::RseqResume::At(to) => {
            ctx.set_field(UserContextField::InstrPointer, to);
            true
        }
        linux_syscall::RseqResume::Segv => {
            force_fault_signal(
                thread,
                Signal::SIGSEGV,
                SigInfo::from_kernel(Signal::SIGSEGV),
            );
            false
        }
    }
}

/// `handle_signal` is done with a signal it ran no handler for: the ones it
/// ignores, the ones it stops on, a default `SIGCONT`, what init discards.
///
/// Nothing will `sigreturn`, so the mask an `rt_sigsuspend` or a `ppoll`
/// left in `saved_sigmask` for the frame -- `sigmask`, which the dequeue
/// already took -- goes back now (`restore_saved_sigmask()`), or the
/// temporary mask of the call stays the thread's mask for good. And the
/// syscall the signal cut short, if any, is made again.
fn taken_without_handler(
    thread: &CurrentThread,
    sigmask: Sigset,
    interrupted: &mut Option<Interrupted>,
) {
    thread.inner().lock_linux().taken_without_handler(sigmask);
    Interrupted::no_handler_ran(interrupted);
}

/// How much stack one signal frame takes, which is what the writable-memory
/// check has to ask about.
///
/// A 32-bit process gets Linux's `rt_sigframe_ia32`, which is not the native
/// frame with its words halved but a structure of its own --- and a much
/// smaller one, so asking about the native size would refuse a stack that has
/// room for the frame it is actually about to get.
#[cfg(target_arch = "x86_64")]
fn sigframe_size(thread: &CurrentThread, siginfo: bool) -> usize {
    if thread.proc().linux().abi().is_32bit() {
        // And WHICH of i386's two frames, which the action decides: without
        // `SA_SIGINFO` the handler takes one argument and the frame is
        // `struct sigframe_ia32`, the bigger of the two.
        sigframe32::frame32_size(siginfo)
    } else {
        native_sigframe_size()
    }
}

/// The same, where there is no 32-bit personality to ask about:
/// `Abi::Linux32` is only ever set on x86_64.
#[cfg(not(target_arch = "x86_64"))]
fn sigframe_size(_thread: &CurrentThread, _siginfo: bool) -> usize {
    native_sigframe_size()
}

/// The `siginfo`, the `ucontext` and the restorer's address.
fn native_sigframe_size() -> usize {
    core::mem::size_of::<SigInfo>()
        + core::mem::size_of::<SignalUserContext>()
        + core::mem::size_of::<usize>()
}

fn handle_signal(
    thread: &CurrentThread,
    mut ctx: Box<UserContext>,
    signal: Signal,
    sigmask: Sigset,
    signal_info: SigInfo,
    interrupted: &mut Option<Interrupted>,
) -> Box<UserContext> {
    let user_sp = ctx.get_field(UserContextField::StackPointer);
    let user_pc = ctx.get_field(UserContextField::InstrPointer);
    let action = thread.proc().linux().signal_action(signal);
    // Handle default/ignore actions without entering a handler.
    if action.handler == SIG_IGN {
        // SIGCONT still resumes a stopped process even when ignored.
        if signal == Signal::SIGCONT {
            let proc = thread.proc();
            if let Some(lp) = proc.try_linux() {
                lp.job_continue(proc);
            }
        }
        taken_without_handler(thread, sigmask, interrupted);
        return ctx;
    }
    if linux_object::process::takes_job_stop(action.handler, signal) {
        let proc = thread.proc();
        if proc.id() == INIT_PID {
            // `sig_task_ignored()`: SIGSTOP never reaches the global init,
            // and a default-action stop never reaches a SIGNAL_UNKILLABLE
            // task. A stopped init reaps nothing and reboots nothing.
            warn!(
                "signal {:?} for init (pid 1) would stop it; discarded (Linux semantics)",
                signal
            );
        } else {
            if let Some(lp) = proc.try_linux() {
                lp.job_stop(proc, signal as u8);
            }
        }
        // The syscall the stop woke, if it did, is made again once the
        // process is continued: `check_signals` ended it only so that the
        // stop could happen at all.
        taken_without_handler(thread, sigmask, interrupted);
        return ctx;
    }
    if signal == Signal::SIGCONT {
        let proc = thread.proc();
        if let Some(lp) = proc.try_linux() {
            lp.job_continue(proc);
        }
        if action.handler == SIG_DFL {
            taken_without_handler(thread, sigmask, interrupted);
            return ctx;
        }
        // Custom handler: fall through after resuming.
    }
    if action.handler == SIG_DFL {
        // Per-signal default disposition. Linux's default for the job-control and
        // a few status signals is NOT to terminate: SIGCHLD/SIGURG/SIGWINCH are
        // ignored. Stop/continue are handled above. Everything else still
        // terminates, as before.
        match signal {
            Signal::SIGCHLD | Signal::SIGURG | Signal::SIGWINCH => {
                trace!(
                    "default-ignore signal {:?} for pid={}",
                    signal,
                    thread.proc().id()
                );
                taken_without_handler(thread, sigmask, interrupted);
                return ctx;
            }
            _ => {}
        }
        // Linux never applies a default terminate/core action to init: a
        // signal PID 1 has no handler for is simply discarded. Here it killed
        // the supervisor (`kill -HUP 1` from a root shell, or any signal that
        // races init's handler installation at boot), leaving the system
        // running with no PID 1 — no service restarts, no shutdown path.
        if thread.proc().id() == INIT_PID {
            warn!(
                "signal {:?} for init (pid 1) has no handler; discarded (Linux semantics)",
                signal
            );
            taken_without_handler(thread, sigmask, interrupted);
            return ctx;
        }
        // Resolve addresses back to "<file>+<offset>" through the process's own
        // mappings. A bare `pc=0x499f8c` is unusable — the same number means a
        // different function in every process — while `libglib-2.0.so.0+0x1f8c`
        // names the guilty binary and can be fed straight to `addr2line` or
        // `objdump -d` on the host's copy of that file. File-backed VMOs carry
        // their path as the kernel-object name (see `File::get_vmo`).
        let maps = thread.proc().vmar().mappings_dump();
        let resolve = |addr: usize| -> Option<String> {
            let m = maps.iter().find(|m| addr >= m.start && addr < m.end)?;
            let off = m.file_offset + (addr - m.start);
            Some(if m.name.is_empty() {
                alloc::format!("<anon:{}>+{:#x}", m.vmo_id, off)
            } else {
                alloc::format!("{}+{:#x}", m.name, off)
            })
        };
        // Record the death in the dmesg ring at error! (survives LOG=error): a
        // process that dies on a default-disposition signal — apk killed by
        // SIGPIPE when a fetch connection resets, Xorg aborting in early init —
        // otherwise vanishes with no trace at all, and a `Done(139)`/silent exit
        // gives no clue which signal took it down.
        // Who sent it, when a process did: a daemon that vanishes at boot on
        // a SIGTERM is no fault of its own, and the line named only the
        // victim, so the one to look at was nowhere.
        let sender = signal_info.sender().map(|pid| {
            let name = linux_object::process::find_task(pid as u64)
                .map_or_else(|| String::from("gone"), |process| process.name());
            alloc::format!(" sent by pid={pid} ({name})")
        });
        info!(
            "[exit] pid={} ({}) killed by signal {:?} ({}, shells print {}){} at pc={:#x} \
             [{}] (default disposition)",
            thread.proc().id(),
            thread.proc().name(),
            signal,
            signal as i32,
            128 + signal as i32,
            sender.unwrap_or_default(),
            user_pc,
            resolve(user_pc).unwrap_or_else(|| String::from("unmapped")),
        );
        // For a crash/abort signal, dump the top of the user stack: any word
        // that lands in the process's own code is a return address, so the
        // abort()/assert() CALLER chain can be read off by mapping these back
        // against the binary — turning a bare 'killed by SIGABRT' into "which
        // function aborted" without a debugger. Read through the process page
        // table's physmap image, exactly like the page-fault code-bytes dump.
        #[cfg(not(feature = "libos"))]
        if matches!(
            signal,
            Signal::SIGABRT
                | Signal::SIGSEGV
                | Signal::SIGILL
                | Signal::SIGBUS
                | Signal::SIGFPE
                | Signal::SIGTRAP
        ) {
            use kernel_hal::vm::{GenericPageTable, PageTable};
            let rsp = ctx.get_field(UserContextField::StackPointer);
            let pt = PageTable::from_current();
            // 8-aligned u64s never cross a page boundary (4096 % 8 == 0), so a
            // single physmap read per word is safe.
            let rd = |va: usize| -> Option<u64> {
                pt.query(va & !0xfff).ok().map(|(pa, _, _)| {
                    // The physmap of this architecture: x86_64's base was
                    // written here, and on riscv64 (aarch64 too) every crash
                    // dump read an address no table maps -- the kernel's own
                    // page fault, on a program that merely died.
                    let kv = kernel_hal::mem::phys_to_virt(pa & !0xfff) + (va & 0xfff);
                    unsafe { core::ptr::read_volatile(kv as *const u64) }
                })
            };
            let base = rsp & !0x7;
            let mut words = alloc::vec::Vec::new();
            for i in 0..96usize {
                match rd(base + i * 8) {
                    Some(w) => words.push(w),
                    None => break,
                }
            }
            error!(
                "[crash] pid={} SIG={:?} rsp={:#x} stack[0..{}]={:#x?}",
                thread.proc().id(),
                signal,
                rsp,
                words.len(),
                words
            );
            // Every stack word that points into an EXECUTABLE mapping is a
            // return address, so this is the abort()/assert() caller chain,
            // in order, already resolved to file+offset. Duplicates are kept:
            // repeats are how a recursive/looping frame shows itself.
            let mut frames = alloc::vec::Vec::new();
            for w in words.iter() {
                let a = *w as usize;
                if let Some(m) = maps.iter().find(|m| a >= m.start && a < m.end) {
                    if m.flags.contains(zircon_object::vm::MMUFlags::EXECUTE) {
                        frames.push(resolve(a).unwrap_or_else(|| alloc::format!("{:#x}", a)));
                    }
                }
            }
            error!(
                "[crash-bt] pid={} {} candidate return addresses (innermost first): {:?}",
                thread.proc().id(),
                frames.len(),
                frames
            );
        }
        // `code` above is the number a SHELL prints for a signal death
        // (128 + n); the STATUS a `wait` reads is a different shape entirely.
        // Store "killed by this signal", so `WIFSIGNALED` can be true.
        thread
            .proc()
            .exit(linux_object::process::exit_code_killed_by(signal as u8));
        return ctx;
    }
    // The set the handler runs under: what the thread already had blocked,
    // plus the `sa_mask` this action asked for, plus the signal itself unless
    // `SA_NODEFER`. `sa_mask` is the whole reason a handler can safely touch
    // data the signal also touches, and it was stored by the syscall and read
    // by nobody -- so a handler that asked for SIGTERM to be held off while it
    // ran was not given that, and a `sigprocmask(SIG_BLOCK, NULL, &old)`
    // inside it reported the mask from before the signal. `sigmask` below is
    // the one the frame carries back on `sigreturn`, and stays what it was.
    {
        // `thread.inner()` is a temporary, so the guard needs a binding that
        // outlives it; the one-liners elsewhere get away with it only because
        // the whole thing is a single statement.
        let inner = thread.inner();
        let mut linux = inner.lock_linux();
        let live = linux.signal_mask();
        linux.set_signal_mask(action.handler_mask(live, signal));
    }
    // `SA_RESETHAND` puts the disposition back to `SIG_DFL` BEFORE the handler
    // runs: that is what makes a one-shot handler one-shot, and what lets a
    // handler for a fault re-raise it and die the way it would have. Unread,
    // the handler stayed installed for good.
    if action.resets_to_default() {
        thread.proc().linux().set_signal_action(
            signal,
            SignalAction {
                handler: SIG_DFL,
                ..action
            },
        );
    }
    // What the sender left for the handler: `si_pid`/`si_uid` of a `kill`,
    // the child and its status of a `SIGCHLD`. Bare (number only) otherwise.
    // `handle_signal` took it out with the signal.
    thread.inner().lock_linux().deliver_siginfo(signal_info);
    // `uc_stack`: the alternate stack as it was, for `sigreturn` to put
    // back; taking it disarms an `SS_AUTODISARM` stack for the length of
    // the handler (`signal_delivered()`). It went to userspace as zeros.
    let uc_stack = thread
        .inner()
        .lock_linux()
        .signal_alternate_stack
        .take_for_frame();
    // `SA_RESTART`: the syscall this signal cut short is made again when the
    // handler returns, so the frame -- and the handler's `ucontext` -- carry
    // the context of the syscall instruction about to be made, not of its
    // `EINTR`. That is where Linux puts it too, and what musl's cancellation
    // handler reads: a thread cancelled in a restarted `read` is at the
    // syscall, inside `__cp_begin..__cp_end`, and is acted on there.
    Interrupted::enter_handler(interrupted, &action, &mut ctx);
    #[allow(unused_mut)]
    let mut signal_context = SignalUserContext {
        stack: uc_stack,
        sig_mask: sigmask,
        // The registers the signal interrupted, not just the program counter:
        // a handler reads them out of here (`MachineContext::from_context`).
        context: MachineContext::from_context(&mut ctx),
        ..Default::default()
    };
    // And the FPU it interrupted, in the frame's `fpregs_mem` (see
    // `linux_object::signal::fpu`); `fpregs` is pointed at it below, once
    // the frame's address is known.
    #[cfg(target_arch = "x86_64")]
    {
        signal_context.fpregs_mem = linux_object::signal::FpregsMem::of_context(&ctx);
    }
    // Where the frame goes. `SA_ONSTACK` is the reason `sigaltstack(2)` exists:
    // a handler for the signal a blown stack raises cannot run on that stack.
    // It was stored by the syscall and read by nobody, so every handler ran on
    // the interrupted stack -- including the SIGSEGV handler Rust's runtime and
    // glibc install precisely to survive one.
    // The stack as it was before this delivery, which `take_for_frame`
    // has just disarmed if it is `SS_AUTODISARM`: read back from the thread
    // now, such a stack was never used at all (kselftest signal/sas).
    let alt = signal_context.stack;
    let want_alt_stack = action.flags.contains(SignalActionFlags::ONSTACK);
    let frame_top = sigframe_top(user_sp, &alt, want_alt_stack);
    // And whether it can go there at all. `sp` is whatever the interrupted
    // program left in the stack register; the pushes below go through a raw
    // pointer with the user page table live, so an unmapped or kernel address
    // here is the kernel writing where userspace told it to. Linux checks the
    // same range with `access_ok()` and answers a bad one with a forced
    // SIGSEGV, which is what a process gets for handing the kernel a stack
    // pointer it cannot use.
    let want_siginfo = action.flags.contains(SignalActionFlags::SIGINFO);
    let frame_size = RED_ZONE_MAX_SIZE + sigframe_size(thread, want_siginfo);
    //
    // Only the row of the maps that holds the frame's base can hold the
    // frame (rows do not overlap, and the frame is never empty), so that row
    // is all `frame_fits_writable` is shown: the same answer as the whole
    // `mappings_dump`, which this built -- a row and a name per mapping,
    // sorted -- on every signal a handler took.
    let usable = frame_top.filter(|top| {
        let base = top.saturating_sub(frame_size);
        match thread.proc().vmar().run_containing(base) {
            Some((start, end, flags)) => frame_fits_writable(
                &[(
                    start,
                    end,
                    flags.contains(zircon_object::vm::MMUFlags::WRITE),
                )],
                base,
                frame_size,
            ),
            None => false,
        }
    });
    let mut sp = match usable {
        Some(sp) => sp,
        None => {
            error!(
                "[exit] pid={} nowhere to put the {:?} frame: sp={:#x} is not writable user memory (forcing SIGSEGV)",
                thread.proc().id(),
                signal,
                user_sp,
            );
            thread
                .proc()
                .exit(linux_object::process::exit_code_killed_by(
                    Signal::SIGSEGV as u8,
                ));
            return ctx;
        }
    };
    // The frame's pages, faulted in now through the address space, where a
    // page that cannot be had is an answer. The pushes below are raw stores
    // from the kernel: on a page not yet committed they take a KERNEL page
    // fault, and with no memory for it that fault is unresolvable -- an
    // `[isolate]`d kernel #PF in `run_user` (QEMU 2 GiB under a fork bomb,
    // 2026-11-23) rather than the forced SIGSEGV Linux gives a process
    // whose signal frame cannot be written (`force_sigsegv` after a failed
    // `copy_to_user`).
    if let Err(err) = prefault_writable(&thread.proc().vmar(), sp.saturating_sub(frame_size), sp) {
        error!(
            "[exit] pid={} no memory for the {:?} frame at sp={:#x}: {:?} (forcing SIGSEGV)",
            thread.proc().id(),
            signal,
            sp,
            err,
        );
        thread
            .proc()
            .exit(linux_object::process::exit_code_killed_by(
                Signal::SIGSEGV as u8,
            ));
        return ctx;
    }
    // Work out the return address before anything is pushed: a handler we
    // cannot bring back is one we must not enter. Without a restorer and
    // without the kernel's trampoline its `ret` goes to address 0, which is
    // the fault this whole path exists to stop (`/sbin/init` dying `pc=0
    // ra=0`). Dying here instead costs the process the same life but names
    // the reason, and it is what the "nowhere to put the frame" case above
    // already does.
    #[cfg(not(target_arch = "x86_64"))]
    let ra = match return_address(thread, &action) {
        Some(ra) => ra,
        None => {
            error!(
                "[exit] pid={} no way back from the {:?} handler: no restorer \
                 and no sigreturn trampoline (forcing SIGSEGV)",
                thread.proc().id(),
                signal,
            );
            thread
                .proc()
                .exit(linux_object::process::exit_code_killed_by(
                    Signal::SIGSEGV as u8,
                ));
            return ctx;
        }
    };
    #[cfg(target_arch = "x86_64")]
    if thread.proc().linux().abi().is_32bit() {
        if !want_siginfo {
            return setup_old_i386_frame(thread, ctx, sp, signal, &action, sigmask);
        }
        return setup_i386_frame(
            thread,
            ctx,
            sp,
            signal,
            &action,
            signal_info,
            uc_stack,
            sigmask,
        );
    }
    // Always use the 3-argument SA_SIGINFO calling convention; extra args are harmless
    // for 1-argument handlers on SysV ABIs, and avoids crashing when flags are unset.
    sp = push_stack(sp & !0xF, signal_info); // & !0xF for 16 bytes aligned
    let siginfo_ptr = sp;
    #[cfg(target_arch = "x86_64")]
    {
        // `uc_mcontext.fpregs`: the frame's own FPU image, where
        // `push_stack` is about to put it.
        let uctx_at = (sp & !0xF) - core::mem::size_of::<SignalUserContext>();
        signal_context.context.fpstate =
            uctx_at + core::mem::offset_of!(SignalUserContext, fpregs_mem);
    }
    sp = push_stack(sp & !0xF, signal_context);
    let uctx_ptr = sp;
    // The return address is `action.restorer`, libc's trampoline into
    // `sigreturn`: on the stack on x86_64, in a register elsewhere.
    #[cfg(target_arch = "x86_64")]
    {
        sp = push_stack::<usize>(sp & !0xF, action.restorer);
    }
    // Save the interrupted context under the stack pointer its `sigreturn`
    // will be made with, which is how that `sigreturn` finds it again when
    // other handlers have been entered (and perhaps never left) since.
    thread.backup_context(*ctx, siginfo_ptr, uctx_ptr, sigreturn_sp(sp));
    // The handler starts with a clean FPU, as Linux's do
    // (`fpu__clear_user_states`); the interrupted one is in the backup and
    // in the frame.
    #[cfg(target_arch = "x86_64")]
    linux_object::signal::fpu::clear_for_handler(&mut ctx);
    #[cfg(not(target_arch = "x86_64"))]
    ctx.set_ra(ra);
    // set trapframe
    ctx.setup_uspace(
        action.handler,
        sp,
        &[signal as usize, siginfo_ptr, uctx_ptr],
    );
    ctx
}

/// Enter a 32-bit process's handler, with the frame i386 wants.
///
/// The native path is three pushes and three registers; this is one structure
/// and three stack words. Both halves of that matter:
///
/// - the frame is `struct rt_sigframe_ia32`, whose header **is** the
///   handler's arguments, because i386 passes arguments on the stack;
/// - the `siginfo` and the `ucontext` in it are the 32-bit layouts, not the
///   native ones ([`linux_object::signal::ucontext::i386`]).
///
/// `ax`, `dx` and `cx` are set as well, which is not redundant: Linux's
/// `ia32_setup_rt_frame` leaves them holding the same three values, and a
/// handler written in assembly is entitled to read them there.
#[allow(clippy::too_many_arguments)]
#[cfg(target_arch = "x86_64")]
fn setup_i386_frame(
    thread: &CurrentThread,
    mut ctx: Box<UserContext>,
    frame_top: usize,
    signal: Signal,
    action: &SignalAction,
    signal_info: SigInfo,
    uc_stack: SignalStack,
    sigmask: Sigset,
) -> Box<UserContext> {
    use linux_object::signal::ucontext::i386::{SigContext32, SignalStack32, SignalUserContext32};
    let frame = match sigframe32::Frame32::at(frame_top) {
        Some(frame) => frame,
        None => {
            // The same answer the native path gives a stack pointer it
            // cannot use, and for the same reason: the alternative is the
            // kernel writing a frame wherever the arithmetic wrapped to.
            error!(
                "[exit] pid={} nowhere to put the 32-bit {:?} frame: top={:#x} (forcing SIGSEGV)",
                thread.proc().id(),
                signal,
                frame_top,
            );
            thread
                .proc()
                .exit(linux_object::process::exit_code_killed_by(
                    Signal::SIGSEGV as u8,
                ));
            return ctx;
        }
    };
    let mut uc = SignalUserContext32 {
        stack: SignalStack32::from_native(&uc_stack),
        context: SigContext32::from_context(&mut ctx),
        ..Default::default()
    };
    uc.set_mask(sigmask);
    // SAFETY: the user page table is live and the caller has checked that
    // `frame_size` bytes below `frame_top` lie in one writable user mapping,
    // with `frame_size` the 32-bit frame's own size.
    #[allow(unsafe_code)]
    unsafe {
        sigframe32::write_frame(frame, action.restorer, signal as u32, &signal_info, &uc);
    }
    thread.backup_context(
        *ctx,
        frame.siginfo_ptr,
        frame.uctx_ptr,
        frame.sigreturn_sp(),
    );
    ctx.setup_uspace(
        action.handler,
        frame.sp,
        &[signal as usize, frame.siginfo_ptr, frame.uctx_ptr],
    );
    {
        let g = ctx.general_mut();
        g.rax = signal as usize;
        g.rdx = frame.siginfo_ptr;
        g.rcx = frame.uctx_ptr;
    }
    ctx
}

/// Enter a 32-bit process's handler with the **old** frame, which is what an
/// action without `SA_SIGINFO` gets.
///
/// Linux chooses between its two ia32 frames on that one flag
/// (`ia32_setup_frame` against `ia32_setup_rt_frame`), and so does the libc
/// on the other side: musl's i386 `__libc_sigaction` sets `sa_restorer` to
/// `__restore` --- a plain `sigreturn` --- for every action without
/// `SA_SIGINFO`, and to `__restore_rt` only for those with it. So a 32-bit
/// program that installs a handler through `signal(3)` returns from it by
/// calling `sigreturn`, and a kernel that pushed the `rt_` frame regardless
/// hands that call a frame it cannot read.
///
/// Three differences from the `rt_` frame, and each is one Linux makes:
///
/// - the handler takes **one** argument, so the header is two words;
/// - there is no `siginfo` and no `ucontext`: the `sigcontext_32` is in the
///   frame itself, and the mask rides in its `oldmask` and in the
///   `extramask` behind it;
/// - and the alternate stack is **not** in the frame, so the `sigreturn` of
///   one cannot put it back. An `SS_AUTODISARM` stack therefore stays
///   disarmed after a handler without `SA_SIGINFO`, which is Linux's own
///   behaviour: `restore_altstack()` is in `sys_rt_sigreturn` and in nothing
///   else.
#[cfg(target_arch = "x86_64")]
fn setup_old_i386_frame(
    thread: &CurrentThread,
    mut ctx: Box<UserContext>,
    frame_top: usize,
    signal: Signal,
    action: &SignalAction,
    sigmask: Sigset,
) -> Box<UserContext> {
    use linux_object::signal::ucontext::i386::SigContext32;
    let frame = match sigframe32::OldFrame32::at(frame_top) {
        Some(frame) => frame,
        None => {
            // The same answer, and for the same reason, as the `rt_` path's.
            error!(
                "[exit] pid={} nowhere to put the old 32-bit {:?} frame: top={:#x} (forcing SIGSEGV)",
                thread.proc().id(),
                signal,
                frame_top,
            );
            thread
                .proc()
                .exit(linux_object::process::exit_code_killed_by(
                    Signal::SIGSEGV as u8,
                ));
            return ctx;
        }
    };
    let sc = SigContext32::from_context(&mut ctx);
    // SAFETY: the user page table is live and the caller has checked that
    // `OLD_FRAME32_SIZE` bytes below `frame_top` lie in one writable user
    // mapping --- `sigframe_size` was asked about this frame, not the other.
    #[allow(unsafe_code)]
    unsafe {
        sigframe32::write_old_frame(frame, action.restorer, signal as u32, &sc, sigmask);
    }
    // `sc_ptr` goes in the slot the `rt_` frame uses for its `ucontext`,
    // because that is what `sys_sigreturn` reads the registers out of; the
    // `siginfo` slot is zero, there being no `siginfo` in this frame. The key
    // is EIGHT bytes up, not four: the trampoline for this frame pops the
    // signal number before the `int $0x80`.
    thread.backup_context(*ctx, 0, frame.sc_ptr, frame.sigreturn_sp());
    // One argument, and the other two zero: an old frame's handler is
    // `void (int)`, and i386 reads its arguments off the stack anyway.
    ctx.setup_uspace(action.handler, frame.sp, &[signal as usize, 0, 0]);
    {
        // `ia32_setup_frame` leaves these three holding the signal number and
        // two zeros, and a handler written in assembly may read them.
        let g = ctx.general_mut();
        g.rax = signal as usize;
        g.rdx = 0;
        g.rcx = 0;
    }
    ctx
}

/// The part of a user-fault report that does not depend on the fault kind:
/// registers, the faulting instruction's bytes and a user-stack backtrace.
/// Shared by the page-fault (SIGSEGV) and CPU-exception (#GP, #DE, ...)
/// paths so a `movaps` on a misaligned stack or a non-canonical pointer --
/// which raise #GP, not a page fault -- get the same forensics instead of a
/// bare `[exit] killed by signal SIGSEGV`. `pc_is_data_fault` is false when
/// `pc` may itself be the bad address (an instruction-fetch fault, or a #GP
/// raised after a jump to a non-canonical RIP).
fn dump_user_fault_context(
    thread: &CurrentThread,
    vmar: &Arc<VmAddressRegion>,
    pc: usize,
    pc_is_data_fault: bool,
) {
    // The faulting address says WHAT was touched; the registers say
    // WHICH operand carried it. A write to 0 is a null pointer, and
    // the register holding 0 here is the one whose value never got
    // filled in -- knowing it is `rdi` (an argument, a `this`) or
    // `rax` (a return value that should have been checked) is the
    // difference between a guess and a direction.
    if let Ok(regs) = thread.with_context(|ctx| alloc::format!("{:x?}", ctx.general())) {
        error!("  regs: {}", regs);
    }
    // And the instruction itself. Several registers are usually
    // zero at a fault and only the opcode says which one was being
    // dereferenced -- with `rax`, `rdx`, `rbp` and `r9` all zero
    // there is no reading the faulting operand off the dump alone.
    //
    // Only safe when `pc` is known-good memory: reading it is an
    // unchecked `copy_from_nonoverlapping` with NO fault fixup, so a
    // `pc` that is itself the bad address turns a recoverable user
    // SIGSEGV into an unresolved KERNEL page fault and the
    // isolate/kill cascade. Every desktop process jumping to one bad
    // address once took the kernel down through this read.
    //
    // Two independent guards, because either alone is insufficient:
    //  * `pc_is_data_fault` -- on an INSTRUCTION-FETCH page fault
    //    (`EXECUTE` flag) `pc` IS the unmapped address that faulted.
    //  * the mapping test -- a CPU exception carries no fault address
    //    and no access flags at all, so a #GP raised after a jump to a
    //    non-canonical or unmapped RIP reaches here with the caller
    //    unable to tell. `UserInPtr`'s own check is a bounds check, not
    //    a mapping check (and under `libos` it accepts every address),
    //    so the page must be confirmed mapped and executable here.
    // The address is in the report above (`pc=... [unmapped]`) either
    // way, so skipping the bytes loses nothing.
    if pc_is_data_fault && addr_is_executable(vmar, pc) {
        if let Ok(bytes) = kernel_hal::user::UserInPtr::<u8>::from(pc).read_array(16) {
            let mut hex = String::new();
            for b in &bytes {
                hex.push_str(&alloc::format!("{b:02x} "));
            }
            error!("  code: {}", hex.trim_end());
        }
    }
    // Finally, WHO got here. `pc` names the function that faulted
    // (`wl_list_remove`, `memcpy`, ...) but those are leaves called
    // from hundreds of places; the caller is what points at the
    // bug. Scan the live stack above `sp` for words that land in an
    // executable mapping and print them as `lib+offset`: a poor
    // man's backtrace that needs no frame pointers and no DWARF
    // (`addr2line -e <lib> <offset>` / `nm -D` on the user side
    // turns each into a function). Stale return addresses from
    // earlier calls show up too, so read it as a set of candidate
    // callers, innermost first, not as an exact chain.
    //
    // Read through the VMO (`read_memory`), never by dereferencing
    // the user pointer: an unmapped or not-yet-committed stack page
    // would otherwise re-fault from kernel mode with no fixup, the
    // same cascade the `code:` read above guards against.
    let sp = thread
        .with_context(|ctx| ctx.get_field(UserContextField::StackPointer))
        .unwrap_or(0);
    for line in user_stack_backtrace(vmar, sp) {
        error!("  {}", line);
    }
    // And, for a process that was driving the GPU, what the kernel last told
    // it. A Vulkan ICD is stripped and exports a dozen symbols, so
    // `libvulkan_nouveau.so+0xe9c48` above resolves to nothing on the user
    // side and the backtrace names a library rather than a function. The
    // driver's own answers do not have that problem: the last DRM ioctls this
    // process issued say which phase it was in and whether the call before the
    // fault returned an error it then ignored. Empty -- and silent -- for
    // every process that never opened `/dev/dri/*`.
    for line in linux_object::fs::devfs::drm_trail::dump_for(thread.proc().id() as u32) {
        error!("  {}", line);
    }
}

/// Deliver a *synchronous* fault signal (SIGSEGV / SIGBUS / SIGILL / SIGFPE).
///
/// A faulting instruction is re-executed when the thread returns to user mode.
/// If the fault signal is merely queued but cannot actually be delivered — it is
/// blocked by the signal mask or already pending (we are re-faulting on the
/// same instruction) — the thread loops on the same fault forever and starves
/// every CPU (observed as a 0x9b SIGSEGV storm, ~71k faults, that hung the
/// whole system under network load and stalled downloads like `apk update`).
///
/// Mirror Linux `force_sig`: in any of those un-deliverable cases, or when the
/// disposition is the default/ignore action, terminate the process. A custom
/// handler gets to run, and a fault inside it finds its own signal blocked
/// (`handler_mask`), so the next fault terminates instead of looping; see
/// [`fault_signal_kills`].
/// The exit code of a process a fault kills: a death by `signal`, which
/// `wait` reports as `WIFSIGNALED`. `128 + signo` here was a shell's number,
/// not a status word: `bash` printed nothing for a segfault and `system()`
/// saw a program that had exited with 139.
fn undeliverable_fault_exit_code(signal: Signal) -> i64 {
    linux_object::process::exit_code_killed_by(signal as u8)
}

/// What a page fault the process could not have caused on purpose is told
/// about itself (`force_sig_fault`): `SEGV_MAPERR` when nothing is mapped at
/// the address, `SEGV_ACCERR` when something is but not for this access, and
/// `si_addr` in both cases. A page the mapping covers but its object no
/// longer has (`OUT_OF_RANGE`: the file was truncated, the VMO shrunk under
/// the mapping) is `SIGBUS`/`BUS_ADRERR`, as Linux's `VM_FAULT_SIGBUS`.
fn page_fault_info(vaddr: usize, err: ZxError) -> SigInfo {
    let (signal, code) = match err {
        ZxError::NOT_FOUND => (Signal::SIGSEGV, SignalCode::SEGV_MAPERR),
        ZxError::OUT_OF_RANGE => (Signal::SIGBUS, SignalCode::BUS_ADRERR),
        _ => (Signal::SIGSEGV, SignalCode::SEGV_ACCERR),
    };
    SigInfo::fault(signal, code, vaddr)
}

/// The signal [`page_fault_info`] reports.
fn page_fault_signal(err: ZxError) -> Signal {
    match err {
        ZxError::OUT_OF_RANGE => Signal::SIGBUS,
        _ => Signal::SIGSEGV,
    }
}

/// Whether the fault `signal` kills instead of reaching a handler:
/// `force_sig_info_to_task()`'s test, blocked or ignored, plus the default
/// action, which for these signals is death, and a copy already pending.
///
/// Being inside some handler is not on the list. It was, and that killed a
/// process for any fault taken after a handler it had left with
/// `siglongjmp` -- the frame is never returned from, so `handling_signal`
/// stayed set for good: Ruby recovering from a stack overflow, anything that
/// probes memory with a SIGSEGV handler, every timeout made of SIGALRM and a
/// jump. And a fault inside a handler for another signal is delivered by
/// Linux, nested. The loop the gate stood against cannot happen without it:
/// a handler's own signal is blocked while it runs (`handler_mask`), so a
/// SIGSEGV handler that faults again is caught by the mask.
fn fault_signal_kills(linux: &LinuxThread, signal: Signal, handler: usize) -> bool {
    linux.signal_mask().contains(signal)
        || linux.signals.contains(signal)
        || handler == SIG_DFL
        || handler == SIG_IGN
}

/// [`fault_signal_kills`] for the current thread, read the way
/// [`force_fault_signal`] will read it a moment later.
fn fault_kills(thread: &CurrentThread, signal: Signal) -> bool {
    let action = thread.proc().linux().signal_action(signal);
    fault_signal_kills(&thread.inner().lock_linux(), signal, action.handler)
}

/// The `si_code` of a fault signal, by name.
///
/// The number alone says nothing: `si_code` is scoped to its signal, and the
/// value 1 is `SEGV_MAPERR`, `BUS_ADRALN`, `ILL_ILLOPC` and `FPE_INTDIV` at
/// once. In a death report, "nothing was mapped there" and "something was,
/// but not for this access" are two different bugs, and `SignalCode(1)` is
/// neither of them.
fn fault_code_name(signal: Signal, code: SignalCode) -> &'static str {
    if code == SignalCode::KERNEL {
        return "SI_KERNEL";
    }
    match (signal, code) {
        (Signal::SIGSEGV, SignalCode::SEGV_MAPERR) => "SEGV_MAPERR",
        (Signal::SIGSEGV, SignalCode::SEGV_ACCERR) => "SEGV_ACCERR",
        (Signal::SIGBUS, SignalCode::BUS_ADRALN) => "BUS_ADRALN",
        (Signal::SIGILL, SignalCode::ILL_ILLOPC) => "ILL_ILLOPC",
        (Signal::SIGFPE, SignalCode::FPE_INTDIV) => "FPE_INTDIV",
        (Signal::SIGSYS, SignalCode::SYS_SECCOMP) => "SYS_SECCOMP",
        (Signal::SIGSYS, SignalCode::SYS_USER_DISPATCH) => "SYS_USER_DISPATCH",
        _ => "si_code",
    }
}

fn force_fault_signal(thread: &CurrentThread, signal: Signal, info: SigInfo) {
    let action = thread.proc().linux().signal_action(signal);
    let inner = thread.inner();
    let undeliverable = fault_signal_kills(&inner.lock_linux(), signal, action.handler);
    // `force_sig_info_to_task`: a fault signal it cannot deliver goes back
    // to its default, unblocked, and a default that dumps core is the run
    // loop's to carry out.
    let dumps = undeliverable && coredump::forced(thread, signal);
    if undeliverable && !dumps {
        // error!, not warn!, and for the same reason the sibling path above
        // spells out: this is a process DYING, and at `LOG=error` — what a
        // desktop actually boots with — a warn! line is not printed at all.
        // So the loudest case of all, a fault the process had no handler for,
        // was the one that vanished without a trace: the program's window
        // disappears, nothing reaches the console, and the only evidence left
        // is a shell exit status nobody is watching. That is exactly how
        // "glxgears opens for under a second and then closes with no apparent
        // errors" looks from the outside.
        //
        // The process name goes in too, as it does above: a bare pid says
        // nothing when the question is *which* program just died.
        // ... and it says WHERE. This line used to carry only the signal,
        // on the understanding that its caller had already printed the fault
        // report with the address, the pc and the code bytes. That holds for
        // the two callers that can get here -- the page fault and the CPU
        // exception -- but not for the person reading the log: a `dmesg |
        // tail` wide enough to catch this line need not be wide enough to
        // catch the report, and then the only evidence of a death is a line
        // that names a signal and nothing else. That is how a round of
        // chasing `claude-desktop`'s segfault came back with "killed by
        // SIGSEGV" and no address. The pc, the faulting address and the
        // `si_code` are all in hand right here; a report that needs a second
        // line to be worth anything is a report that will be read without it.
        let pc = thread
            .with_context(|ctx| ctx.get_field(UserContextField::InstrPointer))
            .unwrap_or(0);
        let vmar = thread.proc().vmar();
        let addr = info.fault_addr();
        error!(
            "[exit] pid={} ({}) killed by fault signal {:?} ({}) at pc={:#x} [{}], \
             addr={:#x} [{}], {} — undeliverable, terminating",
            thread.proc().id(),
            thread.proc().name(),
            signal,
            signal as i32,
            pc,
            describe_addr(&vmar, pc),
            addr,
            describe_addr(&vmar, addr),
            fault_code_name(signal, info.code),
        );
        let exit_code = undeliverable_fault_exit_code(signal);
        thread.proc().exit(exit_code);
        thread.exit_linux(exit_code as i32);
    } else {
        // Deliverable custom handler: unblock so it cannot be deferred and queue
        // it for the next pass of the run loop, with where and why.
        let mut linux = inner.lock_linux();
        let mut unblock = Sigset::empty();
        unblock.insert(signal);
        linux.unblock_signals(&unblock);
        linux.queue_signal(signal, Some(info));
    }
}

/// The stack pointer a handler entered with `handler_sp` makes its
/// `sigreturn` with. On x86_64 the handler's `ret` has popped the restorer's
/// address by then; elsewhere the return address was in a register and the
/// stack is as the handler found it.
/// Where a signal handler of `thread` must return to.
///
/// The generic syscall ABI (aarch64, riscv64) has no `sa_restorer` field and
/// no `SA_RESTORER`: Linux there writes its own `rt_sigreturn` stub into the
/// return-address register and ignores whatever the libc passed. glibc on
/// those architectures accordingly passes nothing, and so does any program
/// that issues `rt_sigaction` itself — which this kernel turned into a jump
/// to address 0 the moment such a handler returned. Measured in QEMU riscv64
/// in this container: `/sbin/init` dying `pc=0 ra=0` sixty seconds into every
/// boot, when its `SIGALRM` handler returned, and taking the guest with it
/// because it is PID 1.
///
/// A restorer that *is* there is still used, so a libc that supplies one
/// (musl, which defines `SA_RESTORER` for riscv64) keeps the path it had.
/// The kernel's trampoline is the fallback, and the only thing that changes
/// is that a zero is no longer entered as if it were code.
/// `None` means there is no way back out of the handler: no restorer and no
/// trampoline. The caller must not enter the handler then — see the call
/// site. Returning 0 and entering it anyway is the bug this function exists
/// to remove, just moved one frame later.
#[cfg(not(target_arch = "x86_64"))]
fn return_address(thread: &CurrentThread, action: &SignalAction) -> Option<usize> {
    handler_return_address(
        given_restorer(action),
        thread.proc().linux().sigreturn_trampoline(),
    )
}

/// The restorer `action` names, or 0 when it names none: only with
/// `SA_RESTORER` in its flags, as Linux's arm64 `setup_return` reads it.
/// Without the flag the field is whatever the libc left there: glibc's
/// aarch64 `sigaction` does not set it, and a static QEMU's vCPU-kick
/// handler (`SIG_IPI`) returned to the stack garbage it held (0x20000) and
/// died on its first kick.
#[cfg_attr(target_arch = "x86_64", allow(dead_code))]
fn given_restorer(action: &SignalAction) -> usize {
    if action.flags.contains(SignalActionFlags::RESTORER) {
        action.restorer
    } else {
        0
    }
}

/// The choice itself, with no thread to reach into, so the x86_64 the CI runs
/// its tests on can check it. Unused on x86_64 outside those tests: there the
/// ABI requires `SA_RESTORER` and the kernel answers `EINVAL` without one.
#[cfg_attr(target_arch = "x86_64", allow(dead_code))]
fn handler_return_address(restorer: usize, trampoline: usize) -> Option<usize> {
    match (restorer, trampoline) {
        (0, 0) => None,
        (0, trampoline) => Some(trampoline),
        (restorer, _) => Some(restorer),
    }
}

fn sigreturn_sp(handler_sp: usize) -> usize {
    if cfg!(target_arch = "x86_64") {
        handler_sp + core::mem::size_of::<usize>()
    } else {
        handler_sp
    }
}

/// Push a object onto stack
/// # Safety
///
/// This function is handling a raw pointer to the top of the stack .
pub fn push_stack<T>(stack_top: usize, val: T) -> usize {
    unsafe {
        let stack_top = (stack_top as *mut T).sub(1);
        *stack_top = val;
        stack_top as usize
    }
}

macro_rules! run_with_irq_enable {
    ($($body:tt)*) => {
        {
            intr_on();
            let ret = { $($body)* };
            kernel_hal::interrupt::intr_off();
            ret
        }
    };
}

/// Handle what brought the thread out of user mode. For a syscall cut short
/// by a signal, `Some` with what it takes to make it again (`Interrupted`).
/// Wake-up preemption on the way back to user mode from a system call: Linux's
/// `exit_to_user_mode` checking `TIF_NEED_RESCHED`.
///
/// The trap path below only honours a reschedule request on an *interrupt*
/// taken in user mode. The waker's IPI is an interrupt, but when it lands while
/// the thread is inside a system call it is taken in kernel mode, where nobody
/// looks; the request stays pending, and every later wake for this CPU
/// coalesces onto it without sending another IPI. So a thread that makes
/// system calls often (a server loop, anything calling `getcpu`,
/// `clock_gettime` without a vDSO, `read` on a ready descriptor) held the CPU
/// against a woken neighbour until a timer tick happened to land in user mode:
/// a 1 ms `nanosleep` beside four such threads came back 2.9 ms late on
/// average and 24 ms late at worst in QEMU, against 0.3 ms beside four pure
/// compute loops.
///
/// Same rules as the interrupt path: peek, ask the RUN_TO_PARITY floor, and
/// only then consume; a request the floor denies arms the floor timer instead.
/// One relaxed load when no request is pending, which is almost every call.
#[cfg(not(feature = "libos"))]
async fn honour_wake_preempt_on_syscall_exit(thread: &CurrentThread) {
    if !kernel_hal::thread::need_resched_pending() {
        return;
    }
    if thread.sched_may_preempt_on_wake() {
        if kernel_hal::thread::take_need_resched() {
            kernel_hal::thread::preempt_now().await;
        }
    } else if let Some(floor) = thread.sched_wake_preempt_floor_end() {
        kernel_hal::thread::arm_wake_preempt_floor(floor);
    }
}

/// Whether the return from a system call can hand the context straight back
/// to `run_user`: no reschedule is asked for, so
/// `honour_wake_preempt_on_syscall_exit` would return at once, and the thread
/// is not stopping, so `run_user` would not leave its loop before
/// `wait_for_run`. Both are re-asked where they always were.
#[inline]
fn syscall_exit_is_quiet(thread: &CurrentThread) -> bool {
    #[cfg(not(feature = "libos"))]
    if kernel_hal::thread::need_resched_pending() {
        return false;
    }
    !thread_should_stop(thread)
}

mod seccomp_gate;
use seccomp_gate::*;
mod sud_gate;

async fn handle_user_trap(
    thread: &CurrentThread,
    mut ctx: Box<UserContext>,
    resume: &mut Option<Box<UserContext>>,
) -> ZxResult<Option<Interrupted>> {
    let reason = ctx.trap_reason();
    // An interrupt or exception taken in user mode -- a tick, a
    // preemption, a fault -- is what ends an `rseq` critical section
    // (`rseq_preempt`); a syscall is not.
    if !matches!(reason, TrapReason::Syscall) {
        if let Some(ext) = thread.inner().linux_ext() {
            if ext.rseq_is_on() {
                ext.rseq_kick();
            }
        }
    }
    #[cfg(target_arch = "x86_64")]
    if let TrapReason::PageFault(vaddr, _) = reason {
        if vsyscall::is_call(thread, &ctx, vaddr) {
            return vsyscall::emulate(thread, ctx, vaddr).await;
        }
    }
    #[cfg(target_arch = "x86_64")]
    if let TrapReason::SoftwareBreakpoint = reason {
        if uprobe_trap::hit(thread, &mut ctx) {
            thread.put_context(ctx);
            return Ok(None);
        }
    }
    if let TrapReason::Syscall = reason {
        let num = syscall_num(&ctx);
        let args = syscall_args(&ctx);
        ctx.advance_pc(reason);
        // `syscall(-1)` is the number a tracer skips a call with, and it
        // comes back with what the answer register holds: `-ENOSYS` for one
        // the program made itself (`el0_svc_common` puts it there).
        if num == ptrace_stops::SKIPPED {
            ctx.set_field(UserContextField::ReturnValue, -38isize as usize);
        }
        let ip = ctx.get_field(UserContextField::InstrPointer);
        thread.put_context(ctx);
        // Syscall User Dispatch first: a call it sends back is shown to
        // nobody else, tracer and seccomp included.
        if thread.linux_ext().is_some_and(LinuxThreadExt::sud_is_on)
            && sud_gate::sud_dispatches(thread, num, ip)
        {
            return Ok(None);
        }
        // The syscall-entry stop of a traced thread, where its tracer may
        // change the call or skip it. It comes before seccomp, which then
        // judges the call the tracer left. Linux's own calls only: not a
        // FreeBSD or a 32-bit process's.
        #[cfg(target_arch = "x86_64")]
        let linux_abi = thread.proc().linux().abi() == Abi::Linux;
        #[cfg(not(target_arch = "x86_64"))]
        let linux_abi = true;
        let (num, args) = if linux_object::process::ptrace::any_traced() && linux_abi {
            match ptrace_stops::syscall_entry(thread, num, args).await {
                Some(call) => call,
                None => return Ok(None),
            }
        } else {
            (num, args)
        };
        // Before anything else looks at the number -- the personality, the
        // gateway, the redirect, hunter -- because every one of them is a way
        // to have something done.
        let (mut num, mut args) = (num, args);
        if thread
            .linux_ext()
            .is_some_and(LinuxThreadExt::seccomp_is_on)
        {
            match ptrace_stops::seccomp(thread, num, args, ip).await? {
                Some(call) => (num, args) = call,
                None => {
                    let cut = Interrupted::seccomp_cut(thread, num, &args);
                    // Not made, and over all the same: a tracer that saw the
                    // entry sees the exit, with the answer seccomp gave
                    // (`syscall_trace_enter` -1, then `syscall_exit_work`).
                    // One cut short to be made again has no exit yet.
                    if cut.is_none() && linux_object::process::ptrace::any_traced() {
                        let ret = thread
                            .with_context(|ctx| ctx.get_field(UserContextField::ReturnValue))?;
                        ptrace_stops::syscall_exit(thread, num, ret, None).await;
                    }
                    return Ok(cut);
                }
            }
        }
        // Skipped by its tracer (`orig_rax` -1): the answer is what the
        // tracer left in `rax` (`x0`, `a0`), and the exit stop comes as for
        // any call.
        if num == ptrace_stops::SKIPPED {
            let ret = thread.with_context(|ctx| ctx.get_field(UserContextField::ReturnValue))?;
            ptrace_stops::syscall_exit(thread, num, ret, None).await;
            return Ok(None);
        }
        let mut syscall = linux_syscall::Syscall {
            thread,
            thread_fn,
            syscall_entry: kernel_hal::context::syscall_entry as *const () as usize,
        };
        // Looked up once for the personality checks and the redirect below:
        // each `linux()` is a downcast and an integrity check, and this path
        // asked three times on every syscall.
        #[cfg(any(target_arch = "x86_64", feature = "zircon-gateway"))]
        let linux_proc = thread.proc().linux();
        // FreeBSD-personality processes speak the FreeBSD/amd64 ABI: different
        // syscall numbers and a carry-flag return convention (result in %rax,
        // secondary in %rdx, error signalled by CF with the errno in %rax). The
        // whole path is amd64-only, matching the ABI it implements.
        #[cfg(target_arch = "x86_64")]
        if linux_proc.abi() == Abi::Freebsd {
            trace!("FreeBSD syscall: {} {:x?}", num, args);
            let ret = run_with_irq_enable! {
                syscall.bsd_syscall(num, args).await
            };
            thread.with_context(|ctx| {
                let g = ctx.general_mut();
                g.rax = ret.rax;
                g.rdx = ret.rdx;
                if ret.error {
                    g.rflags |= 1; // set carry: error
                } else {
                    g.rflags &= !1; // clear carry: success
                }
            })?;
            return Ok(None);
        }
        // A 32-bit process speaks the i386 numbering, which is a different
        // table and not an offset: its `write` is 4, and 4 natively is `stat`.
        #[cfg(target_arch = "x86_64")]
        if linux_proc.abi().is_32bit() {
            let ret = run_with_irq_enable! {
                syscall.compat32_syscall(num as u32, args).await as usize
            };
            thread.with_context(|ctx| ctx.set_field(UserContextField::ReturnValue, ret))?;
            return Ok(Interrupted::after_i386(num, &args, ret));
        }
        #[cfg(feature = "zircon-gateway")]
        if let Some(zx_num) = zircon_gateway_number(num) {
            // The same security hook as every Linux syscall, on the gateway
            // number as the process spelled it: a syscall whitelist that
            // leaves the gateway out keeps it out.
            let pid = thread.proc().id();
            if hunter::check_syscall(pid, num as u32, &args).is_err() {
                let ret = -(linux_object::error::LxError::EPERM as isize) as usize;
                thread.with_context(|ctx| ctx.set_field(UserContextField::ReturnValue, ret))?;
                return Ok(None);
            }
            let mut zx = zircon_syscall::Syscall { thread, thread_fn };
            let zx_args = if zx_num & ZIRCON_GATEWAY_INDIRECT != 0 {
                // Seven or eight arguments do not fit the Linux registers:
                // the first one points at all eight instead.
                kernel_hal::user::UserInPtr::<usize>::from(args[0])
                    .read_array(8)
                    .ok()
                    .and_then(|v| core::convert::TryFrom::try_from(v).ok())
            } else {
                let mut a = [0usize; 8];
                a[..6].copy_from_slice(&args);
                Some(a)
            };
            let zx_num = zx_num & !ZIRCON_GATEWAY_INDIRECT;
            trace!("Zircon gateway syscall: {} {:x?}", zx_num, zx_args);
            let ret = match zx_args {
                _ if zx_num == ECLIPSE_CHANNEL_REPLY_WAIT => match reply_then(thread.proc(), &args)
                {
                    Err(e) => e as isize as usize,
                    Ok(channel) => run_with_irq_enable! {
                        match linux_object::process::interruptible(wait_then_read(channel, args)).await {
                            Ok(Ok(())) => 0,
                            Ok(Err(e)) => e as isize as usize,
                            Err(_) => zircon_object::ZxError::INTERNAL_INTR_RETRY as isize as usize,
                        }
                    },
                },
                _ if zx_num == ECLIPSE_FIFO_REPLY_WAIT => {
                    match fifo_turn::reply_then(thread.proc(), &args) {
                        Err(e) => e as isize as usize,
                        Ok(turn) => run_with_irq_enable! {
                            match linux_object::process::interruptible(turn.wait_then_read()).await {
                                Ok(Ok(())) => 0,
                                Ok(Err(e)) => e as isize as usize,
                                Err(_) => zircon_object::ZxError::INTERNAL_INTR_RETRY as isize as usize,
                            }
                        },
                    }
                }
                _ if zx_num == ECLIPSE_NET_LENT_TURN => {
                    match net_lend::give_then(thread.proc(), &args) {
                        Err(e) => e as isize as usize,
                        Ok(turn) => run_with_irq_enable! {
                            match linux_object::process::interruptible(turn.wait_then_answer()).await {
                                Ok(Ok(())) => 0,
                                Ok(Err(e)) => e as isize as usize,
                                Err(_) => zircon_object::ZxError::INTERNAL_INTR_RETRY as isize as usize,
                            }
                        },
                    }
                }
                _ if zx_num == ECLIPSE_INTERRUPT_WAIT_FOR => run_with_irq_enable! {
                    match linux_object::process::interruptible(zx.sys_interrupt_wait_for(
                        args[0] as _,
                        args[1] as u64,
                        args[2].into(),
                    ))
                    .await
                    {
                        Ok(Ok(())) => 0,
                        Ok(Err(e)) => e as isize as usize,
                        Err(_) => zircon_object::ZxError::INTERNAL_INTR_RETRY as isize as usize,
                    }
                },
                _ if zx_num >= ECLIPSE_GATEWAY_EXT => {
                    eclipse_gateway_call(thread.proc(), zx_num, &args) as usize
                }
                _ if !zircon_gateway_allows(zx_num) => {
                    zircon_object::ZxError::NOT_SUPPORTED as isize as usize
                }
                // A blocking wait or call gives way to a Linux signal, like
                // any Linux syscall: the thread returns to userspace, runs the
                // handler, and the call answers `ZX_ERR_INTERNAL_INTR_RETRY`
                // for the caller to retry. A channel call's reply, if it
                // arrives later, waits in the channel to be read.
                Some(zx_args) => run_with_irq_enable! {
                    match linux_object::process::interruptible(zx.syscall(zx_num, zx_args)).await {
                        Ok(ret) => ret as usize,
                        Err(_) => zircon_object::ZxError::INTERNAL_INTR_RETRY as isize as usize,
                    }
                },
                None => zircon_object::ZxError::INVALID_ARGS as isize as usize,
            };
            thread.with_context(|ctx| ctx.set_field(UserContextField::ReturnValue, ret))?;
            #[cfg(not(feature = "libos"))]
            honour_wake_preempt_on_syscall_exit(thread).await;
            return Ok(None);
        }
        // A syscall a userspace server answers: the kernel sends it there and
        // gives back what it says, or runs it here if it says so.
        #[cfg(feature = "zircon-gateway")]
        if let Some(redirect) = linux_proc.syscall_redirect().get() {
            if redirect.covers(num) {
                use linux_object::error::LxError;
                use linux_object::process::syscall_redirect::Forwarded;
                let pid = thread.proc().id();
                let answer = if hunter::check_syscall(pid, num as u32, &args).is_err() {
                    Forwarded::Return(-(LxError::EPERM as isize))
                } else {
                    let redirect = redirect.clone();
                    let tid = thread.id();
                    run_with_irq_enable! {
                        match linux_object::process::interruptible(
                            redirect.forward(pid, tid, num, &args),
                        )
                        .await
                        {
                            Ok(answer) => answer,
                            Err(_) => Forwarded::Return(-(LxError::EINTR as isize)),
                        }
                    }
                };
                if let Forwarded::Return(ret) = answer {
                    thread.with_context(|ctx| {
                        ctx.set_field(UserContextField::ReturnValue, ret as usize)
                    })?;
                    #[cfg(not(feature = "libos"))]
                    honour_wake_preempt_on_syscall_exit(thread).await;
                    return Ok(None);
                }
            }
        }
        trace!("Syscall: {} {:x?}", num as u32, args);
        let ret = run_with_irq_enable! {
            syscall.syscall(num as u32, args).await as usize
        };
        trace!("Syscall ret: {} -> {:x}", num as u32, ret);
        // The way back out in one acquisition of the thread's lock, when
        // nothing stands between writing the return value and taking the
        // context back for user mode: see `syscall_exit_is_quiet`. `run_user`
        // then skips `wait_for_run`, which would have taken the lock again
        // only to answer the same. Otherwise the long way, as before.
        let traced = linux_object::process::ptrace::any_traced();
        if !traced && syscall_exit_is_quiet(thread) {
            *resume = thread
                .with_context_then_take(|ctx| ctx.set_field(UserContextField::ReturnValue, ret))?;
        } else {
            thread.with_context(|ctx| ctx.set_field(UserContextField::ReturnValue, ret))?;
            if traced {
                // The tracer sees a cut-short call as Linux shows it, with
                // the restart code in `rax`, and one it gives another value
                // there is not made again.
                let shown = Interrupted::after(num, &args, ret).map(|cut| cut.restart_code(num));
                if !ptrace_stops::syscall_exit(thread, num, ret, shown).await {
                    return Ok(None);
                }
            }
            #[cfg(not(feature = "libos"))]
            honour_wake_preempt_on_syscall_exit(thread).await;
        }
        return Ok(Interrupted::after(num, &args, ret));
    }

    thread.put_context(ctx);

    let pid = thread.proc().id();
    let handled: ZxResult = match reason {
        TrapReason::Interrupt(vector) => {
            kernel_hal::interrupt::handle_irq(vector);
            #[cfg(not(feature = "libos"))]
            if vector == kernel_hal::context::TIMER_INTERRUPT_VEC {
                // perf software sampling: the timer fired while this thread was
                // in user mode, so its saved PC is the interrupted user
                // instruction. Feed it to any enabled perf event (cheap no-op
                // when nothing is profiling). This gives `perf top` a live
                // user-space profile without a hardware PMU.
                let pc = thread
                    .with_context(|ctx| ctx.get_field(UserContextField::InstrPointer))
                    .unwrap_or(0);
                if pc != 0 {
                    linux_object::perf::tick(
                        thread.proc().id() as i32,
                        thread.id() as i32,
                        kernel_hal::cpu::cpu_id() as u32,
                        pc as u64,
                    );
                }
            }
            #[cfg(not(feature = "libos"))]
            {
                // Two independent reasons to give the CPU up here.
                //
                // 1. The timeslice elapsed. The slice length comes from the
                //    thread's Linux scheduling policy / nice value (see
                //    `Thread::tick_should_preempt`), so `nice` and `SCHED_*`
                //    policies give a real, observable bias in CPU share while
                //    still cutting executor churn on CPU-bound workloads.
                //
                // 2. **Wake-up preemption.** Something became runnable on this
                //    CPU while we were holding it. Without this the woken task
                //    waited for the *whole* remaining slice (up to 20 ms), because
                //    the executor only reconsiders its run queue when the polled
                //    future returns `Pending` — and a CPU-bound user thread does
                //    that only at slice expiry. That latency is invisible to any
                //    single-threaded benchmark (nothing else is ever runnable)
                //    yet it is precisely what makes an interactive session feel
                //    slow next to Linux, which preempts on wake-up via
                //    `check_preempt_curr` + a reschedule IPI. `take_need_resched`
                //    is checked on *every* interrupt vector, not just the timer,
                //    so the reschedule IPI the waker sends turns into a yield
                //    immediately instead of at the next 4 ms tick.
                //    But not in the first `BASE_SLICE_NS` of the running
                //    thread's slice: that is EEVDF's RUN_TO_PARITY (Linux 6.6),
                //    and without it a single wake-heavy neighbour preempts
                //    whatever is running after microseconds, over and over, each
                //    yield leaving a weak executor and a stack behind. See
                //    `Thread::sched_may_preempt_on_wake`.
                //
                //    The order matters: PEEK at the request, ask the thread, and
                //    only then consume it. Taking it and declining to yield
                //    would drop a coalesced request, and the woken task would
                //    wait out the whole remaining slice -- the regression the
                //    request exists to prevent. Left pending, it is honoured at
                //    the next interrupt past the floor, so the latency a woken
                //    task can lose is bounded by one scheduler tick.
                //
                //    And the wake verdict is read BEFORE the tick. A thread
                //    with no slice on record (just resumed after a sleep that
                //    paid for its slice, or a `set_sched`) is one the floor
                //    lets a wake through -- `wake_preempt_allowed` refuses to
                //    turn an unknown run length into latency. But the tick is
                //    what starts that slice, so asked after it, the floor saw a
                //    slice begun this very nanosecond and denied the wake on
                //    the one vector that carries most of them.
                let wake_may_preempt = kernel_hal::thread::need_resched_pending()
                    && thread.sched_may_preempt_on_wake();
                let slice_expired = vector == kernel_hal::context::TIMER_INTERRUPT_VEC
                    && thread.tick_should_preempt();
                let wake_resched = (slice_expired || wake_may_preempt)
                    && kernel_hal::thread::need_resched_pending()
                    && kernel_hal::thread::take_need_resched();
                // A short turn the run queue gave this thread past a woken
                // one (`preempt_behind`), now over.
                let quota_over = kernel_hal::thread::quota_turn_over();
                // Behind the woken tasks (`preempt_behind`): this thread has
                // had the CPU for a slice, or for the floor at least, and the
                // tasks waiting because they were woken have had none of it.
                // The run queue's urgent quota still serves it within a few
                // short turns. A wake honoured at a system call's exit stays
                // `preempt_now` (`honour_wake_preempt_on_syscall_exit`): a
                // thread that calls the kernel that often is more likely one
                // of a pipeline than a loop.
                if slice_expired || wake_resched || quota_over {
                    if thread.sched_took_more_than_half() {
                        kernel_hal::thread::preempt_behind().await;
                    } else {
                        kernel_hal::thread::preempt_now().await;
                    }
                } else if kernel_hal::thread::need_resched_pending() {
                    // Denied inside the floor. Left to the next interrupt, that
                    // is the 4 ms tick for a thread in a userspace loop, which
                    // takes none -- so the floor the comment above calls
                    // 0.75 ms was five times that, and a neighbour that parks
                    // briefly and often got served once per tick. Arm the timer
                    // for the floor so the floor is the floor.
                    if let Some(floor) = thread.sched_wake_preempt_floor_end() {
                        kernel_hal::thread::arm_wake_preempt_floor(floor);
                    }
                }
            }
            Ok(())
        }
        TrapReason::PageFault(vaddr, flags) => {
            trace!(
                "page fault from user mode @ {:#x}({:?}), pid={}",
                vaddr,
                flags,
                pid
            );
            let vmar = thread.proc().vmar();
            let mut fault_result = vmar.handle_page_fault(vaddr, flags);
            // Below a `MAP_GROWSDOWN` mapping: grow it and take the fault again.
            if fault_result == Err(ZxError::NOT_FOUND)
                && linux_object::process::grow_down_to(thread.proc(), vaddr)
            {
                fault_result = vmar.handle_page_fault(vaddr, flags);
            }
            // Under test frame fault injection (`FAILPAGE`), a refused frame is
            // not a shortage: retry it before the OOM killer is asked, or the
            // test measures whom the killer picks instead of the kernel's own
            // failure paths. A real shortage still ends in the loop below.
            if kernel_hal::mem::failpage::enabled() {
                let mut tries = 0;
                while fault_result == Err(ZxError::NO_MEMORY) && tries < 16 {
                    tries += 1;
                    fault_result = vmar.handle_page_fault(vaddr, flags);
                }
            }
            // No frame for the page: the OOM killer frees memory by badness
            // and the fault is taken again (`pagefault_out_of_memory`), as in
            // Linux. Before, the thread that touched the page got SIGSEGV,
            // whoever held the memory.
            let mut oom_attempt = 0;
            while fault_result == Err(ZxError::NO_MEMORY) {
                use linux_object::process::{pagefault_out_of_memory, FaultOom};
                if pagefault_out_of_memory(oom_attempt) == FaultOom::GiveUp {
                    break;
                }
                oom_attempt += 1;
                kernel_hal::thread::sleep_until(
                    kernel_hal::timer::timer_now() + core::time::Duration::from_millis(20),
                )
                .await;
                if thread_should_stop(thread) || linux_object::process::is_oom_victim(pid) {
                    // This process was the victim: its SIGKILL ends it on the
                    // way out of the trap, with no SIGSEGV report on top.
                    return Ok(None);
                }
                fault_result = vmar.handle_page_fault(vaddr, flags);
            }
            if oom_attempt > 0 && fault_result.is_ok() {
                debug!(
                    "page fault @ {:#x} served after {} OOM wait(s), pid={}",
                    vaddr, oom_attempt, pid
                );
            }
            if fault_result.is_ok() {
                // `ru_minflt`: every fault the address space resolves is one.
                thread.note_minor_fault();
            }
            if let Err(err) = fault_result {
                // Only the reports below name it: read here, not on the
                // faults that are served (every one of them paid for it).
                let pc = thread
                    .with_context(|ctx| ctx.get_field(UserContextField::InstrPointer))
                    .unwrap_or(0);
                let signal = page_fault_signal(err);
                if !fault_kills(thread, signal) {
                    // The process asked for this fault: a handler is waiting
                    // for it and will run. That is a JIT, a GC write barrier,
                    // a guard page -- a path taken thousands of times a
                    // second -- and the report below went to the console on
                    // every one of them: a serial line at 115200 baud spent
                    // ~130 ms printing it, against ~7 us on Linux, which says
                    // nothing either (`show_signal_msg` only speaks when
                    // `unhandled_signal()`).
                    debug!(
                        "page fault @ {:#x}({:?}) -> {:?} to its handler, pid={} pc={:#x}",
                        vaddr, flags, signal, pid, pc,
                    );
                    force_fault_signal(thread, signal, page_fault_info(vaddr, err));
                    return Ok(None);
                }
                error!(
                    "unhandled page fault @ {:#x}({:?}) [{}] {}: {:?}, pid={} proc={} pc={:#x} [{}] -> {:?}",
                    vaddr,
                    flags,
                    describe_addr(&vmar, vaddr),
                    describe_fault_perms(&vmar, vaddr),
                    err,
                    pid,
                    thread.proc().name(),
                    pc,
                    describe_addr(&vmar, pc),
                    signal,
                );
                dump_user_fault_context(
                    thread,
                    &vmar,
                    pc,
                    !flags.contains(kernel_hal::MMUFlags::EXECUTE),
                );
                force_fault_signal(thread, signal, page_fault_info(vaddr, err));
            }
            Ok(())
        }
        TrapReason::UndefinedInstruction => {
            warn!("undefined instruction from user mode, pid={}", pid);
            let pc = thread
                .with_context(|ctx| ctx.get_field(UserContextField::InstrPointer))
                .unwrap_or(0);
            force_fault_signal(
                thread,
                Signal::SIGILL,
                SigInfo::fault(Signal::SIGILL, SignalCode::ILL_ILLOPC, pc),
            );
            Ok(())
        }
        TrapReason::SoftwareBreakpoint | TrapReason::HardwareBreakpoint => {
            if ptrace_stops::breakpoint(thread, reason) {
                return Ok(None);
            }
            warn!("breakpoint from user mode, pid={}", pid);
            thread.inner().lock_linux().signals.insert(Signal::SIGTRAP);
            Ok(())
        }
        TrapReason::UnalignedAccess => {
            warn!("unaligned access from user mode, pid={}", pid);
            // The data address is not in the trap frame here; the code is.
            force_fault_signal(
                thread,
                Signal::SIGBUS,
                SigInfo::fault(Signal::SIGBUS, SignalCode::BUS_ADRALN, 0),
            );
            Ok(())
        }
        TrapReason::GernelFault(trap_num) => {
            let signal = cpu_fault_signal(trap_num);
            let pc = thread
                .with_context(|ctx| ctx.get_field(UserContextField::InstrPointer))
                .unwrap_or(0);
            // error!, not warn!: at the default LOG=error a #GP (misaligned
            // SSE access, non-canonical pointer) or #DE left only the `[exit]
            // killed by signal SIGSEGV` line, with no fault address, no
            // registers and no caller -- indistinguishable from a page fault
            // and unresolvable without the report the page-fault path prints.
            // A fault a handler is waiting for gets none of it, as above.
            let vmar = thread.proc().vmar();
            // A #DE is `FPE_INTDIV` at the instruction; a #GP and the rest
            // are what Linux sends as `SI_KERNEL` with no address.
            let info = match signal {
                Signal::SIGFPE => SigInfo::fault(signal, SignalCode::FPE_INTDIV, pc),
                _ => SigInfo::fault(signal, SignalCode::KERNEL, 0),
            };
            if !fault_kills(thread, signal) {
                debug!(
                    "cpu fault trap={:#x} -> {:?} to its handler, pid={} pc={:#x}",
                    trap_num, signal, pid, pc,
                );
                force_fault_signal(thread, signal, info);
                return Ok(None);
            }
            error!(
                "cpu fault from user mode: trap={:#x} -> {:?}, pid={} proc={} tid={} pc={:#x} [{}]",
                trap_num,
                signal,
                pid,
                thread.proc().name(),
                thread.id(),
                pc,
                describe_addr(&vmar, pc),
            );
            dump_user_fault_context(thread, &vmar, pc, true);
            force_fault_signal(thread, signal, info);
            Ok(())
        }
        _ => {
            error!(
                "unsupported trap from user mode: {:x?}, pid={}, {:#x?}",
                reason,
                pid,
                thread.context_cloned(),
            );
            Err(ZxError::NOT_SUPPORTED)
        }
    };
    handled.map(|()| None)
}

/// Map a CPU exception (trap) number to the appropriate Linux signal.
///
/// On x86_64 the mapping follows Linux kernel conventions from
/// `arch/x86/kernel/traps.c`.  On other architectures a conservative
/// default of SIGSEGV is used.
fn cpu_fault_signal(trap_num: usize) -> Signal {
    cfg_if! {
        if #[cfg(target_arch = "x86_64")] {
            match trap_num as u8 {
                0x00 => Signal::SIGFPE,   // #DE  Divide Error
                0x04 => Signal::SIGSEGV,  // #OF  Overflow
                0x05 => Signal::SIGSEGV,  // #BR  Bound-Range Exceeded
                0x07 => Signal::SIGFPE,   // #NM  Device Not Available (no FPU)
                0x08 => Signal::SIGKILL,  // #DF  Double Fault
                0x09 => Signal::SIGFPE,   // Coprocessor Segment Overrun
                0x0a => Signal::SIGSEGV,  // #TS  Invalid TSS
                0x0b => Signal::SIGBUS,   // #NP  Segment Not Present
                // #SS is SIGBUS, not SIGSEGV: `DO_ERROR(X86_TRAP_SS, SIGBUS,
                // 0, NULL, "stack segment", stack_segment)` in traps.c, and it
                // sits between two neighbours that really are SIGSEGV.
                0x0c => Signal::SIGBUS,   // #SS  Stack-Segment Fault
                0x0d => Signal::SIGSEGV,  // #GP  General Protection Fault
                0x10 => Signal::SIGFPE,   // #MF  x87 FP Exception
                0x13 => Signal::SIGFPE,   // #XF  SIMD FP Exception
                _    => Signal::SIGSEGV,
            }
        } else {
            let _ = trap_num;
            Signal::SIGSEGV
        }
    }
}

fn syscall_num(ctx: &UserContext) -> usize {
    let regs = ctx.general();
    cfg_if! {
        if #[cfg(target_arch = "x86_64")] {
            // A 32-bit thread put its number in `eax`, not `rax`: the upper
            // half of the register is whatever the kernel last left there, and
            // `int $0x80` does not clear it.
            if ctx.is_compat32() {
                return regs.rax & 0xffff_ffff;
            }
            regs.rax
        } else if #[cfg(target_arch = "aarch64")] {
            regs.x8
        } else if #[cfg(target_arch = "riscv64")] {
            regs.a7
        } else {
            unimplemented!()
        }
    }
}

/// A syscall a signal cut short, which is made again either by a handler
/// installed with `SA_RESTART` (`linux_syscall::restarts_after_handler` says
/// which ones), by any handler at all (taking a PI lock,
/// `linux_syscall::restarts_whatever_the_handler`) or by a job-control stop
/// that ran no handler at all (`linux_syscall::restarts_after_stop`).
///
/// What making it again takes is the two registers its `EINTR` overwrote or
/// may have: the number, which shares `rax` with the result on x86_64, and
/// the first argument, which shares `x0`/`a0` with it elsewhere. The other
/// argument registers come back from a syscall as they went in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Interrupted {
    num: usize,
    arg0: usize,
    /// What a handler run over it does with it.
    by_handler: ByHandler,
    /// A signal that runs no handler -- a stop -- was taken over it, and no
    /// handler since.
    stopped: bool,
}

impl Interrupted {
    /// The length of the instruction a syscall is made with: `syscall` on
    /// x86_64, `svc #0` and `ecall` elsewhere. The context a syscall returns
    /// with is past it.
    const SYSCALL_INSN_LEN: usize = if cfg!(target_arch = "x86_64") { 2 } else { 4 };

    /// What syscall `num`, made with `args`, leaves to make again once it
    /// has answered `ret`: something only if it was cut short by a signal,
    /// and is one Linux restarts.
    fn after(num: usize, args: &[usize; 6], ret: usize) -> Option<Self> {
        let eintr = -(linux_object::error::LxError::EINTR as isize) as usize;
        (ret == eintr && linux_syscall::restarts_after_stop(num as u32, args)).then(|| Self {
            // A relative sleep is made again as `restart_syscall`, which
            // sleeps to the end it had (`linux_syscall::restart_number`). It
            // is only ever rewound past a stop: no handler makes it again.
            num: linux_syscall::restart_number(num as u32, args) as usize,
            arg0: args[0],
            by_handler: if linux_syscall::restarts_whatever_the_handler(num as u32, args) {
                ByHandler::Always
            } else if linux_syscall::restarts_after_handler(num as u32, args) {
                ByHandler::WithSaRestart
            } else {
                ByHandler::Never
            },
            stopped: false,
        })
    }

    /// The call `num` the thread made with `args` was not made because a
    /// signal cut short its wait for a seccomp supervisor
    /// (`seccomp_do_user_notification`): made again like a `-ERESTARTSYS`,
    /// or like a `-ERESTARTNOINTR` when the filter asked for it and the
    /// supervisor had not read it. Whatever the call is.
    fn seccomp_cut(thread: &CurrentThread, num: usize, args: &[usize; 6]) -> Option<Self> {
        let always = thread.linux_ext()?.take_seccomp_cut()?;
        Some(Self {
            num,
            arg0: args[0],
            by_handler: if always {
                ByHandler::Always
            } else {
                ByHandler::WithSaRestart
            },
            stopped: false,
        })
    }

    /// The code Linux leaves in `rax` for a syscall cut short like this one,
    /// where only a tracer sees it: `ERESTART_RESTARTBLOCK` for a sleep made
    /// again as `restart_syscall`, else `ERESTARTNOINTR`, `ERESTARTSYS` or
    /// `ERESTARTNOHAND` as a handler leaves it to be made again always,
    /// with `SA_RESTART`, or never.
    fn restart_code(&self, num: usize) -> isize {
        if self.num != num {
            return 516;
        }
        match self.by_handler {
            ByHandler::Always => 513,
            ByHandler::WithSaRestart => 512,
            ByHandler::Never => 514,
        }
    }

    /// [`Self::after`] for a 32-bit process's syscall: the rules are asked
    /// in native numbers, and what is made again is the i386 number (0 for
    /// `restart_syscall`), which is what goes back in `eax`. It used to be
    /// nothing at all, so `SA_RESTART` and a stop/continue handed 32-bit
    /// programs `EINTR` from `read`, `waitpid` and `nanosleep`.
    #[cfg(target_arch = "x86_64")]
    fn after_i386(num: usize, args: &[usize; 6], ret: usize) -> Option<Self> {
        use linux_syscall::compat32::restart::{restart_number32, restart_view};
        let (native, nargs) = restart_view(num as u32, args)?;
        Self::after(native as usize, &nargs, ret).map(|call| Self {
            num: restart_number32(num as u32, native, &nargs) as usize,
            ..call
        })
    }

    /// A handler is about to be entered over the syscall `slot` holds, if
    /// any: with `SA_RESTART` the syscall is made again when the handler
    /// returns, and without it, it stays cut short. Either way the slot is
    /// spent -- a stop taken before the handler included: from here on it is
    /// the handler that decides, as it is in Linux.
    fn enter_handler(slot: &mut Option<Self>, action: &SignalAction, ctx: &mut UserContext) {
        if let Some(call) = slot.take() {
            let again = match call.by_handler {
                ByHandler::Always => true,
                ByHandler::WithSaRestart => action.restarts_syscalls(),
                ByHandler::Never => false,
            };
            if again {
                call.rewind(ctx);
            }
        }
    }

    /// A signal that runs no handler -- a stop, above all -- is being taken
    /// over the syscall `slot` holds, if any. Linux makes a syscall again
    /// when it was cut short and no handler is run for it (`-ERESTARTSYS`,
    /// `-ERESTARTNOHAND` and the rest, in `arch_do_signal_or_restart`); for
    /// a stop, the `EINTR` was only ever there to get the thread out of its
    /// wait so that it could stop.
    fn no_handler_ran(slot: &mut Option<Self>) {
        if let Some(call) = slot {
            call.stopped = true;
        }
    }

    /// The thread is about to go back to user mode: the last moment for the
    /// syscall `slot` holds. Made again if a signal with no handler was
    /// taken over it and no handler since; otherwise the program gets its
    /// `EINTR`.
    fn leave(slot: &mut Option<Self>, ctx: &mut UserContext) {
        if let Some(call) = slot.take() {
            if call.stopped {
                call.rewind(ctx);
            }
        }
    }

    /// Put `ctx` back on the syscall instruction, with the registers the
    /// syscall was made with, so that returning to it makes it again.
    fn rewind(self, ctx: &mut UserContext) {
        let pc = ctx.get_field(UserContextField::InstrPointer);
        ctx.set_field(
            UserContextField::InstrPointer,
            pc.wrapping_sub(Self::SYSCALL_INSN_LEN),
        );
        let regs = ctx.general_mut();
        cfg_if! {
            if #[cfg(target_arch = "x86_64")] {
                regs.rax = self.num;
            } else if #[cfg(target_arch = "aarch64")] {
                regs.x8 = self.num;
                regs.x0 = self.arg0;
            } else if #[cfg(target_arch = "riscv64")] {
                regs.a7 = self.num;
                regs.a0 = self.arg0;
            } else {
                let _ = (regs, self.arg0);
                unimplemented!()
            }
        }
    }
}

/// Whether a handler run over a syscall a signal cut short makes it again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ByHandler {
    /// Only with `SA_RESTART` (`-ERESTARTSYS`).
    WithSaRestart,
    /// Whatever the handler (`-ERESTARTNOINTR`): taking a PI lock.
    Always,
    /// Never: `pause`, `poll`, a timed `futex` wait come back `EINTR` from
    /// any handler, and are made again only past a stop.
    Never,
}

fn syscall_args(ctx: &UserContext) -> [usize; 6] {
    let regs = ctx.general();
    cfg_if! {
        if #[cfg(target_arch = "x86_64")] {
            // i386 passes its six arguments in `ebx ecx edx esi edi ebp`,
            // where x86_64 uses `rdi rsi rdx r10 r8 r9`: different registers
            // AND a different order, so neither half of the question can be
            // skipped. Each is taken as the 32 bits the program wrote, zero
            // extended -- every address it can name is below 4 GiB, and a
            // signed argument is the business of the one call that has one
            // (`lseek`, which is why that call is not mapped at all; see
            // `linux_syscall::compat32`).
            if ctx.is_compat32() {
                const LOW32: usize = 0xffff_ffff;
                return [
                    regs.rbx & LOW32,
                    regs.rcx & LOW32,
                    regs.rdx & LOW32,
                    regs.rsi & LOW32,
                    regs.rdi & LOW32,
                    regs.rbp & LOW32,
                ];
            }
            [regs.rdi, regs.rsi, regs.rdx, regs.r10, regs.r8, regs.r9]
        } else if #[cfg(target_arch = "aarch64")] {
            [regs.x0, regs.x1, regs.x2, regs.x3, regs.x4, regs.x5]
        } else if #[cfg(target_arch = "riscv64")] {
            [regs.a0, regs.a1, regs.a2, regs.a3, regs.a4, regs.a5]
        } else {
            unimplemented!()
        }
    }
}

// `Abi::Linux32` is only ever set on x86_64 (see its own documentation), and
// the frame this builds is made of that architecture's registers, so there is
// nothing for it to do on the others and nothing it could compile into. The
// LAYOUTS it uses stay compiled everywhere, in
// `linux_object::signal::ucontext`, so their tests still run on any host.
/// The stops of a traced thread (`ptrace(2)`).
mod coredump;
mod ptrace_stops;
#[cfg(target_arch = "x86_64")]
mod sigframe32;
#[cfg(target_arch = "x86_64")]
mod uprobe_trap;
#[cfg(target_arch = "x86_64")]
mod vsyscall;

#[cfg(feature = "zircon-gateway")]
mod device_claim;
#[cfg(feature = "zircon-gateway")]
use device_claim::claim_device;
#[cfg(feature = "zircon-gateway")]
mod block_serve;
#[cfg(feature = "zircon-gateway")]
mod dev_serve;
#[cfg(feature = "zircon-gateway")]
mod device_pci;
#[cfg(feature = "zircon-gateway")]
mod device_port;
#[cfg(feature = "zircon-gateway")]
mod display_lend;
#[cfg(feature = "zircon-gateway")]
mod fifo_turn;
#[cfg(feature = "zircon-gateway")]
mod fs_serve;
#[cfg(feature = "zircon-gateway")]
mod gem_serve;
#[cfg(feature = "zircon-gateway")]
mod mount_help;
#[cfg(feature = "zircon-gateway")]
mod net_lend;
#[cfg(feature = "zircon-gateway")]
mod net_wire;
#[cfg(feature = "zircon-gateway")]
mod netns_stack;
#[cfg(feature = "zircon-gateway")]
mod syncobj_serve;
#[cfg(feature = "zircon-gateway")]
mod usb_announce;

#[cfg(test)]
mod user_trap_tests;

#[cfg(test)]
mod fault_report_tests;

#[cfg(test)]
mod init_presence_tests;

#[cfg(test)]
mod fault_signal_tests;

#[cfg(test)]
mod loader_tests;

#[cfg(all(test, feature = "zircon-gateway"))]
mod gateway_tests;

#[cfg(all(test, feature = "zircon-gateway"))]
mod serve_tests;

#[cfg(test)]
mod park_tests;

#[cfg(test)]
mod init_pid_and_backtrace_bounds_tests;

#[cfg(test)]
mod syscall_restart_tests;

#[cfg(test)]
mod handler_return_address_tests {
    //! Which address a signal handler returns through, and the one case where
    //! there is none. The caller must not enter a handler it cannot bring
    //! back: without a return address its `ret` goes to 0, which is exactly
    //! the fault the kernel's trampoline exists to stop.

    use super::handler_return_address;

    #[test]
    fn a_restorer_from_the_libc_wins() {
        // musl defines `SA_RESTORER` for riscv64 and points it at its own
        // `__restore`, so that path must not change.
        assert_eq!(
            handler_return_address(0x16f052, 0x7fff_0000),
            Some(0x16f052)
        );
    }

    #[test]
    fn without_a_restorer_the_kernels_trampoline_is_used() {
        // What glibc, and any program issuing `rt_sigaction` itself, leaves.
        assert_eq!(handler_return_address(0, 0x7fff_0000), Some(0x7fff_0000));
    }

    #[test]
    fn a_restorer_without_sa_restorer_is_ignored() {
        // glibc's aarch64 `sigaction` leaves `sa_restorer` unset and does not
        // pass `SA_RESTORER`: the field is stack garbage, never a return path.
        use linux_object::signal::{SignalAction, SignalActionFlags};
        let mut a = SignalAction {
            restorer: 0x20000,
            ..Default::default()
        };
        assert_eq!(super::given_restorer(&a), 0);
        a.flags = SignalActionFlags::RESTORER;
        assert_eq!(super::given_restorer(&a), 0x20000);
    }

    #[test]
    fn with_neither_there_is_no_address_at_all() {
        // Not `Some(0)`: a zero here used to be loaded into the return
        // register and jumped to, which is how `/sbin/init` died `pc=0 ra=0`.
        assert_eq!(handler_return_address(0, 0), None);
    }
}

#[cfg(all(test, feature = "zircon-gateway"))]
mod zircon_gateway_tests {
    use super::*;

    #[test]
    fn gateway_numbers_name_zircon_syscalls_only_while_it_is_on() {
        set_zircon_gateway(false);
        assert_eq!(zircon_gateway_number(ZIRCON_GATEWAY_BASE + 6), None);
        set_zircon_gateway(true);
        assert_eq!(zircon_gateway_number(ZIRCON_GATEWAY_BASE + 6), Some(6));
        assert_eq!(
            zircon_gateway_number(ZIRCON_GATEWAY_BASE + (ZIRCON_GATEWAY_INDIRECT as usize | 4)),
            Some(ZIRCON_GATEWAY_INDIRECT | 4)
        );
        // Linux's own numbers and the ones past the range stay Linux's.
        assert_eq!(zircon_gateway_number(1), None);
        assert_eq!(zircon_gateway_number(ZIRCON_GATEWAY_BASE - 1), None);
        assert_eq!(
            zircon_gateway_number(ZIRCON_GATEWAY_BASE + ZIRCON_GATEWAY_LEN),
            None
        );
        set_zircon_gateway(false);
    }

    #[test]
    fn the_gateway_lets_through_ipc_and_not_thread_or_process_lifecycle() {
        // channel_call_noretry, channel_create, object_wait_one, handle_close
        for n in [6, 7, 81, 45] {
            assert!(zircon_gateway_allows(n), "{} should pass", n);
        }
        // thread_exit, process_exit, the composite thread exits,
        // thread_create, process_create, vmar_map, interrupt_create
        for n in [165, 97, 1004, 1005, 164, 95, 185, 51] {
            assert!(!zircon_gateway_allows(n), "{} should be refused", n);
        }
    }

    #[test]
    fn the_gateway_lets_through_dma_memory_but_not_a_bti_of_its_own() {
        // bti_pin, bti_release_quarantine, pmt_unpin, vmo_create_contiguous
        for n in [1, 2, 89, 193, 200] {
            assert!(zircon_gateway_allows(n), "{} should pass", n);
        }
        // bti_create, iommu_create, resource_create, vmo_create_physical
        for n in [0, 59, 102, 194] {
            assert!(!zircon_gateway_allows(n), "{} should be refused", n);
        }
    }

    #[test]
    fn the_gateway_lets_a_driver_wait_on_its_interrupt_but_not_make_one() {
        // interrupt_ack, interrupt_bind, interrupt_destroy, interrupt_wait
        for n in [49, 50, 52, 54] {
            assert!(zircon_gateway_allows(n), "{} should pass", n);
        }
        // interrupt_create, interrupt_trigger
        for n in [51, 53] {
            assert!(!zircon_gateway_allows(n), "{} should be refused", n);
        }
    }
}
