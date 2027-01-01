use super::*;
use core::task::Poll;
use core::time::Duration;
use futures::future::{select, Either};
use futures::{pin_mut, poll};
use kernel_hal::timer::timer_now;
use kernel_hal::MMUFlags;
use linux_object::process::{
    check_signals_of, Capabilities, SignalPark, CAP_FULL_SET, CAP_SETPCAP, CAP_SYSLOG,
    CAP_SYS_ADMIN, CAP_SYS_BOOT, CAP_SYS_NICE, CAP_SYS_RESOURCE,
};
use linux_object::time::*;
use zircon_object::task::ThreadState;
use zircon_object::{ZxError, ZxResult};

/// `arch_prctl(2)`'s four codes, from `<asm/prctl.h>`. Out here rather than
/// inside the call so a test can say what they are: the dispatch below reads
/// each of them back through the same name it was written with, so a code that
/// drifted would still match itself and nothing in this file would notice --
/// while user code, which sends the number, would be answered `EINVAL`. For
/// `ARCH_SET_FS` that is every thread's TLS pointer.
#[cfg(target_arch = "x86_64")]
const ARCH_SET_GS: i32 = 0x1001;
/// See [`ARCH_SET_GS`].
#[cfg(target_arch = "x86_64")]
const ARCH_SET_FS: i32 = 0x1002;
/// See [`ARCH_SET_GS`].
#[cfg(target_arch = "x86_64")]
const ARCH_GET_FS: i32 = 0x1003;
/// See [`ARCH_SET_GS`].
#[cfg(target_arch = "x86_64")]
const ARCH_GET_GS: i32 = 0x1004;

/// Whether `addr` may become a thread's FS or GS base: `EPERM` outside user
/// space, as `do_arch_prctl_64` answers.
///
/// Both bases reach the CPU through `wrmsr` on the way back to user mode, and
/// `wrmsr` to IA32_FS_BASE/IA32_GS_BASE raises #GP when the value is not
/// canonical -- in kernel mode, on the exit path, where it is a kernel fault
/// rather than a user one. `arch_prctl` is not the only way in: Linux's
/// `copy_thread` runs a `CLONE_SETTLS` pointer through this same check.
#[cfg(target_arch = "x86_64")]
pub(crate) fn user_base_settable(addr: usize) -> LxResult<()> {
    use zircon_object::vm::{USER_ASPACE_BASE, USER_ASPACE_SIZE};
    if addr < (USER_ASPACE_BASE + USER_ASPACE_SIZE) as usize {
        Ok(())
    } else {
        Err(LxError::EPERM)
    }
}

