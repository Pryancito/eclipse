//! # hunter — kernel security subsystem for Eclipse OS
//!
//! `hunter` is an in-kernel **security solution** combining an **LSM-style
//! enforcement layer** with a **behavioural intrusion-detection system**. The
//! kernel calls a handful of well-defined hooks; hunter consults its [`policy`]
//! engine, runs [`heuristics`], tracks memory protections in [`wx`], and records
//! every decision in a tamper-evident [`event_log`] readable at `/proc/hunter`.
//!
//! ## Hooks
//!
//! | Hook                  | Kernel call site            | Domain          |
//! |-----------------------|-----------------------------|-----------------|
//! | [`check_syscall`]     | syscall dispatch            | seccomp + IDS   |
//! | [`check_elf_binary`]  | `execve` / loader / interp  | exec integrity  |
//! | [`check_mmap`]        | `mmap`                      | W^X memory      |
//! | [`check_exec_integrity`] | `execve` / loader / interp | exec integrity (SHA-256) |
//! | [`check_exec_av`]     | `execve` / loader / interp  | antivirus (signatures) |
//! | [`media::note_mount`] | `mount(2)` / `umount2`      | removable media scan |
//! | [`firewall::check`]   | `connect` / `bind` / `sendto` | per-application firewall |
//! | [`check_mprotect`]    | `mprotect`                  | W^X memory      |
//! | [`check_munmap`]      | `munmap`                    | W^X bookkeeping |
//! | [`check_file_write`] | `write` family on a file  | behavior (ransomware) |
//! | [`check_file_rename`] | `rename` family           | behavior (ransomware) |
//! | [`check_file_unlink`] | `unlink` / `unlinkat`     | behavior (ransomware) |
//! | [`check_process_write`] | `process_vm_writev`     | behavior (injection) |
//! | [`task_fork`]         | `fork` / `clone`            | policy lifecycle|
//! | [`task_exec`]         | `execve`                    | policy lifecycle|
//! | [`task_exit`]         | process teardown            | state cleanup   |
//! | [`netmon::on_listen`] | `listen`                    | network monitor |
//! | [`netmon::observe`]   | read of `/proc/hunter_net`  | network monitor |
//!
//! Each enforcement domain has an independent [`policy::Mode`] (`Off` /
//! `Report` / `Enforce`) and the control plane can be sealed tighten-only.
//! Operators drive all of it through the [`control`] language, from
//! `/etc/hunter/policy.conf` at boot or a root write to `/proc/hunter`.

#![no_std]
// `#[bench]` and `test::Bencher` are libtest's, and still unstable. The
// benches live in `#[cfg(test)]` modules beside the code they measure --
// `heuristics` and `policy` keep their hot-path helpers private, so a
// `benches/` target would not see one of them. Gated on `test` so a kernel
// build never asks for the feature.
#![cfg_attr(test, feature(test))]

extern crate alloc;
#[cfg(test)]
extern crate test;
#[macro_use]
extern crate log;

pub mod av;
pub mod behavior;
pub mod boot;
pub mod clock;
pub mod control;
pub mod event_log;
pub mod feed;
pub mod firewall;
pub mod heuristics;
pub mod injection;
pub mod integrity;
pub mod media;
pub mod netmon;
pub mod policy;
pub mod ransomware;
pub mod settings;
pub mod wx;

use alloc::format;
use alloc::string::String;

pub use av::check_exec_av;
pub use clock::set_time_source;
pub use event_log::{set_sink, Severity};
pub use integrity::check_exec_integrity;

/// Forget the digests and the scan verdict kept under `image_id`: the exec
/// that made them found afterwards that the bytes may have changed while
/// they were read.
pub fn forget_image(image_id: u64) {
    integrity::forget_image(image_id);
    av::forget_image(image_id);
}
pub use policy::Mode;

/// Reasons hunter rejects an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecurityViolation {
    /// A syscall was not on the calling process's whitelist, or was denied by
    /// the anomaly enforcer.
    SyscallBlocked,
    /// An ELF binary failed integrity or path policy checks.
    InvalidBinary,
    /// A memory mapping requested write+execute (W^X).
    WriteExecViolation,
}

/// Expected ELF `e_machine` for the build target (`None` if unknown).
const EXPECTED_MACHINE: Option<u16> = {
    #[cfg(target_arch = "x86_64")]
    {
        Some(62)
    }
    #[cfg(target_arch = "aarch64")]
    {
        Some(183)
    }
    #[cfg(target_arch = "riscv64")]
    {
        Some(243)
    }
    #[cfg(not(any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64"
    )))]
    {
        None
    }
};

/// Tracks whether [`init`] has already run, so the multiple boot call sites
/// (bare-metal `main` and the loader's first spawn) log the banner only once.
static INITIALIZED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Initializes the hunter security subsystem. Idempotent: safe to call from
/// more than one boot path. Call *after* [`set_time_source`] so the first event
/// carries a real timestamp.
pub fn init() {
    if INITIALIZED.swap(true, core::sync::atomic::Ordering::SeqCst) {
        return;
    }
    event_log::record(
        0,
        Severity::Info,
        "SYSTEM",
        "INIT",
        format!(
            "hunter security subsystem v{} initialized (syscall={}, wx={}, exec={}, anomaly={})",
            env!("CARGO_PKG_VERSION"),
            policy::syscall_mode().as_str(),
            policy::wx_mode().as_str(),
            policy::exec_mode().as_str(),
            policy::anomaly_mode().as_str(),
        ),
    );
    info!(
        "hunter: security subsystem v{} online",
        env!("CARGO_PKG_VERSION")
    );
}

/// Syscall hook. Enforces the per-process whitelist and feeds the anomaly
/// detector. Returns `Err` when the call must be denied.
pub fn check_syscall(pid: u64, num: u32, args: &[usize; 6]) -> Result<(), SecurityViolation> {
    match policy::is_syscall_allowed(pid, num) {
        Ok(()) => {}
        Err(enforce) => {
            let desc = format!("unauthorized syscall #{} args={:x?}", num, args);
            if enforce {
                event_log::record(pid, Severity::Critical, "SYSCALL", "BLOCKED", desc.clone());
                warn!("hunter: BLOCKED syscall [pid={}] {}", pid, desc);
                return Err(SecurityViolation::SyscallBlocked);
            }
            event_log::record(pid, Severity::Warning, "SYSCALL", "WARNING", desc.clone());
            warn!("hunter: syscall violation (report) [pid={}] {}", pid, desc);
        }
    }
    // Anomaly detection runs only on permitted calls; it may deny under Enforce.
    if !heuristics::on_syscall(pid, num) {
        return Err(SecurityViolation::SyscallBlocked);
    }
    // `ptrace` aimed at a process that is not the caller's own descendant.
    if !injection::on_syscall(pid, num, args) {
        return Err(SecurityViolation::SyscallBlocked);
    }
    Ok(())
}

/// `execve` / loader / interpreter hook. Validates ELF integrity and the
/// executable-path policy. Returns `true` if execution may proceed.
pub fn check_elf_binary(path: &str, elf_data: &[u8]) -> bool {
    valid_image(path, elf_data) && check_exec_path(path)
}

