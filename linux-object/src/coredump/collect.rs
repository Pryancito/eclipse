//! What a dump is made of, read off the dying process: the notes
//! (`fill_note_info`), the mappings and how much of each the filter keeps
//! (`dump_vma_snapshot`), the `%` specifiers, and its memory page by page
//! (`get_dump_page`).

use super::elf::{self, Notes, Page, PrStatus, PsInfo, Vma, VmaKind};
use super::emit::CHUNK;
use super::pattern::Specifiers;
use crate::process::{ProcessExt, RLimit};
use crate::signal::SigInfo;
use crate::thread::ThreadExt;
use alloc::{string::String, sync::Arc, vec::Vec};
use kernel_hal::context::UserContext;
#[cfg(not(target_arch = "x86_64"))]
use kernel_hal::context::UserContextField;
use zircon_object::{
    object::{KernelObject, KoID},
    task::{Process, Thread},
    vm::{MMUFlags, VmAddressRegion},
};

/// `RLIMIT_CORE`.
const RLIMIT_CORE: usize = 4;
const PAGE: u64 = 4096;

/// `elf_gregset_t` of a thread, as `ELF_CORE_COPY_REGS` lays it out.
pub fn gregs(ctx: &UserContext) -> Vec<u8> {
    let mut c = *ctx;
    let words: Vec<u64>;
    #[cfg(target_arch = "x86_64")]
    {
        let g = c.general();
        let f = crate::process::ptrace::regs::Frame {
            rax: g.rax as u64,
            rbx: g.rbx as u64,
            rcx: g.rcx as u64,
            rdx: g.rdx as u64,
            rsi: g.rsi as u64,
            rdi: g.rdi as u64,
            rbp: g.rbp as u64,
            rsp: g.rsp as u64,
            r8: g.r8 as u64,
            r9: g.r9 as u64,
            r10: g.r10 as u64,
            r11: g.r11 as u64,
            r12: g.r12 as u64,
            r13: g.r13 as u64,
            r14: g.r14 as u64,
            r15: g.r15 as u64,
            rip: g.rip as u64,
            rflags: g.rflags as u64,
            fsbase: g.fsbase as u64,
            gsbase: g.gsbase as u64,
        };
        words = crate::process::ptrace::regs::to_user(&f, -1).0.to_vec();
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let g = c.general();
        // SAFETY: `GeneralRegs` is `#[repr(C)]` and all `usize`.
        let raw: &[usize] = unsafe {
            core::slice::from_raw_parts(
                g as *const _ as *const usize,
                core::mem::size_of_val(g) / core::mem::size_of::<usize>(),
            )
        };
        let mut w: Vec<u64> = raw.iter().map(|&r| r as u64).collect();
        #[cfg(target_arch = "aarch64")]
        {
            // `user_pt_regs`: x0-x30, sp, pc, pstate.
            w.truncate(31);
            w.push(c.get_field(UserContextField::StackPointer) as u64);
            w.push(c.get_field(UserContextField::InstrPointer) as u64);
            w.push(c.get_field(UserContextField::CpuFlags) as u64);
        }
        #[cfg(target_arch = "riscv64")]
        {
            // `user_regs_struct`: pc where x0 would be, then x1-x31.
            w.truncate(32);
            w[0] = c.get_field(UserContextField::InstrPointer) as u64;
        }
        words = w;
    }
    let _ = &mut c;
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// `NT_PRFPREG`, where it is kept in the form userspace reads it.
pub fn fpregs(ctx: &UserContext) -> Option<Vec<u8>> {
    #[cfg(target_arch = "x86_64")]
    {
        let x = ctx.extended_state();
        let n = crate::process::ptrace::regs::FPREGS_SIZE.min(x.len());
        let mut v = x[..n].to_vec();
        v.resize(crate::process::ptrace::regs::FPREGS_SIZE, 0);
        Some(v)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = ctx;
        None
    }
}

/// The thread's pending and blocked signals.
fn signal_words(t: &Arc<Thread>) -> (u64, u64) {
    t.try_lock_linux()
        .map(|l| (l.signals.val(), l.signal_mask().val()))
        .unwrap_or_default()
}

/// The dump's notes. `threads` are the registers of every thread held, the
/// dumper's first.
pub fn notes(
    proc: &Arc<Process>,
    threads: &[(KoID, UserContext)],
    info: &SigInfo,
    vmas: &[Vma],
) -> Notes {
    let lp = proc.linux();
    let ppid = lp.parent().map_or(0, |p| lp.pid_vnr(p.id())) as i32;
    let own = |raw: u64| if raw == 0 { proc.id() } else { raw };
    let pgrp = lp.pid_vnr(own(lp.pgid_raw())) as i32;
    let sid = lp.pid_vnr(own(lp.sid_raw())) as i32;
    let (cut, cst) = lp.children_cpu_ns();
    let mut out = Vec::new();
    for (tid, ctx) in threads {
        let thread = proc
            .get_child(*tid)
            .ok()
            .and_then(|t| t.downcast_arc::<Thread>().ok());
        let (sigpend, sighold) = thread.as_ref().map(signal_words).unwrap_or_default();
        let ns = thread.as_ref().map_or(0, |t| t.get_time());
        let p = PrStatus {
            signo: info.signo,
            sigpend,
            sighold,
            pid: lp.pid_vnr(*tid) as i32,
            ppid,
            pgrp,
            sid,
            utime_us: ns / 1000,
            stime_us: thread.as_ref().map_or(0, |t| t.get_sys_time()) / 1000,
            cutime_us: cut / 1000,
            cstime_us: cst / 1000,
        };
        let fp = fpregs(ctx);
        let status = elf::note(
            "CORE",
            elf::NT_PRSTATUS,
            &elf::prstatus(&p, &gregs(ctx), fp.is_some()),
        );
        let rest = fp
            .map(|f| alloc::vec![elf::note("CORE", elf::NT_PRFPREG, &f)])
            .unwrap_or_default();
        out.push((status, rest));
    }
    let c = lp.credentials();
    let args: Vec<u8> = lp
        .cmdline()
        .iter()
        .flat_map(|a| a.bytes().chain(Some(0)))
        .collect();
    let ps = PsInfo {
        sname: b'R',
        nice: 0,
        flag: 0,
        uid: c.ruid,
        gid: c.rgid,
        pid: lp.pid_vnr(proc.id()) as i32,
        ppid,
        pgrp,
        sid,
        fname: crate::fs::proc_comm(proc),
        args,
    };
    let mut auxv: Vec<u8> = lp
        .auxv()
        .iter()
        .flat_map(|w| (*w as u64).to_le_bytes())
        .collect();
    if auxv.len() < 16 || auxv[auxv.len() - 16..].iter().any(|&b| b != 0) {
        auxv.extend_from_slice(&[0u8; 16]);
    }
    let limit = super::core_file_note_size_limit() as usize;
    Notes {
        threads: out,
        psinfo: elf::note("CORE", elf::NT_PRPSINFO, &elf::prpsinfo(&ps)),
        siginfo: elf::note("CORE", elf::NT_SIGINFO, info.as_bytes()),
        auxv: elf::note("CORE", elf::NT_AUXV, &auxv),
        files: elf::files_note(vmas, limit).map(|f| elf::note("CORE", elf::NT_FILE, &f)),
    }
}

/// How a mapping's pages are read for the dump.
#[derive(Clone, Copy)]
struct Source {
    start: u64,
    end: u64,
    /// A page never touched is faulted in rather than left a hole: file
    /// pages, which have contents whether or not anyone looked.
    faults_in: bool,
}

/// The process's mappings, cut to what `memory_types` keeps, and how to
/// read them.
pub struct Snapshot {
    pub vmas: Vec<Vma>,
    sources: Vec<Source>,
    vmar: Arc<VmAddressRegion>,
}

fn pf_flags(f: MMUFlags) -> u32 {
    let mut out = 0;
    if f.contains(MMUFlags::READ) {
        out |= elf::PF_R;
    }
    if f.contains(MMUFlags::WRITE) {
        out |= elf::PF_W;
    }
    if f.contains(MMUFlags::EXECUTE) {
        out |= elf::PF_X;
    }
    out
}

/// Whether a private mapping has an `anon_vma`: a page of its own was ever
/// put in it. A reservation nobody touched (`PROT_NONE` arenas, thread
/// stacks' guard areas) has none and is not dumped.
fn touched(
    vmar: &VmAddressRegion,
    start: usize,
    end: usize,
    is_file: bool,
    flags: MMUFlags,
) -> bool {
    if is_file {
        return flags.contains(MMUFlags::WRITE);
    }
    let Some((vmo, off)) = vmar
        .find_mapping(start)
        .and_then(|m| m.vmo_and_offset(start))
    else {
        return false;
    };
    let pages = vmo.len() / CHUNK;
    let first = off / CHUNK;
    let last = (first + (end - start) / CHUNK).min(pages);
    if first >= last {
        return false;
    }
    let mut out = [(0usize, 0usize, false); 1];
    vmo.committed_paddrs(first, last, &mut out).0 > 0
}

/// Whether the page at `at` holds something of its own: a frame in its
/// object, or a mapped frame that is not the shared zero page.
fn present(vmar: &VmAddressRegion, at: usize) -> bool {
    let Some(m) = vmar.find_mapping(at) else {
        return false;
    };
    if let Some((vmo, off)) = m.vmo_and_offset(at) {
        let page = off / CHUNK;
        let mut out = [(0usize, 0usize, false); 1];
        if page < vmo.len() / CHUNK && vmo.committed_paddrs(page, page + 1, &mut out).0 > 0 {
            return true;
        }
    }
    m.query_vaddr(at)
        .is_ok_and(|(pa, _, _)| pa != kernel_hal::mem::ZERO_FRAME.paddr())
}

/// `dump_vma_snapshot`.
pub fn snapshot(proc: &Arc<Process>, memory_types: u64) -> Snapshot {
    let lp = proc.linux();
    let vmar = proc.vmar();
    let rows = vmar.try_mappings_dump().unwrap_or_default();
    let mut vmas = Vec::with_capacity(rows.len());
    let mut sources = Vec::with_capacity(rows.len());
    for r in &rows {
        let file_backed = vmar
            .find_mapping(r.start)
            .and_then(|m| m.vmo_and_offset(r.start))
            .is_some_and(|(vmo, _)| vmo.is_file_backed());
        let memfd = r.name.starts_with("/memfd:");
        let is_file = file_backed && r.name.starts_with('/') && !memfd;
        // `always_dump_vma`: only the kernel's own special mappings;
        // `[heap]` and `[stack]` are ordinary anonymous memory.
        let special = matches!(
            r.name.as_str(),
            "[vdso]" | "[vvar]" | "[vsyscall]" | "[sigpage]"
        );
        let k = VmaKind {
            always: special,
            dontdump: lp.with_mm_attrs(|a| a.dontdump.any_in(r.start, r.end)),
            io: false,
            shared: r.shared,
            anon_shared: r.shared && !is_file,
            written: !r.shared && touched(&vmar, r.start, r.end, is_file, r.flags),
            file: is_file,
            file_exec: false,
            head_readable: is_file && r.file_offset == 0 && r.flags.contains(MMUFlags::READ),
        };
        let len = (r.end - r.start) as u64;
        let dump_size = match elf::dump_size(&k, memory_types) {
            elf::DumpSize::Whole => len,
            elf::DumpSize::Nothing => 0,
            elf::DumpSize::FirstPage => PAGE.min(len),
            elf::DumpSize::IfElfHeader => {
                let mut magic = [0u8; 4];
                let ok = crate::process::ptrace::peek(&vmar, r.start, &mut magic);
                if ok && &magic == b"\x7fELF" {
                    PAGE.min(len)
                } else {
                    0
                }
            }
        };
        vmas.push(Vma {
            start: r.start as u64,
            end: r.end as u64,
            flags: pf_flags(r.flags),
            dump_size,
            file: is_file.then(|| r.name.clone()),
            pgoff: (r.file_offset as u64) / PAGE,
        });
        sources.push(Source {
            start: r.start as u64,
            end: r.end as u64,
            faults_in: is_file || special,
        });
    }
    if super::core_sort_vma() != 0 {
        let mut both: Vec<(Vma, Source)> = vmas.into_iter().zip(sources).collect();
        both.sort_by_key(|(v, _)| v.dump_size);
        let (v, s) = both.into_iter().unzip();
        vmas = v;
        sources = s;
    }
    Snapshot {
        vmas,
        sources,
        vmar,
    }
}

impl Snapshot {
    /// `get_dump_page`: the page at `addr`, or a hole where nothing was
    /// ever put.
    pub fn read(&self, addr: u64, buf: &mut [u8; CHUNK]) -> Page {
        let faults_in = self
            .sources
            .iter()
            .find(|s| s.start <= addr && addr < s.end)
            .is_some_and(|s| s.faults_in);
        let at = addr as usize;
        if !faults_in && !present(&self.vmar, at) {
            return Page::Hole;
        }
        if crate::process::ptrace::peek(&self.vmar, at, &mut buf[..]) {
            Page::Data
        } else {
            Page::Hole
        }
    }
}

/// The `%` specifiers' values, owned.
pub struct Names {
    pub tgid: u64,
    pub global_tgid: u64,
    pub tid: u64,
    pub global_tid: u64,
    pub uid: u32,
    pub gid: u32,
    pub dumpable: u8,
    pub signo: i32,
    pub time: i64,
    pub hostname: String,
    pub comm: String,
    pub exe: String,
    pub core_limit: u64,
    pub cpu: usize,
}

impl Names {
    pub fn of(proc: &Arc<Process>, tid: KoID, signo: i32) -> Self {
        let lp = proc.linux();
        let c = lp.credentials();
        let core = core_limit(proc);
        Names {
            tgid: lp.pid_vnr(proc.id()) as u64,
            global_tgid: proc.id(),
            tid: lp.pid_vnr(tid) as u64,
            global_tid: tid,
            uid: c.ruid,
            gid: c.rgid,
            dumpable: lp.dumpable(),
            signo,
            time: kernel_hal::timer::timer_now_realtime().as_secs() as i64,
            hostname: crate::uname::hostname(),
            comm: crate::fs::proc_comm(proc),
            exe: lp.execute_path(),
            core_limit: core.cur,
            cpu: kernel_hal::cpu::cpu_id() as usize,
        }
    }

    pub fn specifiers(&self) -> Specifiers<'_> {
        Specifiers {
            tgid: self.tgid,
            global_tgid: self.global_tgid,
            tid: self.tid,
            global_tid: self.global_tid,
            uid: self.uid,
            gid: self.gid,
            dumpable: self.dumpable,
            signo: self.signo,
            time: self.time,
            hostname: &self.hostname,
            comm: &self.comm,
            exe: (!self.exe.is_empty()).then_some(self.exe.as_str()),
            core_limit: self.core_limit,
            cpu: self.cpu,
            uses_pid: super::core_uses_pid() != 0,
        }
    }
}

/// `RLIMIT_CORE`.
pub fn core_limit(proc: &Arc<Process>) -> RLimit {
    proc.linux()
        .rlimit(RLIMIT_CORE, None, false)
        .unwrap_or(RLimit {
            cur: u64::MAX,
            max: u64::MAX,
        })
}