impl Syscall<'_> {
    #[cfg(target_arch = "x86_64")]
    /// set architecture-specific thread state
    /// for x86_64 currently
    ///
    /// `GS` matters as much as `FS` here. wasm2c's *segue* bounds checking --
    /// what Firefox's RLBox sandboxes compile to -- addresses the sandbox heap
    /// through `%gs:`, and sets the base with `arch_prctl(ARCH_SET_GS, ..)`.
    /// It does not fall back when that fails:
    ///
    /// ```text
    /// wasm_rt_syscall_set_segue_base error: Invalid argument
    /// Redirecting call to abort() to mozalloc_abort
    /// ```
    ///
    /// which is how Firefox died here while only `ARCH_SET_FS` was answered.
    pub fn sys_arch_prctl(&mut self, code: i32, addr: usize) -> SysResult {
        use kernel_hal::context::UserContextField;
        let settable = user_base_settable;

        match code {
            ARCH_SET_FS => {
                info!("sys_arch_prctl: set FSBASE to {:#x}", addr);
                settable(addr)?;
                self.thread
                    .with_context(|ctx| ctx.set_field(UserContextField::ThreadPointer, addr))?;
                Ok(0)
            }
            ARCH_SET_GS => {
                info!("sys_arch_prctl: set GSBASE to {:#x}", addr);
                // The libos trap path drops the user `gsbase` on the floor --
                // the host runtime owns `gs` there -- so accepting this would
                // promise user code a base it will never see. Say no instead.
                if kernel_hal::LIBOS {
                    return Err(LxError::EINVAL);
                }
                settable(addr)?;
                self.thread
                    .with_context(|ctx| ctx.general_mut().gsbase = addr)?;
                Ok(0)
            }
            ARCH_GET_FS => {
                let base = self
                    .thread
                    .with_context(|ctx| ctx.get_field(UserContextField::ThreadPointer))?;
                UserOutPtr::<usize>::from(addr).write(base)?;
                Ok(0)
            }
            ARCH_GET_GS => {
                let base = self.thread.with_context(|ctx| ctx.general().gsbase)?;
                UserOutPtr::<usize>::from(addr).write(base)?;
                Ok(0)
            }
            _ => Err(LxError::EINVAL),
        }
    }

    /// get name and information about current kernel
    ///
    /// All six `utsname` strings come from [`linux_object::uname`], the same
    /// source `/proc/version` and `/proc/sys/kernel/*` read, so every interface
    /// reports one consistent identity. The release string is Linux-formatted
    /// ("0.4.2-eclipse"): glibc and the Go runtime parse it at startup and
    /// refuse to run when it looks older than their build-time minimum — the
    /// crate version previously reported here ("0.1.0-…") failed exactly that.
    pub fn sys_uname(&self, mut buf: UserOutPtr<u8>) -> SysResult {
        info!("uname: buf={:?}", buf);

        use linux_object::uname;

        let version = uname::os_version();
        let hostname = uname::hostname();
        let domainname = uname::domainname();

        // `sys_newuname` copies the struct and THEN lets the caller's persona
        // rewrite two of its fields (`override_architecture` and
        // `override_release`). Both are here, so that a 32-bit process under
        // `linux32` is told `i686` and an old build script under
        // `setarch --uname-2.6` is told a 2.6 release.
        let persona = self.linux_process().personality();
        let arch = machine_for(
            persona,
            uname_machine(
                cfg!(target_arch = "x86_64"),
                cfg!(target_arch = "aarch64"),
                cfg!(target_arch = "riscv64"),
            ),
        );
        let release = release_for(persona, uname::OS_RELEASE);

        // The whole 390-byte struct, each name cut to its 65-byte field
        // (`sys_newuname` copies the arrays, not the strings). Writing
        // each name with `write_cstring` at its offset let a name longer
        // than the field run into the next one, and the last one past the
        // caller's struct.
        let utsname = uname::utsname_bytes([
            uname::OS_TYPE.as_bytes(), // sysname
            hostname.as_bytes(),       // nodename
            release.as_bytes(),        // release
            version.as_bytes(),        // version
            arch.as_bytes(),           // machine
            domainname.as_bytes(),     // domainname
        ]);
        buf.write_array(&utsname)?;
        Ok(0)
    }

    /// set the system hostname
    /// (see [linux man sethostname(2)](https://www.man7.org/linux/man-pages/man2/sethostname.2.html)).
    ///
    /// Alpine's boot scripts (`busybox hostname -F /etc/hostname`) and the
    /// `hostname` utility depend on this; the new name is immediately visible
    /// through `uname`, `gethostname` and `/proc/sys/kernel/hostname`.
    pub fn sys_sethostname(&mut self, base: UserInPtr<u8>, len: usize) -> SysResult {
        info!("sethostname: base={:?}, len={}", base, len);
        // `kernel/sys.c`: `if (!ns_capable(current->nsproxy->uts_ns->user_ns,
        // CAP_SYS_ADMIN)) return -EPERM;`, ahead of the length check.
        let lp = self.linux_process();
        if !lp
            .credentials()
            .ns_capable(lp.nsproxy().uts.user_ns(), CAP_SYS_ADMIN)
        {
            return Err(LxError::EPERM);
        }
        if len > linux_object::uname::HOST_NAME_MAX {
            return Err(LxError::EINVAL);
        }
        let bytes = base.read_array(len)?;
        let name = alloc::string::String::from_utf8_lossy(&bytes);
        linux_object::uname::set_hostname(&name);
        Ok(0)
    }

    /// set the system NIS domain name
    /// (see [linux man setdomainname(2)](https://www.man7.org/linux/man-pages/man2/setdomainname.2.html)).
    pub fn sys_setdomainname(&mut self, base: UserInPtr<u8>, len: usize) -> SysResult {
        info!("setdomainname: base={:?}, len={}", base, len);
        // `kernel/sys.c`: `if (!ns_capable(current->nsproxy->uts_ns->user_ns,
        // CAP_SYS_ADMIN)) return -EPERM;`, ahead of the length check.
        let lp = self.linux_process();
        if !lp
            .credentials()
            .ns_capable(lp.nsproxy().uts.user_ns(), CAP_SYS_ADMIN)
        {
            return Err(LxError::EPERM);
        }
        if len > linux_object::uname::HOST_NAME_MAX {
            return Err(LxError::EINVAL);
        }
        let bytes = base.read_array(len)?;
        let name = alloc::string::String::from_utf8_lossy(&bytes);
        linux_object::uname::set_domainname(&name);
        Ok(0)
    }

    /// get/set the process execution domain
    /// (see [linux man personality(2)](https://www.man7.org/linux/man-pages/man2/personality.2.html)).
    ///
    /// The persona is a real per-process value: `0xffffffff` queries without
    /// changing it, anything else is stored and the previous persona returned.
    /// Everything runs as `PER_LINUX`; modifier bits such as
    /// `ADDR_NO_RANDOMIZE` (what `setarch -R` sets — trivially satisfied here,
    /// mappings are not randomized) are kept so the caller reads back what it
    /// configured and inheritance across fork/exec behaves like Linux.
    pub fn sys_personality(&self, persona: usize) -> SysResult {
        let proc = self.linux_process();
        if persona as u32 == PERSONALITY_QUERY {
            return Ok(proc.personality() as usize);
        }
        info!("personality: persona={:#x}", persona);
        Ok(proc.set_personality(persona as u32) as usize)
    }

    /// determine CPU and NUMA node on which the calling thread is running
    /// (see [linux man getcpu(2)](https://www.man7.org/linux/man-pages/man2/getcpu.2.html)).
    ///
    /// musl's `sched_getcpu` is a direct wrapper over this syscall, and thread
    /// pools / allocators (jemalloc arenas, Go's scheduler instrumentation) use
    /// it for CPU-local sharding. There is a single NUMA node here.
    pub fn sys_getcpu(
        &self,
        mut cpu: UserOutPtr<u32>,
        mut node: UserOutPtr<u32>,
        _tcache: usize,
    ) -> SysResult {
        cpu.write_if_not_null(kernel_hal::cpu::cpu_id() as u32)?;
        node.write_if_not_null(0)?;
        Ok(0)
    }

    /// `ioprio_get(2)`: the I/O priority of the task `which`/`who` names,
    /// or the best (numerically lowest) one across a process group or a
    /// user's tasks, as `ioprio_best` folds them.
    ///
    /// One task reports the word it set (`get_task_raw_ioprio`), so a task
    /// that never set one is `IOPRIO_CLASS_NONE`, 0: that is how `ionice -p`
    /// tells "none" from a setting. In a group or a user's tasks, a task
    /// that never set one counts with what `get_task_ioprio` derives from
    /// its nice value, best-effort level `(nice + 20) / 5` ([`effective_ioprio`]).
    /// Linux 6.18, measured: nice 7 and nothing set is 0 for the process
    /// and best-effort 5 for its group. This reported the derived word for
    /// the process too.
    pub fn sys_ioprio_get(&self, which: usize, who: usize) -> SysResult {
        info!("ioprio_get: which={}, who={}", which, who);
        let which = ioprio_which(which)?;
        let tasks = self.priority_targets(which, who)?;
        let best = if which == linux_object::process::PRIO_PROCESS {
            tasks.first().map(|t| t.ioprio())
        } else {
            tasks
                .iter()
                .map(|t| effective_ioprio(t.ioprio(), t.sched_nice()))
                .reduce(ioprio_best)
        };
        Ok(best.ok_or(LxError::ESRCH)? as usize)
    }

    /// `ioprio_set(2)`: record the I/O priority of every task `which`/`who`
    /// names.
    ///
    /// This used to validate the class and answer 0, storing nothing and
    /// asking nothing: `ionice -c3 -p PID` on a pid that did not exist
    /// succeeded, on somebody else's process succeeded, `-c1` (real-time)
    /// was granted to anyone, and `ionice -p PID` afterwards reported the
    /// default whatever had been set. There is still no I/O scheduler to
    /// act on the value, but a setting that reads back as set is what every
    /// caller checks; the rest is Linux's order: `ioprio_check_cap` first
    /// (`EINVAL`/`EPERM` before anybody is looked up), then the tasks
    /// (`ESRCH` when there is none), then `set_task_ioprio`'s owner test on
    /// each, stopping at the first refusal like the kernel's loop does.
    ///
    /// See [linux man ioprio_set(2)](https://www.man7.org/linux/man-pages/man2/ioprio_set.2.html).
    pub fn sys_ioprio_set(&self, which: usize, who: usize, ioprio: usize) -> SysResult {
        info!(
            "ioprio_set: which={}, who={}, ioprio={:#x}",
            which, who, ioprio
        );
        let caller = self.linux_process().credentials();
        let capable = self.linux_process().capable(CAP_SYS_NICE)
            || self.linux_process().capable(CAP_SYS_ADMIN);
        let ioprio = ioprio_set_verdict(ioprio, capable)?;
        let which = ioprio_which(which)?;
        for thread in self.priority_targets(which, who)? {
            let linux = thread.proc().try_linux().ok_or(LxError::ESRCH)?;
            if !LinuxProcess::may_set_ioprio_of(&caller, &linux.credentials()) {
                return Err(LxError::EPERM);
            }
            thread.set_ioprio(ioprio);
        }
        Ok(0)
    }

    /// get capabilities of a process
    /// (see [linux man capget(2)](https://www.man7.org/linux/man-pages/man2/capget.2.html)).
    ///
    /// Implements the header version-negotiation protocol from
    /// `linux/capability.h`: an unrecognised version gets the preferred one
    /// (V3) written back plus `EINVAL`, which is how libcap probes. It reports
    /// the sets the process keeps, the ones every privilege check asks. Tools
    /// like `ping` and container runtimes check themselves with this before
    /// attempting privileged operations.
    pub fn sys_capget(
        &self,
        mut header: UserInOutPtr<CapUserHeader>,
        mut data: UserOutPtr<CapUserData>,
    ) -> SysResult {
        let hdr = header.read()?;
        info!("capget: version={:#x}, pid={}", hdr.version, hdr.pid);
        if cap_version_elems(hdr.version).is_none() {
            header.write(CapUserHeader {
                version: LINUX_CAPABILITY_VERSION_3,
                pid: hdr.pid,
            })?;
        }
        let elems = match capget_plan(hdr.version, hdr.pid, data.is_null())? {
            Some(elems) => elems,
            None => return Ok(0),
        };
        // `cap_get_target_pid`: the caller's own sets, or those of the task
        // `pid` names, which must exist (`ESRCH`). The very sets every gate
        // asks, so what this publishes and what the kernel honours cannot
        // drift apart.
        let caps = if capget_names_the_caller(hdr.pid, self.zircon_process().id()) {
            self.linux_process().capabilities()
        } else {
            process_of_task(hdr.pid as KoID)
                .and_then(|p| p.try_linux().map(|lp| lp.capabilities()))
                .ok_or(LxError::ESRCH)?
        };
        data.write_array(&cap_user_data(&caps)[..elems])?;
        Ok(0)
    }

    /// set capabilities of a process
    /// (see [linux man capset(2)](https://www.man7.org/linux/man-pages/man2/capset.2.html)).
    ///
    /// The version negotiation is [`sys_capget`](Self::sys_capget)'s; then
    /// Linux's own order (`SYSCALL_DEFINE2(capset)`, then `cap_capset`): the
    /// call may only affect the caller (`EPERM` for any other pid, negative
    /// ones included: there is no `EINVAL` for a bad pid here, unlike
    /// `capget`), and the new sets must fit inside the old ones
    /// ([`capset_sets_verdict`]). Sets that pass become the process's own,
    /// and every privilege check asks them from then on. They used to be
    /// checked and thrown away: a root daemon that put `CAP_DAC_OVERRIDE`
    /// down still read every file.
    pub fn sys_capset(
        &self,
        mut header: UserInOutPtr<CapUserHeader>,
        data: UserInPtr<CapUserData>,
    ) -> SysResult {
        let hdr = header.read()?;
        info!("capset: version={:#x}, pid={}", hdr.version, hdr.pid);
        let elems = match cap_version_elems(hdr.version) {
            Some(n) => n,
            None => {
                header.write(CapUserHeader {
                    version: LINUX_CAPABILITY_VERSION_3,
                    pid: hdr.pid,
                })?;
                return Err(LxError::EINVAL);
            }
        };
        capset_target(hdr.pid, self.zircon_process().id())?;
        let new = CapSets::from_user(&data.read_array(elems)?);
        // Landlock's `hook_capset`: an inheritable set that only
        // `CAP_SETPCAP` lets through is a use of `CAP_SETPCAP` (commoncap's
        // `cap_inh_is_capped` asked `cap_capable` alone, which no LSM sees).
        let old = self.linux_process().capabilities();
        let old_sets = CapSets {
            effective: old.effective,
            permitted: old.permitted,
            inheritable: old.inheritable,
        };
        if new.inheritable & !(old.inheritable | old.permitted) != 0
            && capset_sets_verdict(&old_sets, old.bounding, &new).is_ok()
            && !linux_object::landlock::cap_allowed(CAP_SETPCAP)
        {
            return Err(LxError::EPERM);
        }
        self.linux_process()
            .change_capabilities(|caps| capset_apply(caps, &new))?;
        Ok(0)
    }

    /// Read and/or clear kernel message ring buffer; set console_loglevel
    pub fn sys_syslog(&self, type_: i32, mut buf: UserOutPtr<u8>, len: i32) -> SysResult {
        info!("syslog: type={}, buf={:?}, len={}", type_, buf, len);
        let privileged =
            self.linux_process().capable(CAP_SYSLOG) || self.linux_process().capable(CAP_SYS_ADMIN);
        match syslog_plan(type_, buf.is_null(), len, privileged)? {
            SyslogPlan::Nothing => Ok(0),
            SyslogPlan::Clear => {
                linux_object::fs::kmsg::clear();
                Ok(0)
            }
            SyslogPlan::ConsoleOff => {
                linux_object::sysctl::console_off();
                Ok(0)
            }
            SyslogPlan::ConsoleOn => {
                linux_object::sysctl::console_on();
                Ok(0)
            }
            SyslogPlan::ConsoleLevel(level) => {
                linux_object::sysctl::set_console_loglevel(level);
                Ok(0)
            }
            SyslogPlan::BufferSize | SyslogPlan::Unread => Ok(kernel_hal::console::klog_buf_size()),
            SyslogPlan::Read(len) => {
                let cap = len.min(kernel_hal::console::klog_buf_size().max(1));
                let mut tmp = crate::try_zeroed_buf(cap)?;
                let n = kernel_hal::console::klog_read(&mut tmp);
                if n > 0 {
                    buf.write_array(&tmp[..n])?;
                }
                Ok(n)
            }
        }
    }

    /// provides a simple way of getting overall system statistics
    pub fn sys_sysinfo(&mut self, mut sys_info: UserOutPtr<SysInfo>) -> SysResult {
        // `uptime` was the headline: returning the zeroed default made
        // `uptime`/`top` always report "up 0 min". Fill the fields we can
        // source cheaply so userspace tools show real numbers.
        let (used, total) = kernel_hal::mem::memory_usage();
        // `do_sysinfo`: `info->procs = nr_threads`, which is TASKS. A count
        // of processes made `top`'s task total smaller than the list it was
        // printing, by one per thread any program had started.
        let procs = linux_object::loadavg::count_threads();
        let sysinfo = SysInfo {
            // Seconds since boot, from the monotonic timer (same source as
            // /proc/uptime).
            // Rounded up, as `do_sysinfo` does (`tv_sec + !!tv_nsec`), so
            // it is never behind a `CLOCK_BOOTTIME` read before the call.
            // On the caller's boot clock, which a time namespace moves
            // (`timens_add_boottime`).
            uptime: uptime_secs(linux_object::process::time_ns::from_host(7, timer_now())),
            // Approximate 1/5/15-minute run-queue load averages, in the
            // fixed point sysinfo expects (value << 16).
            loads: linux_object::loadavg::loadavg_sysinfo(),
            totalram: total as u64,
            freeram: total.saturating_sub(used) as u64,
            procs: procs as u16,
            // The swap `/proc/meminfo` counts: none while nothing can be
            // written out to an area `swapon` took.
            totalswap: linux_object::fs::swap::counted_kb().0 as u64 * 1024,
            freeswap: linux_object::fs::swap::counted_kb().1 as u64 * 1024,
            mem_unit: 1,
            ..SysInfo::default()
        };
        sys_info.write(sysinfo)?;
        Ok(0)
    }

    /// `riscv_flush_icache(start, end, flags)`: make the code this process
    /// wrote visible to instruction fetch. glibc calls it from
    /// `__riscv_flush_icache` (a JIT, QEMU's TCG, the dynamic loader); it
    /// was `ENOSYS` here, so a static QEMU logged it at every start-up. The
    /// range is not looked at, as on Linux (a FENCE.I has no range), and
    /// `SYS_RISCV_FLUSH_ICACHE_LOCAL` (1) still flushes every hart: the
    /// thread may run on any of them next, and Linux's deferred per-mm
    /// bookkeeping for that case is not worth having for so rare a call.
    #[cfg(target_arch = "riscv64")]
    pub fn sys_riscv_flush_icache(&self, flags: usize) -> SysResult {
        const LOCAL: usize = 1;
        if flags & !LOCAL != 0 {
            return Err(LxError::EINVAL);
        }
        kernel_hal::sbi::remote_fence_i_all();
        Ok(0)
    }

    /// `membarrier` issues memory barriers across the threads of the system
    /// (see [membarrier(2)](https://man7.org/linux/man-pages/man2/membarrier.2.html)).
    ///
    /// We advertise and accept the query, the global/private *expedited*
    /// barrier commands and their SYNC_CORE variants. Registration commands are
    /// accepted as no-ops (expedited membarrier is always permitted here).
    ///
    /// The barrier itself is a local sequentially-consistent fence. We do not
    /// broadcast a cross-CPU IPI: on this kernel the IPI receive path always
    /// flushes the whole TLB, so forcing that on every `membarrier` (a call the
    /// runtimes that use it may issue often) would be far too costly. This is a
    /// deliberate simplification — adequate for the userspaces that call it,
    /// short of the full system-wide ordering guarantee.
    pub fn sys_membarrier(&self, cmd: i32, flags: u32, cpu_id: i32) -> SysResult {
        use core::sync::atomic::{fence, Ordering};

        info!("membarrier: cmd={:#x}, flags={:#x}", cmd, flags);

        let proc = self.linux_process();
        let registered = proc.membarrier_register(0);
        let (answer, barrier, register) = membarrier_verdict(cmd, flags, registered)?;
        if register != 0 {
            proc.membarrier_register(register);
        }
        if barrier {
            fence(Ordering::SeqCst);
        }
        if cmd == MEMBARRIER_PRIVATE_EXPEDITED_RSEQ {
            // `membarrier_private_expedited(MEMBARRIER_FLAG_RSEQ)`: each
            // thread looks at its critical section before it next runs in
            // user mode. The caller does so on its way back from this call.
            let one_cpu = (flags & MEMBARRIER_FLAG_CPU != 0).then_some(cpu_id);
            if let Some(cpu) = one_cpu {
                if cpu < 0 || cpu as usize >= kernel_hal::cpu::cpu_count() as usize {
                    return Err(LxError::EINVAL);
                }
            }
            for t in self.zircon_process().threads() {
                crate::rseq::rseq_fence(&t);
            }
        }
        Ok(answer)
    }

    /// The `Futex` a process-shared futex word names, or `None` when this
    /// word is not shared and the per-process table is the right home for it.
    /// See [`linux_object::sync::shared_futex::shared_futex_at`].
    fn shared_futex(&self, uaddr: usize) -> Option<Arc<zircon_object::signal::Futex>> {
        linux_object::sync::shared_futex::shared_futex_at(&self.zircon_process().vmar(), uaddr)
    }

    /// provides a method for waiting until a certain condition becomes true.
    /// - `uaddr` - points to the futex word.
    /// - `op` -  the operation to perform on the futex
    /// - `val` -  a value whose meaning and purpose depends on op
    /// - `val2` - provides a timeout for the attempt or acts as val2 when op is REQUEUE
    /// - `uaddr2` - when op is REQUEUE, points to the target futex
    /// - `val3` - expected futex value for CMP_REQUEUE; bitset mask for *_BITSET
    pub async fn sys_futex(
        &self,
        uaddr: usize,
        op: u32,
        val: u32,
        val2: usize,
        uaddr2: usize,
        val3: u32,
    ) -> SysResult {
        self.futex_at(uaddr, op, val, val2, uaddr2, val3, self.narrow_abi())
            .await
    }

    /// `futex`, with the width of the `struct timespec` at `val2` given
    /// rather than asked of the process.
    ///
    /// Every check, every clock and the whole operation table are here, so
    /// that i386's `futex_time64` (422) --- which passes a
    /// `struct __kernel_timespec`, 16 bytes, from a 32-bit process --- is the
    /// same call with `abi32 = false` and not a second implementation. See
    /// [`crate::compat32::time64`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn futex_at(
        &self,
        uaddr: usize,
        op: u32,
        val: u32,
        val2: usize,
        uaddr2: usize,
        val3: u32,
        abi32: bool,
    ) -> SysResult {
        debug!(
            "Futex uaddr: {:#x}, op: {:x}, val: {}, val2(timeout_addr): {:x}",
            uaddr, op, val, val2,
        );
        // Everything Linux decides from `op` and `val3` alone is decided
        // here, before the address is looked at: see `futex_op_check`.
        let cmd = futex_op_check(op, val3)?;
        // Validate the futex word EVERY call, not just when the `Futex` is
        // created. `get_futex` caches an `&AtomicI32` made from this address
        // and keeps it in the process for good, so a check at insert time says
        // nothing about whether the mapping is still there now — and every op
        // below dereferences it. An unmapped futex word used to take the
        // machine down rather than answer EFAULT:
        //
        //     [KERNEL PAGE FAULT] vaddr=0x7125048a65 rip=<sys_futex...>
        //         (unresolved by the user vmar)
        //
        // reproducible to the byte across boots, from PulseAudio.
        kernel_hal::kstats::note_futex_op();
        // `get_futex_key`: a word that is not aligned is `EINVAL` for every
        // operation, before anything is read.
        if !uaddr.is_multiple_of(core::mem::size_of::<u32>()) {
            return Err(LxError::EINVAL);
        }
        let private = op & FUTEX_PRIVATE_FLAG != 0;
        let word: UserInPtr<i32> = uaddr.into();
        // Mapped is enough for the operations that only make a key of the
        // address. The ones that load the word need to be allowed to read
        // it, and the priority-inheritance ones store into it as well: a
        // word in a page that does not allow that passed for good here and
        // was then a kernel fault with the futex's lock held.
        let checked = match cmd {
            FUTEX_WAKE | FUTEX_WAKE_BITSET | FUTEX_REQUEUE | FUTEX_WAKE_OP => word.check(),
            FUTEX_LOCK_PI | FUTEX_LOCK_PI2 | FUTEX_TRYLOCK_PI | FUTEX_UNLOCK_PI => {
                word.check_for(MMUFlags::READ | MMUFlags::WRITE)
            }
            _ => word.check_for(MMUFlags::READ),
        };
        if let Err(e) = checked {
            // A private key is made from the address alone (`access_ok` is
            // a range check), so the operations that never read the word --
            // a wake, a plain requeue, a wake-op (whose atomic step is on
            // the SECOND word) -- find nobody and answer 0 even for
            // an unmapped one. Everything else reads it and faults; so does
            // a shared key, which has to look the page up.
            if private && cmd == FUTEX_WAKE_OP {
                return self.futex_wake_op(None, op, val, val2, uaddr2, val3);
            }
            if private && matches!(cmd, FUTEX_WAKE | FUTEX_WAKE_BITSET | FUTEX_REQUEUE) {
                return Ok(0);
            }
            return Err(e.into());
        }
        // The bounds check above descended the VMAR once. Counted here rather
        // than inside `check`, which every syscall uses: the question is what
        // the *futex* path costs.
        kernel_hal::kstats::note_futex_vmar_walks(1);
        // A futex without FUTEX_PRIVATE_FLAG may name a word two DIFFERENT
        // processes share, so it cannot be served from the per-process table.
        // See `linux_object::sync::shared_futex` for why this is what every GL
        // application under Xwayland hangs on when it is missing.
        let (mut futex, shared) = match (op & FUTEX_PRIVATE_FLAG == 0)
            .then(|| self.shared_futex(uaddr))
            .flatten()
        {
            Some(futex) => (futex, true),
            None => (
                self.linux_process()
                    .get_futex_of_kind(uaddr, op & FUTEX_PRIVATE_FLAG == 0)
                    .ok_or(LxError::EINVAL)?,
                false,
            ),
        };
        match cmd {
            // ── Priority-inheritance lock ops: LOCK_PI / LOCK_PI2 / TRYLOCK_PI ──
            //
            // These MUST work, not merely fail politely. musl's
            // pthread_mutexattr_setprotocol(PTHREAD_PRIO_INHERIT) probes the
            // kernel once (src/thread/pthread_mutexattr_setprotocol.c):
            //
            //     volatile int lk = 0;
            //     r = -__syscall(SYS_futex, &lk, FUTEX_LOCK_PI, 0, 0);
            //     a_store(&check_pi_result, r);
            //     if (r) return r;            <- the kernel errno, VERBATIM
            //
            // There is no translation layer: whatever errno the kernel answers
            // is what the caller sees. PulseAudio's pa_mutex_new() then asserts
            // `r == 0 || r == ENOTSUP` (pulsecore/mutex-posix.c:57) and aborts
            // the whole process otherwise -- which is how supertux2 (OpenAL ->
            // libpulse) died on real hardware with both ENOSYS (#1046) and,
            // had it been reached, any other non-95 errno. Rather than guess
            // which errno each libc/library pair tolerates, implement the ops:
            // an uncontended FUTEX_LOCK_PI on a zero word succeeds (r == 0),
            // musl then marks the mutex PI (`attr |= 8`) and routes every
            // contended lock/unlock of it through LOCK_PI/UNLOCK_PI below.
            //
            // Lock-word protocol (Linux ABI, shared with musl/glibc):
            //   bits 0..30  FUTEX_TID_MASK    owner TID, 0 = free
            //   bit  30     FUTEX_OWNER_DIED  robust-mutex owner death marker
            //   bit  31     FUTEX_WAITERS     someone is (or was) blocked in
            //                                 the kernel; unlock must go there
            // Acquire: CAS `owner==0` -> `tid | preserved flag bits`. Contended:
            // set FUTEX_WAITERS, sleep on the word (the enqueue re-checks the
            // value under the queue lock, so an unlock in between turns into
            // EAGAIN and a retry, never a lost wakeup), loop. No ownership
            // hand-off (Linux gives the word straight to the top waiter; here
            // the unlocker leaves `FUTEX_WAITERS` with owner 0 and wakes one,
            // and whoever gets there first takes it -- musl's fast path refuses
            // a non-zero word for PI mutexes, so it always comes back here).
            // Priority boosting itself is not implemented: this kernel has no
            // thread priorities, so there is nothing to inherit, and the
            // lock/unlock protocol above is the whole user-visible contract.
            FUTEX_LOCK_PI | FUTEX_LOCK_PI2 | FUTEX_TRYLOCK_PI => {
                let tid = (self.thread.id() as i32) & FUTEX_TID_MASK;
                // The timeout is ABSOLUTE: CLOCK_REALTIME for LOCK_PI
                // (always), and for LOCK_PI2 whichever clock
                // FUTEX_CLOCK_REALTIME selects (monotonic otherwise).
                // TRYLOCK_PI never sleeps and ignores it.
                let deadline = if cmd == FUTEX_TRYLOCK_PI {
                    NO_FUTEX_DEADLINE
                } else {
                    let timeout_addr: UserInPtr<TimeSpec> = val2.into();
                    // Validated: a `timespec` out of range is EINVAL.
                    let timeout = crate::narrow::narrow_get_if_not_null(abi32, &timeout_addr)?
                        .map(|timeout| timeout.try_into_duration())
                        .transpose()?;
                    // One reading of the machine's clock for both, so the
                    // time between two readings is not added to the wait.
                    let host_now = timer_now();
                    let now = futex_clock_now(
                        cmd == FUTEX_LOCK_PI || op & FUTEX_CLOCK_REALTIME != 0,
                        &linux_object::process::time_ns::current(),
                        host_now,
                    );
                    futex_deadline(host_now, timeout, Some(now))
                };
                let mut handed_off = false;
                let mut retry = false;
                loop {
                    // Every pass after the first comes back from a sleep or
                    // a lost CAS, and the word was only checked before the
                    // first. A sibling `munmap`/`mprotect(PROT_NONE)` in
                    // between made the load and CAS below a kernel page fault
                    // this kernel cannot fix up -- with the queue lock held in
                    // `compare_exchange_by_waiters` and the next sleep's
                    // check-and-enqueue, which halts the machine. Asked again
                    // here it is EFAULT. A shared word is reached through the
                    // frame, not the user address, so it is looked up again
                    // as well: the object may have shrunk and freed that
                    // frame while we slept (`shared_futex::intern` retargets
                    // the futex to the one backing the offset now). Only the
                    // contended path pays.
                    if retry {
                        word.check_for(MMUFlags::READ | MMUFlags::WRITE)?;
                        if shared {
                            futex = self.shared_futex(uaddr).ok_or(LxError::EFAULT)?;
                        }
                    }
                    retry = true;
                    let cur = futex.load().map_err(futex_err)?;
                    let owner = cur & FUTEX_TID_MASK;
                    // `futex_lock_pi_atomic`: after the EDEADLK check, a
                    // queued waiter decides, and an ordinary one has no
                    // `pi_state` to attach to (`attach_to_pi_state`).
                    if owner != tid && futex.top_waiter_is_ordinary() {
                        return Err(LxError::EINVAL);
                    }
                    if owner == 0 {
                        // Free (possibly with WAITERS / OWNER_DIED still set):
                        // take it the way `futex_lock_pi_atomic`
                        // (kernel/futex/pi.c) does with no top waiter:
                        //
                        //     newval = uval & FUTEX_OWNER_DIED;
                        //     newval |= vpid;
                        //
                        // The robust owner-death marker survives to the new
                        // owner (EOWNERDEAD); a stale FUTEX_WAITERS does not,
                        // or every later unlock of the mutex would come to
                        // the kernel for nobody. Only while a waiter is
                        // still queued here (the ones an unlock did not
                        // wake) is WAITERS kept, as Linux keeps it by
                        // attaching to that waiter's pi_state, so the next
                        // unlock wakes them.
                        //
                        // A thread an UNLOCK_PI woke is the other case: Linux
                        // hands it the lock in `wake_futex_pi` as
                        // `FUTEX_WAITERS | vpid`, the bit set unconditionally,
                        // and this retry is where that hand-off happens here.
                        let kept = tid | (cur & FUTEX_OWNER_DIED);
                        let new = if handed_off {
                            futex.compare_exchange(cur, kept | FUTEX_WAITERS)
                        } else {
                            futex.compare_exchange_by_waiters(cur, kept | FUTEX_WAITERS, kept)
                        }
                        .map_err(futex_err)?;
                        if new.is_ok() {
                            return Ok(0);
                        }
                        continue;
                    }
                    if owner == tid {
                        return Err(LxError::EDEADLK);
                    }
                    // `attach_to_pi_owner`: an owner TID no task has is
                    // `ESRCH`, for a try as much as for a lock. Waiting on it,
                    // as this used to, waited for an unlock nobody could make.
                    #[cfg(test)]
                    pi_owner_lookup_hook::run();
                    if linux_object::process::find_thread(owner as u64).is_none()
                        && linux_object::process::find_task(owner as u64).is_none()
                    {
                        // ...but only when the word still names it: Linux's
                        // `handle_exit_race`. `cur` was read before the
                        // lookup, and in between the owner can unlock and
                        // exit -- the last iteration of a worker loop. That
                        // is no dead owner, it is a free lock, and ESRCH for
                        // it is worse than a wrong errno: musl's
                        // `pthread_mutex_timedlock_pi` answers anything but
                        // 0, ETIMEDOUT and EDEADLK by sleeping until its
                        // deadline, which for `pthread_mutex_lock` is never
                        // (six threads on one PRIO_INHERIT mutex hung so
                        // in QEMU riscv64, word 0, three threads asleep).
                        let again = futex.load().map_err(futex_err)?;
                        if pi_owner_still_named(cur, again) {
                            return Err(LxError::ESRCH);
                        }
                        continue;
                    }
                    if cmd == FUTEX_TRYLOCK_PI {
                        return Err(LxError::EAGAIN);
                    }
                    // Contended: publish FUTEX_WAITERS so the owner's unlock
                    // comes through FUTEX_UNLOCK_PI, then sleep on the word.
                    let contended = cur | FUTEX_WAITERS;
                    if cur != contended
                        && futex
                            .compare_exchange(cur, contended)
                            .map_err(futex_err)?
                            .is_err()
                    {
                        continue;
                    }
                    let future = futex.wait_pi(contended);
                    // ALWAYS through `blocking_run`, even with no timeout:
                    // see `futex_deadline`. Awaiting the raw future here left
                    // a contended PI mutex unkillable. And a POSIX signal must
                    // end it too — same race as FUTEX_WAIT — or `kill`/
                    // `__synccall` leave the waiter deaf while the lock is
                    // contended.
                    let thread = self.thread.inner();
                    let futex_wait = future;
                    pin_mut!(futex_wait);
                    let interrupted = async {
                        let mut park = SignalPark::new(&thread);
                        loop {
                            park.prepare();
                            if check_signals_of(&thread).is_err() {
                                return;
                            }
                            park.park(None).await;
                        }
                    };
                    pin_mut!(interrupted);
                    let raced = async {
                        match select(futex_wait, interrupted).await {
                            Either::Left((res, _)) => res,
                            Either::Right(((), mut futex_wait)) => match poll!(&mut futex_wait) {
                                Poll::Ready(res) => res,
                                Poll::Pending => Err(ZxError::CANCELED),
                            },
                        }
                    };
                    pin_mut!(raced);
                    let res: ZxResult = self
                        .thread
                        .blocking_run(raced, ThreadState::BlockedFutex, deadline, None)
                        .await;
                    match res {
                        // Woken by UNLOCK_PI, or the word changed under us
                        // before we were queued: re-read and retry.
                        Ok(_) => {
                            handed_off = true;
                            continue;
                        }
                        Err(ZxError::BAD_STATE) => continue,
                        Err(ZxError::TIMED_OUT) => return Err(LxError::ETIMEDOUT),
                        Err(ZxError::CANCELED) => return Err(LxError::EINTR),
                        Err(e) => return Err(futex_err(e)),
                    }
                }
            }
            FUTEX_UNLOCK_PI => {
                let tid = (self.thread.id() as i32) & FUTEX_TID_MASK;
                if futex.load().map_err(futex_err)? & FUTEX_TID_MASK != tid {
                    // Only the owner may unlock (Linux: EPERM).
                    return Err(LxError::EPERM);
                }
                // `futex_unlock_pi`: a top waiter with no `pi_state`.
                if futex.top_waiter_is_ordinary() {
                    return Err(LxError::EINVAL);
                }
                // Release under the queue lock (see `store_by_waiters`): with
                // a waiter queued leave `FUTEX_WAITERS` + owner 0 and wake one
                // of them; with nobody queued clear the word entirely so the
                // next lock is a pure-userspace CAS again.
                if futex
                    .store_by_waiters(FUTEX_WAITERS, 0)
                    .map_err(futex_err)?
                {
                    futex.wake(1);
                }
                Ok(0)
            }
            FUTEX_WAIT | FUTEX_WAIT_BITSET => {
                // Fast-path EAGAIN: the userspace cmpxchg often loses by the
                // time we get here (the canonical contended-mutex case in
                // musl/glibc). Short-circuit before allocating the Waiter
                // future and engaging the blocking machinery — the slow path
                // re-checks under the queue lock so this is purely an
                // optimization.
                //
                // The timeout is read first, though: `SYSCALL_DEFINE6(futex)`
                // copies and validates it before `do_futex` compares the word,
                // so an unreadable or malformed one is `EFAULT`/`EINVAL` even
                // when the word has already moved.
                let timeout_addr: UserInPtr<TimeSpec> = val2.into();
                let timeout = crate::narrow::narrow_get_if_not_null(abi32, &timeout_addr)?
                    .map(|timeout| timeout.try_into_duration())
                    .transpose()?;
                if !futex.value_eq(val as i32).map_err(futex_err)? {
                    return Err(LxError::EAGAIN);
                }
                // FUTEX_WAIT_BITSET keeps its mask: only a FUTEX_WAKE_BITSET
                // sharing a bit with it (or a plain FUTEX_WAKE) ends it.
                // `futex_op_check` refused a zero mask.
                let mask = if cmd == FUTEX_WAIT_BITSET {
                    val3
                } else {
                    zircon_object::signal::FUTEX_MATCH_ANY
                };
                let future = futex.wait_bitset(val as _, mask);
                // FUTEX_WAIT takes a RELATIVE timeout; FUTEX_WAIT_BITSET takes
                // an ABSOLUTE one on the clock FUTEX_CLOCK_REALTIME selects.
                // One reading of the machine's clock for the caller's clock
                // and the deadline below (see the PI path).
                let host_now = timer_now();
                let on_clock = (cmd == FUTEX_WAIT_BITSET).then(|| {
                    futex_clock_now(
                        op & FUTEX_CLOCK_REALTIME != 0,
                        &linux_object::process::time_ns::current(),
                        host_now,
                    )
                });
                // ALWAYS through `blocking_run`, even with no timeout: see
                // `futex_deadline`. A null `timespec` is the ordinary case --
                // every contended `pthread_mutex_lock` -- and awaiting the raw
                // future there made the wait uninterruptible by anything.
                //
                // AND A SIGNAL HAS TO END IT TOO. `blocking_run` races the
                // future against the killer and the deadline, and nothing
                // else; `run_user` looks at the pending set when a syscall
                // RETURNS. So a thread parked in an untimed FUTEX_WAIT --
                // which is every `pthread_cond_wait` and every contended
                // `pthread_mutex_lock` in the system -- took no signal at
                // all, however long it sat there.
                //
                // What that costs is not a late `kill`: it is `setuid`,
                // `seteuid`, `setgid` and friends. musl implements all of
                // them with `__synccall`, which blocks every application
                // signal, stops each OTHER thread with SIGRT34 and waits for
                // it to check in. One thread in a condvar and the process is
                // parked FOR GOOD, deaf to ^C because the signals are
                // blocked. That is gzdoom printing its version banner and
                // never coming back, and it would be any threaded musl
                // program that drops privilege.
                //
                // Linux ends the wait with EINTR and runs the handler
                // (`futex_wait` sleeps in TASK_INTERRUPTIBLE); so does this,
                // through `ZxError::CANCELED`, which maps to EINTR. musl's
                // `__timedwait` expects it and re-waits.
                let thread = self.thread.inner();
                let futex_wait = future;
                pin_mut!(futex_wait);
                let interrupted = async {
                    let mut park = SignalPark::new(&thread);
                    loop {
                        // Clear the wake bits BEFORE looking, so a signal
                        // queued after the look wakes the park at once.
                        park.prepare();
                        if check_signals_of(&thread).is_err() {
                            return;
                        }
                        park.park(None).await;
                    }
                };
                pin_mut!(interrupted);
                let raced = async {
                    match select(futex_wait, interrupted).await {
                        Either::Left((res, _)) => res,
                        Either::Right(((), mut futex_wait)) => {
                            // The signal won a race a FUTEX_WAKE may already
                            // have half-won: `Waiter::wake` marks the waiter
                            // woken and consumes a wake count before this
                            // future is polled again. Poll it once more and
                            // report the wake, rather than dropping the
                            // future (which tombstones the waiter) and
                            // losing a `pthread_cond_signal` for good.
                            match poll!(&mut futex_wait) {
                                Poll::Ready(res) => res,
                                Poll::Pending => Err(ZxError::CANCELED),
                            }
                        }
                    }
                };
                pin_mut!(raced);
                // Registered for as long as the park lasts, and only here --
                // past the `value_eq` short-circuit, so the uncontended and
                // lost-the-cmpxchg cases (every hot `pthread_mutex_lock`) pay
                // nothing. A futex that never returns is otherwise recorded
                // nowhere at all: see `linux_object::sync::stall`. Whether the
                // word is SHARED is the part that matters, because a shared
                // one is the libxshmfence handshake every GL application under
                // Xwayland parks in.
                let _stall = linux_object::sync::stall::register(
                    if shared {
                        linux_object::sync::stall::Kind::FutexShared
                    } else {
                        linux_object::sync::stall::Kind::FutexPrivate
                    },
                    uaddr as u64,
                    val as i32 as i64,
                );
                let deadline = futex_deadline(host_now, timeout, on_clock);
                let res: ZxResult = loop {
                    // [diag] Every 5 s of an untimed wait, look at the word:
                    // a word that moved while this waiter sleeps is a lost
                    // wake, and the queue tells whether the wake took the
                    // waiter off it (woken, never run) or never came.
                    let step = timer_now() + Duration::from_secs(5);
                    let watch = linux_object::sync::stall::futex_watch() && step < deadline;
                    let r = self
                        .thread
                        .blocking_run(
                            raced.as_mut(),
                            ThreadState::BlockedFutex,
                            if watch { step } else { deadline },
                            None,
                        )
                        .await;
                    if watch && matches!(r, Err(ZxError::TIMED_OUT)) {
                        // Seconds after the word was checked: it may be gone
                        // by now, and the peek dereferences it.
                        if word.check_for(MMUFlags::READ).is_err() {
                            continue;
                        }
                        let (now_val, queued, live) = futex.debug_peek();
                        if now_val != Some(val as i32) {
                            warn!(
                                "[futex-watch] tid {} waits on {:#x} for {} but it holds {:?}: queue {} ({} live), {}",
                                self.thread.id(),
                                uaddr,
                                val as i32,
                                now_val,
                                queued,
                                live,
                                if live == 0 { "taken off the queue but never run" } else { "never woken" },
                            );
                        }
                        continue;
                    }
                    break r;
                };
                match res {
                    Ok(_) => Ok(0),
                    Err(e) => Err(futex_err(e)),
                }
            }
            // `futex_wake` wakes one before it compares the count
            // (`if (++ret >= nr_wake) break;`), so 0 or a negative `int`
            // wakes one, not none and not everybody.
            //
            // A word a `FUTEX_LOCK_PI` waiter is queued on is a PI lock, and
            // the ordinary wakes and requeues refuse it (`this->pi_state` in
            // `futex_wake`, `futex_wake_op`, `futex_requeue`): `EINVAL`.
            FUTEX_WAKE | FUTEX_WAKE_BITSET | FUTEX_WAKE_OP if futex.has_pi_waiter() => {
                Err(LxError::EINVAL)
            }
            FUTEX_WAKE => Ok(futex.wake(futex_wake_count(val))),
            FUTEX_WAKE_BITSET => Ok(futex.wake_bitset(futex_wake_count(val), val3)),
            // Old glibc condvars (before 2.25) signal through this one. It
            // used to be `ENOSYS`.
            FUTEX_WAKE_OP => self.futex_wake_op(Some(&futex), op, val, val2, uaddr2, val3),
            FUTEX_REQUEUE | FUTEX_CMP_REQUEUE => {
                // `futex_requeue`: either count negative as an `int` is
                // `EINVAL`. They used to be read as huge unsigned counts.
                if (val as i32) < 0 || (val2 as u32 as i32) < 0 {
                    return Err(LxError::EINVAL);
                }
                if futex.has_pi_waiter() {
                    return Err(LxError::EINVAL);
                }
                // The TARGET word is resolved exactly like the source one
                // above. A requeue that carries no FUTEX_PRIVATE_FLAG names a
                // word another process may be waiting on, and taking its
                // queue from the per-process table would move those waiters
                // onto a queue nobody else can ever reach -- they would sleep
                // for good. Linux keys both sides through `get_futex_key`.
                //
                // A NULL PRIVATE target is a valid key on Linux, as a NULL
                // private source is above: `get_futex_key` checks the
                // alignment (EINVAL) and `access_ok` (a range check NULL
                // passes) and keys on the address, so the call succeeds.
                // There is no word here to hang a queue on (the table holds a
                // reference to each word, and none can be made to address
                // 0), so such a call wakes its `val` and moves nobody: the
                // waiters Linux would park on a queue only a FUTEX_WAKE of
                // NULL could reach stay where they were instead.
                if private && uaddr2 == 0 {
                    let res = futex.requeue(
                        val3 as i32,
                        val as _,
                        0,
                        &futex,
                        None,
                        cmd == FUTEX_CMP_REQUEUE,
                    );
                    return res.map_err(futex_err);
                }
                let requeue_futex = match (op & FUTEX_PRIVATE_FLAG == 0)
                    .then(|| self.shared_futex(uaddr2))
                    .flatten()
                {
                    Some(futex) => futex,
                    None => self
                        .linux_process()
                        .get_futex_of_kind(uaddr2, op & FUTEX_PRIVATE_FLAG == 0)
                        .ok_or(LxError::EINVAL)?,
                };
                // FUTEX_CMP_REQUEUE checks *uaddr against val3 first; a
                // mismatch comes back as `BAD_STATE`, which maps to EAGAIN,
                // what Linux answers. The result is how many were woken plus
                // how many moved -- FUTEX_WAKE above already returns its own
                // count, and answering 0 here told every caller that a
                // broadcast had reached nobody.
                let res = futex.requeue(
                    val3 as i32,
                    val as _,
                    val2,
                    &requeue_futex,
                    None,
                    cmd == FUTEX_CMP_REQUEUE,
                );
                match res {
                    Ok(count) => Ok(count),
                    Err(e) => Err(futex_err(e)),
                }
            }
            _ => {
                warn!("unsupported futex operation: {:#x} (cmd {})", op, cmd);
                Err(LxError::ENOSYS)
            }
        }
    }

    /// `FUTEX_WAKE_OP`: the atomic step on the second word, a wake on the
    /// first (`first`, `None` for a private one that is not mapped, NULL
    /// included, whose key finds nobody) and, if the test on the second
    /// word's old value holds, a wake on the second. The step and the
    /// second wake are done whatever the first word is: a NULL first word
    /// skipped them both (gVisor `PrivateFutexTest.WakeOp0*`).
    fn futex_wake_op(
        &self,
        first: Option<&Arc<zircon_object::signal::Futex>>,
        op: u32,
        val: u32,
        val2: usize,
        uaddr2: usize,
        val3: u32,
    ) -> SysResult {
        let (apply, test) = futex_wake_op_decode(val3)?;
        if !uaddr2.is_multiple_of(core::mem::size_of::<u32>()) {
            return Err(LxError::EINVAL);
        }
        let second: UserInPtr<i32> = uaddr2.into();
        // Loaded and stored below.
        second.check_for(MMUFlags::READ | MMUFlags::WRITE)?;
        let futex2 = match (op & FUTEX_PRIVATE_FLAG == 0)
            .then(|| self.shared_futex(uaddr2))
            .flatten()
        {
            Some(futex) => futex,
            None => self
                .linux_process()
                .get_futex_of_kind(uaddr2, op & FUTEX_PRIVATE_FLAG == 0)
                .ok_or(LxError::EINVAL)?,
        };
        // `arch_futex_atomic_op_inuser`: one atomic step on the
        // second word, which keeps the value it had.
        let old = loop {
            let old = futex2.load().map_err(futex_err)?;
            if futex2
                .compare_exchange(old, apply(old))
                .map_err(futex_err)?
                .is_ok()
            {
                break old;
            }
        };
        let mut woken = first.map_or(0, |futex| futex.wake(futex_wake_count(val)));
        if test(old) {
            woken += futex2.wake(futex_wake_count(val2 as u32));
        }
        Ok(woken)
    }

    /// Combines and extends the functionality of setrlimit() and getrlimit()
    ///
    /// Four of the sixteen resources used to be answered -- three of them
    /// with a constant, whatever the caller had asked for -- and the other
    /// twelve with `ENOSYS`, which is not an answer a program expects:
    /// `ulimit -a` walks all sixteen, and a daemon that turns its core dumps
    /// off with `setrlimit(RLIMIT_CORE, {0, 0})` was told the call does not
    /// exist.
    ///
    /// And `pid` was read only to be printed. Every call landed on the
    /// CALLER, so `prlimit(other, RLIMIT_NOFILE, &new)` moved the caller's
    /// own descriptor budget and reported success: a program asking about
    /// somebody else got its own answer, and a program *setting* somebody
    /// else's limit changed the wrong process.
    pub fn sys_prlimit64(
        &mut self,
        pid: usize,
        resource: usize,
        new_limit: UserInPtr<RLimit>,
        mut old_limit: UserOutPtr<RLimit>,
    ) -> SysResult {
        info!(
            "prlimit64: pid: {}, resource: {}, new_limit: {:x?}, old_limit: {:x?}",
            pid, resource, new_limit, old_limit
        );
        // `struct rlimit64` is the same sixteen bytes in both ABIs, but on
        // i386 it is aligned to 4 and not to 8, so neither of these can go
        // through `UserPtr::read`/`write`. See [`crate::narrow`].
        let new_limit = self.get_wide_if_not_null(&new_limit)?;
        let old = self.do_prlimit(pid, resource, new_limit)?;
        self.put_wide_if_not_null(&mut old_limit, old)?;
        Ok(0)
    }

    /// `do_prlimit`: the whole of `prlimit64(2)` except the copying to and
    /// from user memory.
    ///
    /// Split off for the reason Linux splits it: the i386 calls ask exactly
    /// this question and then read and write a DIFFERENT structure --- a
    /// `struct rlimit` of two 32-bit words, where "infinity" is `0xffffffff`
    /// and anything bigger is clamped, not truncated. See
    /// [`crate::compat32::rlimit`].
    pub(crate) fn do_prlimit(
        &self,
        pid: usize,
        resource: usize,
        new_limit: Option<RLimit>,
    ) -> linux_object::error::LxResult<RLimit> {
        // `capable(CAP_SYS_RESOURCE)` is asked of whoever is CALLING, both
        // here and inside `prlimit_target`; the target's own privileges never
        // enter into it.
        let may_raise_hard = self.linux_process().capable(CAP_SYS_RESOURCE);
        // `tsk = pid ? find_task_by_vpid(pid) : current;`
        let target = self.prlimit_target(pid)?;
        let linux = target.try_linux().ok_or(LxError::ESRCH)?;
        let old = linux.rlimit(resource, new_limit, may_raise_hard)?;
        // `update_rlimit_cpu()`: a finite CPU limit is looked at from the
        // target's next return from user mode (`run_cpu_timers`).
        if resource == linux_object::process::RLIMIT_CPU
            && new_limit.is_some_and(|l| l.cur != linux_object::process::RLIM_INFINITY)
        {
            linux.itimers().watch_cpu_limit();
        }
        Ok(old)
    }

    /// The process `prlimit64(pid, ...)` is about: the caller for `pid == 0`
    /// or for its own pid, otherwise whichever process that is, a zombie
    /// included -- `ESRCH` when there is none, a child `wait4` has already
    /// collected among them, and `EPERM` when it is not the caller's to
    /// touch.
    fn prlimit_target(&self, pid: usize) -> linux_object::error::LxResult<Arc<Process>> {
        // A `pid_t`: the low 32 bits of the register, and a negative one is
        // a task `find_task_by_vpid` does not find.
        let pid = crate::intarg::task_pid(pid)?;
        let me = self.zircon_process();
        if pid == 0 || pid as u64 == me.id() {
            return Ok(me.clone());
        }
        let target = linux_object::process::find_task(pid as u64).ok_or(LxError::ESRCH)?;
        let allowed = {
            let other = target.try_linux().ok_or(LxError::ESRCH)?;
            LinuxProcess::may_touch_limits_of(
                &self.linux_process().credentials(),
                &other.credentials(),
            )
        };
        if allowed {
            Ok(target)
        } else {
            Err(LxError::EPERM)
        }
    }

    /// `getrlimit` gets resource limits.
    pub fn sys_getrlimit(&mut self, resource: usize, rlim: UserOutPtr<RLimit>) -> SysResult {
        info!("getrlimit: resource={}, rlim={:?}", resource, rlim);
        // `prlimit64` reads a NULL as "not asked"; `getrlimit` has nowhere
        // else to put the answer, so Linux's `copy_to_user` fails: EFAULT,
        // after the resource number was judged.
        if rlim.is_null() {
            self.do_prlimit(0, resource, None)?;
            return Err(LxError::EFAULT);
        }
        self.sys_prlimit64(0, resource, 0.into(), rlim)
    }

    /// `setrlimit` sets resource limits.
    pub fn sys_setrlimit(&mut self, resource: usize, rlim: UserInPtr<RLimit>) -> SysResult {
        info!("setrlimit: resource={}, rlim={:?}", resource, rlim);
        // `setrlimit` copies the limit in before anything else: a NULL is
        // EFAULT, not the "change nothing" it means to `prlimit64`.
        if rlim.is_null() {
            return Err(LxError::EFAULT);
        }
        self.sys_prlimit64(0, resource, rlim, 0.into())
    }

    #[allow(unsafe_code)]
    /// fills the buffer pointed to by `buf` with up to `buflen` random bytes.
    /// - `buf` - buffer that needed to fill
    /// - `buflen` - length of buffer
    /// - `flag` - a bit mask that can contain zero or more of the following values ORed together:
    ///   - GRND_RANDOM
    ///   - GRND_NONBLOCK
    ///
    /// - returns the number of bytes that were copied to the buffer buf.
    ///
    /// reboot() reboots the system, or enables/disables the reboot keystroke.
    pub fn sys_reboot(
        &mut self,
        magic1: u32,
        magic2: u32,
        cmd: u32,
        _arg: UserInPtr<u8>,
    ) -> SysResult {
        warn!(
            "reboot: magic1={:#x}, magic2={:#x}, cmd={:#x}",
            magic1, magic2, cmd
        );
        // `kernel/reboot.c`, before the magic numbers are even looked at:
        //
        // ```c
        // /* We only trust the superuser with rebooting the system. */
        // if (!ns_capable(pid_ns->user_ns, CAP_SYS_BOOT))
        //         return -EPERM;
        // ```
        //
        // The magic numbers are there to catch a wild call, not to keep
        // anyone out: they are public constants. Without this line any
        // process at all could power the machine off.
        if !self.linux_process().capable(CAP_SYS_BOOT) {
            return Err(LxError::EPERM);
        }
        if magic1 != 0xfee1dead
            || (magic2 != 0x28121969
                && magic2 != 0x05121996
                && magic2 != 0x16041998
                && magic2 != 0x20112000)
        {
            warn!("reboot: invalid magic!");
            return Err(LxError::EINVAL);
        }
        // In a child PID namespace it is the namespace that goes down.
        if let Some(answer) = self.reboot_pid_ns(cmd) {
            return answer;
        }
        // Whatever stops the machine first writes what is only in memory:
        // the stores through `MAP_SHARED` mappings above all, which no
        // filesystem knows of. `sync()` before `reboot(2)` is userspace's
        // job on Linux, but a store this skipped is lost for good.
        if matches!(cmd, 0x4321fedc | 0xcdef0123 | 0x01234567 | 0xa1b2c3d4) {
            let _ = self.sync_all_filesystems();
        }
        match cmd {
            0x4321fedc => {
                // LINUX_REBOOT_CMD_POWER_OFF
                warn!("reboot: poweroff...");
                kernel_hal::cpu::power_off();
            }
            0x89abcdef => {
                // LINUX_REBOOT_CMD_CAD_ON
                Ok(0)
            }
            0x00000000 => {
                // LINUX_REBOOT_CMD_CAD_OFF
                Ok(0)
            }
            0xcdef0123 => {
                // LINUX_REBOOT_CMD_HALT
                warn!("reboot: halt...");
                kernel_hal::cpu::power_off();
            }
            0x456789ab => {
                // LINUX_REBOOT_CMD_SW_SUSPEND
                warn!("reboot: sw_suspend unimplemented");
                Err(LxError::EINVAL)
            }
            0x01234567 | 0xa1b2c3d4 => {
                // LINUX_REBOOT_CMD_RESTART / RESTART2
                warn!("reboot: restarting...");
                kernel_hal::cpu::reset();
            }
            _ => {
                warn!("reboot: unknown command {:#x}", cmd);
                Err(LxError::EINVAL)
            }
        }
    }

    #[allow(unsafe_code)]
    /// fills the buffer pointed to by `buf` with up to `buflen` random bytes.
    /// - `buf` - buffer that needed to fill
    /// - `buflen` - length of buffer
    /// - `flag` - a bit mask of `GRND_NONBLOCK`, `GRND_RANDOM` and
    ///   `GRND_INSECURE`; anything else is `EINVAL` (see [`getrandom_args`]).
    /// - returns the number of bytes that were copied to the buffer buf.
    ///
    /// The entropy source here is always ready and never blocks, so none of
    /// the three flags changes what comes back -- but which flags *exist* is
    /// still the caller's question to ask, and a program that probes for
    /// `GRND_INSECURE` needs to be told whether this kernel knows the bit.
    pub fn sys_getrandom(&mut self, buf: UserOutPtr<u8>, len: usize, flag: u32) -> SysResult {
        info!("getrandom: buf: {:?}, len: {:?}, flag {:?}", buf, len, flag);
        let len = getrandom_args(len, flag)?;
        let mut written = 0;
        let mut chunk = [0u8; 1024];
        while written < len {
            let left = len - written;
            let current_len = left.min(chunk.len());
            kernel_hal::rand::fill_random(&mut chunk[..current_len]);
            buf.add(written).write_array(&chunk[..current_len])?;
            written += current_len;
        }
        Ok(len)
    }
}