/// The `execve` gate: [`check_elf_binary`] on the name the program was run by,
/// plus the location checks on `resolved`, the file that name leads to through
/// every link.
///
/// The lists are kept in names (the allowlist learns them, `/etc/hunter/*`
/// spell them), so they are asked of the name. Where the file actually *is*
/// cannot be asked of the name: `ln -s /tmp/evil ~/launch` names a file in
/// `/tmp` without saying so, and a `deny` on `/usr/bin/nc` means nothing if
/// `nc` is reached through another link to the same file. So a resolved path
/// that is blacklisted is blocked, and one in an untrusted location is a
/// violation of the exec mode, whatever the name looked like.
pub fn check_exec_target(name: &str, resolved: &str, elf_data: &[u8]) -> bool {
    if !check_elf_binary(name, elf_data) {
        return false;
    }
    // Asked of where the file IS, like the blacklist below: a link in /tmp
    // to a program on an unscanned stick is still that program. Its own
    // switch, not the exec mode: see `media`.
    if !media::check_exec(resolved) {
        return false;
    }
    let mode = policy::exec_mode();
    if mode == Mode::Off || policy::canonicalize(resolved) == policy::canonicalize(name) {
        return true;
    }
    if policy::is_exec_blacklisted(resolved) {
        event_log::record(
            0,
            Severity::Critical,
            "EXEC",
            "BLOCKED",
            format!("blacklisted program: {} (run as {})", resolved, name),
        );
        warn!(
            "hunter: BLOCKED blacklisted program: {} (as {})",
            resolved, name
        );
        return false;
    }
    if !policy::is_untrusted_exec_path(resolved) {
        return true;
    }
    let what = format!("untrusted path: {} (run as {})", resolved, name);
    if mode == Mode::Enforce {
        event_log::record(
            0,
            Severity::Critical,
            "EXEC",
            "BLOCKED",
            format!("blocked exec ({})", what),
        );
        warn!("hunter: BLOCKED exec ({})", what);
        return false;
    }
    event_log::record(
        0,
        Severity::Warning,
        "EXEC",
        "WARNING",
        format!("exec policy violation ({})", what),
    );
    true
}

/// `EM_386`: the 32-bit image an x86_64 kernel also runs, in the CPU's
/// compatibility mode.
#[cfg(target_arch = "x86_64")]
const COMPAT32_MACHINE: u16 = 3;

/// Whether `(EI_CLASS, e_machine)` name an image this kernel will execute.
///
/// The pair, not either half. The class and the machine used to be checked
/// independently -- any class the parser knows, then `e_machine` against
/// [`EXPECTED_MACHINE`] -- and that is both too loose and too tight. Too
/// loose, because an `ELFCLASS32` file claiming `EM_X86_64` passed. And too
/// tight, because an `ELFCLASS32` / `EM_386` image is one this kernel does
/// run, in compatibility mode, and hunter rejected it before the loader was
/// ever asked: `hunter: rejected binary (foreign ELF machine)`, which the
/// shell reports as `Permission denied`.
///
/// This has to agree with `linux_object::loader`'s own `runnable_here`. Two
/// gates that disagree about what runs are one gate that lies: whichever is
/// stricter decides, and it decides with the other one's error message.
fn runnable_machine(class: u8, machine: u16) -> bool {
    const ELFCLASS32: u8 = 1;
    const ELFCLASS64: u8 = 2;
    #[cfg(target_arch = "x86_64")]
    if class == ELFCLASS32 && machine == COMPAT32_MACHINE {
        return true;
    }
    class == ELFCLASS64 && EXPECTED_MACHINE == Some(machine)
}

/// The format half of [`check_elf_binary`]: an ELF image for this machine or
/// a `#!` script.
fn valid_image(path: &str, elf_data: &[u8]) -> bool {
    // A valid executable is either an ELF image or a `#!` script (both of which
    // the loader knows how to run). Anything else is rejected — it would fail
    // to load anyway, and this records the attempt.
    let is_elf = elf_data.len() >= 4 && &elf_data[0..4] == b"\x7fELF";
    let is_script = elf_data.len() >= 2 && &elf_data[0..2] == b"#!";
    if !is_elf && !is_script {
        reject_exec(path, "unrecognized executable format");
        return false;
    }
    // ELF integrity: e_ident + e_type + e_machine when enough header is present.
    // (Scripts get path-policy only — magic validation is inapplicable.)
    if is_elf && elf_data.len() >= 20 {
        let class = elf_data[4];
        let data = elf_data[5];
        let version = elf_data[6];
        if class != 1 && class != 2 {
            reject_exec(path, "bad ELF class");
            return false;
        }
        if data != 1 && data != 2 {
            reject_exec(path, "bad ELF endianness");
            return false;
        }
        if version != 1 {
            reject_exec(path, "bad ELF version");
            return false;
        }
        let rd16 = |lo: usize| -> u16 {
            let a = elf_data[lo] as u16;
            let b = elf_data[lo + 1] as u16;
            if data == 1 {
                a | (b << 8)
            } else {
                (a << 8) | b
            }
        };
        let e_type = rd16(16);
        // ET_EXEC (2) or ET_DYN (3) are the only types we execute.
        if e_type != 2 && e_type != 3 {
            reject_exec(path, "unexpected ELF type");
            return false;
        }
        if EXPECTED_MACHINE.is_some() {
            let e_machine = rd16(18);
            if !runnable_machine(class, e_machine) {
                reject_exec(path, "foreign ELF machine");
                return false;
            }
        }
    }

    true
}

/// Executable-path policy check only (no ELF integrity). Used for dynamic-linker
/// and shebang interpreters, where the target may legitimately be a script and
/// magic validation would be inappropriate (P7). Returns `true` if execution
/// from `path` may proceed under the current [`policy::exec_mode`]. A verdict
/// and nothing else: the trust-on-first-use learning is [`learn_exec`], for
/// the caller to do once the other gates have agreed.
pub fn check_exec_path(path: &str) -> bool {
    let exec_mode = policy::exec_mode();
    if exec_mode == Mode::Off {
        return true;
    }

    // 1. Blacklist — operator-curated hard deny, highest precedence. A
    //    blacklisted program is always blocked while the exec domain is active
    //    (this is the deny half of the "whitelist that never denies" model).
    if policy::is_exec_blacklisted(path) {
        event_log::record(
            0,
            Severity::Critical,
            "EXEC",
            "BLOCKED",
            format!("blacklisted program: {}", path),
        );
        warn!("hunter: BLOCKED blacklisted program: {}", path);
        return false;
    }

    // 2. Learning (trust-on-first-use) — never denies. A program that is not
    //    blacklisted and not from a world-writable location is allowed here,
    //    and is added to the allowlist by [`learn_exec`] once every other gate
    //    has let it through: the listing is the only decision made here.
    //
    //    Learning used to happen right here, which was before the gates that
    //    run after this one -- the media lock, the blacklist of the resolved
    //    path, the integrity appraisal and the antivirus. A piece of malware
    //    the AV then refused had already been written onto the trusted list,
    //    and hunterd had persisted it to /etc/hunter: a permanent trust for a
    //    program hunter itself would not run.
    if policy::exec_learning_enabled()
        && (policy::is_exec_listed(path) || !policy::is_world_writable_exec_path(path))
    {
        return true;
    }

    // 3. Denylist of untrusted locations + optional deny-by-default allowlist.
    let reason = if policy::is_untrusted_exec_path(path) {
        "untrusted path"
    } else if policy::exec_allowlist_active() && !policy::is_exec_allowed(path) {
        "not on trusted-program allowlist"
    } else {
        return true;
    };
    if exec_mode == Mode::Enforce {
        event_log::record(
            0,
            Severity::Critical,
            "EXEC",
            "BLOCKED",
            format!("blocked exec ({}): {}", reason, path),
        );
        warn!("hunter: BLOCKED exec ({}): {}", reason, path);
        return false;
    }
    event_log::record(
        0,
        Severity::Warning,
        "EXEC",
        "WARNING",
        format!("exec policy violation ({}): {}", reason, path),
    );
    warn!(
        "hunter: exec policy violation ({}, report): {}",
        reason, path
    );
    true
}

