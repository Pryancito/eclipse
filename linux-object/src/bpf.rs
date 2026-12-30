//! `bpf(2)` objects: the descriptors of a map and of a program, and the
//! socket-filter hook. What a program may do and how it runs is the
//! `ebpf` crate's; this file is what the kernel adds around it: who may
//! load what ([`unprivileged_disabled`]), the memory charged for it, the
//! clocks and randomness a helper asks for ([`KernelEnv`]), and running a
//! socket's filter over a message ([`SocketFilter::keep`]).

use crate::error::{LxError, LxResult};
use crate::fs::{FileLike, OpenFlags, PollStatus};
use crate::kmem::Charge;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use async_trait::async_trait;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use ebpf::map::Map;
use ebpf::verifier::Program;
use lock::Mutex;
use zircon_object::object::*;

pub use ebpf;

/// `/proc/sys/kernel/unprivileged_bpf_disabled`: 0, an unprivileged caller
/// may make maps and load socket filters (the tests need it, and what an
/// unprivileged program can do is the verifier's to bound); 1, it may not,
/// and that cannot be undone; 2, it may not, and root may set it back to 0.
static UNPRIV_DISABLED: AtomicU32 = AtomicU32::new(0);

pub fn unprivileged_disabled() -> u32 {
    UNPRIV_DISABLED.load(Ordering::Relaxed)
}

/// Write the sysctl. `1` is final, as in Linux.
pub fn set_unprivileged_disabled(v: u32) -> LxResult<()> {
    if v > 2 {
        return Err(LxError::EINVAL);
    }
    let old = UNPRIV_DISABLED.load(Ordering::Relaxed);
    if old == 1 && v != 1 {
        return Err(LxError::EPERM);
    }
    UNPRIV_DISABLED.store(v, Ordering::Relaxed);
    Ok(())
}

/// The kernel's answer for an `ebpf` error.
pub fn errno(e: ebpf::Error) -> LxError {
    use ebpf::Error::*;
    match e {
        Inval => LxError::EINVAL,
        Acces => LxError::EACCES,
        Perm => LxError::EPERM,
        TooBig => LxError::E2BIG,
        NoMem => LxError::ENOMEM,
        NoEnt => LxError::ENOENT,
        Exist => LxError::EEXIST,
        Fault => LxError::EFAULT,
        // `ENOTSUPP` (524) is kernel-internal and has no `LxError`; Linux
        // lets it reach userspace from a ring buffer's lookup, and a
        // program reading errno sees "unknown error 524". `EOPNOTSUPP` is
        // the public number for the same thing.
        NotSupp => LxError::EOPNOTSUPP,
        Busy => LxError::EBUSY,
        BadFd => LxError::EBADF,
    }
}

/// A map's descriptor.
pub struct BpfMap {
    base: KObjectBase,
    pub map: Arc<Map>,
    flags: Mutex<OpenFlags>,
    _charge: Charge,
}

impl_kobject!(BpfMap);

impl BpfMap {
    pub fn new(map: Arc<Map>, charge: Charge) -> Arc<Self> {
        Arc::new(BpfMap {
            base: KObjectBase::new(),
            map,
            flags: Mutex::new(OpenFlags::RDWR | OpenFlags::CLOEXEC),
            _charge: charge,
        })
    }
}

static NEXT_PROG_ID: AtomicU32 = AtomicU32::new(1);

/// A program's descriptor.
pub struct BpfProg {
    base: KObjectBase,
    pub prog: Program,
    pub id: u32,
    /// `prog_tag`: the first 8 bytes of a hash of the instructions.
    pub tag: [u8; 8],
    pub name: [u8; 16],
    flags: Mutex<OpenFlags>,
    /// Runs that stopped on the interpreter's own check (a verifier bug);
    /// shown in `fdinfo`, never expected to be anything but 0.
    pub faults: AtomicU64,
    pub runs: AtomicU64,
    _charge: Charge,
}

impl_kobject!(BpfProg);