/// The deadline a `futex` wait gets when it was given no timeout: far enough
/// out never to fire, and the same "no deadline" this kernel already uses for
/// a thread blocked on an exception (`Thread::handle_exception`).
pub const NO_FUTEX_DEADLINE: Duration = Duration::from_nanos(u64::MAX);

/// `FUTEX_*` command numbers and the two flag bits `op` carries
/// (`include/uapi/linux/futex.h`).
///
/// They are NOT bitflags: `FUTEX_WAIT_BITSET` (9) would alias `FUTEX_WAKE`
/// (1) if the command were read a bit at a time, so the command is `op` with
/// the two flag bits masked off, compared as a whole.
pub(crate) const FUTEX_WAIT: u32 = 0;
pub(crate) const FUTEX_WAKE: u32 = 1;
pub(crate) const FUTEX_REQUEUE: u32 = 3;
pub(crate) const FUTEX_CMP_REQUEUE: u32 = 4;
pub(crate) const FUTEX_WAKE_OP: u32 = 5;

/// `sysinfo`'s `uptime`: whole seconds since boot, a part second counting
/// as one.
fn uptime_secs(since_boot: core::time::Duration) -> u64 {
    since_boot.as_secs() + u64::from(since_boot.subsec_nanos() != 0)
}

#[cfg(test)]
#[test]
fn sysinfo_uptime_rounds_a_part_second_up() {
    use core::time::Duration;
    assert_eq!(uptime_secs(Duration::from_secs(159)), 159);
    assert_eq!(uptime_secs(Duration::new(159, 1)), 160);
    assert_eq!(uptime_secs(Duration::new(0, 999_999_999)), 1);
}