/// The learning half of trust-on-first-use: puts `path` on the trusted
/// allowlist, under the same terms [`check_exec_path`] allows it on. The
/// kernel calls it once a program has passed *every* exec gate -- the path
/// policy, the media lock, the integrity appraisal, the antivirus -- and never
/// before, so a program that any of them refused is never trusted. Does
/// nothing when the exec domain is off or learning is, or for a program that
/// is already listed, blacklisted, or in a world-writable place.
pub fn learn_exec(path: &str) {
    if policy::exec_mode() == Mode::Off || !policy::exec_learning_enabled() {
        return;
    }
    if policy::is_exec_blacklisted(path)
        || policy::is_exec_listed(path)
        || policy::is_world_writable_exec_path(path)
    {
        return;
    }
    if policy::learn_exec_path(path) {
        event_log::record(
            0,
            Severity::Notice,
            "EXEC",
            "LEARN",
            format!("learned trusted program: {}", policy::canonicalize(path)),
        );
    }
}

fn reject_exec(path: &str, why: &str) {
    event_log::record(
        0,
        Severity::Warning,
        "EXEC",
        "BLOCKED",
        format!("{} for {}", why, path),
    );
    warn!("hunter: rejected binary ({}): {}", why, path);
}

/// W^X pre-map hook for `mmap`: decides on the *immediate* write+execute
/// conjunction using only the requested protections, so a violating mapping is
/// rejected *before* it is created. Returns `true` if the mapping may proceed.
/// The kernel must call [`record_mapping`] with the resolved address afterwards.
pub fn check_mmap(pid: u64, prot_write: bool, prot_exec: bool) -> bool {
    let mode = policy::wx_mode();
    if mode == Mode::Off || !(prot_write && prot_exec) {
        return true;
    }
    wx_violation(pid, mode, "mmap", "writable+executable mapping (W^X)")
}

/// Post-map bookkeeping: records that `[addr, addr+len)` was mapped writable,
/// so a later `mprotect(PROT_EXEC)` over it is recognised as the two-step
/// W-then-X sequence. Call after `mmap` resolves the real address.
pub fn record_mapping(pid: u64, addr: usize, len: usize, prot_write: bool) {
    if prot_write && policy::wx_mode() != Mode::Off {
        wx::record_writable(pid, addr, len);
    }
}

/// W^X hook for `mprotect`. Catches both the immediate write+execute request
/// and execute-over-an-ever-writable-region (the two-step bypass). Call
/// *before* applying the protection change. Returns `true` if it may proceed.
pub fn check_mprotect(
    pid: u64,
    addr: usize,
    len: usize,
    prot_write: bool,
    prot_exec: bool,
) -> bool {
    let mode = policy::wx_mode();
    if mode == Mode::Off {
        return true;
    }
    let immediate = prot_write && prot_exec;
    let w_then_x = prot_exec && wx::is_ever_writable(pid, addr, len);
    if immediate || w_then_x {
        let reason = if immediate {
            "writable+executable mapping (W^X)"
        } else {
            "executable mapping over an ever-writable region (W^X)"
        };
        if !wx_violation(pid, mode, "mprotect", reason) {
            return false;
        }
    }
    // Allowed (or report-only): if this grants WRITE, remember the region.
    if prot_write {
        wx::record_writable(pid, addr, len);
    }
    true
}

/// `munmap` hook: forgets writable-region bookkeeping for the unmapped range.
pub fn check_munmap(pid: u64, addr: usize, len: usize) {
    if policy::wx_mode() != Mode::Off {
        wx::clear_region(pid, addr, len);
    }
}

/// Logs a W^X violation and returns whether the action may proceed (`true` in
/// `Report`, `false` in `Enforce`). Must not be called in `Off`.
fn wx_violation(pid: u64, mode: Mode, op: &str, reason: &str) -> bool {
    if mode == Mode::Enforce {
        event_log::record(
            pid,
            Severity::Critical,
            "WX",
            "BLOCKED",
            format!("{}: blocked {}", op, reason),
        );
        warn!("hunter: BLOCKED W^X {} [pid={}]", op, pid);
        false
    } else {
        event_log::record(
            pid,
            Severity::Warning,
            "WX",
            "WARNING",
            format!("{}: {}", op, reason),
        );
        true
    }
}

/// Fork/clone hook: inherits the parent's whitelist into the child and seeds a
/// fresh anomaly window, so a process cannot shed policy or counters by forking.
pub fn task_fork(parent_pid: u64, child_pid: u64) {
    policy::inherit_policy(parent_pid, child_pid);
    heuristics::on_exec(child_pid);
    behavior::on_fork(parent_pid, child_pid);
}

/// Exec hook: re-applies any default whitelist to the new image and resets the
/// anomaly window so a benign-then-malicious exec cannot launder counters.
pub fn task_exec(pid: u64, path: &str) {
    policy::apply_default_policy(pid);
    heuristics::on_exec(pid);
    behavior::on_exec(pid, path);
}

/// Process-exit hook. Releases all per-process security state so a recycled pid
/// never inherits a stale policy, anomaly counters, or W^X intervals.
pub fn task_exit(pid: u64) {
    policy::remove_policy(pid);
    heuristics::forget(pid);
    wx::forget(pid);
    behavior::forget(pid);
}

/// Write hook (`write`, `pwrite`, `writev`, `pwritev`), called per chunk
/// before the chunk reaches a regular file opened as `path`. `existing_len`
/// answers the file's current size and is asked at most once per file per
/// window. Returns `false` when the write must be refused (`EPERM`). The
/// kernel should ask [`behavior::watching`] first and skip the call (and the
/// work of finding `path`) when it says no.
pub fn check_file_write(
    pid: u64,
    path: &str,
    data: &[u8],
    existing_len: &mut dyn FnMut() -> u64,
) -> bool {
    ransomware::on_write(pid, path, data, existing_len)
}

/// Rename hook, called once the rename has passed its own checks and before
/// it is made. Both paths absolute. Returns `false` to refuse it (`EPERM`).
pub fn check_file_rename(pid: u64, old: &str, new: &str) -> bool {
    ransomware::on_rename(pid, old, new)
}

/// Unlink hook, the same for `unlink`/`unlinkat` (not `rmdir`).
pub fn check_file_unlink(pid: u64, path: &str) -> bool {
    ransomware::on_unlink(pid, path)
}

/// Cross-process write hook (`process_vm_writev`; a writer of
/// `/proc/<pid>/mem` would call it too), after the kernel has resolved
/// `target` to a process. Returns `false` to refuse the write (`EPERM`).
pub fn check_process_write(pid: u64, target: u64) -> bool {
    injection::check_process_write(pid, target, "process_vm_writev into")
}