impl BpfProg {
    pub fn new(prog: Program, name: [u8; 16], charge: Charge) -> Arc<Self> {
        // FNV-1a of the instruction bytes. Linux's tag is a SHA-1 of the
        // program with map fds blanked; what matters to userspace is that
        // the same program gets the same tag, and different ones differ.
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for i in &prog.insns {
            let mut b = i.to_bytes();
            if i.is_ld_imm64() && i.src != 0 {
                b[4..].fill(0);
            }
            for x in b {
                h ^= x as u64;
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
        }
        Arc::new(BpfProg {
            base: KObjectBase::new(),
            prog,
            id: NEXT_PROG_ID.fetch_add(1, Ordering::Relaxed),
            tag: h.to_be_bytes(),
            name,
            flags: Mutex::new(OpenFlags::RDWR | OpenFlags::CLOEXEC),
            faults: AtomicU64::new(0),
            runs: AtomicU64::new(0),
            _charge: charge,
        })
    }

    /// One run over `ctx` (and `packet`): r0, or `None` when the run was
    /// stopped by the interpreter's own bounds check.
    pub fn run(&self, ctx: &mut [u8], packet: &[u8], env: &KernelEnv) -> Option<u64> {
        self.runs.fetch_add(1, Ordering::Relaxed);
        let o = ebpf::interp::run(&self.prog, ctx, packet, env);
        if o.faulted {
            if self.faults.fetch_add(1, Ordering::Relaxed) == 0 {
                warn!(
                    "bpf: prog {} stopped by the interpreter's bounds check",
                    self.id
                );
            }
            return None;
        }
        Some(o.ret)
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

macro_rules! anon_file {
    ($t:ty, $name:expr) => {
        #[async_trait]
        impl FileLike for $t {
            fn flags(&self) -> OpenFlags {
                *self.flags.lock()
            }
            fn set_flags(&self, f: OpenFlags) -> LxResult {
                self.flags.lock().take_settable(f);
                Ok(())
            }
            fn link_name(&self) -> String {
                String::from($name)
            }
            fn fdinfo(&self) -> String {
                self.info()
            }
            async fn read(&self, _buf: &mut [u8]) -> LxResult<usize> {
                Err(LxError::EINVAL)
            }
            fn write(&self, _buf: &[u8]) -> LxResult<usize> {
                Err(LxError::EINVAL)
            }
            async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
                Err(LxError::ESPIPE)
            }
            fn poll(&self, _events: crate::fs::PollEvents) -> LxResult<PollStatus> {
                Ok(PollStatus::default())
            }
            async fn async_poll(&self, events: crate::fs::PollEvents) -> LxResult<PollStatus> {
                self.poll(events)
            }
        }
    };
}

anon_file!(BpfMap, "anon_inode:bpf-map");
anon_file!(BpfProg, "anon_inode:bpf-prog");

impl BpfMap {
    fn info(&self) -> String {
        let d = &self.map.def;
        format!(
            "map_type:\t{}\nkey_size:\t{}\nvalue_size:\t{}\nmax_entries:\t{}\nmap_flags:\t{:#x}\nmap_extra:\t0x0\nmemlock:\t{}\nmap_id:\t{}\nfrozen:\t{}\n",
            d.map_type,
            d.key_size,
            d.value_size,
            d.max_entries,
            d.flags,
            d.check().unwrap_or(0),
            self.map.id,
            self.map.frozen() as u8
        )
    }
}

impl BpfProg {
    fn info(&self) -> String {
        format!(
            "prog_type:\t{}\nprog_jited:\t0\nprog_tag:\t{}\nmemlock:\t{}\nprog_id:\t{}\nrun_time_ns:\t0\nrun_cnt:\t{}\nverified_insns:\t{}\n",
            self.prog.prog_type,
            hex(&self.tag),
            self.prog.insns.len() * 8,
            self.id,
            self.runs.load(Ordering::Relaxed),
            self.prog.insns.len()
        )
    }
}

/// What a helper asks of the kernel during a run.
pub struct KernelEnv {
    pub socket_cookie: u64,
    pub socket_uid: u32,
}

impl ebpf::helpers::Env for KernelEnv {
    fn ktime_ns(&self) -> u64 {
        kernel_hal::timer::timer_now().as_nanos() as u64
    }
    fn prandom_u32(&self) -> u32 {
        let mut b = [0u8; 4];
        kernel_hal::rand::fill_random(&mut b);
        u32::from_ne_bytes(b)
    }
    fn cpu(&self) -> u32 {
        kernel_hal::cpu::cpu_id() as u32
    }
    fn pid_tgid(&self) -> u64 {
        match crate::process::current_ucred() {
            Some((pid, _, _)) => ((pid as u64) << 32) | pid as u64,
            None => 0,
        }
    }
    fn uid_gid(&self) -> u64 {
        match crate::process::current_ucred() {
            Some((_, uid, gid)) => ((gid as u64) << 32) | uid as u64,
            None => 0,
        }
    }
    fn socket_cookie(&self) -> u64 {
        self.socket_cookie
    }
    fn socket_uid(&self) -> u32 {
        self.socket_uid
    }
}

/// A socket's attached program (`SO_ATTACH_BPF`).
#[derive(Clone)]
pub struct SocketFilter(pub Arc<BpfProg>);

impl core::fmt::Debug for SocketFilter {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "SocketFilter(prog {})", self.0.id)
    }
}

impl SocketFilter {
    /// `sk_filter_trim_cap(sk, skb, 1)`: how many bytes of the message to
    /// keep, or `None` to drop it (silently, for the sender: Linux tells a
    /// unix datagram's sender it went). An answer of 0 drops; more than the
    /// message keeps it whole; a run stopped by the interpreter drops it.
    pub fn keep(&self, data: &[u8], cookie: u64) -> Option<usize> {
        let mut ctx = ebpf::ctx::SkBuff {
            len: data.len() as u32,
            ..Default::default()
        }
        .to_bytes();
        let uid = crate::process::current_ucred().map_or(65534, |(_, uid, _)| uid);
        let env = KernelEnv {
            socket_cookie: cookie,
            socket_uid: uid,
        };
        match self.0.run(&mut ctx, data, &env) {
            Some(r) if r as u32 != 0 => Some((r as u32 as usize).min(data.len())),
            _ => None,
        }
    }
}

/// A socket's cookie: a number of its own that never comes back.
pub fn new_socket_cookie() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The program behind descriptor `fd` of the calling process, for
/// `SO_ATTACH_BPF`: `EBADF` for no descriptor, `EINVAL` for one that is not
/// a socket filter program (Linux: `bpf_prog_get_type`).
pub fn socket_filter_by_fd(fd: i32) -> LxResult<SocketFilter> {
    use crate::process::ProcessExt;
    use zircon_object::task::Thread;
    if fd < 0 {
        return Err(LxError::EBADF);
    }
    let arc = kernel_hal::thread::get_current_thread().ok_or(LxError::EBADF)?;
    let thread = arc.downcast::<Thread>().map_err(|_| LxError::EBADF)?;
    let proc = thread.proc().clone();
    let file = proc.linux().get_file_like((fd as usize).into())?;
    let prog = file
        .downcast_arc::<BpfProg>()
        .map_err(|_| LxError::EINVAL)?;
    if prog.prog.prog_type != ebpf::prog_type::SOCKET_FILTER {
        return Err(LxError::EINVAL);
    }
    Ok(SocketFilter(prog))
}