/// A futex object's error as `sys_futex` reports it. The object answers
/// [`FUTEX_FAULT`](zircon_object::signal::FUTEX_FAULT) when the word cannot be
/// accessed -- unmapped or `mprotect`ed away by a sibling thread since the
/// syscall checked it -- and that is `EFAULT` here, as Linux's
/// `get_futex_value_locked`/`cmpxchg_futex_value_locked` answer. Nothing
/// else in the Linux paths yields it: the only other `INVALID_ARGS` a futex
/// object produces is for a `new_owner`, which `sys_futex` never passes.
pub(crate) fn futex_err(e: ZxError) -> LxError {
    if e == zircon_object::signal::FUTEX_FAULT {
        LxError::EFAULT
    } else {
        e.into()
    }
}
pub(crate) const FUTEX_LOCK_PI: u32 = 6;
pub(crate) const FUTEX_UNLOCK_PI: u32 = 7;
pub(crate) const FUTEX_TRYLOCK_PI: u32 = 8;
pub(crate) const FUTEX_WAIT_BITSET: u32 = 9;
pub(crate) const FUTEX_WAKE_BITSET: u32 = 10;
pub(crate) const FUTEX_WAIT_REQUEUE_PI: u32 = 11;
pub(crate) const FUTEX_CMP_REQUEUE_PI: u32 = 12;
pub(crate) const FUTEX_LOCK_PI2: u32 = 13;
pub(crate) const FUTEX_PRIVATE_FLAG: u32 = 0x80;
pub(crate) const FUTEX_CLOCK_REALTIME: u32 = 0x100;

/// The three fields of a PI futex's lock word (`<linux/futex.h>`), shared with
/// musl and glibc. They were written twice, once in each of the two commands
/// that read the word, so nothing kept the two copies in step and nothing
/// could say what either one was.
///
/// `FUTEX_WAITERS`: somebody is, or was, blocked in the kernel on this word,
/// so the owner's unlock has to come through `FUTEX_UNLOCK_PI` instead of
/// being done in userspace.
const FUTEX_WAITERS: i32 = 0x8000_0000_u32 as i32;
/// `FUTEX_OWNER_DIED`: the owner died holding it (robust mutexes), and the
/// next owner is to be told `EOWNERDEAD`.
const FUTEX_OWNER_DIED: i32 = 0x4000_0000;
/// `FUTEX_TID_MASK`: the rest of the word is the owner's TID, 0 meaning free.
const FUTEX_TID_MASK: i32 = 0x3fff_ffff;

/// How many a `FUTEX_WAKE` of `val` wakes: at least one, as `futex_wake`
/// counts after waking.
pub(crate) fn futex_wake_count(val: u32) -> usize {
    (val as i32).max(1) as usize
}

/// `FUTEX_WAKE_OP`'s `val3`, decoded as `futex_atomic_op_inuser` does:
/// the operation applied to the old value of the second word, and the
/// comparison of that old value that decides whether its waiters are woken.
/// An operation or a comparison Linux does not have is `ENOSYS`.
pub(crate) fn futex_wake_op_decode(
    val3: u32,
) -> LxResult<(impl Fn(i32) -> i32, impl Fn(i32) -> bool)> {
    let op = (val3 >> 28) & 7;
    let cmp = (val3 >> 24) & 15;
    // Twelve-bit signed fields (`sign_extend32(.., 11)`).
    let mut oparg = (((val3 >> 12) & 0xfff) as i32) << 20 >> 20;
    let cmparg = ((val3 & 0xfff) as i32) << 20 >> 20;
    // `FUTEX_OP_OPARG_SHIFT`: the argument is a bit number, masked to 31.
    if val3 & (8 << 28) != 0 {
        oparg = 1i32.wrapping_shl((oparg & 31) as u32);
    }
    if op > 4 || cmp > 5 {
        return Err(LxError::ENOSYS);
    }
    let apply = move |old: i32| match op {
        0 => oparg,
        1 => old.wrapping_add(oparg),
        2 => old | oparg,
        3 => old & !oparg,
        _ => old ^ oparg,
    };
    let test = move |old: i32| match cmp {
        0 => old == cmparg,
        1 => old != cmparg,
        2 => old < cmparg,
        3 => old <= cmparg,
        4 => old > cmparg,
        _ => old >= cmparg,
    };
    Ok((apply, test))
}

/// What `do_futex` decides from `op` and `val3` BEFORE it touches `uaddr`,
/// answered in the same order Linux answers it, with the command it settled
/// on:
///
/// * `FUTEX_CLOCK_REALTIME` is only defined for `FUTEX_WAIT_BITSET`,
///   `FUTEX_WAIT_REQUEUE_PI` and `FUTEX_LOCK_PI2`: on any other command it
///   is `ENOSYS`. It used to be silently ignored, so a `FUTEX_WAIT` carrying
///   it (a relative timeout, which has no clock to select) was accepted where
///   Linux refuses it, and a program probing for the flag got the wrong
///   answer.
/// * A command number Linux does not have is `ENOSYS`, and the requeue-PI
///   pair (glibc condvars over PI mutexes) is not implemented here, so it is
///   `ENOSYS` too. Both come BEFORE the futex word is checked: an unknown
///   command on an unmapped address used to be `EFAULT`, and the answer to
///   "does this kernel know the command" must not depend on the address.
/// * The bitset a `FUTEX_WAIT_BITSET` or `FUTEX_WAKE_BITSET` names is
///   `val3`, and an empty one is `EINVAL` in `futex_wait` and `futex_wake`
///   alike (a wait no wake could ever match; a wake that matches no waiter).
///   `FUTEX_WAIT` and `FUTEX_WAKE` do not read `val3` at all: they pass
///   `FUTEX_BITSET_MATCH_ANY` themselves.
pub(crate) fn futex_op_check(op: u32, val3: u32) -> LxResult<u32> {
    let cmd = op & !(FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME);
    if op & FUTEX_CLOCK_REALTIME != 0
        && !matches!(
            cmd,
            FUTEX_WAIT_BITSET | FUTEX_WAIT_REQUEUE_PI | FUTEX_LOCK_PI2
        )
    {
        return Err(LxError::ENOSYS);
    }
    match cmd {
        FUTEX_WAIT | FUTEX_WAKE | FUTEX_REQUEUE | FUTEX_CMP_REQUEUE | FUTEX_WAKE_OP
        | FUTEX_LOCK_PI | FUTEX_UNLOCK_PI | FUTEX_TRYLOCK_PI | FUTEX_LOCK_PI2 => Ok(cmd),
        FUTEX_WAIT_BITSET | FUTEX_WAKE_BITSET => {
            if val3 == 0 {
                Err(LxError::EINVAL)
            } else {
                Ok(cmd)
            }
        }
        // The requeue-PI pair (glibc condvars over PI mutexes) is not
        // implemented; glibc falls back to plain requeue on ENOSYS.
        FUTEX_WAIT_REQUEUE_PI | FUTEX_CMP_REQUEUE_PI => Err(LxError::ENOSYS),
        _ => Err(LxError::ENOSYS),
    }
}

/// What the clock an absolute `futex` timeout is on reads now, as the caller
/// reads it: `CLOCK_REALTIME` when `realtime`, else `CLOCK_MONOTONIC` moved by
/// the caller's time namespace (`futex_init_timeout` -> `timens_ktime_to_host`),
/// where `host_monotonic` is the machine's.
///
/// The machine's monotonic clock here instead put every timed
/// `FUTEX_WAIT_BITSET` of a process in a time namespace off by the
/// namespace's offset: `pthread_cond_timedwait` on a `CLOCK_MONOTONIC`
/// condition, and every timed wait of Rust's `std`, slept the offset too long
/// (or, with a negative one, did not sleep at all).
pub(crate) fn futex_clock_now(
    realtime: bool,
    ns: &linux_object::process::time_ns::TimeNamespace,
    host_monotonic: Duration,
) -> Duration {
    if realtime {
        Duration::from(TimeSpec::now())
    } else {
        ns.from_host(
            Some(linux_object::process::time_ns::TimensClock::Monotonic),
            host_monotonic,
        )
    }
}

/// How long a `futex` wait blocks, as a deadline on the kernel's monotonic
/// clock.
///
/// `timeout` is `None` when the caller passed a null `timespec`, which
/// futex(2) documents as "block indefinitely". **Indefinitely still means
/// interruptibly**, so this answers with a deadline that never fires rather
/// than an `Option` a caller could serve by awaiting the raw future -- and
/// that distinction is the whole reason the function exists. A futex wait
/// that skips `Thread::blocking_run` registers no killer and never enters
/// `BlockedFutex`, and `FutexFuture` has no timer, no signal check and no
/// wakeup of its own, so once a thread parks there NOTHING in the kernel can
/// end the wait but a matching `FUTEX_WAKE`: not a signal, not `kill -9`, not
/// the process exiting, and `/proc` does not even show it as blocked. The
/// untimed wait is the ordinary one -- it is what a contended
/// `pthread_mutex_lock` and a `pthread_cond_wait` without a deadline come
/// down to -- so that is a whole process wedged past rescue.
///
/// `on_clock` says how `timeout` is expressed:
/// * `None` -- RELATIVE to now, which is what plain `FUTEX_WAIT` takes.
/// * `Some(now)` -- ABSOLUTE, a point on the clock the operation selected,
///   with `now` read from that same clock. `FUTEX_WAIT_BITSET` and the PI
///   locks take these: on `CLOCK_REALTIME` when `FUTEX_CLOCK_REALTIME` is set
///   (and always, for `FUTEX_LOCK_PI`), on `CLOCK_MONOTONIC` otherwise.
pub fn futex_deadline(
    now_monotonic: Duration,
    timeout: Option<Duration>,
    on_clock: Option<Duration>,
) -> Duration {
    let timeout = match timeout {
        Some(timeout) => timeout,
        None => return NO_FUTEX_DEADLINE,
    };
    match on_clock {
        // An absolute deadline is a point on the CALLER's clock while the
        // kernel sleeps on the monotonic one, so carry over only what is left
        // of it. One already past saturates to nothing left, which is the
        // immediate ETIMEDOUT Linux gives.
        Some(clock_now) => now_monotonic.saturating_add(timeout.saturating_sub(clock_now)),
        // Saturating rather than `+`: adding a `Duration` panics on overflow,
        // and the timeout came from userspace.
        None => now_monotonic.saturating_add(timeout),
    }
}

/// `struct __user_cap_header_struct` from `linux/capability.h`, the in/out
/// header both `capget(2)` and `capset(2)` start with.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CapUserHeader {
    /// One of the `_LINUX_CAPABILITY_VERSION_{1,2,3}` magics; rewritten to the
    /// preferred version when the caller sends an unknown one (the libcap
    /// probing protocol).
    pub version: u32,
    /// Target process; 0 means the calling process.
    pub pid: i32,
}

/// `struct __user_cap_data_struct`: one 32-bit slice of the three capability
/// sets. Version 1 uses one element, versions 2/3 use two (64 bits).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct CapUserData {
    /// Capabilities the process may currently exercise.
    pub effective: u32,
    /// Capabilities the process is permitted to make effective.
    pub permitted: u32,
    /// Capabilities preserved across `execve`.
    pub inheritable: u32,
}

const LINUX_CAPABILITY_VERSION_1: u32 = 0x1998_0330;
const LINUX_CAPABILITY_VERSION_2: u32 = 0x2007_1026;
const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;

/// Number of `CapUserData` elements a capability ABI version transfers, or
/// `None` for an unrecognised version (which triggers the write-back probe
/// reply). Pure, so the negotiation table is unit-testable.
fn cap_version_elems(version: u32) -> Option<usize> {
    match version {
        LINUX_CAPABILITY_VERSION_1 => Some(1),
        LINUX_CAPABILITY_VERSION_2 | LINUX_CAPABILITY_VERSION_3 => Some(2),
        _ => None,
    }
}

/// What `capget(2)` does before it looks at any process, from
/// `SYSCALL_DEFINE2(capget)`:
///
/// ```c
/// ret = cap_validate_magic(header, &tocopy);
/// if ((dataptr == NULL) || (ret != 0))
///         return ((dataptr == NULL) && (ret == -EINVAL)) ? 0 : ret;
/// if (get_user(pid, &header->pid)) return -EFAULT;
/// if (pid < 0) return -EINVAL;
/// ```
///
/// `Ok(None)` is the probe: a null `data` is answered 0 whatever the header
/// says, after the version was written back if it was unknown. That is how
/// libcap learns the kernel's version (`capget(&hdr, NULL)` with version 0).
/// It used to be `EINVAL` here whenever the version was unknown, null data or
/// not, and `EINVAL` for a negative pid ahead of the null test as well.
/// `Ok(Some(n))` is a real read of `n` elements.
fn capget_plan(version: u32, pid: i32, data_is_null: bool) -> LxResult<Option<usize>> {
    let elems = cap_version_elems(version);
    if data_is_null {
        return Ok(None);
    }
    let elems = elems.ok_or(LxError::EINVAL)?;
    if pid < 0 {
        return Err(LxError::EINVAL);
    }
    Ok(Some(elems))
}

/// Whether a `capget` `pid` names the caller: 0, or its own process id
/// (`cap_get_target_pid`: `if (pid && (pid != task_pid_vnr(current)))`
/// looks the task up, else `current`).
fn capget_names_the_caller(pid: i32, self_pid: KoID) -> bool {
    pid == 0 || pid as KoID == self_pid
}

/// The process the task `pid` belongs to: the process of that id, a
/// zombie's included, or the one owning a thread of that id, since Linux's
/// `find_task_by_vpid` takes a TID. `None` when there is no such task, as
/// for a child `wait4` has collected that is still in its job finishing its
/// teardown.
fn process_of_task(pid: KoID) -> Option<Arc<zircon_object::task::Process>> {
    linux_object::process::find_task(pid).or_else(|| {
        linux_object::process::all_live_processes()
            .into_iter()
            .find(|proc| proc.get_child(pid).is_ok())
    })
}

/// What `do_syslog` decided to do with a call, once it has refused what it
/// refuses.
#[derive(Debug, PartialEq, Eq)]
enum SyslogPlan {
    /// Answer 0 and touch nothing: open, close, or a read of zero bytes.
    Nothing,
    /// `SYSLOG_ACTION_CLEAR`: what `/dev/kmsg`'s `SEEK_DATA` finds starts
    /// after what is logged now.
    Clear,
    /// `SYSLOG_ACTION_CONSOLE_OFF` and `_ON` (`kernel.printk`).
    ConsoleOff,
    ConsoleOn,
    /// `SYSLOG_ACTION_CONSOLE_LEVEL`: `kernel.printk`'s first number.
    ConsoleLevel(i32),
    /// Copy up to this many bytes of the log out.
    Read(usize),
    /// `SYSLOG_ACTION_SIZE_UNREAD`: how much is unread.
    Unread,
    /// `SYSLOG_ACTION_SIZE_BUFFER`: the size of the ring.
    BufferSize,
}

/// `personality(0xffffffff)` is the read, not a persona anyone can set:
/// `PER_QUERY` in `<sys/personality.h>`. Out here so a test can say so --
/// inside the call, the word that asks and the word that is compared were the
/// same constant, and `setarch --list` reading back a persona it never set
/// would have looked like success.
const PERSONALITY_QUERY: u32 = 0xffff_ffff;

/// `PER_MASK` (`<linux/personality.h>`): the execution domain lives in the
/// LOW BYTE of the persona and everything above it is a modifier flag. The
/// distinction is load-bearing and measured, not read: on this container's
/// Linux a `personality(PER_LINUX32 | ADDR_LIMIT_3GB)` --- `0x800_0008` ---
/// still answers `i686` from `uname`, which it would not if the domain were
/// tested with `&` or compared whole.
const PER_MASK: u32 = 0x00ff;

/// `PER_LINUX32`: the domain `linux32` and `setarch i386` put a process in.
/// See [`machine_for`].
const PER_LINUX32: u32 = 0x0008;

/// `UNAME26`: the modifier that makes `uname` report a 2.6 release, which is
/// what `setarch --uname-2.6` sets. A flag bit, so tested with `&`. See
/// [`release_for`].
const UNAME26: u32 = 0x0020_0000;

/// `membarrier(2)`'s commands (`<linux/membarrier.h>`). `MEMBARRIER_CMD_QUERY`
/// is 0 and the rest are single bits, because the answer to the query is the
/// OR of the commands that work -- so these numbers are not just a dispatch,
/// they are a value this kernel hands to userspace.
const MEMBARRIER_QUERY: i32 = 0;
/// See [`MEMBARRIER_QUERY`].
const MEMBARRIER_GLOBAL: i32 = 1 << 0;
/// See [`MEMBARRIER_QUERY`].
const MEMBARRIER_GLOBAL_EXPEDITED: i32 = 1 << 1;
/// See [`MEMBARRIER_QUERY`].
const MEMBARRIER_REGISTER_GLOBAL_EXPEDITED: i32 = 1 << 2;
/// See [`MEMBARRIER_QUERY`].
const MEMBARRIER_PRIVATE_EXPEDITED: i32 = 1 << 3;
/// See [`MEMBARRIER_QUERY`].
const MEMBARRIER_REGISTER_PRIVATE_EXPEDITED: i32 = 1 << 4;
/// See [`MEMBARRIER_QUERY`].
const MEMBARRIER_PRIVATE_EXPEDITED_SYNC_CORE: i32 = 1 << 5;
/// See [`MEMBARRIER_QUERY`].
const MEMBARRIER_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE: i32 = 1 << 6;
/// `MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ`: every thread of the process
/// that is inside an `rseq` critical section is sent to its abort handler.
const MEMBARRIER_PRIVATE_EXPEDITED_RSEQ: i32 = 1 << 7;
/// See [`MEMBARRIER_PRIVATE_EXPEDITED_RSEQ`].
const MEMBARRIER_REGISTER_PRIVATE_EXPEDITED_RSEQ: i32 = 1 << 8;
/// `MEMBARRIER_CMD_FLAG_CPU`: the `rseq` command only for the thread on one
/// CPU.
const MEMBARRIER_FLAG_CPU: u32 = 1;
/// The `REGISTER_*` commands this process has made (Linux 6.3).
const MEMBARRIER_GET_REGISTRATIONS: i32 = 1 << 9;

/// The commands [`Syscall::sys_membarrier`] answers, which is what it reports
/// for `MEMBARRIER_CMD_QUERY`.
const MEMBARRIER_SUPPORTED: i32 = MEMBARRIER_GLOBAL
    | MEMBARRIER_GLOBAL_EXPEDITED
    | MEMBARRIER_REGISTER_GLOBAL_EXPEDITED
    | MEMBARRIER_PRIVATE_EXPEDITED
    | MEMBARRIER_REGISTER_PRIVATE_EXPEDITED
    | MEMBARRIER_PRIVATE_EXPEDITED_SYNC_CORE
    | MEMBARRIER_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE
    | MEMBARRIER_PRIVATE_EXPEDITED_RSEQ
    | MEMBARRIER_REGISTER_PRIVATE_EXPEDITED_RSEQ
    | MEMBARRIER_GET_REGISTRATIONS;

/// What `membarrier(2)` answers, and whether a fence has to be issued before
/// it does. Pure, so the numbers and the three kinds of command are testable
/// without one.
///
/// A program reads the query's answer to decide what it may call afterwards,
/// so an advertised command that then says `EINVAL` -- or one that works but
/// is missing from the answer -- is a contradiction userspace cannot work
/// around.
///
/// `registered` is what the process has registered so far; the third value
/// is what this call registers. A private expedited barrier the process did
/// not register for is `EPERM` (`membarrier_private_expedited`), which is
/// how a library learns it has to register first; a global one is not.
fn membarrier_verdict(cmd: i32, flags: u32, registered: u32) -> LxResult<(usize, bool, u32)> {
    let needs = |reg: i32| {
        if registered & reg as u32 == 0 {
            Err(LxError::EPERM)
        } else {
            Ok((0, true, 0))
        }
    };
    // The only defined flag (MEMBARRIER_CMD_FLAG_CPU) applies to the RSEQ
    // command alone.
    let allowed = if cmd == MEMBARRIER_PRIVATE_EXPEDITED_RSEQ {
        MEMBARRIER_FLAG_CPU
    } else {
        0
    };
    if flags & !allowed != 0 {
        return Err(LxError::EINVAL);
    }
    match cmd {
        MEMBARRIER_QUERY => Ok((MEMBARRIER_SUPPORTED as usize, false, 0)),
        MEMBARRIER_GLOBAL | MEMBARRIER_GLOBAL_EXPEDITED => Ok((0, true, 0)),
        MEMBARRIER_PRIVATE_EXPEDITED => needs(MEMBARRIER_REGISTER_PRIVATE_EXPEDITED),
        MEMBARRIER_PRIVATE_EXPEDITED_SYNC_CORE => {
            needs(MEMBARRIER_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE)
        }
        MEMBARRIER_PRIVATE_EXPEDITED_RSEQ => needs(MEMBARRIER_REGISTER_PRIVATE_EXPEDITED_RSEQ),
        // A registration orders nothing; it is remembered.
        MEMBARRIER_REGISTER_GLOBAL_EXPEDITED
        | MEMBARRIER_REGISTER_PRIVATE_EXPEDITED
        | MEMBARRIER_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE
        | MEMBARRIER_REGISTER_PRIVATE_EXPEDITED_RSEQ => Ok((0, false, cmd as u32)),
        MEMBARRIER_GET_REGISTRATIONS => Ok((registered as usize, false, 0)),
        _ => Err(LxError::EINVAL),
    }
}