/// Renders the full `/proc/hunter` report: status header + recent event ring.
pub fn render_report() -> String {
    let s = event_log::stats();
    let mut out = String::new();
    out.push_str(&format!(
        "hunter security subsystem v{}\n",
        env!("CARGO_PKG_VERSION")
    ));
    out.push_str(&format!(
        "enforcement: syscall={} wx={} exec={} anomaly={} integrity={} av={} behavior={}{}\n",
        policy::syscall_mode().as_str(),
        policy::wx_mode().as_str(),
        policy::exec_mode().as_str(),
        policy::anomaly_mode().as_str(),
        policy::integrity_mode().as_str(),
        policy::av_mode().as_str(),
        behavior::mode().as_str(),
        if policy::is_tighten_only() {
            " [tighten-only]"
        } else {
            ""
        },
    ));
    out.push_str(&format!(
        "events: total={} blocked={} warnings={} reported={} critical={} dropped={} critical_dropped={}\n",
        s.total, s.blocked, s.warnings, s.warnings_allowed, s.criticals, s.dropped, s.critical_dropped
    ));
    out.push_str(&format!(
        "active syscall policies: {}\n",
        policy::active_policy_count()
    ));
    out.push_str(&format!(
        "exec allowlist: {} (configured={}, learned={}); blacklist={}; learning={}\n",
        if policy::exec_allowlist_active() {
            "active"
        } else {
            "inactive"
        },
        policy::trusted_exec_count(),
        policy::learned_exec_count(),
        policy::blacklisted_exec_count(),
        if policy::exec_learning_enabled() {
            "on"
        } else {
            "off"
        },
    ));
    out.push_str(&format!(
        "heuristics: anomaly-detection={} privileged-deny={}\n",
        if heuristics::anomaly_detection_enabled() {
            "on"
        } else {
            "off"
        },
        if heuristics::privileged_deny_enabled() {
            "on"
        } else {
            "off"
        },
    ));
    out.push_str(&format!(
        "integrity: pinned={} require-hash={}\n",
        integrity::exec_hash_count(),
        if integrity::require_hash() {
            "on"
        } else {
            "off"
        },
    ));
    out.push_str(&format!(
        "boot: {} pinned={} (see /proc/hunter_boot)\n",
        boot::verdict().as_str(),
        boot::pin_count(),
    ));
    let (av_hashes, av_patterns, av_hits) = av::stats();
    out.push_str(&format!(
        "av: signatures={} (hash={} bytes={}) detections={}\n",
        av_hashes + av_patterns,
        av_hashes,
        av_patterns,
        av_hits
    ));
    out.push_str(&media::render());
    out.push_str(&format!(
        "netmon: alerts={} rules={} reported={}\n",
        if netmon::alerts_enabled() {
            "on"
        } else {
            "off"
        },
        netmon::rules().len(),
        netmon::reported(),
    ));
    out.push_str(&behavior::render_status());
    // The switches changed since boot, for hunterd to keep in
    // /var/lib/hunter/settings (see `settings`).
    out.push_str(&settings::render());
    // Machine-readable dump of learned programs so a userspace helper can
    // persist them to /etc/hunter/whitelist (kernel never writes the FS).
    let learned = policy::learned_exec_paths();
    if !learned.is_empty() {
        out.push_str(&format!("learned-programs ({}):\n", learned.len()));
        for p in &learned {
            out.push_str("  ");
            out.push_str(p);
            out.push('\n');
        }
    }
    out.push_str("\nrecent events (oldest first):\n");
    out.push_str(&event_log::render());
    out
}

/// Serialization point for the tests.
///
/// Every piece of state in this crate is process-wide -- the policy atomics,
/// the lazy_static maps, the W^X intervals, the event rings -- and cargo runs a
/// crate's tests in threads unless told otherwise (the CI passes
/// `--test-threads=1`, a developer's `cargo test` does not). Every test that
/// touches any of it takes this lock first and resets what it uses, so the
/// suite means the same thing either way.
#[cfg(test)]
pub(crate) mod test_globals {
    extern crate std;

    static LOCK: self::std::sync::Mutex<()> = self::std::sync::Mutex::new(());

    pub(crate) fn lock() -> self::std::sync::MutexGuard<'static, ()> {
        // A test that panics while holding this poisons it; that is not a
        // failure for the tests that follow, so step over it.
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    // hunter's state is global (atomics + lazy_static maps) and the
    // tighten-only latch is one-way, so the test sections must run in a fixed
    // order in a single thread. They are therefore driven sequentially from one
    // `#[test]`, with the latch exercised last.
    #[test]
    fn hunter_behaviour() {
        let _g = crate::test_globals::lock();
        policy::reset_for_test();
        seccomp_section();
        elf_validation_section();
        elf_integrity_section();
        wx_section();
        allowlist_section();
        tighten_only_section();
    }

    fn seccomp_section() {
        policy::set_syscall_mode(Mode::Enforce);
        assert_eq!(check_syscall(42, 1, &[0; 6]), Ok(()));

        policy::register_policy(42, vec![1, 2]);
        assert_eq!(check_syscall(42, 1, &[0; 6]), Ok(()));
        assert_eq!(check_syscall(42, 2, &[0; 6]), Ok(()));
        assert_eq!(
            check_syscall(42, 3, &[0; 6]),
            Err(SecurityViolation::SyscallBlocked)
        );

        policy::set_syscall_mode(Mode::Report);
        assert_eq!(check_syscall(42, 3, &[0; 6]), Ok(()));

        policy::set_syscall_mode(Mode::Off);
        assert_eq!(check_syscall(42, 3, &[0; 6]), Ok(()));

        policy::set_syscall_mode(Mode::Enforce);
        task_exit(42);
        assert_eq!(check_syscall(42, 3, &[0; 6]), Ok(()));
    }

    fn elf_validation_section() {
        policy::set_exec_mode(Mode::Enforce);
        assert!(check_elf_binary("/bin/init", b"\x7fELFsomething"));
        // Shebang scripts are a valid executable format (path policy only).
        assert!(check_elf_binary("/usr/bin/run", b"#!/bin/sh\n"));
        assert!(!check_elf_binary("/tmp/run", b"#!/bin/sh\n")); // untrusted path
        assert!(!check_elf_binary("/tmp/malicious", b"\x7fELFsomething"));
        assert!(!check_elf_binary("/bin/../tmp/malicious", b"\x7fELF"));
        assert!(!check_elf_binary("/bin/init", b"MZsomething"));
        // /proc/self/fd magic-link is treated as untrusted.
        assert!(!check_elf_binary("/proc/self/fd/3", b"\x7fELF"));

        policy::set_exec_mode(Mode::Report);
        assert!(check_elf_binary("/tmp/tool", b"\x7fELF...."));
        assert!(!check_elf_binary("/tmp/tool", b"nope"));
    }

    fn elf_integrity_section() {
        policy::set_exec_mode(Mode::Off);
        // Minimal valid 64-bit LE ELF header for the host (x86_64=62).
        let mut h = [0u8; 20];
        h[0..4].copy_from_slice(b"\x7fELF");
        h[4] = 2; // 64-bit
        h[5] = 1; // little-endian
        h[6] = 1; // version
        h[16] = 2; // e_type ET_EXEC
        h[18] = 62; // e_machine x86_64
        assert!(check_elf_binary("/bin/ok", &h));
        // Foreign machine (aarch64=183) rejected on an x86_64 build.
        let mut bad = h;
        bad[18] = 183;
        assert!(!check_elf_binary("/bin/foreign", &bad));
        // Bogus e_type rejected.
        let mut badt = h;
        badt[16] = 9;
        assert!(!check_elf_binary("/bin/badtype", &badt));

        // An i386 image (ELFCLASS32 + EM_386) is one an x86_64 kernel runs,
        // in the CPU's compatibility mode, so hunter must not be the gate
        // that stops it: it used to reject `/bin/i386-hello` as a "foreign
        // ELF machine" before the loader was ever asked, and the shell
        // reported that as `Permission denied`.
        #[cfg(target_arch = "x86_64")]
        {
            let mut i386 = h;
            i386[4] = 1; // ELFCLASS32
            i386[18] = 3; // EM_386
            assert!(check_elf_binary("/bin/i386", &i386));

            // The class and the machine are judged TOGETHER. Each of these
            // passed when they were checked independently, and neither names
            // an image that exists: a 32-bit header with 64-bit fields, and
            // the other way round.
            let mut mixed = h;
            mixed[4] = 1; // ELFCLASS32 ...
            mixed[18] = 62; // ... claiming EM_X86_64
            assert!(!check_elf_binary("/bin/mixed", &mixed));
            let mut mixed2 = h;
            mixed2[18] = 3; // ELFCLASS64 claiming EM_386
            assert!(!check_elf_binary("/bin/mixed2", &mixed2));

            // And a 32-bit image for another machine is still foreign: ARM
            // (EM_ARM = 40) is not what compatibility mode runs.
            let mut arm32 = h;
            arm32[4] = 1;
            arm32[18] = 40;
            assert!(!check_elf_binary("/bin/arm32", &arm32));
        }
    }

    fn wx_section() {
        policy::set_wx_mode(Mode::Enforce);
        // W only and X only are fine in isolation.
        assert!(check_mmap(7, true, false));
        assert!(check_mmap(7, false, true));
        // Immediate W+X blocked (pre-map).
        assert!(!check_mmap(7, true, true));

        // Two-step W-then-X: map writable (allowed + recorded), then mprotect
        // executable over the same range -> blocked.
        assert!(check_mmap(8, true, false));
        record_mapping(8, 0x20000, 0x1000, true);
        assert!(!check_mprotect(8, 0x20000, 0x1000, false, true));
        // After munmap the region is forgotten and X alone is fine again.
        check_munmap(8, 0x20000, 0x1000);
        assert!(check_mprotect(8, 0x20000, 0x1000, false, true));

        policy::set_wx_mode(Mode::Report);
        assert!(check_mmap(9, true, true)); // logged, allowed

        policy::set_wx_mode(Mode::Off);
        assert!(check_mmap(9, true, true));
        task_exit(7);
        task_exit(8);
        task_exit(9);
    }

    fn allowlist_section() {
        // --- deny-by-default allowlist (learning off) ---
        policy::set_exec_learning(false);
        policy::set_exec_mode(Mode::Enforce);
        assert!(!policy::exec_allowlist_active());
        assert!(check_elf_binary("/opt/app/foo", b"\x7fELF")); // inactive -> allowed

        policy::add_trusted_exec_path(String::from("/usr/bin/bash"));
        policy::add_trusted_exec_prefix(String::from("/bin/"));
        assert!(policy::exec_allowlist_active());
        assert!(check_elf_binary("/usr/bin/bash", b"\x7fELF")); // exact trusted
        assert!(check_elf_binary("/bin/ls", b"\x7fELF")); // under trusted dir
        assert!(!check_elf_binary("/opt/app/foo", b"\x7fELF")); // untrusted -> blocked
        assert!(!check_elf_binary("/bin/../opt/evil", b"\x7fELF")); // traversal

        policy::set_exec_mode(Mode::Report);
        assert!(check_elf_binary("/opt/app/foo", b"\x7fELF")); // report: allowed
        policy::clear_trusted_exec();
        assert!(!policy::exec_allowlist_active());

        // --- blacklist: hard deny even in Report (domain active) ---
        policy::add_blacklisted_exec_path(String::from("/usr/bin/evil"));
        policy::add_blacklisted_exec_prefix(String::from("/opt/danger/"));
        assert!(!check_elf_binary("/usr/bin/evil", b"\x7fELF"));
        assert!(!check_elf_binary("/opt/danger/x", b"\x7fELF"));
        assert!(check_elf_binary("/usr/bin/ok", b"\x7fELF")); // not blacklisted

        // --- learning: never denies, auto-adds safe programs ---
        policy::set_exec_learning(true);
        assert_eq!(policy::learned_exec_count(), 0);
        // A relative apk-style path is safe (not world-writable) -> allowed,
        // and learned once the kernel says every gate agreed.
        assert!(check_elf_binary(
            "lib/apk/exec/busybox-1.37.0-r",
            b"\x7fELF"
        ));
        learn_exec("lib/apk/exec/busybox-1.37.0-r");
        assert!(policy::is_exec_listed("/lib/apk/exec/busybox-1.37.0-r"));
        assert_eq!(policy::learned_exec_count(), 1);
        // Re-exec does not double-learn.
        assert!(check_elf_binary(
            "/lib/apk/exec/busybox-1.37.0-r",
            b"\x7fELF"
        ));
        learn_exec("/lib/apk/exec/busybox-1.37.0-r");
        assert_eq!(policy::learned_exec_count(), 1);
        // World-writable programs are not auto-learned.
        assert!(!policy::is_world_writable_exec_path(
            "/lib/apk/exec/busybox-1.37.0-r"
        ));
        assert!(policy::is_world_writable_exec_path("/tmp/payload"));
        // Blacklist still wins under learning.
        assert!(!check_elf_binary("/usr/bin/evil", b"\x7fELF"));

        // reset
        policy::set_exec_learning(false);
        policy::clear_trusted_exec();
        policy::set_exec_mode(Mode::Off);
    }

    #[test]
    fn a_disguised_proc_fd_link_is_never_learned_and_never_trusted() {
        let _g = crate::test_globals::lock();
        policy::reset_for_test();
        // The kernel boots hunter with learning on (linux-object reads
        // /etc/hunter and calls set_exec_learning(true)), and learning is the
        // path that writes permanent trust. A magic link lives in no
        // world-writable directory, so the only thing keeping it out was the
        // /proc/*/fd/* test -- which ran on the raw path, one spelling of it.
        policy::set_exec_learning(true);
        policy::set_exec_mode(Mode::Report);
        for p in [
            "/proc/self/fd/3",
            "//proc/self/fd/3",
            "/bin/../proc/self/fd/3",
        ] {
            check_exec_path(p);
            assert!(
                !policy::is_exec_listed(p),
                "a magic link must never be learned: {}",
                p
            );
        }
        assert_eq!(policy::learned_exec_count(), 0);
        // And under enforcement all three are blocked, not just the plain one.
        policy::set_exec_mode(Mode::Enforce);
        for p in [
            "/proc/self/fd/3",
            "//proc/self/fd/3",
            "/bin/../proc/self/fd/3",
        ] {
            assert!(!check_exec_path(p), "should be blocked: {}", p);
        }
        // A real program on the same boot still learns and still runs.
        assert!(check_exec_path("/usr/bin/apt-get"));
        learn_exec("/usr/bin/apt-get");
        assert!(policy::is_exec_listed("/usr/bin/apt-get"));
        // The magic links are not learned even when asked to be.
        learn_exec("/bin/../proc/self/fd/3");
        assert_eq!(policy::learned_exec_count(), 1);
        policy::reset_for_test();
    }

    #[test]
    fn a_blacklisted_directory_typed_loosely_still_blocks_the_exec() {
        let _g = crate::test_globals::lock();
        policy::reset_for_test();
        // The blacklist blocks even in Report mode -- it is the one hard deny
        // in the exec policy -- so a prefix that cannot match is the whole
        // rule silently doing nothing.
        policy::set_exec_mode(Mode::Report);
        policy::add_blacklisted_exec_prefix(String::from("/opt/../opt/danger/"));
        assert!(!check_elf_binary("/opt/danger/payload", b"\x7fELF"));
        assert!(check_elf_binary("/opt/safe/payload", b"\x7fELF"));
        policy::reset_for_test();
    }