const SYSLOG_ACTION_CLOSE: i32 = 0;
const SYSLOG_ACTION_OPEN: i32 = 1;
const SYSLOG_ACTION_READ: i32 = 2;
const SYSLOG_ACTION_READ_ALL: i32 = 3;
const SYSLOG_ACTION_READ_CLEAR: i32 = 4;
const SYSLOG_ACTION_CLEAR: i32 = 5;
const SYSLOG_ACTION_CONSOLE_OFF: i32 = 6;
const SYSLOG_ACTION_CONSOLE_ON: i32 = 7;
const SYSLOG_ACTION_CONSOLE_LEVEL: i32 = 8;
const SYSLOG_ACTION_SIZE_UNREAD: i32 = 9;
const SYSLOG_ACTION_SIZE_BUFFER: i32 = 10;

/// `do_syslog` up to the point where it touches the log, in its order.
///
/// First `check_syslog_permissions`: with `dmesg_restrict` off (the default,
/// and the only setting here), every action but `SYSLOG_ACTION_READ_ALL` and
/// `SYSLOG_ACTION_SIZE_BUFFER` needs `CAP_SYSLOG` (or `CAP_SYS_ADMIN`, with a
/// warning), and the check runs before the action is even looked at, so an
/// unprivileged caller of an unknown action hears `EPERM`, not `EINVAL`.
/// Then the `switch`: a read needs a buffer and a non-negative length
/// (`EINVAL`) and a read of zero bytes is answered 0 without looking;
/// `SYSLOG_ACTION_CONSOLE_LEVEL` takes 1 to 8 (`EINVAL`); and an action the
/// kernel does not know is `EINVAL`.
///
/// None of that was asked. `dmesg -C`, `dmesg -c` and `dmesg -n 1` from an
/// unprivileged user were answered 0 (Linux: "Operation not permitted");
/// `klogctl(11, ...)`, or any garbage action, was answered 0 too, which a
/// program probing the kernel for a new action reads as support; a level
/// of 0 or 99 was taken; and a read into a null buffer went to the copy,
/// which answers `EFAULT` where Linux says `EINVAL` before it copies.
fn syslog_plan(type_: i32, buf_is_null: bool, len: i32, privileged: bool) -> LxResult<SyslogPlan> {
    let restricted = type_ != SYSLOG_ACTION_READ_ALL && type_ != SYSLOG_ACTION_SIZE_BUFFER;
    if restricted && !privileged {
        return Err(LxError::EPERM);
    }
    match type_ {
        SYSLOG_ACTION_CLOSE | SYSLOG_ACTION_OPEN => Ok(SyslogPlan::Nothing),
        SYSLOG_ACTION_CLEAR => Ok(SyslogPlan::Clear),
        SYSLOG_ACTION_CONSOLE_OFF => Ok(SyslogPlan::ConsoleOff),
        SYSLOG_ACTION_CONSOLE_ON => Ok(SyslogPlan::ConsoleOn),
        SYSLOG_ACTION_READ | SYSLOG_ACTION_READ_ALL | SYSLOG_ACTION_READ_CLEAR => {
            // A negative `len` would sign-extend to a huge `usize`, letting
            // the read write past the (smaller) user buffer.
            if buf_is_null || len < 0 {
                return Err(LxError::EINVAL);
            }
            if len == 0 {
                return Ok(SyslogPlan::Nothing);
            }
            Ok(SyslogPlan::Read(len as usize))
        }
        SYSLOG_ACTION_CONSOLE_LEVEL => {
            if !(1..=8).contains(&len) {
                return Err(LxError::EINVAL);
            }
            Ok(SyslogPlan::ConsoleLevel(len))
        }
        SYSLOG_ACTION_SIZE_UNREAD => Ok(SyslogPlan::Unread),
        SYSLOG_ACTION_SIZE_BUFFER => Ok(SyslogPlan::BufferSize),
        _ => Err(LxError::EINVAL),
    }
}

/// `capset(2)`'s only target is the caller: `SYSCALL_DEFINE2(capset)`, `/*
/// may only affect current now */ if (pid != 0 && pid != task_pid_vnr(current))
/// return -EPERM;`. There is no `EINVAL` for a negative pid, unlike `capget`:
/// -1 is just another process that is not the caller.
///
/// It used to answer 0 for any other pid, which told `setcap`-style tooling
/// and anything that drops another process's capabilities that it had.
fn capset_target(pid: i32, self_pid: KoID) -> LxResult {
    if pid == 0 || pid as KoID == self_pid {
        Ok(())
    } else {
        Err(LxError::EPERM)
    }
}

/// The three capability sets as 64-bit masks, assembled from the one or two
/// `CapUserData` elements the negotiated version transfers. Version 1
/// sends one element, and the upper 32 bits are then zero (the kernel:
/// `if (i < tocopy) ... else effective.val |= 0`), so a version 1 `capset`
/// drops capabilities 32 and up. A bit past `CAP_LAST_CAP` is not a
/// capability and is dropped (`mk_kernel_cap`: `& CAP_VALID_MASK`): on Linux
/// 6.18 root's `capset` with bit 41 set in each set answers 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CapSets {
    effective: u64,
    permitted: u64,
    inheritable: u64,
}

impl CapSets {
    fn from_user(data: &[CapUserData]) -> Self {
        let mut sets = CapSets {
            effective: 0,
            permitted: 0,
            inheritable: 0,
        };
        for (i, elem) in data.iter().take(2).enumerate() {
            let shift = 32 * i as u32;
            sets.effective |= (elem.effective as u64) << shift;
            sets.permitted |= (elem.permitted as u64) << shift;
            sets.inheritable |= (elem.inheritable as u64) << shift;
        }
        sets.effective &= CAP_FULL_SET;
        sets.permitted &= CAP_FULL_SET;
        sets.inheritable &= CAP_FULL_SET;
        sets
    }
}

/// The two `CapUserData` elements `capget(2)` writes for `caps`, low half
/// first; a version 1 caller is handed the first one only.
fn cap_user_data(caps: &Capabilities) -> [CapUserData; 2] {
    let mut out = [CapUserData::default(); 2];
    for (i, elem) in out.iter_mut().enumerate() {
        let shift = 32 * i as u32;
        elem.effective = (caps.effective >> shift) as u32;
        elem.permitted = (caps.permitted >> shift) as u32;
        elem.inheritable = (caps.inheritable >> shift) as u32;
    }
    out
}

/// `cap_capset` (`security/commoncap.c`): may a process holding `old`, with
/// bounding set `bset`, make `new` its sets? Four subset tests, each
/// `EPERM`, in the kernel's order:
///
/// ```c
/// if (cap_inh_is_capped() &&
///     !cap_issubset(*inheritable, cap_combine(old->cap_inheritable, old->cap_permitted)))
///         return -EPERM;   /* incapable of using this inheritable set */
/// if (!cap_issubset(*inheritable, cap_combine(old->cap_inheritable, old->cap_bset)))
///         return -EPERM;   /* no new pI capabilities outside bounding set */
/// if (!cap_issubset(*permitted, old->cap_permitted))
///         return -EPERM;   /* verify restrictions on target's new Permitted set */
/// if (!cap_issubset(*effective, *permitted))
///         return -EPERM;   /* verify the _new_Effective_ is a subset of the _new_Permitted_ */
/// ```
///
/// A set may only ever shrink: nothing checked this before, so a process
/// running as any user could `capset` itself every capability and be told
/// it had them (nothing stored them, but the answer was the lie).
///
/// `cap_inh_is_capped` is false for a caller with `CAP_SETPCAP` in its
/// effective set (`capset` only ever changes the caller, so `old` is that
/// caller): it may make inheritable what it does not hold, as long as the
/// bounding set allows it. Measured on Linux 6.18: root without
/// `CAP_NET_ADMIN` in its permitted set may still make it inheritable, and
/// gets `EPERM` once `CAP_SETPCAP` is out of its effective set.
fn capset_sets_verdict(old: &CapSets, bset: u64, new: &CapSets) -> LxResult {
    let subset = |part: u64, whole: u64| part & !whole == 0;
    let inh_is_capped = old.effective & (1 << CAP_SETPCAP) == 0;
    if inh_is_capped && !subset(new.inheritable, old.inheritable | old.permitted) {
        return Err(LxError::EPERM);
    }
    if !subset(new.inheritable, old.inheritable | bset) {
        return Err(LxError::EPERM);
    }
    if !subset(new.permitted, old.permitted) {
        return Err(LxError::EPERM);
    }
    if !subset(new.effective, new.permitted) {
        return Err(LxError::EPERM);
    }
    Ok(())
}

/// `capset(2)` on `caps`: [`capset_sets_verdict`] against the sets they
/// hold now and their bounding set, then the three sets asked for. The
/// bounding set is not one of them.
fn capset_apply(caps: &mut Capabilities, new: &CapSets) -> LxResult {
    let old = CapSets {
        effective: caps.effective,
        permitted: caps.permitted,
        inheritable: caps.inheritable,
    };
    capset_sets_verdict(&old, caps.bounding, new)?;
    caps.effective = new.effective;
    caps.permitted = new.permitted;
    caps.inheritable = new.inheritable;
    // `cap_capset`: `new->cap_ambient = cap_intersect(new->cap_ambient,
    // cap_intersect(*permitted, *inheritable))`.
    caps.trim_ambient();
    Ok(())
}

/// `IOPRIO_CLASS_SHIFT`: the class sits above a 13-bit level.
const IOPRIO_CLASS_SHIFT: u16 = 13;
/// `IOPRIO_CLASS_NONE`: never set; reads as the nice-derived best-effort.
const IOPRIO_CLASS_NONE: u16 = 0;
/// `IOPRIO_CLASS_RT`: real-time, `CAP_SYS_NICE`/`CAP_SYS_ADMIN` only.
const IOPRIO_CLASS_RT: u16 = 1;
/// `IOPRIO_CLASS_BE`: best-effort, the default class.
const IOPRIO_CLASS_BE: u16 = 2;
/// `IOPRIO_CLASS_IDLE`: served when nobody else wants the disk.
const IOPRIO_CLASS_IDLE: u16 = 3;
/// `IOPRIO_NR_LEVELS`: RT and BE have levels `0..8`.
const IOPRIO_NR_LEVELS: u16 = 8;
/// `IOPRIO_BE_NORM`: the best-effort level of a nice-0 task.
const IOPRIO_BE_NORM: u16 = 4;

/// `IOPRIO_PRIO_VALUE(class, level)`.
const fn ioprio_value(class: u16, level: u16) -> u16 {
    (class << IOPRIO_CLASS_SHIFT) | level
}

/// `IOPRIO_PRIO_CLASS` and `IOPRIO_PRIO_LEVEL` (`IOPRIO_PRIO_DATA`).
fn ioprio_class_and_level(ioprio: u16) -> (u16, u16) {
    (
        ioprio >> IOPRIO_CLASS_SHIFT,
        ioprio & ((1 << IOPRIO_CLASS_SHIFT) - 1),
    )
}

/// `IOPRIO_WHO_PROCESS`/`_PGRP`/`_USER` are `1`/`2`/`3`; `setpriority`'s
/// `PRIO_PROCESS`/`_PGRP`/`_USER` are `0`/`1`/`2` and mean the same three
/// things (`who == 0` is "mine" in every flavour, in both calls). Anything
/// else is `EINVAL`.
fn ioprio_which(which: usize) -> LxResult<usize> {
    match which {
        1..=3 => Ok(which - 1),
        _ => Err(LxError::EINVAL),
    }
}

/// `ioprio_check_cap()`: what an `ioprio_set` word may say, and who may
/// say it.
///
/// ```c
/// switch (class) {
/// case IOPRIO_CLASS_RT:
///         if (!capable(CAP_SYS_NICE) && !capable(CAP_SYS_ADMIN))
///                 return -EPERM;
///         fallthrough;
/// case IOPRIO_CLASS_BE:
///         if (level >= IOPRIO_NR_LEVELS)
///                 return -EINVAL;
///         break;
/// case IOPRIO_CLASS_IDLE:
///         break;
/// case IOPRIO_CLASS_NONE:
///         if (level)
///                 return -EINVAL;
///         break;
/// default:
///         return -EINVAL;
/// }
/// ```
///
/// `capable` is the caller's `CAP_SYS_NICE || CAP_SYS_ADMIN`. The word
/// comes back as the `u16` a thread stores.
pub(crate) fn ioprio_set_verdict(ioprio: usize, capable: bool) -> LxResult<u16> {
    let word = u16::try_from(ioprio).map_err(|_| LxError::EINVAL)?;
    let (class, level) = ioprio_class_and_level(word);
    match class {
        IOPRIO_CLASS_RT | IOPRIO_CLASS_BE => {
            if class == IOPRIO_CLASS_RT && !capable {
                return Err(LxError::EPERM);
            }
            if level >= IOPRIO_NR_LEVELS {
                return Err(LxError::EINVAL);
            }
        }
        IOPRIO_CLASS_IDLE => {}
        IOPRIO_CLASS_NONE => {
            if level != 0 {
                return Err(LxError::EINVAL);
            }
        }
        _ => return Err(LxError::EINVAL),
    }
    Ok(word)
}

/// `task_nice_ioprio()`: the best-effort level a task that never set an I/O
/// priority is served at, `(nice + 20) / 5`, so nice 0 is level 4 and the
/// two ends of the nice range are levels 0 and 7.
pub(crate) fn nice_ioprio(nice: i8) -> u16 {
    let level = (nice as i16 + 20) / 5;
    ioprio_value(IOPRIO_CLASS_BE, level as u16)
}

/// `get_task_ioprio()`: what a task reports -- the word it set, or, when
/// its class is `IOPRIO_CLASS_NONE` (never set), [`nice_ioprio`].
pub(crate) fn effective_ioprio(stored: u16, nice: i8) -> u16 {
    if ioprio_class_and_level(stored).0 == IOPRIO_CLASS_NONE {
        nice_ioprio(nice)
    } else {
        stored
    }
}

/// `ioprio_best()`: of two effective priorities, the one served first. The
/// word orders the right way round -- RT (1) below BE (2) below IDLE (3),
/// and level 0 before level 7 within a class -- so it is the minimum; a
/// class of NONE is read as the best-effort default first.
pub(crate) fn ioprio_best(a: u16, b: u16) -> u16 {
    let default = ioprio_value(IOPRIO_CLASS_BE, IOPRIO_BE_NORM);
    let valid = |p: u16| {
        if ioprio_class_and_level(p).0 == IOPRIO_CLASS_NONE {
            default
        } else {
            p
        }
    };
    valid(a).min(valid(b))
}

/// Whether a PI word whose owner no task has still names that owner, read
/// again after the lookup failed: only then is the owner dead (`ESRCH`).
/// A word that moved meanwhile was unlocked (and its owner may have exited
/// since), and the acquire starts over -- Linux's `handle_exit_race`.
fn pi_owner_still_named(before_lookup: i32, after_lookup: i32) -> bool {
    before_lookup == after_lookup
}

/// What a test runs between the read of a PI word and the look-up of the
/// owner it names: the window in which that owner unlocks and exits.
#[cfg(test)]
pub(crate) mod pi_owner_lookup_hook {
    extern crate std;
    use core::cell::Cell;

    std::thread_local! {
        static HOOK: Cell<Option<fn()>> = const { Cell::new(None) };
    }

    /// Run `f` (once) on this thread before the next owner look-up.
    pub(crate) fn set(f: fn()) {
        HOOK.with(|h| h.set(Some(f)));
    }

    pub(super) fn run() {
        if let Some(f) = HOOK.with(|h| h.take()) {
            f();
        }
    }
}

#[cfg(test)]
mod abi_numbers_tests {
    //! The numbers this file hands to userspace, or reads from it, written
    //! out here by hand from the headers and compared against nothing else in
    //! the file.
    //!
    //! Each of them used to be declared inside the call that reads it, where
    //! the word that asks and the word it is compared against were the same
    //! constant: changing it left every test green and broke only the
    //! programs on the other side of the syscall, which send the number.

    use super::*;

    /// `arch_prctl`'s four codes (`<asm/prctl.h>`). `ARCH_SET_FS` is every
    /// thread's TLS pointer, and `ARCH_SET_GS` is what wasm2c's bounds
    /// checking sets -- Firefox aborts on an `EINVAL` from it, which is how
    /// the GS half came to be implemented at all.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn the_arch_prctl_codes_are_the_ones_asm_prctl_gives() {
        assert_eq!(ARCH_SET_GS, 0x1001, "ARCH_SET_GS");
        assert_eq!(ARCH_SET_FS, 0x1002, "ARCH_SET_FS");
        assert_eq!(ARCH_GET_FS, 0x1003, "ARCH_GET_FS");
        assert_eq!(ARCH_GET_GS, 0x1004, "ARCH_GET_GS");
    }

    /// The three fields of a PI futex's lock word (`<linux/futex.h>`), which
    /// musl and glibc read and write directly in userspace.
    ///
    /// They have to tile the word exactly: an overlap would read part of a
    /// TID as a flag -- or an owner's death as part of its TID, so the next
    /// owner looks like a live one and the mutex is never handed over -- and
    /// a gap would be a bit of the word nothing in the protocol owns.
    #[test]
    fn the_pi_lock_word_fields_are_the_ones_linux_futex_h_gives() {
        assert_eq!(FUTEX_WAITERS as u32, 0x8000_0000, "FUTEX_WAITERS");
        assert_eq!(FUTEX_OWNER_DIED, 0x4000_0000, "FUTEX_OWNER_DIED");
        assert_eq!(FUTEX_TID_MASK, 0x3fff_ffff, "FUTEX_TID_MASK");
        assert_eq!(FUTEX_WAITERS & FUTEX_OWNER_DIED, 0, "the two flags overlap");
        assert_eq!(
            FUTEX_TID_MASK & (FUTEX_WAITERS | FUTEX_OWNER_DIED),
            0,
            "a flag bit is inside the TID field"
        );
        assert_eq!(
            (FUTEX_TID_MASK | FUTEX_OWNER_DIED | FUTEX_WAITERS) as u32,
            u32::MAX,
            "the three fields leave a bit of the word unowned"
        );
    }

    /// `personality(0xffffffff)` is the read, not a persona anyone may set
    /// (`PER_QUERY`). Told to set it instead, `setarch --list` would read
    /// back a persona it never configured and call it success.
    #[test]
    fn the_personality_query_is_the_word_sys_personality_h_gives() {
        assert_eq!(PERSONALITY_QUERY, 0xffff_ffff);
    }

    /// `membarrier`'s commands (`<linux/membarrier.h>`). The query is 0 and
    /// the rest are single bits because the query's answer is the OR of the
    /// commands that work: these numbers are a value this kernel hands out,
    /// not just a dispatch.
    #[test]
    fn the_membarrier_commands_are_the_bits_linux_membarrier_h_gives() {
        assert_eq!(MEMBARRIER_QUERY, 0, "MEMBARRIER_CMD_QUERY");
        assert_eq!(MEMBARRIER_GLOBAL, 0x1, "GLOBAL");
        assert_eq!(MEMBARRIER_GLOBAL_EXPEDITED, 0x2, "GLOBAL_EXPEDITED");
        assert_eq!(
            MEMBARRIER_REGISTER_GLOBAL_EXPEDITED, 0x4,
            "REGISTER_GLOBAL_EXPEDITED"
        );
        assert_eq!(MEMBARRIER_PRIVATE_EXPEDITED, 0x8, "PRIVATE_EXPEDITED");
        assert_eq!(
            MEMBARRIER_REGISTER_PRIVATE_EXPEDITED, 0x10,
            "REGISTER_PRIVATE_EXPEDITED"
        );
        assert_eq!(
            MEMBARRIER_PRIVATE_EXPEDITED_SYNC_CORE, 0x20,
            "PRIVATE_EXPEDITED_SYNC_CORE"
        );
        assert_eq!(
            MEMBARRIER_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE, 0x40,
            "REGISTER_PRIVATE_EXPEDITED_SYNC_CORE"
        );
        assert_eq!(
            MEMBARRIER_PRIVATE_EXPEDITED_RSEQ, 0x80,
            "PRIVATE_EXPEDITED_RSEQ"
        );
        assert_eq!(
            MEMBARRIER_REGISTER_PRIVATE_EXPEDITED_RSEQ, 0x100,
            "REGISTER_PRIVATE_EXPEDITED_RSEQ"
        );
        assert_eq!(MEMBARRIER_GET_REGISTRATIONS, 0x200, "GET_REGISTRATIONS");
        // The query answers with the OR of exactly those ten.
        assert_eq!(membarrier_verdict(0, 0, 0), Ok((0x3ff, false, 0)));
    }

    /// And every command the query advertises is one the call then accepts.
    /// A bit in that answer which comes back `EINVAL` is a contradiction a
    /// program has no way around: the answer is read precisely to decide what
    /// may be called afterwards.
    #[test]
    fn every_command_the_query_advertises_is_one_the_call_accepts() {
        let (answer, barrier, _) = membarrier_verdict(MEMBARRIER_QUERY, 0, 0).unwrap();
        assert!(!barrier, "the query is not a barrier");
        for bit in 0..31 {
            let cmd = 1i32 << bit;
            let advertised = answer as i32 & cmd != 0;
            // Registered for everything, so a private barrier is not EPERM.
            let accepted = membarrier_verdict(cmd, 0, u32::MAX).is_ok();
            assert_eq!(
                advertised, accepted,
                "command {:#x}: advertised {}, accepted {}",
                cmd, advertised, accepted
            );
        }
        // The barrier commands fence; registering one does not.
        assert_eq!(
            membarrier_verdict(MEMBARRIER_GLOBAL, 0, 0),
            Ok((0, true, 0))
        );
        assert_eq!(
            membarrier_verdict(MEMBARRIER_PRIVATE_EXPEDITED_SYNC_CORE, 0, u32::MAX),
            Ok((0, true, 0))
        );
        assert_eq!(
            membarrier_verdict(MEMBARRIER_REGISTER_GLOBAL_EXPEDITED, 0, 0),
            Ok((0, false, MEMBARRIER_REGISTER_GLOBAL_EXPEDITED as u32))
        );
        // The one flag the uapi defines belongs to the rseq command alone,
        // which needs its own registration.
        assert_eq!(
            membarrier_verdict(MEMBARRIER_PRIVATE_EXPEDITED_RSEQ, 1, u32::MAX),
            Ok((0, true, 0))
        );
        assert_eq!(
            membarrier_verdict(MEMBARRIER_PRIVATE_EXPEDITED_RSEQ, 1, 0),
            Err(LxError::EPERM)
        );
        assert_eq!(
            membarrier_verdict(MEMBARRIER_PRIVATE_EXPEDITED_RSEQ, 2, u32::MAX),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            membarrier_verdict(MEMBARRIER_GLOBAL, 1, 0),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            membarrier_verdict(MEMBARRIER_QUERY, 1, 0),
            Err(LxError::EINVAL)
        );
    }
}