    #[test]
    fn sealing_the_control_plane_stops_the_exec_policy_being_undone() {
        let _g = crate::test_globals::lock();
        policy::reset_for_test();
        policy::set_exec_mode(Mode::Enforce);
        policy::add_trusted_exec_prefix(String::from("/bin/"));
        assert!(check_elf_binary("/bin/ls", b"\x7fELF"));
        assert!(!check_elf_binary("/opt/app/foo", b"\x7fELF"));

        policy::seal_tighten_only();
        // Each of these used to walk straight past the latch, and each of them
        // ends with /opt/app/foo running while /proc/hunter still says
        // `exec=enforce`.
        policy::add_trusted_exec_prefix(String::from("/"));
        policy::add_trusted_exec_path(String::from("/opt/app/foo"));
        policy::clear_trusted_exec();
        policy::set_exec_learning(true);
        assert!(!check_elf_binary("/opt/app/foo", b"\x7fELF"));
        assert!(check_elf_binary("/bin/ls", b"\x7fELF"));
        policy::reset_for_test();
    }

    fn tighten_only_section() {
        policy::set_wx_mode(Mode::Report);
        policy::seal_tighten_only();
        // Relaxing is refused once sealed.
        policy::set_wx_mode(Mode::Off);
        assert_eq!(policy::wx_mode(), Mode::Report);
        // Tightening still works.
        policy::set_wx_mode(Mode::Enforce);
        assert_eq!(policy::wx_mode(), Mode::Enforce);
    }
}

#[cfg(test)]
mod elf_header_tests {
    //! What `check_elf_binary` reads out of the first twenty bytes of a
    //! program. The suite above checks that a non-ELF is refused; this
    //! checks the header fields themselves, every one of which could be
    //! ignored without a test noticing -- and an image hunter waves through
    //! is one the loader then runs.

    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    /// A well-formed little-endian ET_EXEC header for this build's machine.
    fn an_elf() -> Vec<u8> {
        let mut v = vec![0u8; 20];
        v[0..4].copy_from_slice(b"\x7fELF");
        v[4] = 2; // ELFCLASS64
        v[5] = 1; // ELFDATA2LSB
        v[6] = 1; // EV_CURRENT
        v[16] = 2; // ET_EXEC, little endian
        if let Some(m) = EXPECTED_MACHINE {
            v[18] = (m & 0xff) as u8;
            v[19] = (m >> 8) as u8;
        }
        v
    }

    /// Path policy off, so only the header decides.
    fn only_the_header() -> impl Drop {
        let g = crate::test_globals::lock();
        policy::reset_for_test();
        event_log::reset_for_test();
        policy::set_exec_mode(Mode::Off);
        g
    }

    #[test]
    fn a_well_formed_header_is_accepted() {
        let _g = only_the_header();
        assert!(check_elf_binary("/bin/ok", &an_elf()));
    }

    #[test]
    fn a_header_that_stops_before_the_machine_field_is_not_read_past_its_end() {
        // The length gate is twenty because `e_machine` lives at 18..20. Lower
        // it and this call reads index 19 off the end of the slice and panics,
        // which is what this test catches. The verdict is deliberately not
        // asserted: whether an incomplete header is accepted or refused is a
        // policy question, and a later hardening is free to change it without
        // touching this test.
        let _g = only_the_header();
        let mut v = an_elf();
        v.truncate(19);
        let _ = check_elf_binary("/bin/short", &v);
    }

    #[test]
    fn a_class_that_is_neither_32_nor_64_bit_is_refused() {
        let _g = only_the_header();
        let mut v = an_elf();
        v[4] = 7;
        assert!(!check_elf_binary("/bin/badclass", &v));
    }

    #[test]
    fn an_endianness_byte_that_means_nothing_is_refused() {
        // Laid out big-endian, so the only thing wrong with this header is
        // the byte that says which way to read it. Drop that check and the
        // reader falls into its big-endian arm for anything that is not 1:
        // the header then parses cleanly and the program runs.
        let _g = only_the_header();
        let mut v = an_elf();
        v[5] = 7;
        v[16] = 0;
        v[17] = 2;
        if let Some(m) = EXPECTED_MACHINE {
            v[18] = (m >> 8) as u8;
            v[19] = (m & 0xff) as u8;
        }
        assert!(!check_elf_binary("/bin/badendian", &v));
    }

    #[test]
    fn a_big_endian_header_is_read_big_endian_and_accepted() {
        // ELFDATA2MSB is a real value, and the fields after it are then
        // big-endian: read them the other way round and a valid program
        // looks like a foreign machine.
        let _g = only_the_header();
        let mut v = an_elf();
        v[5] = 2;
        v[16] = 0;
        v[17] = 2;
        if let Some(m) = EXPECTED_MACHINE {
            v[18] = (m >> 8) as u8;
            v[19] = (m & 0xff) as u8;
        }
        assert!(check_elf_binary("/bin/bigendian", &v));
    }

    #[test]
    fn a_header_version_that_is_not_the_current_one_is_refused() {
        let _g = only_the_header();
        let mut v = an_elf();
        v[6] = 2;
        assert!(!check_elf_binary("/bin/badversion", &v));
    }

    #[test]
    fn a_shared_object_runs_and_a_core_dump_does_not() {
        // ET_DYN is the type every position-independent executable has, so
        // refusing it refuses most of userspace; ET_CORE is not a program.
        let _g = only_the_header();
        let mut v = an_elf();
        v[16] = 3;
        assert!(check_elf_binary("/bin/pie", &v));
        v[16] = 4;
        assert!(!check_elf_binary("/bin/core", &v));
    }
}

#[cfg(test)]
mod exec_learning_tests {
    //! Trust on first use: the half of the exec policy that never denies.
    use super::*;
    use alloc::string::String;

    fn start() -> impl Drop {
        let g = crate::test_globals::lock();
        policy::reset_for_test();
        event_log::reset_for_test();
        g
    }

    #[test]
    fn learning_a_program_says_so_in_the_log() {
        // The log line is the whole point: a userspace helper reads it (and
        // `/proc/hunter`) to persist what was learned, and an operator reads
        // it to see what walked onto the allowlist while learning was on.
        let _g = start();
        policy::set_exec_mode(Mode::Enforce);
        policy::set_exec_learning(true);
        assert!(check_exec_path("/usr/bin/new-thing"));
        learn_exec("/usr/bin/new-thing");
        assert!(event_log::render().contains("learned trusted program"));
        assert_eq!(policy::learned_exec_count(), 1);
    }

    #[test]
    fn the_verdict_alone_learns_nothing() {
        // The gates run in a row (path policy, media lock, integrity, AV), and
        // learning used to be a side effect of the first. A program the last
        // gate refused was on the trusted list by then, and hunterd wrote it
        // to /etc/hunter/trusted -- permanent trust for refused malware. The
        // verdict and the learning are two calls now; the kernel makes the
        // second only after every gate said yes.
        let _g = start();
        policy::set_exec_mode(Mode::Enforce);
        policy::set_exec_learning(true);
        assert!(check_exec_path("/usr/bin/suspect"));
        assert!(check_elf_binary("/usr/bin/suspect", b"\x7fELF"));
        assert!(
            !policy::is_exec_listed("/usr/bin/suspect"),
            "allowed through the path policy, but not yet trusted"
        );
        assert_eq!(policy::learned_exec_count(), 0);
        assert!(!event_log::render().contains("learned trusted program"));
        // The gates that follow the path policy could still say no, so the
        // learning is not theirs to skip: a blacklisted or world-writable
        // program is refused the trust even when asked for it directly.
        policy::add_blacklisted_exec_path(String::from("/usr/bin/nc"));
        learn_exec("/usr/bin/nc");
        learn_exec("/tmp/dropper");
        assert_eq!(policy::learned_exec_count(), 0);
        learn_exec("/usr/bin/suspect");
        assert!(policy::is_exec_listed("/usr/bin/suspect"));
        assert_eq!(policy::learned_exec_count(), 1);
    }