#[cfg(test)]
mod membarrier_registration_tests {
    use super::*;

    /// A private expedited barrier needs its registration first, a global
    /// one does not, and `GET_REGISTRATIONS` answers what was registered
    /// (kselftest membarrier_test_single_thread). Every command was
    /// answered 0 before, so a library never learned to register.
    #[test]
    fn a_private_barrier_needs_its_registration_and_the_registrations_read_back() {
        let pe = MEMBARRIER_PRIVATE_EXPEDITED;
        let reg_pe = MEMBARRIER_REGISTER_PRIVATE_EXPEDITED as u32;
        assert_eq!(membarrier_verdict(pe, 0, 0), Err(LxError::EPERM));
        assert_eq!(
            membarrier_verdict(MEMBARRIER_PRIVATE_EXPEDITED_SYNC_CORE, 0, reg_pe),
            Err(LxError::EPERM),
            "each kind is registered on its own"
        );
        assert_eq!(
            membarrier_verdict(MEMBARRIER_GLOBAL_EXPEDITED, 0, 0),
            Ok((0, true, 0))
        );
        assert_eq!(membarrier_verdict(pe, 0, reg_pe), Ok((0, true, 0)));
        assert_eq!(
            membarrier_verdict(MEMBARRIER_GET_REGISTRATIONS, 0, reg_pe),
            Ok((reg_pe as usize, false, 0))
        );
    }
}

#[cfg(test)]
mod ioprio_tests {
    use super::*;

    const RT: u16 = IOPRIO_CLASS_RT;
    const BE: u16 = IOPRIO_CLASS_BE;
    const IDLE: u16 = IOPRIO_CLASS_IDLE;

    fn word(class: u16, level: u16) -> usize {
        ioprio_value(class, level) as usize
    }

    #[test]
    fn real_time_is_for_cap_sys_nice_only() {
        assert_eq!(ioprio_set_verdict(word(RT, 4), false), Err(LxError::EPERM));
        assert_eq!(
            ioprio_set_verdict(word(RT, 4), true),
            Ok(ioprio_value(RT, 4))
        );
        // The capability opens the class, not the level range.
        assert_eq!(ioprio_set_verdict(word(RT, 8), true), Err(LxError::EINVAL));
    }

    /// The count is written out rather than read from `IOPRIO_NR_LEVELS`:
    /// a loop over the constant it is checking shrinks along with it, and
    /// moving the constant to 7 passed green because both the guard and this
    /// test followed it.
    #[test]
    fn best_effort_has_eight_levels() {
        assert_eq!(IOPRIO_NR_LEVELS, 8, "the level count moved");
        for level in 0..8 {
            assert_eq!(
                ioprio_set_verdict(word(BE, level), false),
                Ok(ioprio_value(BE, level))
            );
        }
        assert_eq!(ioprio_set_verdict(word(BE, 8), false), Err(LxError::EINVAL));
        assert_eq!(
            ioprio_set_verdict(word(BE, 0x1fff), true),
            Err(LxError::EINVAL)
        );
    }

    #[test]
    fn idle_is_for_anyone_and_none_takes_no_level() {
        assert_eq!(
            ioprio_set_verdict(word(IDLE, 0), false),
            Ok(ioprio_value(IDLE, 0))
        );
        assert_eq!(ioprio_set_verdict(word(IOPRIO_CLASS_NONE, 0), false), Ok(0));
        assert_eq!(
            ioprio_set_verdict(word(IOPRIO_CLASS_NONE, 1), false),
            Err(LxError::EINVAL)
        );
    }

    #[test]
    fn an_unknown_class_or_a_word_too_wide_is_einval() {
        assert_eq!(ioprio_set_verdict(word(4, 0), true), Err(LxError::EINVAL));
        assert_eq!(ioprio_set_verdict(word(7, 3), true), Err(LxError::EINVAL));
        assert_eq!(ioprio_set_verdict(1 << 16, true), Err(LxError::EINVAL));
        assert_eq!(ioprio_set_verdict(usize::MAX, true), Err(LxError::EINVAL));
    }

    #[test]
    fn a_task_that_never_set_one_is_best_effort_at_its_nice_level() {
        assert_eq!(nice_ioprio(0), ioprio_value(BE, 4));
        assert_eq!(nice_ioprio(-20), ioprio_value(BE, 0));
        assert_eq!(nice_ioprio(19), ioprio_value(BE, 7));
        assert_eq!(nice_ioprio(10), ioprio_value(BE, 6));
        assert_eq!(nice_ioprio(-1), ioprio_value(BE, 3));
        assert_eq!(effective_ioprio(0, 10), ioprio_value(BE, 6));
    }

    #[test]
    fn what_was_set_is_what_is_read_back_whatever_the_nice() {
        assert_eq!(
            effective_ioprio(ioprio_value(IDLE, 0), -20),
            ioprio_value(IDLE, 0)
        );
        assert_eq!(
            effective_ioprio(ioprio_value(RT, 7), 19),
            ioprio_value(RT, 7)
        );
        assert_eq!(
            effective_ioprio(ioprio_value(BE, 0), 19),
            ioprio_value(BE, 0)
        );
    }

    #[test]
    fn the_best_of_a_group_is_the_one_served_first() {
        assert_eq!(
            ioprio_best(ioprio_value(IDLE, 0), ioprio_value(BE, 7)),
            ioprio_value(BE, 7)
        );
        assert_eq!(
            ioprio_best(ioprio_value(BE, 7), ioprio_value(RT, 7)),
            ioprio_value(RT, 7)
        );
        assert_eq!(
            ioprio_best(ioprio_value(BE, 2), ioprio_value(BE, 5)),
            ioprio_value(BE, 2)
        );
        // NONE reads as the best-effort default, so it loses to BE 2 and
        // beats BE 5 -- it is not the numerically smallest word.
        assert_eq!(ioprio_best(0, ioprio_value(BE, 5)), ioprio_value(BE, 4));
        assert_eq!(ioprio_best(0, ioprio_value(BE, 2)), ioprio_value(BE, 2));
    }

    #[test]
    fn the_who_flavours_are_offset_by_one_from_setpriority() {
        assert_eq!(ioprio_which(1), Ok(0));
        assert_eq!(ioprio_which(2), Ok(1));
        assert_eq!(ioprio_which(3), Ok(2));
        assert_eq!(ioprio_which(0), Err(LxError::EINVAL));
        assert_eq!(ioprio_which(4), Err(LxError::EINVAL));
    }
}

#[cfg(test)]
mod syslog_tests {
    //! `do_syslog` before it touches the log: who may ask what, and what a
    //! malformed ask is answered.

    use super::*;

    /// `check_syslog_permissions`: only `READ_ALL` and `SIZE_BUFFER` (what
    /// plain `dmesg` uses) are open to everyone; clearing, the console
    /// switches and the level need `CAP_SYSLOG`. They were all answered 0.
    #[test]
    fn everything_but_reading_the_whole_log_and_its_size_needs_cap_syslog() {
        assert_eq!(
            syslog_plan(SYSLOG_ACTION_READ_ALL, false, 100, false),
            Ok(SyslogPlan::Read(100))
        );
        assert_eq!(
            syslog_plan(SYSLOG_ACTION_SIZE_BUFFER, true, 0, false),
            Ok(SyslogPlan::BufferSize)
        );
        for action in [
            SYSLOG_ACTION_CLOSE,
            SYSLOG_ACTION_OPEN,
            SYSLOG_ACTION_READ,
            SYSLOG_ACTION_READ_CLEAR,
            SYSLOG_ACTION_CLEAR,
            SYSLOG_ACTION_CONSOLE_OFF,
            SYSLOG_ACTION_CONSOLE_ON,
            SYSLOG_ACTION_CONSOLE_LEVEL,
            SYSLOG_ACTION_SIZE_UNREAD,
        ] {
            assert_eq!(
                syslog_plan(action, false, 1, false),
                Err(LxError::EPERM),
                "action {}",
                action
            );
            assert!(
                syslog_plan(action, false, 1, true).is_ok(),
                "action {}",
                action
            );
        }
    }

    /// The permission check runs before the action is looked at: an unknown
    /// action is `EPERM` to an unprivileged caller and `EINVAL` to root, and
    /// never 0.
    #[test]
    fn an_unknown_action_is_refused_and_the_permission_check_comes_first() {
        for action in [11, 12, 100, -1, i32::MIN, i32::MAX] {
            assert_eq!(
                syslog_plan(action, false, 0, true),
                Err(LxError::EINVAL),
                "{}",
                action
            );
            assert_eq!(
                syslog_plan(action, false, 0, false),
                Err(LxError::EPERM),
                "{}",
                action
            );
        }
    }

    /// A read needs a buffer and a non-negative length, both `EINVAL` before
    /// anything is copied; a length of 0 is answered 0 without looking.
    #[test]
    fn a_read_needs_a_buffer_and_a_length_and_reads_nothing_for_zero() {
        for action in [
            SYSLOG_ACTION_READ,
            SYSLOG_ACTION_READ_ALL,
            SYSLOG_ACTION_READ_CLEAR,
        ] {
            assert_eq!(syslog_plan(action, true, 100, true), Err(LxError::EINVAL));
            assert_eq!(syslog_plan(action, false, -1, true), Err(LxError::EINVAL));
            assert_eq!(syslog_plan(action, true, -1, true), Err(LxError::EINVAL));
            assert_eq!(syslog_plan(action, false, 0, true), Ok(SyslogPlan::Nothing));
            assert_eq!(
                syslog_plan(action, false, 4096, true),
                Ok(SyslogPlan::Read(4096))
            );
        }
    }

    /// `SYSLOG_ACTION_CONSOLE_LEVEL` takes a level of 1 to 8 in `len`.
    #[test]
    fn the_console_level_is_one_to_eight() {
        for level in 1..=8 {
            assert_eq!(
                syslog_plan(SYSLOG_ACTION_CONSOLE_LEVEL, true, level, true),
                Ok(SyslogPlan::ConsoleLevel(level))
            );
        }
        for level in [0, 9, -1, 99, i32::MAX] {
            assert_eq!(
                syslog_plan(SYSLOG_ACTION_CONSOLE_LEVEL, true, level, true),
                Err(LxError::EINVAL),
                "{}",
                level
            );
        }
        assert_eq!(
            syslog_plan(SYSLOG_ACTION_SIZE_UNREAD, true, 0, true),
            Ok(SyslogPlan::Unread)
        );
    }
}

#[cfg(test)]
mod capability_tests {
    use super::*;

    #[test]
    fn known_versions_map_to_element_counts() {
        assert_eq!(cap_version_elems(LINUX_CAPABILITY_VERSION_1), Some(1));
        assert_eq!(cap_version_elems(LINUX_CAPABILITY_VERSION_2), Some(2));
        assert_eq!(cap_version_elems(LINUX_CAPABILITY_VERSION_3), Some(2));
    }

    #[test]
    fn unknown_versions_are_refused() {
        // 0 is what libcap sends to probe; garbage must also be refused.
        for v in [0u32, 1, 0x2008_0523, u32::MAX] {
            assert_eq!(cap_version_elems(v), None, "version {:#x}", v);
        }
    }

    const V1: u32 = LINUX_CAPABILITY_VERSION_1;
    const V3: u32 = LINUX_CAPABILITY_VERSION_3;

    #[test]
    fn a_capget_with_null_data_is_a_probe_that_always_answers_zero() {
        // libcap: `capget(&hdr, NULL)` with version 0 to learn the kernel's
        // version from the written-back header. The kernel answers 0 to a
        // null `dataptr` whatever the header held, even a negative pid.
        assert_eq!(capget_plan(0, 0, true), Ok(None));
        assert_eq!(capget_plan(V3, 0, true), Ok(None));
        assert_eq!(capget_plan(0, -1, true), Ok(None));
        assert_eq!(capget_plan(V3, -1, true), Ok(None));
    }

    #[test]
    fn a_capget_that_reads_needs_a_known_version_and_a_non_negative_pid() {
        assert_eq!(capget_plan(V1, 0, false), Ok(Some(1)));
        assert_eq!(capget_plan(V3, 42, false), Ok(Some(2)));
        // The version first, then the pid: `cap_validate_magic` runs before
        // the pid is even read.
        assert_eq!(capget_plan(0, 0, false), Err(LxError::EINVAL));
        assert_eq!(capget_plan(0, -1, false), Err(LxError::EINVAL));
        assert_eq!(capget_plan(V3, -1, false), Err(LxError::EINVAL));
        assert_eq!(capget_plan(V3, i32::MIN, false), Err(LxError::EINVAL));
    }

    #[test]
    fn capget_looks_up_any_pid_but_zero_and_its_own() {
        assert!(capget_names_the_caller(0, 7));
        assert!(capget_names_the_caller(7, 7));
        // Another process: `cap_get_target_pid` finds it (or ESRCH). It used
        // to be answered with the caller's own sets, whether it existed or not.
        assert!(!capget_names_the_caller(8, 7));
        assert!(!capget_names_the_caller(1, 7));
    }

    #[test]
    fn capset_may_only_affect_the_caller_and_says_eperm_to_everyone_else() {
        assert_eq!(capset_target(0, 7), Ok(()));
        assert_eq!(capset_target(7, 7), Ok(()));
        // Another pid, existing or not, was answered 0 before.
        assert_eq!(capset_target(8, 7), Err(LxError::EPERM));
        assert_eq!(capset_target(1, 7), Err(LxError::EPERM));
        // `SYSCALL_DEFINE2(capset)` has no `pid < 0` rule: -1 is EPERM like
        // any other pid that is not the caller, not capget's EINVAL.
        assert_eq!(capset_target(-1, 7), Err(LxError::EPERM));
        assert_eq!(capset_target(i32::MIN, 7), Err(LxError::EPERM));
    }

    #[test]
    fn the_sets_are_assembled_low_element_first_and_v1_leaves_the_top_half_zero() {
        let low = CapUserData {
            effective: 0x1,
            permitted: 0x3,
            inheritable: 0x7,
        };
        let high = CapUserData {
            effective: 0x10,
            permitted: 0x30,
            inheritable: 0x70,
        };
        assert_eq!(
            CapSets::from_user(&[low]),
            CapSets {
                effective: 0x1,
                permitted: 0x3,
                inheritable: 0x7
            }
        );
        assert_eq!(
            CapSets::from_user(&[low, high]),
            CapSets {
                effective: 0x10_0000_0001,
                permitted: 0x30_0000_0003,
                inheritable: 0x70_0000_0007
            }
        );
        assert_eq!(
            CapSets::from_user(&[]),
            CapSets {
                effective: 0,
                permitted: 0,
                inheritable: 0
            }
        );
    }

    #[test]
    fn a_bit_past_the_last_capability_is_dropped_before_the_verdict_sees_it() {
        // Linux 6.18: root's `capset` with bit 41 set in each set answers 0
        // (`mk_kernel_cap` keeps `CAP_VALID_MASK`), where the verdict alone
        // would call bit 41 a gain.
        let low = CapUserData {
            effective: 0,
            permitted: 0,
            inheritable: 0,
        };
        let past = CapUserData {
            effective: 1 << 9,
            permitted: 1 << 9,
            inheritable: 1 << 18,
        };
        assert_eq!(
            CapSets::from_user(&[low, past]),
            CapSets {
                effective: 0,
                permitted: 0,
                inheritable: 0
            }
        );
        let all = CapUserData {
            effective: u32::MAX,
            permitted: u32::MAX,
            inheritable: u32::MAX,
        };
        let sets = CapSets::from_user(&[all, all]);
        assert_eq!(
            (sets.effective, sets.permitted, sets.inheritable),
            (CAP_FULL_SET, CAP_FULL_SET, CAP_FULL_SET)
        );
    }

    /// What Linux 6.18 did with root's `capset`, in the order the probe ran
    /// it: CAP_CHOWN out of the effective set and back, then out of the
    /// permitted set for good.
    #[test]
    fn capset_keeps_what_it_allows_and_nothing_it_refuses() {
        const CHOWN: u64 = 1;
        let mut caps = Capabilities::ROOT;
        let drop_eff = sets(CAP_FULL_SET & !CHOWN, CAP_FULL_SET, 0);
        assert_eq!(capset_apply(&mut caps, &drop_eff), Ok(()));
        assert_eq!(caps.effective, CAP_FULL_SET & !CHOWN);
        assert_eq!(caps.permitted, CAP_FULL_SET);
        assert_eq!(
            capset_apply(&mut caps, &sets(CAP_FULL_SET, CAP_FULL_SET, 0)),
            Ok(())
        );
        assert_eq!(caps, Capabilities::ROOT);

        let gone = sets(CAP_FULL_SET & !CHOWN, CAP_FULL_SET & !CHOWN, 0);
        assert_eq!(capset_apply(&mut caps, &gone), Ok(()));
        let after = caps;
        // Effective back: EPERM; permitted back: EPERM; neither moves a bit.
        assert_eq!(
            capset_apply(&mut caps, &sets(CAP_FULL_SET, CAP_FULL_SET & !CHOWN, 0)),
            Err(LxError::EPERM)
        );
        assert_eq!(
            capset_apply(&mut caps, &sets(CAP_FULL_SET & !CHOWN, CAP_FULL_SET, 0)),
            Err(LxError::EPERM)
        );
        assert_eq!(caps, after);
        assert_eq!(
            caps.bounding, CAP_FULL_SET,
            "capset leaves the bounding set alone"
        );
    }

    /// `PR_CAPBSET_DROP(CAP_CHOWN)`, then `capset(FULL, FULL, CAP_CHOWN)`:
    /// EPERM on Linux 6.18, because the bounding set no longer has it and
    /// it was not inheritable before.
    #[test]
    fn capset_asks_the_process_s_own_bounding_set() {
        let mut caps = Capabilities {
            bounding: CAP_FULL_SET & !1,
            ..Capabilities::ROOT
        };
        assert_eq!(
            capset_apply(&mut caps, &sets(CAP_FULL_SET, CAP_FULL_SET, 1)),
            Err(LxError::EPERM)
        );
        assert_eq!(caps.inheritable, 0);
        assert_eq!(
            capset_apply(&mut caps, &sets(CAP_FULL_SET, CAP_FULL_SET, 2)),
            Ok(())
        );
        assert_eq!(caps.inheritable, 2);
    }

    #[test]
    fn capget_writes_each_of_the_three_sets_low_half_first() {
        let caps = Capabilities {
            effective: 0x1_0000_0002,
            permitted: 0x1ff_0000_0003,
            inheritable: 0x100_0000_0004,
            bounding: 0,
            ambient: 0,
        };
        let out = cap_user_data(&caps);
        assert_eq!(
            (out[0].effective, out[0].permitted, out[0].inheritable),
            (2, 3, 4)
        );
        assert_eq!(
            (out[1].effective, out[1].permitted, out[1].inheritable),
            (1, 0x1ff, 0x100)
        );
    }

    #[test]
    fn the_full_set_is_every_capability_up_to_cap_last_cap() {
        use linux_object::process::CAP_LAST_CAP;
        assert_eq!(CAP_FULL_SET.count_ones(), CAP_LAST_CAP + 1);
        assert_ne!(CAP_FULL_SET & (1 << CAP_LAST_CAP), 0);
        assert_eq!(CAP_FULL_SET & (1 << (CAP_LAST_CAP + 1)), 0);
    }

    fn sets(effective: u64, permitted: u64, inheritable: u64) -> CapSets {
        CapSets {
            effective,
            permitted,
            inheritable,
        }
    }

    #[test]
    fn a_process_may_drop_capabilities_but_never_gain_them() {
        let root = sets(CAP_FULL_SET, CAP_FULL_SET, 0);
        // Dropping to a subset, or to nothing, is what daemons do.
        assert_eq!(
            capset_sets_verdict(&root, CAP_FULL_SET, &sets(0x3, 0x3, 0)),
            Ok(())
        );
        assert_eq!(
            capset_sets_verdict(&root, CAP_FULL_SET, &sets(0, 0, 0)),
            Ok(())
        );
        assert_eq!(capset_sets_verdict(&root, CAP_FULL_SET, &root), Ok(()));
        // An unprivileged process holds nothing, so any bit is a gain: EPERM.
        // It used to be answered 0.
        let nobody = sets(0, 0, 0);
        assert_eq!(capset_sets_verdict(&nobody, CAP_FULL_SET, &nobody), Ok(()));
        assert_eq!(
            capset_sets_verdict(&nobody, CAP_FULL_SET, &sets(0, 0x1, 0)),
            Err(LxError::EPERM)
        );
        assert_eq!(
            capset_sets_verdict(&nobody, CAP_FULL_SET, &sets(0, 0, 0x1)),
            Err(LxError::EPERM)
        );
        // A permitted bit outside the old permitted set is a gain for root
        // too: bit 41 is above CAP_LAST_CAP and root does not hold it. The
        // syscall never hands the verdict one: `from_user` drops it.
        assert_eq!(
            capset_sets_verdict(&root, CAP_FULL_SET, &sets(0, 1 << 41, 0)),
            Err(LxError::EPERM)
        );
    }

    #[test]
    fn the_effective_set_must_fit_in_the_new_permitted_set() {
        let root = sets(CAP_FULL_SET, CAP_FULL_SET, 0);
        // Keep bit 0 permitted and make bit 1 effective: `cap_capset`'s
        // last test, against the NEW permitted set, not the old one.
        assert_eq!(
            capset_sets_verdict(&root, CAP_FULL_SET, &sets(0x2, 0x1, 0)),
            Err(LxError::EPERM)
        );
        assert_eq!(
            capset_sets_verdict(&root, CAP_FULL_SET, &sets(0x1, 0x1, 0)),
            Ok(())
        );
    }

    #[test]
    fn the_inheritable_set_is_bounded_by_what_is_held_and_by_the_bounding_set() {
        let held = sets(0x7, 0x7, 0x8);
        // Old inheritable | old permitted = 0xf; bit 4 is in neither.
        assert_eq!(
            capset_sets_verdict(&held, CAP_FULL_SET, &sets(0, 0x7, 0xf)),
            Ok(())
        );
        assert_eq!(
            capset_sets_verdict(&held, CAP_FULL_SET, &sets(0, 0x7, 0x10)),
            Err(LxError::EPERM)
        );
        // Bit 2 is permitted but outside a bounding set of {0, 1, 3}: no new
        // inheritable capability outside the bounding set.
        assert_eq!(
            capset_sets_verdict(&held, 0xb, &sets(0, 0x7, 0x4)),
            Err(LxError::EPERM)
        );
        // ...unless it was inheritable already (old inheritable | bset).
        assert_eq!(capset_sets_verdict(&held, 0x7, &sets(0, 0x7, 0x8)), Ok(()));
    }

    /// What Linux 6.18 did with root that had `CAP_NET_ADMIN` (bit 12) out
    /// of its effective and permitted sets: with `CAP_SETPCAP` effective it
    /// may still make bit 12 inheritable; with `CAP_SETPCAP` out of its
    /// effective set (but still permitted) the same request is `EPERM`.
    #[test]
    fn setpcap_lets_the_inheritable_set_go_past_what_is_held() {
        const NET_ADMIN: u64 = 1 << 12;
        const SETPCAP: u64 = 1 << CAP_SETPCAP;
        let without = CAP_FULL_SET & !NET_ADMIN;
        let held = sets(without, without, 0);
        assert_eq!(
            capset_sets_verdict(&held, CAP_FULL_SET, &sets(without, without, NET_ADMIN)),
            Ok(())
        );
        let unable = sets(without & !SETPCAP, without, 0);
        assert_eq!(
            capset_sets_verdict(
                &unable,
                CAP_FULL_SET,
                &sets(without & !SETPCAP, without, NET_ADMIN)
            ),
            Err(LxError::EPERM)
        );
        // The bounding set still has the last word: `CAP_SETPCAP` lifts
        // only the first of the two inheritable tests.
        assert_eq!(
            capset_sets_verdict(
                &held,
                CAP_FULL_SET & !NET_ADMIN,
                &sets(without, without, NET_ADMIN)
            ),
            Err(LxError::EPERM)
        );
        // And it lifts nothing about the permitted set.
        assert_eq!(
            capset_sets_verdict(&held, CAP_FULL_SET, &sets(without, CAP_FULL_SET, 0)),
            Err(LxError::EPERM)
        );
    }
}

/// sysinfo() return information sturct
#[repr(C)]
#[derive(Debug, Default)]
pub struct SysInfo {
    /// Seconds since boot
    uptime: u64,
    /// 1, 5, and 15 minute load averages
    loads: [u64; 3],
    /// Total usable main memory size
    totalram: u64,
    /// Available memory size
    freeram: u64,
    /// Amount of shared memory
    sharedram: u64,
    /// Memory used by buffers
    bufferram: u64,
    /// Total swa Total swap space sizep space size
    totalswap: u64,
    /// swap space still available
    freeswap: u64,
    /// Number of current processes
    procs: u16,
    /// The uapi `pad` and the alignment hole before `totalhigh`, spelt out
    /// so they are zeros and not whatever the kernel stack held: Rust leaves
    /// implicit padding undefined, and the whole struct is copied out.
    _pad: [u8; 6],
    /// Total high memory size
    totalhigh: u64,
    /// Available high memory size
    freehigh: u64,
    /// Memory unit size in bytes
    mem_unit: u32,
    /// The uapi `_f` tail (0 bytes on LP64) and the struct's trailing
    /// alignment, zeroed for the same reason as `_pad`.
    _f: [u8; 4],
}

#[cfg(test)]
mod futex_op_tests {
    use super::*;

    /// `FUTEX_CLOCK_REALTIME` picks the clock an ABSOLUTE timeout is read on,
    /// so only the commands that take one may carry it; on the rest Linux
    /// answers `ENOSYS`, and it used to be ignored here.
    #[test]
    fn clock_realtime_is_only_for_the_commands_with_an_absolute_timeout() {
        for cmd in [FUTEX_WAIT_BITSET, FUTEX_LOCK_PI2] {
            assert_eq!(
                futex_op_check(cmd | FUTEX_CLOCK_REALTIME | FUTEX_PRIVATE_FLAG, 1),
                Ok(cmd),
                "cmd {cmd} takes an absolute timeout and so takes the flag"
            );
        }
        for cmd in [
            FUTEX_WAIT,
            FUTEX_WAKE,
            FUTEX_REQUEUE,
            FUTEX_CMP_REQUEUE,
            FUTEX_LOCK_PI,
            FUTEX_UNLOCK_PI,
            FUTEX_TRYLOCK_PI,
            FUTEX_WAKE_BITSET,
        ] {
            assert_eq!(
                futex_op_check(cmd | FUTEX_CLOCK_REALTIME, 1),
                Err(LxError::ENOSYS),
                "cmd {cmd} has no clock to select"
            );
            assert_eq!(
                futex_op_check(cmd, 1),
                Ok(cmd),
                "cmd {cmd} without the flag"
            );
        }
    }

    /// A command Linux does not have, and the requeue-PI pair this kernel
    /// does not implement, are `ENOSYS` from `op` alone: the address is not
    /// looked at, so it cannot turn the answer into `EFAULT` or `EINVAL`.
    #[test]
    fn an_unknown_command_is_enosys_before_the_word_is_read() {
        // 0x11 is FUTEX_WAKE with a bit above the highest command set: a
        // command read from its low bits alone would take it for a wake.
        // 5 (FUTEX_WAKE_OP) is served now; 2 is FUTEX_FD, gone from Linux.
        for cmd in [
            2,
            14,
            15,
            0x11,
            0x7f,
            FUTEX_WAIT_REQUEUE_PI,
            FUTEX_CMP_REQUEUE_PI,
        ] {
            assert_eq!(futex_op_check(cmd, 1), Err(LxError::ENOSYS), "cmd {cmd}");
            assert_eq!(
                futex_op_check(cmd | FUTEX_PRIVATE_FLAG, 1),
                Err(LxError::ENOSYS),
                "cmd {cmd}, private"
            );
        }
        // `FUTEX_CLOCK_REALTIME` on the requeue-PI wait is a legal `op`; the
        // answer is still ENOSYS, for the command this time.
        assert_eq!(
            futex_op_check(FUTEX_WAIT_REQUEUE_PI | FUTEX_CLOCK_REALTIME, 1),
            Err(LxError::ENOSYS)
        );
    }

    /// The bitset is `val3` on the `_BITSET` commands and nothing else: empty
    /// there is `EINVAL`, and a plain `FUTEX_WAIT`/`FUTEX_WAKE` ignores
    /// whatever `val3` holds (glibc passes garbage in it for those).
    #[test]
    fn an_empty_bitset_is_einval_only_where_the_bitset_is_read() {
        for cmd in [FUTEX_WAIT_BITSET, FUTEX_WAKE_BITSET] {
            assert_eq!(futex_op_check(cmd, 0), Err(LxError::EINVAL), "cmd {cmd}");
            assert_eq!(
                futex_op_check(cmd | FUTEX_PRIVATE_FLAG, 0),
                Err(LxError::EINVAL),
                "cmd {cmd}, private"
            );
            assert_eq!(futex_op_check(cmd, u32::MAX), Ok(cmd), "match-any");
            assert_eq!(futex_op_check(cmd, 0x4), Ok(cmd), "one bit is a bitset");
        }
        for cmd in [FUTEX_WAIT, FUTEX_WAKE, FUTEX_LOCK_PI] {
            assert_eq!(
                futex_op_check(cmd, 0),
                Ok(cmd),
                "cmd {cmd} does not read val3"
            );
        }
    }

    /// The command is `op` minus the two flag bits, read as a whole: a
    /// bit-by-bit reading would take `FUTEX_WAIT_BITSET` (9 = 8|1) for
    /// `FUTEX_WAKE` (1). Pins the uapi numbers while it is at it.
    #[test]
    fn the_command_is_the_op_minus_its_two_flags() {
        assert_eq!((FUTEX_WAIT_BITSET, FUTEX_WAKE_BITSET), (9, 10));
        assert_eq!((FUTEX_PRIVATE_FLAG, FUTEX_CLOCK_REALTIME), (0x80, 0x100));
        assert_eq!(
            futex_op_check(
                FUTEX_WAIT_BITSET | FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME,
                1
            ),
            Ok(FUTEX_WAIT_BITSET)
        );
        assert_eq!(
            futex_op_check(FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 0),
            Ok(FUTEX_WAKE)
        );
    }
}

/// The `machine` field of `uname(2)` for the target this kernel was built for.
///
/// Takes the three `cfg!` answers instead of asking for them, because a chain
/// of `cfg!` written inline only ever *evaluates* the arm of the machine
/// running the tests: the aarch64 and riscv64 strings were unreachable from
/// any test in the tree, and a typo in one of them is not a cosmetic bug.
/// `uname -m` is what glibc, the Go runtime and every `configure` script read
/// to pick their code paths, so a wrong answer is a userland that will not
/// start, on a board that cannot be tested from here.
const fn uname_machine(x86_64: bool, aarch64: bool, riscv64: bool) -> &'static str {
    if x86_64 {
        "x86_64"
    } else if aarch64 {
        "aarch64"
    } else if riscv64 {
        "riscv64"
    } else {
        "unknown"
    }
}