    #[test]
    fn nothing_is_learned_with_the_exec_domain_off() {
        let _g = start();
        policy::set_exec_mode(Mode::Off);
        policy::set_exec_learning(true);
        learn_exec("/usr/bin/thing");
        assert_eq!(policy::learned_exec_count(), 0);
    }

    #[test]
    fn a_program_the_operator_trusts_runs_from_a_world_writable_place_too() {
        // An explicit allowlist entry is the operator's own decision and
        // outranks the location the file happens to sit in -- otherwise
        // trusting a program under /tmp would be impossible to express.
        let _g = start();
        policy::set_exec_mode(Mode::Enforce);
        policy::add_trusted_exec_path(String::from("/tmp/agent"));
        policy::set_exec_learning(true);
        assert!(policy::is_exec_listed("/tmp/agent"));
        assert!(policy::is_world_writable_exec_path("/tmp/agent"));
        assert!(check_exec_path("/tmp/agent"));
    }
}

#[cfg(test)]
mod wx_bookkeeping_tests {
    //! The two-step W^X bypass: map a page writable, drop the write, add
    //! execute. Catching it needs the writable region to have been
    //! remembered, and the report to say which of the two it was.
    use super::*;

    const ADDR: usize = 0x4000_0000;
    const LEN: usize = 0x1000;

    fn start(pid: u64) -> impl Drop {
        let g = crate::test_globals::lock();
        policy::reset_for_test();
        event_log::reset_for_test();
        policy::set_wx_mode(Mode::Report);
        wx::forget(pid);
        g
    }

    #[test]
    fn an_allowed_writable_mprotect_is_remembered_for_the_next_one() {
        let pid = 8_001;
        let _g = start(pid);
        assert!(check_mprotect(pid, ADDR, LEN, true, false));
        assert!(
            wx::is_ever_writable(pid, ADDR, LEN),
            "a region nobody recorded is a region the second step walks through"
        );
        wx::forget(pid);
    }

    #[test]
    fn the_two_step_bypass_is_named_as_itself_not_as_a_plain_wx_mapping() {
        let pid = 8_002;
        let _g = start(pid);
        assert!(check_mprotect(pid, ADDR, LEN, true, false));
        assert!(check_mprotect(pid, ADDR, LEN, false, true));
        let log = event_log::render();
        assert!(
            log.contains("executable mapping over an ever-writable region"),
            "the report has to name the sequence, not the protections: {}",
            log
        );
        assert!(!log.contains("mprotect: writable+executable mapping"));
        wx::forget(pid);
    }
}

#[cfg(test)]
mod lifecycle_tests {
    //! What the fork/exit hooks do to the state hunter keeps per process.
    use super::*;
    use alloc::vec;

    #[test]
    fn a_child_inherits_its_parents_whitelist_and_not_the_other_way_round() {
        // Inheriting the wrong way round means a process sheds its whitelist
        // by forking, which is the bypass the hook exists to close.
        let _g = crate::test_globals::lock();
        policy::reset_for_test();
        let (parent, child) = (8_101u64, 8_102u64);
        policy::register_policy(parent, vec![60]);
        task_fork(parent, child);
        assert!(policy::is_syscall_allowed(child, 60).is_ok());
        assert!(
            policy::is_syscall_allowed(child, 101).is_err(),
            "the child has to arrive holding the parent's whitelist"
        );
        heuristics::forget(child);
        heuristics::forget(parent);
    }

    /// The window the ORDER of the fork path has to close: until the hook
    /// runs, the child's pid has no whitelist, and a pid with no whitelist is
    /// allowed everything.
    ///
    /// That is deliberate and right (the map miss is how an unsandboxed
    /// process stays unsandboxed), which is exactly why the hook has to run
    /// before the child can execute an instruction. `start_forked_thread`
    /// used to start the child's thread first and inherit afterwards, so on
    /// any machine with a second CPU -- or on one CPU with the parent
    /// preempted in between -- the child could make a syscall its parent's
    /// whitelist forbids. Linux installs the child's credentials and seccomp
    /// filters in `copy_process`, before `wake_up_new_task`, for this reason.
    #[test]
    fn a_child_is_allowed_everything_until_the_fork_hook_has_run() {
        let _g = crate::test_globals::lock();
        policy::reset_for_test();
        let (parent, child) = (8_104u64, 8_105u64);
        policy::set_syscall_mode(policy::Mode::Enforce);
        policy::register_policy(parent, vec![60]);
        assert!(
            policy::is_syscall_allowed(child, 101).is_ok(),
            "a pid with no whitelist is permissive, which is the window"
        );
        task_fork(parent, child);
        assert!(
            policy::is_syscall_allowed(child, 101).is_err(),
            "and the hook is what closes it"
        );
        heuristics::forget(child);
        heuristics::forget(parent);
    }

    #[test]
    fn a_process_that_exits_leaves_no_wx_intervals_behind() {
        // Pids are recycled: an interval left behind is one the next process
        // with this number is judged by.
        let _g = crate::test_globals::lock();
        policy::reset_for_test();
        let pid = 8_103;
        wx::record_writable(pid, 0x5000_0000, 0x1000);
        assert!(wx::is_ever_writable(pid, 0x5000_0000, 0x1000));
        task_exit(pid);
        assert!(!wx::is_ever_writable(pid, 0x5000_0000, 0x1000));
    }

    #[test]
    fn the_banner_is_recorded_once_however_many_boot_paths_call_init() {
        // Two call sites reach `init` (bare-metal `main` and the loader's
        // first spawn), and the latch is what keeps that from being two
        // banners -- and, one day, two of whatever else init grows.
        let _g = crate::test_globals::lock();
        event_log::reset_for_test();
        INITIALIZED.store(false, core::sync::atomic::Ordering::SeqCst);
        init();
        init();
        assert_eq!(
            event_log::render().matches("security subsystem v").count(),
            1
        );
    }
}

#[cfg(test)]
mod benches {
    //! The security gate every syscall passes through, before its handler
    //! runs.
    //!
    //! [`check_syscall`] is called from the dispatch in `linux-syscall`
    //! unconditionally, for every syscall of every process, and nothing had
    //! ever measured it. It is two hooks: the per-process whitelist
    //! ([`policy::is_syscall_allowed`]) and the behavioural detector
    //! ([`heuristics::on_syscall`]), each with its own early-out, so what it
    //! costs depends entirely on the stance the system is in -- and the
    //! stance is not a per-process setting. The rows below walk the three
    //! that a running desktop can actually be in:
    //!
    //! - the default (`Enforce` whitelists, nobody has registered one,
    //!   `HUNTERANOMALY` unset), which is what every syscall pays today;
    //! - the same with the syscall domain turned off, which is the floor;
    //! - the default with **one** process whitelisted, which used not to be
    //!   that process's bill: the whitelist count was a single global
    //!   counter, so the first registration anywhere took the lock-free fast
    //!   path away from every other process on the machine. The registry is
    //!   sharded by pid now, so that row sits back on the default one and is
    //!   kept here to keep it there -- `policy::benches` has the rows that
    //!   take it apart, contended ones included.
    //!
    //! Every row black-boxes its inputs, and the state each one needs is
    //! installed under the same `test_globals` lock the unit tests use --
    //! hunter's stance is global, and `cargo test` runs a `#[bench]` once
    //! each, so a row that changed the mode without the lock would be a race
    //! against the suite.

    use super::*;
    use alloc::vec;
    use test::{black_box, Bencher};

    /// An ordinary syscall: `read` on x86_64. Nothing hunter classifies.
    const ORDINARY: u32 = 0;

    /// The default stance, restored so a row measures the shipped
    /// configuration and not whatever the row before it left behind.
    fn default_stance() {
        policy::reset_for_test();
        heuristics::set_anomaly_detection(false);
        heuristics::set_privileged_deny(false);
    }

    /// **The row.** What every syscall of every process pays in the stance
    /// Eclipse boots in: `Enforce`, no whitelist registered anywhere,
    /// `HUNTERANOMALY` unset.
    ///
    /// Both hooks take their early-out here, so this is three atomic loads
    /// and the `classify` chain -- hold it against
    /// `the_gate_with_the_syscall_domain_off` below, which keeps the second
    /// hook and drops the first.
    #[bench]
    fn the_gate_in_the_default_stance(b: &mut Bencher) {
        let _g = test_globals::lock();
        default_stance();
        let args = [0usize; 6];
        b.iter(|| {
            black_box(check_syscall(
                black_box(1),
                black_box(ORDINARY),
                black_box(&args),
            ))
        });
    }

    /// `HUNTER=off`: the whitelist hook returns on its first load. The
    /// detector hook still runs, because its switch is a different one --
    /// which is the point of the row: turning the policy domain off does not
    /// turn the gate off.
    #[bench]
    fn the_gate_with_the_syscall_domain_off(b: &mut Bencher) {
        let _g = test_globals::lock();
        default_stance();
        policy::set_syscall_mode(Mode::Off);
        let args = [0usize; 6];
        b.iter(|| {
            black_box(check_syscall(
                black_box(1),
                black_box(ORDINARY),
                black_box(&args),
            ))
        });
        default_stance();
    }

    /// The same default stance, with a whitelist registered for **one**
    /// unrelated pid.
    ///
    /// This used to be the cliff: the whitelist count was **machine-wide**,
    /// so the fast path went away the moment anything was sandboxed and
    /// every syscall of every process took one IRQ-off spin lock to look its
    /// pid up in a map it was not in. 6.15 ns became 14.23 ns here, and
    /// uncontended is the best case a single global lock ever has.
    ///
    /// The registry is sharded by pid now, so this row sits back on
    /// `the_gate_in_the_default_stance` (6.01 against 5.89) and is here to
    /// keep it there. `policy::benches` has the rows that take the cliff
    /// apart, contended ones included.
    #[bench]
    fn the_gate_once_any_process_is_whitelisted(b: &mut Bencher) {
        let _g = test_globals::lock();
        default_stance();
        // A pid that is not the caller's: the registration is what matters,
        // not whose it is.
        policy::register_policy(999_001, vec![ORDINARY]);
        let args = [0usize; 6];
        b.iter(|| {
            black_box(check_syscall(
                black_box(1),
                black_box(ORDINARY),
                black_box(&args),
            ))
        });
        policy::remove_policy(999_001);
        default_stance();
    }

    /// The caller's own whitelist hit: the map lookup plus the
    /// `binary_search` of the allowed list. Two syscalls wide, so this is the
    /// search's floor rather than its shape.
    #[bench]
    fn the_gate_for_a_whitelisted_caller(b: &mut Bencher) {
        let _g = test_globals::lock();
        default_stance();
        policy::register_policy(1, vec![ORDINARY, 1]);
        let args = [0usize; 6];
        b.iter(|| {
            black_box(check_syscall(
                black_box(1),
                black_box(ORDINARY),
                black_box(&args),
            ))
        });
        policy::remove_policy(1);
        default_stance();
    }

    /// A control: a function of the gate's shape -- three machine words in,
    /// a `Result<(), SecurityViolation>` out -- that decides nothing.
    ///
    /// The rows above are an out-of-line call returning a one-byte enum in a
    /// register, and that call is not free. Without this row, the floor it
    /// sits on would be read as the gate's cost.
    #[bench]
    fn the_gate_shaped_control(b: &mut Bencher) {
        #[inline(never)]
        fn decides_nothing(
            _pid: u64,
            _num: u32,
            _args: &[usize; 6],
        ) -> Result<(), SecurityViolation> {
            Ok(())
        }
        let args = [0usize; 6];
        b.iter(|| {
            black_box(decides_nothing(
                black_box(1),
                black_box(ORDINARY),
                black_box(&args),
            ))
        });
    }
}

#[cfg(test)]
mod exec_target_tests {
    //! `check_exec_target` asks the lists of the name and the location of the
    //! file the name resolves to.

    use super::*;

    /// A minimal x86-64-or-whatever ELF header that `valid_image` accepts.
    fn elf() -> [u8; 64] {
        let mut h = [0u8; 64];
        h[..4].copy_from_slice(b"\x7fELF");
        h[4] = 2; // ELFCLASS64
        h[5] = 1; // little endian
        h[6] = 1; // EV_CURRENT
        h[16] = 2; // ET_EXEC
        let m = EXPECTED_MACHINE.unwrap_or(0).to_le_bytes();
        h[18] = m[0];
        h[19] = m[1];
        h
    }

    #[test]
    fn a_link_into_tmp_is_judged_by_where_the_file_is() {
        let _g = crate::test_globals::lock();
        policy::reset_for_test();
        policy::set_exec_mode(Mode::Enforce);
        assert!(check_exec_target("/usr/bin/tool", "/usr/bin/tool", &elf()));
        assert!(
            !check_exec_target("/home/u/launch", "/tmp/evil", &elf()),
            "a link from a trusted-looking name ran a file in /tmp"
        );
        policy::set_exec_mode(Mode::Report);
        assert!(check_exec_target("/home/u/launch", "/tmp/evil", &elf()));
        policy::reset_for_test();
    }

    #[test]
    fn a_blacklisted_file_is_blocked_through_any_name() {
        let _g = crate::test_globals::lock();
        policy::reset_for_test();
        policy::set_exec_mode(Mode::Report);
        policy::add_blacklisted_exec_path(alloc::string::String::from("/bin/nc.real"));
        assert!(!check_exec_target("/usr/bin/nc", "/bin/nc.real", &elf()));
        assert!(check_exec_target("/usr/bin/cat", "/bin/cat.real", &elf()));
        policy::reset_for_test();
    }

    #[test]
    fn a_program_the_gate_refuses_is_not_learned_as_trusted() {
        let _g = crate::test_globals::lock();
        policy::reset_for_test();
        media::reset_for_test();
        policy::set_exec_mode(Mode::Enforce);
        policy::set_exec_learning(true);
        // Refused for where the file is (a blacklisted file behind a link).
        policy::add_blacklisted_exec_path(alloc::string::String::from("/bin/nc.real"));
        assert!(!check_exec_target("/usr/bin/nc", "/bin/nc.real", &elf()));
        assert!(
            !policy::is_exec_listed("/usr/bin/nc"),
            "a name whose file is blacklisted was learned as trusted"
        );
        // Refused for being on a stick that has not been scanned.
        media::set_lock(true);
        media::note_mount("/dev/sdb1", "/media/usb", "vfat");
        assert!(!check_exec_target(
            "/home/u/setup",
            "/media/usb/setup.elf",
            &elf()
        ));
        assert!(
            !policy::is_exec_listed("/home/u/setup"),
            "a name whose file is on a locked stick was learned as trusted"
        );
        assert_eq!(policy::learned_exec_count(), 0);
        // One that every gate lets through is learned on request.
        assert!(check_exec_target("/usr/bin/tool", "/usr/bin/tool", &elf()));
        learn_exec("/usr/bin/tool");
        assert!(policy::is_exec_listed("/usr/bin/tool"));
        media::reset_for_test();
        policy::reset_for_test();
    }
}