/// The `machine` a process in persona `persona` is told it runs on:
/// Linux's `override_architecture`, which is the second half of
/// `sys_newuname` and the reason `linux32 uname -m` says `i686`.
///
/// Measured on this container's Linux rather than read off the man page,
/// because the man page does not say which bits are compared:
///
/// | persona | `uname -m` |
/// |---|---|
/// | `0` | `x86_64` |
/// | `PER_LINUX32` | **`i686`** |
/// | `PER_LINUX32 \| UNAME26` | **`i686`** |
/// | `PER_LINUX32 \| ADDR_LIMIT_3GB` | **`i686`** |
///
/// So the domain is the low byte and nothing else, and the test is an
/// EQUALITY: `PER_LINUX` with a flag on is not `PER_LINUX32`, and
/// `PER_LINUX32` with a flag on still is.
///
/// Only `x86_64` is renamed. Linux guards the rewrite with
/// `strncmp(name->machine, "x86_64", 6)`, so an aarch64 or riscv64 kernel in
/// this persona reports its own name --- there is no 32-bit x86 to pretend to
/// be. Note that this is the ONLY route to `i686`: a 32-bit ELF does not get
/// the persona by being loaded (Linux's `set_personality_ia32` does not touch
/// `PER_MASK`), which is exactly why `linux32` exists as a command.
fn machine_for(persona: u32, machine: &'static str) -> &'static str {
    if persona & PER_MASK == PER_LINUX32 && machine == "x86_64" {
        "i686"
    } else {
        machine
    }
}

/// The `release` a process in persona `persona` is told it runs, for the one
/// persona that changes it: Linux's `override_release`, which `UNAME26`
/// turns on and `setarch --uname-2.6` is the front end for. Build scripts
/// older than the 3.0 renumbering parse the release and refuse a leading `3`
/// or more, and this is the escape hatch Linux gave them.
///
/// The shape is Linux's, to the character: `2.6.<patchlevel + 60>` followed by
/// whatever of the real release is not part of its leading numeric triple.
/// Measured here, where the release is `6.18.44-fc-v233`:
///
/// ```text
///     uname -r                 6.18.44-fc-v233
///     personality(UNAME26)     2.6.78-fc-v233
/// ```
///
/// `78` is `18 + 60`: the PATCHLEVEL, the middle number, which is what
/// `(LINUX_VERSION_CODE >> 8) & 0xff` picks out. The tail is found by Linux's
/// own scan --- walk while the characters are digits or dots and stop at the
/// third dot or at the first character that is neither --- so a release with
/// no tail gets none.
fn release_for(persona: u32, release: &str) -> alloc::string::String {
    use alloc::string::ToString;
    if persona & UNAME26 == 0 {
        return release.to_string();
    }
    // Linux's scan, which decides both where the triple ends and what of it
    // is a number: it stops at the third dot or at the first character that
    // is neither a digit nor a dot.
    let mut dots = 0usize;
    let mut end = release.len();
    for (at, c) in release.char_indices() {
        if c == '.' {
            dots += 1;
            if dots >= 3 {
                end = at;
                break;
            }
        } else if !c.is_ascii_digit() {
            end = at;
            break;
        }
    }
    // The middle component of the triple is the patchlevel. A release with no
    // second component has a patchlevel of 0, as a version code built from it
    // would.
    let patchlevel = release[..end]
        .split('.')
        .nth(1)
        .and_then(|n| n.parse::<u32>().ok())
        .unwrap_or(0);
    // `& 0xff` is not decoration: `LINUX_VERSION_CODE` gives the field eight
    // bits, so a patchlevel of 200 wraps there too rather than overflowing.
    alloc::format!("2.6.{}{}", (patchlevel & 0xff) + 60, &release[end..])
}

#[cfg(test)]
mod persona_rewrite_tests {
    use super::{machine_for, release_for, PER_LINUX32, PER_MASK, UNAME26};

    /// The persona words, from `<linux/personality.h>`. Asserted rather than
    /// reused so that a constant that drifted is caught here: userspace sends
    /// these numbers, and a kernel comparing a drifted constant against
    /// itself would notice nothing.
    #[test]
    fn the_persona_words_are_the_ones_in_the_header() {
        assert_eq!(PER_LINUX32, 0x0008);
        assert_eq!(UNAME26, 0x0020_0000);
        assert_eq!(PER_MASK, 0x00ff);
    }

    /// **The measurement, reproduced byte for byte.** On this container's
    /// Linux --- release `6.18.44-fc-v233` --- a `personality(UNAME26)`
    /// followed by `uname` answers `2.6.78-fc-v233`, and `78` is the
    /// PATCHLEVEL `18` plus 60.
    ///
    /// This is the one test that would catch taking the first number of the
    /// triple instead of the second (`2.6.66`), or the third (`2.6.104`), or
    /// dropping the tail.
    #[test]
    fn the_release_a_uname26_process_reads_is_the_one_linux_answered() {
        assert_eq!(
            release_for(UNAME26, "6.18.44-fc-v233"),
            "2.6.78-fc-v233",
            "the rewrite no longer reproduces the measurement"
        );
    }

    /// A release with nothing after its triple gets nothing after the
    /// rewrite, which is this kernel's own case (`OS_RELEASE` is `0.7.0`).
    #[test]
    fn a_release_with_no_tail_keeps_none() {
        assert_eq!(release_for(UNAME26, "0.7.0"), "2.6.67");
        assert_eq!(release_for(UNAME26, "0.7.0-libos"), "2.6.67-libos");
    }

    /// Where the tail starts is Linux's scan, not a split on `-`: it stops at
    /// the THIRD dot or at the first character that is neither a digit nor a
    /// dot. So a fourth component is tail, dot and all.
    #[test]
    fn the_tail_is_whatever_is_not_part_of_the_leading_triple() {
        assert_eq!(release_for(UNAME26, "1.2.3.4"), "2.6.62.4");
        assert_eq!(release_for(UNAME26, "1.2.3rc1"), "2.6.62rc1");
        // No second component at all: a patchlevel of 0, as a version code
        // built from this release would have.
        assert_eq!(release_for(UNAME26, "5"), "2.6.60");
    }

    /// And without the persona the release is handed back untouched. The
    /// guard is the whole reason `uname` does not lie to everyone.
    #[test]
    fn a_process_without_uname26_reads_the_real_release() {
        assert_eq!(release_for(0, "6.18.44-fc-v233"), "6.18.44-fc-v233");
        assert_eq!(release_for(PER_LINUX32, "0.7.0"), "0.7.0");
    }

    /// Only `x86_64` is renamed, and only for this domain.
    #[test]
    fn only_x86_64_becomes_i686_and_only_in_the_32_bit_domain() {
        assert_eq!(machine_for(PER_LINUX32, "x86_64"), "i686");
        assert_eq!(machine_for(0, "x86_64"), "x86_64");
        assert_eq!(machine_for(PER_LINUX32, "aarch64"), "aarch64");
        assert_eq!(machine_for(PER_LINUX32, "riscv64"), "riscv64");
        // The two measured levers, as pure calls: the domain is the low byte
        // and is compared whole.
        assert_eq!(machine_for(0x18, "x86_64"), "x86_64");
        assert_eq!(machine_for(0x108, "x86_64"), "i686");
    }
}

#[cfg(test)]
mod uname_machine_tests {
    use super::uname_machine;

    /// The three answers, including the two no test in the tree could reach
    /// while the chain was written inline: a host build only ever evaluates
    /// its own arm.
    #[test]
    fn every_architecture_this_kernel_builds_for_gets_the_name_linux_uses() {
        assert_eq!(uname_machine(true, false, false), "x86_64");
        assert_eq!(uname_machine(false, true, false), "aarch64");
        assert_eq!(uname_machine(false, false, true), "riscv64");
    }

    /// A fourth target added to the tree without a line here must say so,
    /// rather than inherit whichever name happened to be last.
    #[test]
    fn an_architecture_with_no_name_here_says_unknown() {
        assert_eq!(uname_machine(false, false, false), "unknown");
    }

    /// The order is a fallback chain, so it has to be read in order. Exactly
    /// one flag is true in a real build; this pins what the chain does if that
    /// ever stops holding, instead of leaving it to whoever edits it next.
    #[test]
    fn the_first_flag_that_is_set_is_the_one_that_answers() {
        assert_eq!(uname_machine(true, true, true), "x86_64");
        assert_eq!(uname_machine(false, true, true), "aarch64");
    }

    /// And that this build is one the chain has a name for. `sys_uname` calls
    /// it with exactly these three flags, so a fourth target added to the tree
    /// without a line above makes this fail here rather than making glibc fail
    /// on the board.
    #[test]
    fn the_target_this_kernel_is_being_built_for_has_a_name_in_the_chain() {
        let flags = [
            cfg!(target_arch = "x86_64"),
            cfg!(target_arch = "aarch64"),
            cfg!(target_arch = "riscv64"),
        ];
        assert_eq!(
            flags.iter().filter(|f| **f).count(),
            1,
            "un build es de exactamente una arquitectura"
        );
        assert_ne!(
            uname_machine(flags[0], flags[1], flags[2]),
            "unknown",
            "esta arquitectura no tiene linea en la cadena: uname -m diria \
             «unknown» y glibc y Go no arrancarian"
        );
    }
}

#[cfg(test)]
mod futex_deadline_tests {
    use super::{futex_deadline, NO_FUTEX_DEADLINE};
    use core::time::Duration;

    /// A timed `FUTEX_WAIT_BITSET` on `CLOCK_MONOTONIC` from a process whose
    /// time namespace moves that clock waits what is left of the deadline on
    /// ITS clock, not the namespace's offset more or less. Found because a
    /// Rust program in a container (`std`'s timed waits are exactly this) slept
    /// 1000 s for a 10 ms `Condvar::wait_timeout`.
    #[test]
    fn an_absolute_monotonic_wait_in_a_time_namespace_waits_what_is_left_on_its_clock() {
        use linux_object::process::time_ns::{TimeNamespace, TimensClock};
        use linux_object::process::UserNamespace;
        let host_now = Duration::from_secs(50);
        for offset_secs in [1000i64, -20] {
            let ns = TimeNamespace::new_from(&TimeNamespace::initial(), UserNamespace::initial());
            ns.set_offsets(&[(TimensClock::Monotonic, offset_secs, 0)], host_now, true)
                .unwrap();
            let own_now = super::futex_clock_now(false, &ns, host_now);
            // What `clock_gettime(CLOCK_MONOTONIC)` shows the caller.
            let expected = if offset_secs >= 0 {
                host_now + Duration::from_secs(offset_secs as u64)
            } else {
                host_now - Duration::from_secs(offset_secs.unsigned_abs())
            };
            assert_eq!(own_now, expected, "offset {offset_secs} s");
            // What the caller computed: 10 ms from now, on its own clock.
            let timeout = own_now + Duration::from_millis(10);
            let deadline = futex_deadline(host_now, Some(timeout), Some(own_now));
            assert_eq!(
                deadline,
                host_now + Duration::from_millis(10),
                "offset {offset_secs} s: the wait must end 10 ms from now on the machine's clock"
            );
        }
        // Outside any namespace it is the machine's clock.
        let own = super::futex_clock_now(false, &TimeNamespace::initial(), host_now);
        assert_eq!(own, host_now);
    }

    /// The monotonic clock at the moment `sys_futex` computes a deadline.
    /// Anything but zero, so a deadline that forgot to start from *now* is
    /// visibly different from one that did.
    fn kernel_now() -> Duration {
        Duration::new(1_234, 500_000_000)
    }

    /// A `futex` wait with a null `timespec` blocks indefinitely, and that
    /// must be expressed as a deadline that never fires -- NOT as "no
    /// deadline", which is the shape that lets a caller skip
    /// `Thread::blocking_run`.
    ///
    /// The distinction is not cosmetic. Without `blocking_run` the thread
    /// registers no killer with `Thread::kill`, never enters `BlockedFutex`,
    /// and waits on a `FutexFuture` that has no timer and no signal check --
    /// so a plain contended `pthread_mutex_lock` becomes a wait nothing in
    /// the kernel can end but a matching `FUTEX_WAKE`.
    #[test]
    fn no_timeout_is_a_deadline_that_never_fires() {
        assert_eq!(
            futex_deadline(kernel_now(), None, None),
            NO_FUTEX_DEADLINE,
            "a relative wait with no timeout must still get a deadline"
        );
        assert_eq!(
            futex_deadline(kernel_now(), None, Some(Duration::from_secs(9_999))),
            NO_FUTEX_DEADLINE,
            "an absolute wait with a null timespec ignores the clock too"
        );
    }

    /// Pinned against literals, not against `NO_FUTEX_DEADLINE` itself: the
    /// point of the constant is that it is far enough out that a kernel that
    /// boots today never reaches it. `u64::MAX` nanoseconds is ~584 years of
    /// uptime, and this is the same value `Thread::handle_exception` already
    /// uses for a blocked-on-exception thread.
    #[test]
    fn the_never_deadline_is_centuries_away() {
        assert_eq!(NO_FUTEX_DEADLINE.as_nanos(), u64::MAX as u128);
        assert!(
            NO_FUTEX_DEADLINE.as_secs() > 500 * 365 * 24 * 3600,
            "a 'never' deadline that can be reached is a timeout: {:?}",
            NO_FUTEX_DEADLINE
        );
    }

    /// Plain `FUTEX_WAIT` takes a RELATIVE timeout, counted from now.
    #[test]
    fn a_relative_timeout_counts_from_now() {
        assert_eq!(
            futex_deadline(kernel_now(), Some(Duration::from_millis(250)), None),
            kernel_now() + Duration::from_millis(250)
        );
    }

    /// `FUTEX_WAIT_BITSET` and the PI locks take an ABSOLUTE deadline on the
    /// clock they selected, while the kernel sleeps on the monotonic one.
    /// Only what is LEFT of it carries over.
    #[test]
    fn an_absolute_deadline_carries_over_what_is_left_of_it() {
        // The caller asked for 09:00:03 on a clock that reads 09:00:01, so
        // there are two seconds left however far that clock is from the
        // kernel's own.
        let clock_now = Duration::from_secs(1_600_000_001);
        let absolute = Duration::from_secs(1_600_000_003);
        assert_eq!(
            futex_deadline(kernel_now(), Some(absolute), Some(clock_now)),
            kernel_now() + Duration::from_secs(2),
            "an absolute deadline must not be used as a monotonic one"
        );
    }

    /// The realtime and monotonic clocks read wildly different numbers (one
    /// is seconds since 1970, the other since boot), so reading the wrong one
    /// for an absolute deadline is the difference between "in 2 seconds" and
    /// "in fifty years". Both must give the same remaining time.
    #[test]
    fn the_clock_the_deadline_is_on_is_the_clock_it_is_measured_against() {
        let left = Duration::from_secs(2);
        let realtime = futex_deadline(
            kernel_now(),
            Some(Duration::from_secs(1_600_000_000) + left),
            Some(Duration::from_secs(1_600_000_000)),
        );
        let monotonic = futex_deadline(
            kernel_now(),
            Some(Duration::from_secs(42) + left),
            Some(Duration::from_secs(42)),
        );
        assert_eq!(realtime, monotonic);
        assert_eq!(realtime, kernel_now() + left);
    }

    /// An absolute deadline already in the past is not an error and not a
    /// wait: Linux answers `ETIMEDOUT` straight away, which here is a
    /// deadline of "now" that `blocking_run`'s `sleep_until` has already
    /// passed. It must saturate rather than underflow.
    #[test]
    fn an_absolute_deadline_already_past_times_out_at_once() {
        let clock_now = Duration::from_secs(1_600_000_010);
        let absolute = Duration::from_secs(1_600_000_000);
        assert_eq!(
            futex_deadline(kernel_now(), Some(absolute), Some(clock_now)),
            kernel_now(),
            "a deadline ten seconds in the past must expire now, not wrap"
        );
    }

    /// The timeout comes from userspace, and `Duration + Duration` PANICS on
    /// overflow -- in the kernel, from an unprivileged `futex` call. Both
    /// paths saturate.
    #[test]
    fn an_absurd_timeout_saturates_instead_of_panicking() {
        let huge = Duration::new(u64::MAX, 999_999_999);
        assert_eq!(
            futex_deadline(kernel_now(), Some(huge), None),
            Duration::MAX
        );
        assert_eq!(
            futex_deadline(kernel_now(), Some(huge), Some(Duration::ZERO)),
            Duration::MAX
        );
    }

    /// A deadline already reached and a deadline that never fires are the two
    /// ends of the range, and nothing in between may collapse onto either.
    #[test]
    fn a_finite_timeout_is_never_the_never_deadline() {
        for timeout in [
            Duration::ZERO,
            Duration::from_nanos(1),
            Duration::from_secs(60),
            Duration::from_secs(365 * 24 * 3600),
        ] {
            let deadline = futex_deadline(kernel_now(), Some(timeout), None);
            assert_ne!(
                deadline, NO_FUTEX_DEADLINE,
                "a {:?} timeout must stay a timeout",
                timeout
            );
            assert_eq!(deadline, kernel_now() + timeout);
        }
    }
}

/// `getrandom(2)` flags (`include/uapi/linux/random.h`).
const GRND_NONBLOCK: u32 = 0x0001;
const GRND_RANDOM: u32 = 0x0002;
const GRND_INSECURE: u32 = 0x0004;

/// How many bytes a `getrandom(len, flags)` will deliver, or `EINVAL` when
/// `flags` is not a word `getrandom(2)` defines.
///
/// The `flags` argument used to be read by nobody: every bit of it, including
/// the ones `getrandom` will never define, came back as a successful draw.
/// That is the wrong answer to a feature probe -- `GRND_INSECURE` arrived in
/// Linux 5.6, and the way a program finds out whether it has it is by asking
/// and reading the errno.
///
/// The cap is Linux's own (`if (len > INT_MAX) len = INT_MAX;`): the count is
/// handed back through the syscall's signed return value, and a request past
/// `INT_MAX` is answered with a short draw rather than a number the caller
/// cannot use.
pub(crate) fn getrandom_args(len: usize, flags: u32) -> Result<usize, LxError> {
    if flags & !(GRND_NONBLOCK | GRND_RANDOM | GRND_INSECURE) != 0 {
        return Err(LxError::EINVAL);
    }
    // "Requesting insecure and blocking randomness at the same time makes no
    // sense" (`drivers/char/random.c`). `GRND_NONBLOCK` beside `GRND_INSECURE`
    // does make sense and is accepted.
    if flags & (GRND_INSECURE | GRND_RANDOM) == GRND_INSECURE | GRND_RANDOM {
        return Err(LxError::EINVAL);
    }
    Ok(len.min(i32::MAX as usize))
}

#[cfg(test)]
mod getrandom_tests {
    use super::*;

    #[test]
    fn the_three_flags_getrandom_defines_come_through() {
        for flags in [
            0,
            GRND_NONBLOCK,
            GRND_RANDOM,
            GRND_INSECURE,
            GRND_NONBLOCK | GRND_RANDOM,
            GRND_NONBLOCK | GRND_INSECURE,
        ] {
            assert_eq!(getrandom_args(32, flags), Ok(32), "{flags:#x}");
        }
    }

    #[test]
    fn asking_for_insecure_and_blocking_randomness_at_once_makes_no_sense() {
        assert_eq!(
            getrandom_args(32, GRND_INSECURE | GRND_RANDOM),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            getrandom_args(32, GRND_INSECURE | GRND_RANDOM | GRND_NONBLOCK),
            Err(LxError::EINVAL)
        );
    }

    #[test]
    fn a_bit_getrandom_does_not_define_is_refused() {
        for flags in [0x8, 0x10, 1 << 31, u32::MAX] {
            assert_eq!(
                getrandom_args(32, flags),
                Err(LxError::EINVAL),
                "{flags:#x}"
            );
        }
    }

    #[test]
    fn a_request_larger_than_a_signed_int_is_cut_down_to_one() {
        assert_eq!(getrandom_args(i32::MAX as usize, 0), Ok(i32::MAX as usize));
        assert_eq!(
            getrandom_args(i32::MAX as usize + 1, 0),
            Ok(i32::MAX as usize)
        );
        assert_eq!(getrandom_args(usize::MAX, 0), Ok(i32::MAX as usize));
        // The cap is a cap, not a rounding: a short request is untouched.
        assert_eq!(getrandom_args(0, 0), Ok(0));
        assert_eq!(getrandom_args(1, 0), Ok(1));
    }
}

#[cfg(test)]
mod benches {
    //! `futex`, `capget`/`capset`, `syslog`, the `ioprio` pair and the
    //! remaining odds: the calls that live in no family of their own.
    //!
    //! `futex_op_check` is the one worth reading. It runs on every
    //! `pthread_mutex_lock` that contends and every `pthread_cond_wait`, and
    //! the futex path is the one place in the kernel where a few nanoseconds
    //! are a visible share of the call: `FUTEX_WAKE` with no waiters is
    //! ~330 ns from userspace and 11 ns of futex code, so anything the
    //! syscall adds before the futex is a measurable part of the rest.
    //!
    //! Every row black-boxes its inputs. Two cycles (~0.6 ns) is `b.iter`'s
    //! own loop; a row there with an opaque input is a real compare and
    //! branch, with a constant input it is a call that was folded away.

    use super::*;
    use test::{black_box, Bencher};

    /// `FUTEX_WAIT | FUTEX_PRIVATE_FLAG`, which is what glibc sends for a
    /// contended process-private mutex: every one of them goes through here.
    #[bench]
    fn futex_op_of_a_private_wait(b: &mut Bencher) {
        let op = FUTEX_WAIT | FUTEX_PRIVATE_FLAG;
        b.iter(|| black_box(futex_op_check(black_box(op), black_box(0))));
    }

    /// `FUTEX_WAKE | FUTEX_PRIVATE_FLAG`: the unlock side.
    #[bench]
    fn futex_op_of_a_private_wake(b: &mut Bencher) {
        let op = FUTEX_WAKE | FUTEX_PRIVATE_FLAG;
        b.iter(|| black_box(futex_op_check(black_box(op), black_box(0))));
    }

    /// `FUTEX_WAIT_BITSET`, which carries a mask that must not be empty --
    /// the one arm where `val3` is read.
    #[bench]
    fn futex_op_of_a_bitset_wait(b: &mut Bencher) {
        let op = FUTEX_WAIT_BITSET | FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME;
        b.iter(|| black_box(futex_op_check(black_box(op), black_box(u32::MAX))));
    }

    /// An operation this kernel does not implement: `ENOSYS`, which is what
    /// makes glibc fall back instead of hanging.
    #[bench]
    fn futex_op_unimplemented(b: &mut Bencher) {
        b.iter(|| {
            black_box(futex_op_check(
                black_box(FUTEX_WAIT_REQUEUE_PI),
                black_box(0),
            ))
        });
    }

    /// A relative `FUTEX_WAIT` timeout, turned into a monotonic deadline.
    #[bench]
    fn futex_relative_deadline(b: &mut Bencher) {
        let now = Duration::from_secs(1000);
        let timeout = Duration::from_millis(50);
        b.iter(|| {
            black_box(futex_deadline(
                black_box(now),
                black_box(Some(timeout)),
                black_box(None),
            ))
        });
    }

    /// The untimed wait, whose deadline has to be a real one that never
    /// fires rather than no deadline at all -- which is the difference
    /// between an interruptible park and a wedged process.
    #[bench]
    fn futex_untimed_deadline(b: &mut Bencher) {
        let now = Duration::from_secs(1000);
        b.iter(|| {
            black_box(futex_deadline(
                black_box(now),
                black_box(None),
                black_box(None),
            ))
        });
    }

    /// `capget(&hdr, NULL)` with an unknown version: libcap's probe for the
    /// kernel's capability version, which must be 0 and not `EINVAL`.
    #[bench]
    fn capget_version_probe(b: &mut Bencher) {
        b.iter(|| black_box(capget_plan(black_box(0), black_box(0), black_box(true))));
    }

    /// A real `capget` of the caller's own capabilities.
    #[bench]
    fn capget_of_the_caller(b: &mut Bencher) {
        b.iter(|| {
            black_box((
                capget_plan(
                    black_box(LINUX_CAPABILITY_VERSION_3),
                    black_box(0),
                    black_box(false),
                ),
                capget_names_the_caller(black_box(0), black_box(4242)),
            ))
        });
    }

    /// `capset`'s verdict: whether the three sets asked for are reachable
    /// from the ones held, against the bounding set.
    #[bench]
    fn capset_verdict(b: &mut Bencher) {
        let old = CapSets {
            effective: CAP_FULL_SET,
            permitted: CAP_FULL_SET,
            inheritable: 0,
        };
        let new = CapSets {
            effective: 0,
            permitted: CAP_FULL_SET,
            inheritable: 0,
        };
        b.iter(|| {
            black_box(capset_sets_verdict(
                black_box(&old),
                black_box(CAP_FULL_SET),
                black_box(&new),
            ))
        });
    }

    /// `syslog(SYSLOG_ACTION_READ_ALL, buf, len)`: what `dmesg` sends, and
    /// the one action an unprivileged caller may make.
    #[bench]
    fn syslog_read_all_plan(b: &mut Bencher) {
        b.iter(|| {
            black_box(syslog_plan(
                black_box(SYSLOG_ACTION_READ_ALL),
                black_box(false),
                black_box(4096),
                black_box(false),
            ))
        });
    }

    /// `ioprio_get`/`ioprio_set`: the class and level out of the word, the
    /// `which` argument, and the verdict on a value a caller asked for.
    #[bench]
    fn ioprio_decode_and_verdict(b: &mut Bencher) {
        b.iter(|| {
            black_box((
                ioprio_class_and_level(black_box(2 << 13 | 4)),
                ioprio_which(black_box(1)),
                ioprio_set_verdict(black_box(2 << 13 | 4), black_box(false)),
            ))
        });
    }

    /// The priority a thread actually runs at: what was set, or what its
    /// nice value implies when nothing was.
    #[bench]
    fn ioprio_effective_value(b: &mut Bencher) {
        b.iter(|| {
            black_box((
                nice_ioprio(black_box(-5)),
                effective_ioprio(black_box(0), black_box(-5)),
                ioprio_best(black_box(2 << 13), black_box(1 << 13)),
            ))
        });
    }
}

#[cfg(test)]
mod cap_user_data_layout_tests {
    use super::*;
    use core::mem::{align_of, offset_of, size_of};

    /// `CapUserData` is `struct __user_cap_data_struct`, which `capget`
    /// writes into the caller's buffer and `capset` reads out of it. Linux
    /// spells it
    ///
    /// ```text
    /// struct __user_cap_data_struct {
    ///         __u32 effective;
    ///         __u32 permitted;
    ///         __u32 inheritable;
    /// };
    /// ```
    ///
    /// Three `u32` in a row, and the three sets mean very different things:
    /// trading `effective` and `permitted` would report as already held every
    /// capability the process is merely allowed to raise, and `capset` would
    /// raise the ones it only meant to keep available.
    #[test]
    fn user_cap_data_struct_is_three_words_of_thirty_two_bits() {
        assert_eq!(size_of::<CapUserData>(), 12);
        assert_eq!(align_of::<CapUserData>(), 4);
        assert_eq!(offset_of!(CapUserData, effective), 0);
        assert_eq!(offset_of!(CapUserData, permitted), 4);
        assert_eq!(offset_of!(CapUserData, inheritable), 8);
    }

    /// The twelve bytes as the three sets write them, read back: this notices
    /// two sets trading places even where their offsets are not read one by
    /// one.
    #[test]
    #[allow(unsafe_code)]
    fn the_twelve_bytes_are_the_sets_that_wrote_them() {
        let data = CapUserData {
            effective: 0xaaaa_0001,
            permitted: 0xbbbb_0002,
            inheritable: 0xcccc_0003,
        };
        let bytes: [u8; 12] =
            unsafe { core::ptr::read_unaligned(&data as *const _ as *const [u8; 12]) };
        assert_eq!(&bytes[0..4], &0xaaaa_0001u32.to_le_bytes());
        assert_eq!(&bytes[4..8], &0xbbbb_0002u32.to_le_bytes());
        assert_eq!(&bytes[8..12], &0xcccc_0003u32.to_le_bytes());
    }
}
#[cfg(test)]
mod sysinfo_layout_tests {
    //! `struct sysinfo` as `sysinfo(2)` hands it to userspace.
    //!
    //! `free`, `top` and `htop` read this out of a buffer they sized
    //! themselves, field by field, and nothing here pinned any of it: not
    //! the size, not the order. Measured over the crate's whole suite, the
    //! six swaps its same-typed neighbours allow all survived -- and a swap
    //! of `totalram` and `freeram` makes `free` report the used memory as
    //! the total.
    //!
    //! Against `include/uapi/linux/sysinfo.h`, on a 64-bit arch, which is
    //! every arch this kernel builds for: `__kernel_ulong_t` is eight bytes
    //! throughout.

    use super::*;
    use core::mem::{align_of, offset_of, size_of};

    /// The uapi has two padding fields this declaration leaves out: an
    /// explicit `__u16 pad` after `procs`, and a `char _f[]` tail sized so
    /// the struct comes out the same total. On a 64-bit arch the tail is
    /// `20 - 2*8 - 4` bytes long, which is none, and the `pad` sits exactly
    /// where Rust puts the padding it needs to align the `u64` that follows
    /// -- so the two layouts agree byte for byte. That agreement is what is
    /// checked here rather than assumed.
    #[test]
    fn sysinfo_is_the_uapi_struct_sysinfo_field_by_field() {
        assert_eq!(size_of::<SysInfo>(), 112);
        assert_eq!(align_of::<SysInfo>(), 8);
        assert_eq!(offset_of!(SysInfo, uptime), 0);
        // The three load averages, eight bytes each.
        assert_eq!(offset_of!(SysInfo, loads), 8);
        assert_eq!(offset_of!(SysInfo, totalram), 32);
        assert_eq!(offset_of!(SysInfo, freeram), 40);
        assert_eq!(offset_of!(SysInfo, sharedram), 48);
        assert_eq!(offset_of!(SysInfo, bufferram), 56);
        assert_eq!(offset_of!(SysInfo, totalswap), 64);
        assert_eq!(offset_of!(SysInfo, freeswap), 72);
        assert_eq!(offset_of!(SysInfo, procs), 80);
        // Bytes 82..88 are the uapi's explicit `pad` and the alignment
        // padding behind it.
        assert_eq!(offset_of!(SysInfo, totalhigh), 88);
        assert_eq!(offset_of!(SysInfo, freehigh), 96);
        assert_eq!(offset_of!(SysInfo, mem_unit), 104);
        // And bytes 108..112 are the tail padding that rounds the struct up
        // to its eight-byte alignment, which is where the uapi's `_f` would
        // start if it were not empty here.
        assert_eq!(offset_of!(SysInfo, mem_unit) + 4 + 4, 112);
    }
}

/// The sixteen resource limits through `prlimit64`, `getrlimit` and
/// `setrlimit`: which process a pid names, whose capability decides a raise,
/// and the old limit going out while the new one goes in.
#[cfg(test)]
mod rlimit_wiring_tests;

mod acct;
mod bpf;
mod keyctl;
mod reboot_ns;
mod swap;
/// The machine a program asks about: the two names it can set and the
/// `utsname` it reads them back from, its execution domain, which CPU it is
/// on, and the numbers `uptime` and `top` print.
#[cfg(test)]
mod uts_and_machine_tests;

/// What a program asks about its own privilege and what priority the disk
/// serves it at: the two capability sets through their version
/// negotiation, and an I/O priority set on a task and read back off it.
#[cfg(test)]
mod caps_and_ioprio_tests;

/// The machine as a whole rather than the process: the reboot nobody but
/// root may ask for, the kernel log, the entropy source and the memory
/// barriers, plus the execution base of a thread.
#[cfg(test)]
mod boot_and_log_tests;

/// The futex through the syscall: an operation judged before the word is
/// looked at, the clock an absolute deadline sits on, and the park and wake
/// pair made from two threads of one process.
#[cfg(test)]
mod futex_wiring_tests;
