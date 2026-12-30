//! The Hyper-V enlightenments of a KVM guest: what Linux's
//! `arch/x86/kvm/hyperv.c` does for QEMU's `hv-*` CPU flags (and
//! `hv-passthrough`, which turns on every one the kernel offers).
//!
//! The partition (VM) has the guest OS id, the hypercall page and the
//! reference TSC page; each vCPU its VP index, its synthetic interrupt
//! controller (SynIC: 16 SINTs, a message page and an event-flags page) and
//! four synthetic timers. All pure: guest memory, the clock and the vCPU's
//! local APIC are the caller's, through [`Env`].

/// The MSRs (`hyperv-tlfs.h`).
pub mod msr {
    pub const GUEST_OS_ID: u32 = 0x4000_0000;
    pub const HYPERCALL: u32 = 0x4000_0001;
    pub const VP_INDEX: u32 = 0x4000_0002;
    pub const TIME_REF_COUNT: u32 = 0x4000_0020;
    pub const REFERENCE_TSC: u32 = 0x4000_0021;
    pub const SCONTROL: u32 = 0x4000_0080;
    pub const SVERSION: u32 = 0x4000_0081;
    pub const SIEFP: u32 = 0x4000_0082;
    pub const SIMP: u32 = 0x4000_0083;
    pub const EOM: u32 = 0x4000_0084;
    pub const SINT0: u32 = 0x4000_0090;
    pub const SINT15: u32 = 0x4000_009f;
    pub const STIMER0_CONFIG: u32 = 0x4000_00b0;
    pub const STIMER3_COUNT: u32 = 0x4000_00b7;
}

/// Every Hyper-V MSR this kernel has, for `KVM_GET_MSR_INDEX_LIST` (QEMU
/// turns a feature's MSRs on only when they are listed).
pub fn msr_list() -> impl Iterator<Item = u32> {
    [
        msr::GUEST_OS_ID,
        msr::HYPERCALL,
        msr::VP_INDEX,
        msr::TIME_REF_COUNT,
        msr::REFERENCE_TSC,
        msr::SCONTROL,
        msr::SVERSION,
        msr::SIEFP,
        msr::SIMP,
        msr::EOM,
    ]
    .iter()
    .copied()
    .chain(msr::SINT0..=msr::SINT15)
    .chain(msr::STIMER0_CONFIG..=msr::STIMER3_COUNT)
}

/// The MSR range the Hyper-V code answers (any other there is a #GP).
pub fn hv_msr(m: u32) -> bool {
    (0x4000_0000..=0x4000_00ff).contains(&m)
}

/// `HV_SYNIC_SINT_MASKED`, `_AUTO_EOI`.
pub const SINT_MASKED: u64 = 1 << 16;
pub const SINT_AUTO_EOI: u64 = 1 << 17;
/// `HV_SYNIC_FIRST_VALID_VECTOR`.
const FIRST_VECTOR: u8 = 16;
/// `HVMSG_NONE`, `HVMSG_TIMER_EXPIRED`.
pub const HVMSG_NONE: u32 = 0;
pub const HVMSG_TIMER_EXPIRED: u32 = 0x8000_0010;
/// `struct hv_message`: a 16-byte header, then the payload.
pub const MSG_SIZE: u64 = 256;
/// `struct hv_timer_message_payload`.
const TIMER_PAYLOAD: u8 = 24;

/// Hypercall result codes.
pub mod status {
    pub const SUCCESS: u64 = 0;
    pub const INVALID_HYPERCALL_CODE: u64 = 2;
    pub const INVALID_HYPERCALL_INPUT: u64 = 3;
    pub const INVALID_ALIGNMENT: u64 = 4;
    pub const INVALID_PORT_ID: u64 = 0x11;
}

/// Hypercall codes.
pub mod call {
    pub const NOTIFY_LONG_SPIN_WAIT: u16 = 0x08;
    pub const POST_MESSAGE: u16 = 0x5c;
    pub const SIGNAL_EVENT: u16 = 0x5d;
}

/// VP indexes run below this (KVM_MAX_VCPUS).
const MAX_VP_INDEX: u64 = 4096;

/// `KVM_HYPERV_CONN_ID_MASK`.
pub const CONN_ID_MASK: u64 = 0x00ff_ffff;

/// Synthetic timer config bits (`union hv_stimer_config`).
mod cfg {
    pub const ENABLE: u64 = 1 << 0;
    pub const PERIODIC: u64 = 1 << 1;
    pub const AUTO_ENABLE: u64 = 1 << 3;
    pub const DIRECT: u64 = 1 << 12;
    pub fn vector(c: u64) -> u8 {
        (c >> 4) as u8
    }
    pub fn sint(c: u64) -> u8 {
        ((c >> 16) & 0xf) as u8
    }
}

/// The partition-wide MSRs.
#[derive(Clone, Copy, Debug, Default)]
pub struct Partition {
    pub guest_os_id: u64,
    pub hypercall: u64,
    pub ref_tsc: u64,
    /// The reference counter is `tsc * scale >> 64` (100 ns ticks).
    pub scale: u64,
}

impl Partition {
    /// A partition whose guest TSC runs at `tsc_hz`.
    pub fn new(tsc_hz: u64) -> Self {
        Partition {
            scale: tsc_scale(tsc_hz),
            ..Default::default()
        }
    }

    /// Hypercalls go to Hyper-V (not KVM's own): the guest said who it is
    /// (`kvm_hv_hypercall_enabled`).
    pub fn hypercalls(&self) -> bool {
        self.guest_os_id != 0
    }

    /// The time reference counter at guest TSC `tsc`: what the reference
    /// TSC page gives (`tsc_offset` 0), so the MSR and the page agree.
    pub fn time_ref(&self, tsc: u64) -> u64 {
        ((tsc as u128 * self.scale as u128) >> 64) as u64
    }
}

/// The reference TSC page's `tsc_scale` for a TSC of `hz`: 10^7 ticks a
/// second as a 64.64 fraction of the TSC.
pub fn tsc_scale(hz: u64) -> u64 {
    ((10_000_000u128 << 64) / hz.max(1) as u128).min(u64::MAX as u128) as u64
}

/// What the Hyper-V code needs of the vCPU it runs for.
pub trait Env {
    /// The time reference counter now (100 ns ticks).
    fn now(&self) -> u64;
    fn read(&mut self, gpa: u64, buf: &mut [u8]) -> bool;
    fn write(&mut self, gpa: u64, buf: &[u8]) -> bool;
    /// A fixed interrupt `vector` to this vCPU's local APIC: whether it
    /// took it.
    fn irq(&mut self, vector: u8) -> bool;
    /// SINT `sint` was acknowledged (EOM, or the EOI of its vector): the
    /// GSI routes to it resample (QEMU retries a message then).
    fn acked(&mut self, sint: u8);
    /// The vendor's hypercall instruction (VMCALL or VMMCALL).
    fn hypercall_insn(&self) -> [u8; 3];
}

/// One synthetic timer.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stimer {
    pub config: u64,
    pub count: u64,
    /// When it expires next (reference ticks; 0: not running).
    pub exp_time: u64,
    /// Its message could not go in (slot busy): it waits for an EOM.
    pub msg_pending: bool,
    /// To look at, at the next [`VpHv::process`].
    pending: bool,
    /// Where the host timer is set for (reference ticks).
    deadline: Option<u64>,
}

/// What a Hyper-V MSR write needs beyond the vCPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wrote {
    Done,
    /// SCONTROL, SIEFP or SIMP from the guest: user space hears of it
    /// (`KVM_EXIT_HYPERV_SYNIC`).
    SynicExit(u32),
    /// The SINTs' vectors may have changed (the auto-EOI set).
    Sints,
}

/// One vCPU's Hyper-V state.
#[derive(Clone, Debug)]
pub struct VpHv {
    pub vp_index: u32,
    /// `KVM_CAP_HYPERV_SYNIC(2)` was enabled on the vCPU.
    pub active: bool,
    /// SYNIC2: the message and event pages are not zeroed when enabled.
    pub synic2: bool,
    pub control: u64,
    pub version: u64,
    pub evt_page: u64,
    pub msg_page: u64,
    pub sint: [u64; 16],
    pub stimer: [Stimer; 4],
}

impl VpHv {
    pub fn new(vp_index: u32) -> Self {
        VpHv {
            vp_index,
            active: false,
            synic2: false,
            control: 0,
            version: 1,
            evt_page: 0,
            msg_page: 0,
            sint: [SINT_MASKED; 16],
            stimer: [Stimer::default(); 4],
        }
    }

    /// SINT `i`'s vector, unless masked.
    fn sint_vector(&self, i: usize) -> Option<u8> {
        let s = self.sint[i];
        (s & SINT_MASKED == 0).then_some(s as u8)
    }

    /// The vectors the SINTs use, and those of them that are auto-EOI, as
    /// 256-bit sets (`synic_update_vector`).
    pub fn vectors(&self) -> ([u64; 4], [u64; 4]) {
        let (mut all, mut auto) = ([0u64; 4], [0u64; 4]);
        if !self.active {
            return (all, auto);
        }
        for i in 0..16 {
            if let Some(v) = self.sint_vector(i) {
                if v < FIRST_VECTOR {
                    continue;
                }
                all[v as usize / 64] |= 1 << (v % 64);
                if self.sint[i] & SINT_AUTO_EOI != 0 {
                    auto[v as usize / 64] |= 1 << (v % 64);
                }
            }
        }
        (all, auto)
    }

    /// Any timer running (worth a [`Self::process`]).
    pub fn timers_on(&self) -> bool {
        self.stimer
            .iter()
            .any(|t| t.config & cfg::ENABLE != 0 || t.pending)
    }

    /// RDMSR of a Hyper-V MSR (`host`: `KVM_GET_MSRS`); `None` is a #GP.
    pub fn get_msr(&self, p: &Partition, m: u32, host: bool, env: &dyn Env) -> Option<u64> {
        let synic = (msr::SCONTROL..=msr::STIMER3_COUNT).contains(&m);
        if synic && !self.active && !host {
            return None;
        }
        Some(match m {
            msr::GUEST_OS_ID => p.guest_os_id,
            msr::HYPERCALL => p.hypercall,
            msr::REFERENCE_TSC => p.ref_tsc,
            msr::TIME_REF_COUNT => env.now(),
            msr::VP_INDEX => self.vp_index as u64,
            msr::SCONTROL => self.control,
            msr::SVERSION => self.version,
            msr::SIEFP => self.evt_page,
            msr::SIMP => self.msg_page,
            msr::EOM => 0,
            msr::SINT0..=msr::SINT15 => self.sint[(m - msr::SINT0) as usize],
            msr::STIMER0_CONFIG..=msr::STIMER3_COUNT => {
                let t = &self.stimer[((m - msr::STIMER0_CONFIG) / 2) as usize];
                if m & 1 == 0 {
                    t.config
                } else {
                    t.count
                }
            }
            _ => return None,
        })
    }

    /// WRMSR of a Hyper-V MSR (`host`: `KVM_SET_MSRS`); `None` is a #GP.
    pub fn set_msr(
        &mut self,
        p: &mut Partition,
        m: u32,
        v: u64,
        host: bool,
        env: &mut dyn Env,
    ) -> Option<Wrote> {
        match m {
            msr::GUEST_OS_ID => {
                p.guest_os_id = v;
                if v == 0 {
                    p.hypercall &= !1;
                }
            }
            msr::HYPERCALL => {
                // Stays off until the guest has said who it is.
                if p.guest_os_id == 0 {
                    return Some(Wrote::Done);
                }
                if v & 1 != 0 {
                    let i = env.hypercall_insn();
                    if !env.write(v & !0xfff, &[i[0], i[1], i[2], 0xc3]) {
                        return None;
                    }
                }
                p.hypercall = v;
            }
            msr::REFERENCE_TSC => {
                p.ref_tsc = v;
                if v & 1 != 0 {
                    // tsc_sequence (non-zero: valid), reserved, tsc_scale,
                    // tsc_offset.
                    let mut page = [0u8; 24];
                    page[0..4].copy_from_slice(&1u32.to_le_bytes());
                    page[8..16].copy_from_slice(&p.scale.to_le_bytes());
                    env.write(v & !0xfff, &page);
                }
            }
            msr::VP_INDEX => {
                if !host || v >= MAX_VP_INDEX {
                    return None;
                }
                self.vp_index = v as u32;
            }
            msr::SCONTROL..=msr::STIMER3_COUNT => return self.set_synic_msr(m, v, host, env),
            _ => return None,
        }
        Some(Wrote::Done)
    }

    fn set_synic_msr(&mut self, m: u32, v: u64, host: bool, env: &mut dyn Env) -> Option<Wrote> {
        if !self.active && (!host || v != 0) {
            return None;
        }
        let exit = if host {
            Wrote::Done
        } else {
            Wrote::SynicExit(m)
        };
        match m {
            msr::SCONTROL => {
                self.control = v;
                return Some(exit);
            }
            msr::SVERSION => {
                if !host {
                    return None;
                }
                self.version = v;
            }
            msr::SIEFP | msr::SIMP => {
                if v & 1 != 0 && !host && !self.synic2 && !env.write(v & !0xfff, &[0u8; 4096]) {
                    return None;
                }
                if m == msr::SIMP {
                    self.msg_page = v;
                } else {
                    self.evt_page = v;
                }
                return Some(exit);
            }
            msr::EOM => {
                for s in 0..16 {
                    self.acked(s, env);
                }
            }
            msr::SINT0..=msr::SINT15 => {
                let masked = v & SINT_MASKED != 0;
                // Zero is let through masked (nested Hyper-V writes 0x10000).
                if (v as u8) < FIRST_VECTOR && !host && !masked {
                    return None;
                }
                self.sint[(m - msr::SINT0) as usize] = v;
                return Some(Wrote::Sints);
            }
            msr::STIMER0_CONFIG..=msr::STIMER3_COUNT => {
                let i = ((m - msr::STIMER0_CONFIG) / 2) as usize;
                if m & 1 == 0 {
                    self.set_config(i, v);
                } else {
                    self.set_count(i, v, host);
                }
            }
            _ => return None,
        }
        Some(Wrote::Done)
    }

    fn cleanup(&mut self, i: usize) {
        let t = &mut self.stimer[i];
        t.deadline = None;
        t.pending = false;
        t.msg_pending = false;
        t.exp_time = 0;
    }

    /// `stimer_set_config`.
    fn set_config(&mut self, i: usize, v: u64) {
        self.cleanup(i);
        let t = &mut self.stimer[i];
        let mut new = v;
        if t.config & cfg::ENABLE != 0 && new & cfg::DIRECT == 0 && cfg::sint(new) == 0 {
            new &= !cfg::ENABLE;
        }
        t.config = new;
        t.pending = new & cfg::ENABLE != 0;
    }

    /// `stimer_set_count`.
    fn set_count(&mut self, i: usize, v: u64, host: bool) {
        self.cleanup(i);
        let t = &mut self.stimer[i];
        t.count = v;
        if !host {
            if v == 0 {
                t.config &= !cfg::ENABLE;
            } else if t.config & cfg::AUTO_ENABLE != 0 {
                t.config |= cfg::ENABLE;
            }
        }
        t.pending = t.config & cfg::ENABLE != 0;
    }

    /// SINT `sint` was acknowledged: a timer whose message waited for it
    /// tries again, and the GSI routes to it resample
    /// (`kvm_hv_notify_acked_sint`).
    pub fn acked(&mut self, sint: u8, env: &mut dyn Env) {
        for t in self.stimer.iter_mut() {
            if t.msg_pending
                && t.config & cfg::ENABLE != 0
                && t.config & cfg::DIRECT == 0
                && cfg::sint(t.config) == sint
            {
                t.pending = true;
            }
        }
        env.acked(sint);
    }

    /// The local APIC ended `vector`: every SINT on it is acknowledged
    /// (`kvm_hv_synic_send_eoi`).
    pub fn eoi(&mut self, vector: u8, env: &mut dyn Env) {
        if !self.active {
            return;
        }
        for s in 0..16 {
            if self.sint_vector(s) == Some(vector) {
                self.acked(s as u8, env);
            }
        }
    }

    /// Raise SINT `sint` (`synic_set_irq`): `false` when the SynIC is off,
    /// the SINT masked, or the APIC did not take it.
    pub fn set_irq(&self, sint: u8, env: &mut dyn Env) -> bool {
        if !self.active || sint >= 16 {
            return false;
        }
        match self.sint_vector(sint as usize) {
            Some(v) => env.irq(v),
            None => false,
        }
    }

    /// Put `msg` in SINT `sint`'s slot of the message page and raise the
    /// SINT; a busy slot gets its "message pending" flag instead
    /// (`synic_deliver_msg`). Whether it went in.
    fn deliver_msg(&self, sint: u8, msg: &[u8], env: &mut dyn Env) -> bool {
        if self.msg_page & 1 == 0 {
            return false;
        }
        let at = (self.msg_page & !0xfff) + sint as u64 * MSG_SIZE;
        let mut ty = [0u8; 4];
        if !env.read(at, &mut ty) {
            return false;
        }
        if u32::from_le_bytes(ty) != HVMSG_NONE {
            let mut flags = [0u8; 1];
            if env.read(at + 5, &mut flags) {
                flags[0] |= 1;
                env.write(at + 5, &flags);
            }
            return false;
        }
        env.write(at, msg) && self.set_irq(sint, env)
    }

    /// The timer expired: its message or its direct interrupt
    /// (`stimer_expiration`).
    fn expire(&mut self, i: usize, env: &mut dyn Env) {
        let t = self.stimer[i];
        let ok = if t.config & cfg::DIRECT != 0 {
            env.irq(cfg::vector(t.config))
        } else {
            let mut m = [0u8; 16 + TIMER_PAYLOAD as usize];
            m[0..4].copy_from_slice(&HVMSG_TIMER_EXPIRED.to_le_bytes());
            m[4] = TIMER_PAYLOAD;
            m[16..20].copy_from_slice(&(i as u32).to_le_bytes());
            m[24..32].copy_from_slice(&t.exp_time.to_le_bytes());
            m[32..40].copy_from_slice(&env.now().to_le_bytes());
            self.deliver_msg(cfg::sint(t.config), &m, env)
        };
        let t = &mut self.stimer[i];
        t.msg_pending = !ok;
        if ok && t.config & cfg::PERIODIC == 0 {
            t.config &= !cfg::ENABLE;
        }
    }

    /// Set the timer going from now (`stimer_start`).
    fn start(&mut self, i: usize, now: u64) {
        let t = &mut self.stimer[i];
        if t.config & cfg::PERIODIC != 0 {
            if t.exp_time == 0 {
                t.exp_time = now + t.count;
            } else if now >= t.exp_time {
                let rem = (now - t.exp_time) % t.count;
                t.exp_time = now + (t.count - rem);
            }
            t.deadline = Some(t.exp_time);
            return;
        }
        t.exp_time = t.count;
        if now >= t.count {
            // Already past: expires right away (TLFS 15.3.1).
            t.pending = true;
        } else {
            t.deadline = Some(t.count);
        }
    }

    /// Before an entry: fire the timers that are due and start the ones
    /// that should run (`kvm_hv_process_stimers`). Returns when the
    /// nearest one is due (reference ticks), for the host timer.
    pub fn process(&mut self, env: &mut dyn Env) -> Option<u64> {
        for _ in 0..8 {
            let now = env.now();
            let mut again = false;
            for i in 0..4 {
                let t = &mut self.stimer[i];
                if let Some(d) = t.deadline {
                    if now >= d {
                        t.deadline = None;
                        t.pending = true;
                    }
                }
                if !core::mem::take(&mut t.pending) || t.config & cfg::ENABLE == 0 {
                    continue;
                }
                if t.exp_time != 0 && now >= t.exp_time {
                    self.expire(i, env);
                }
                let t = self.stimer[i];
                if t.config & cfg::ENABLE != 0 && t.count != 0 {
                    if !t.msg_pending {
                        self.start(i, now);
                        again |= self.stimer[i].pending;
                    }
                } else {
                    self.cleanup(i);
                }
            }
            if !again {
                break;
            }
        }
        self.stimer.iter().filter_map(|t| t.deadline).min()
    }
}

/// A hypercall's input (`struct kvm_hv_hcall`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hcall {
    pub param: u64,
    pub ingpa: u64,
    pub outgpa: u64,
}

/// What the caller does with a hypercall.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HcallDo {
    /// Done here: this goes in RAX.
    Result(u64),
    /// `HvSignalEvent` on connection `conn`: signal its eventfd if one is
    /// registered (result SUCCESS), else on to user space.
    SignalEvent(u32),
    /// `KVM_EXIT_HYPERV_HCALL`.
    User,
}

impl Hcall {
    pub fn code(&self) -> u16 {
        self.param as u16
    }

    pub fn fast(&self) -> bool {
        self.param & (1 << 16) != 0
    }

    fn rep(&self) -> bool {
        (self.param >> 32) & 0xfff != 0 || (self.param >> 48) & 0xfff != 0
    }

    fn var_cnt(&self) -> u64 {
        (self.param >> 17) & 0x3ff
    }
}

/// Reserved bits of the hypercall input value.
const HCALL_RSVD: u64 = (0xf << 60) | (0xf << 44) | (0x1f << 27);

/// Decide a hypercall (`kvm_hv_hypercall`); `read` fetches a slow call's
/// 8-byte input from guest memory. `synic` is the vCPU's SynIC is on.
pub fn hypercall(h: &mut Hcall, synic: bool, read: &mut dyn FnMut(u64) -> Option<u64>) -> HcallDo {
    if h.param & HCALL_RSVD != 0 {
        return HcallDo::Result(status::INVALID_HYPERCALL_INPUT);
    }
    let plain = !h.rep() && h.var_cnt() == 0;
    match h.code() {
        call::NOTIFY_LONG_SPIN_WAIT if plain => HcallDo::Result(status::SUCCESS),
        call::SIGNAL_EVENT if plain => {
            if !h.fast() {
                if h.ingpa & 7 != 0 {
                    return HcallDo::Result(status::INVALID_ALIGNMENT);
                }
                match read(h.ingpa) {
                    Some(v) => h.ingpa = v,
                    None => return HcallDo::Result(status::INVALID_ALIGNMENT),
                }
            }
            if h.ingpa & 0xffff_0000_0000 != 0 {
                return post(synic);
            }
            if h.ingpa & !CONN_ID_MASK != 0 {
                return HcallDo::Result(status::INVALID_HYPERCALL_INPUT);
            }
            HcallDo::SignalEvent(h.ingpa as u32)
        }
        call::POST_MESSAGE if plain => post(synic),
        call::NOTIFY_LONG_SPIN_WAIT | call::SIGNAL_EVENT | call::POST_MESSAGE => {
            HcallDo::Result(status::INVALID_HYPERCALL_INPUT)
        }
        _ => HcallDo::Result(status::INVALID_HYPERCALL_CODE),
    }
}

/// An event no eventfd took, or a message: user space, when it can take
/// them.
pub fn post(synic: bool) -> HcallDo {
    if synic {
        HcallDo::User
    } else {
        HcallDo::Result(status::INVALID_HYPERCALL_INPUT)
    }
}

/// `KVM_GET_SUPPORTED_HV_CPUID`: leaves 0x40000000-0x40000005 as
/// `(function, eax, ebx, ecx, edx)`.
pub fn supported_cpuid(max_vcpus: u32) -> [(u32, u32, u32, u32, u32); 6] {
    // VP_RUNTIME no, TIME_REF_COUNT, SYNIC, SYNTIMERS, APIC_ACCESS no,
    // HYPERCALL, VP_INDEX, REFERENCE_TSC.
    let feat_a = (1 << 1) | (1 << 2) | (1 << 3) | (1 << 5) | (1 << 6) | (1 << 9);
    // POST_MESSAGES, SIGNAL_EVENTS.
    let feat_b = (1 << 4) | (1 << 5);
    // STIMER_DIRECT_MODE_AVAILABLE.
    let feat_d = 1 << 19;
    [
        // "Linux KVM Hv".
        (
            0x4000_0000,
            0x4000_0005,
            0x756e_694c,
            0x564b_2078,
            0x7648_204d,
        ),
        // "Hv#1".
        (0x4000_0001, 0x3123_7648, 0, 0, 0),
        // Build 0x3839, version 10.0.
        (0x4000_0002, 0x0000_3839, 0x000a_0000, 0, 0),
        (0x4000_0003, feat_a, feat_b, 0, feat_d),
        // Relaxed timing; spinlock retries: never notify.
        (0x4000_0004, 1 << 5, 0xffff_ffff, 0, 0),
        (0x4000_0005, max_vcpus, 0, 0, 0),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use alloc::vec::Vec;

    struct Fake {
        now: u64,
        mem: BTreeMap<u64, u8>,
        irqs: Vec<u8>,
        acks: Vec<u8>,
        refuse_irq: bool,
    }

    impl Fake {
        fn new() -> Self {
            Fake {
                now: 1000,
                mem: BTreeMap::new(),
                irqs: Vec::new(),
                acks: Vec::new(),
                refuse_irq: false,
            }
        }
        fn u32_at(&self, a: u64) -> u32 {
            let mut b = [0u8; 4];
            for (i, x) in b.iter_mut().enumerate() {
                *x = *self.mem.get(&(a + i as u64)).unwrap_or(&0);
            }
            u32::from_le_bytes(b)
        }
        fn byte(&self, a: u64) -> u8 {
            *self.mem.get(&a).unwrap_or(&0)
        }
    }

    impl Env for Fake {
        fn now(&self) -> u64 {
            self.now
        }
        fn read(&mut self, gpa: u64, buf: &mut [u8]) -> bool {
            for (i, x) in buf.iter_mut().enumerate() {
                *x = self.byte(gpa + i as u64);
            }
            true
        }
        fn write(&mut self, gpa: u64, buf: &[u8]) -> bool {
            for (i, x) in buf.iter().enumerate() {
                self.mem.insert(gpa + i as u64, *x);
            }
            true
        }
        fn irq(&mut self, vector: u8) -> bool {
            if self.refuse_irq {
                return false;
            }
            self.irqs.push(vector);
            true
        }
        fn acked(&mut self, sint: u8) {
            self.acks.push(sint);
        }
        fn hypercall_insn(&self) -> [u8; 3] {
            [0x0f, 0x01, 0xd9]
        }
    }

    fn vp() -> (VpHv, Partition, Fake) {
        let mut v = VpHv::new(0);
        v.active = true;
        v.synic2 = true;
        (v, Partition::new(1_000_000_000), Fake::new())
    }

    #[test]
    fn time_ref_counts_100ns_ticks_of_the_tsc() {
        let p = Partition::new(2_000_000_000);
        // 2 GHz: 200 TSC ticks per reference tick.
        let t = p.time_ref(2_000_000_000);
        assert!((9_999_999..=10_000_000).contains(&t));
        assert!(p.time_ref(400) <= 2);
        // Monotonic.
        assert!(p.time_ref(1 << 40) <= p.time_ref((1 << 40) + 1));
    }

    #[test]
    fn hypercall_page_needs_the_guest_os_id_first() {
        let (mut v, mut p, mut e) = vp();
        v.set_msr(&mut p, msr::HYPERCALL, 0x5000 | 1, false, &mut e)
            .unwrap();
        assert_eq!(p.hypercall, 0);
        assert!(e.mem.is_empty());
        v.set_msr(&mut p, msr::GUEST_OS_ID, 0x8f00 << 48, false, &mut e)
            .unwrap();
        v.set_msr(&mut p, msr::HYPERCALL, 0x5000 | 1, false, &mut e)
            .unwrap();
        assert_eq!(p.hypercall, 0x5001);
        assert_eq!(e.u32_at(0x5000), 0xc3d9_010f);
        assert!(p.hypercalls());
        // Clearing the guest OS id turns the page off.
        v.set_msr(&mut p, msr::GUEST_OS_ID, 0, false, &mut e)
            .unwrap();
        assert_eq!(p.hypercall, 0x5000);
    }

    #[test]
    fn reference_tsc_page_carries_sequence_and_scale() {
        let (mut v, mut p, mut e) = vp();
        v.set_msr(&mut p, msr::REFERENCE_TSC, 0x7000 | 1, false, &mut e)
            .unwrap();
        assert_eq!(v.get_msr(&p, msr::REFERENCE_TSC, false, &e), Some(0x7001));
        assert_eq!(e.u32_at(0x7000), 1);
        let scale = e.u32_at(0x7008) as u64 | (e.u32_at(0x700c) as u64) << 32;
        assert_eq!(scale, p.scale);
        v.set_msr(&mut p, msr::REFERENCE_TSC, 0, false, &mut e)
            .unwrap();
        assert_eq!(p.ref_tsc, 0);
    }

    #[test]
    fn synic_msrs_need_the_synic_and_report_to_user_space() {
        let (mut v, mut p, mut e) = vp();
        v.active = false;
        assert_eq!(v.get_msr(&p, msr::SCONTROL, false, &e), None);
        assert_eq!(v.set_msr(&mut p, msr::SCONTROL, 1, false, &mut e), None);
        // User space may still zero them.
        assert_eq!(
            v.set_msr(&mut p, msr::SCONTROL, 0, true, &mut e),
            Some(Wrote::Done)
        );
        v.active = true;
        assert_eq!(
            v.set_msr(&mut p, msr::SIMP, 0x9001, false, &mut e),
            Some(Wrote::SynicExit(msr::SIMP))
        );
        assert_eq!(v.get_msr(&p, msr::SIMP, false, &e), Some(0x9001));
        assert_eq!(v.get_msr(&p, msr::SVERSION, false, &e), Some(1));
        assert_eq!(v.get_msr(&p, msr::EOM, false, &e), Some(0));
        // SVERSION is read-only to the guest.
        assert_eq!(v.set_msr(&mut p, msr::SVERSION, 2, false, &mut e), None);
        // A vector below 16 only masked.
        assert_eq!(v.set_msr(&mut p, msr::SINT0, 5, false, &mut e), None);
        assert_eq!(
            v.set_msr(&mut p, msr::SINT0, SINT_MASKED, false, &mut e),
            Some(Wrote::Sints)
        );
        // VP_INDEX only from user space.
        assert_eq!(v.set_msr(&mut p, msr::VP_INDEX, 3, false, &mut e), None);
        assert!(v.set_msr(&mut p, msr::VP_INDEX, 3, true, &mut e).is_some());
        assert_eq!(v.get_msr(&p, msr::VP_INDEX, false, &e), Some(3));
    }

    #[test]
    fn sints_raise_their_vector_and_track_auto_eoi() {
        let (mut v, mut p, mut e) = vp();
        v.set_msr(&mut p, msr::SINT0 + 2, 0xb2, false, &mut e)
            .unwrap();
        v.set_msr(&mut p, msr::SINT0 + 3, 0xb3 | SINT_AUTO_EOI, false, &mut e)
            .unwrap();
        let (all, auto) = v.vectors();
        assert_eq!(all[2], (1 << (0xb2 - 128)) | (1 << (0xb3 - 128)));
        assert_eq!(auto[2], 1 << (0xb3 - 128));
        assert!(v.set_irq(2, &mut e));
        assert!(!v.set_irq(4, &mut e), "masked");
        assert_eq!(e.irqs, [0xb2]);
        // The EOI of 0xb2 acknowledges SINT 2.
        v.eoi(0xb2, &mut e);
        assert_eq!(e.acks, [2]);
        // EOM acknowledges them all.
        e.acks.clear();
        v.set_msr(&mut p, msr::EOM, 0, false, &mut e).unwrap();
        assert_eq!(e.acks.len(), 16);
    }

    fn simp(v: &mut VpHv, p: &mut Partition, e: &mut Fake) {
        v.set_msr(p, msr::SIMP, 0x10000 | 1, false, e).unwrap();
        v.set_msr(p, msr::SCONTROL, 1, false, e).unwrap();
        v.set_msr(p, msr::SINT0 + 2, 0xf1, false, e).unwrap();
    }

    const CFG_SINT2: u64 = cfg::ENABLE | (2 << 16);

    #[test]
    fn one_shot_timer_posts_a_message_once() {
        let (mut v, mut p, mut e) = vp();
        simp(&mut v, &mut p, &mut e);
        v.set_msr(
            &mut p,
            msr::STIMER0_CONFIG + 1,
            e.now + 10_000,
            false,
            &mut e,
        )
        .unwrap();
        v.set_msr(&mut p, msr::STIMER0_CONFIG, CFG_SINT2, false, &mut e)
            .unwrap();
        assert_eq!(v.process(&mut e), Some(11_000));
        assert!(e.irqs.is_empty());
        e.now = 11_000;
        assert_eq!(v.process(&mut e), None);
        assert_eq!(e.irqs, [0xf1]);
        let at = 0x10000 + 2 * MSG_SIZE;
        assert_eq!(e.u32_at(at), HVMSG_TIMER_EXPIRED);
        assert_eq!(e.byte(at + 4), TIMER_PAYLOAD);
        assert_eq!(e.u32_at(at + 16), 0, "timer index");
        assert_eq!(e.u32_at(at + 24), 11_000, "expiration time");
        // One-shot: off now.
        assert_eq!(
            v.get_msr(&p, msr::STIMER0_CONFIG, false, &e).unwrap() & 1,
            0
        );
    }

    #[test]
    fn periodic_timer_keeps_its_phase() {
        let (mut v, mut p, mut e) = vp();
        simp(&mut v, &mut p, &mut e);
        v.set_msr(&mut p, msr::STIMER0_CONFIG + 3, 100, false, &mut e)
            .unwrap();
        v.set_msr(
            &mut p,
            msr::STIMER0_CONFIG + 2,
            CFG_SINT2 | cfg::PERIODIC | (1 << 12) | (0xf3 << 4),
            false,
            &mut e,
        )
        .unwrap();
        // Direct mode: the vector, no message.
        assert_eq!(v.process(&mut e), Some(1100));
        for n in 1..=5u64 {
            e.now = 1000 + n * 100 + 7;
            assert_eq!(v.process(&mut e), Some(1000 + (n + 1) * 100));
        }
        assert_eq!(e.irqs, [0xf3; 5]);
        assert_eq!(e.u32_at(0x10000 + 2 * MSG_SIZE), 0);
    }

    #[test]
    fn busy_slot_sets_pending_and_waits_for_eom() {
        let (mut v, mut p, mut e) = vp();
        simp(&mut v, &mut p, &mut e);
        let at = 0x10000 + 2 * MSG_SIZE;
        e.write(at, &HVMSG_TIMER_EXPIRED.to_le_bytes());
        v.set_msr(&mut p, msr::STIMER0_CONFIG + 1, e.now + 10, false, &mut e)
            .unwrap();
        v.set_msr(&mut p, msr::STIMER0_CONFIG, CFG_SINT2, false, &mut e)
            .unwrap();
        e.now += 10;
        assert_eq!(v.process(&mut e), None);
        assert!(e.irqs.is_empty());
        assert_eq!(e.byte(at + 5) & 1, 1, "msg_pending flag");
        assert!(v.stimer[0].msg_pending);
        // Still busy until the guest frees the slot and writes EOM.
        assert_eq!(v.process(&mut e), None);
        assert!(e.irqs.is_empty());
        e.write(at, &0u32.to_le_bytes());
        v.set_msr(&mut p, msr::EOM, 0, false, &mut e).unwrap();
        v.process(&mut e);
        assert_eq!(e.irqs, [0xf1]);
        assert!(!v.stimer[0].msg_pending);
    }

    #[test]
    fn auto_enable_starts_on_the_count_write() {
        let (mut v, mut p, mut e) = vp();
        simp(&mut v, &mut p, &mut e);
        v.set_msr(
            &mut p,
            msr::STIMER0_CONFIG + 2,
            (2 << 16) | cfg::AUTO_ENABLE,
            false,
            &mut e,
        )
        .unwrap();
        assert_eq!(v.process(&mut e), None, "not enabled yet");
        v.set_msr(&mut p, msr::STIMER0_CONFIG + 3, e.now + 50, false, &mut e)
            .unwrap();
        assert_eq!(v.process(&mut e), Some(1050));
        // A count of 0 stops it.
        v.set_msr(&mut p, msr::STIMER0_CONFIG + 3, 0, false, &mut e)
            .unwrap();
        assert_eq!(v.process(&mut e), None);
        assert!(!v.timers_on());
    }

    #[test]
    fn past_one_shot_fires_at_once() {
        let (mut v, mut p, mut e) = vp();
        simp(&mut v, &mut p, &mut e);
        v.set_msr(&mut p, msr::STIMER0_CONFIG + 1, 5, false, &mut e)
            .unwrap();
        v.set_msr(&mut p, msr::STIMER0_CONFIG, CFG_SINT2, false, &mut e)
            .unwrap();
        assert_eq!(v.process(&mut e), None);
        assert_eq!(e.irqs, [0xf1]);
    }

    #[test]
    fn hypercalls_decide_as_kvm() {
        let mut no_read = |_| None;
        let mut h = Hcall {
            param: call::SIGNAL_EVENT as u64 | 1 << 16,
            ingpa: 0x21,
            outgpa: 0,
        };
        assert_eq!(
            hypercall(&mut h, true, &mut no_read),
            HcallDo::SignalEvent(0x21)
        );
        // A flag number: no eventfd can take it, on to user space.
        h.ingpa = 1 << 32 | 0x21;
        assert_eq!(hypercall(&mut h, true, &mut no_read), HcallDo::User);
        h.ingpa = 1 << 50;
        assert_eq!(
            hypercall(&mut h, true, &mut no_read),
            HcallDo::Result(status::INVALID_HYPERCALL_INPUT)
        );
        // Slow: the input is read from memory.
        let mut h = Hcall {
            param: call::SIGNAL_EVENT as u64,
            ingpa: 0x3000,
            outgpa: 0,
        };
        let mut read = |a: u64| (a == 0x3000).then_some(0x22);
        assert_eq!(
            hypercall(&mut h, true, &mut read),
            HcallDo::SignalEvent(0x22)
        );
        let mut h = Hcall {
            param: call::POST_MESSAGE as u64,
            ingpa: 0x3000,
            outgpa: 0,
        };
        assert_eq!(hypercall(&mut h, true, &mut no_read), HcallDo::User);
        assert_eq!(
            hypercall(&mut h, false, &mut no_read),
            HcallDo::Result(status::INVALID_HYPERCALL_INPUT)
        );
        let mut h = Hcall {
            param: 0x1234,
            ingpa: 0,
            outgpa: 0,
        };
        assert_eq!(
            hypercall(&mut h, true, &mut no_read),
            HcallDo::Result(status::INVALID_HYPERCALL_CODE)
        );
        let mut h = Hcall {
            param: call::POST_MESSAGE as u64 | 1 << 60,
            ingpa: 0,
            outgpa: 0,
        };
        assert_eq!(
            hypercall(&mut h, true, &mut no_read),
            HcallDo::Result(status::INVALID_HYPERCALL_INPUT)
        );
    }

    #[test]
    fn supported_cpuid_offers_what_is_implemented() {
        let c = supported_cpuid(288);
        assert_eq!(c[0].0, 0x4000_0000);
        assert_eq!(c[1].1, 0x3123_7648);
        let f = c[3];
        assert_ne!(f.1 & (1 << 2), 0, "SynIC");
        assert_ne!(f.1 & (1 << 9), 0, "reference TSC");
        assert_eq!(f.1 & (1 << 4), 0, "no APIC access MSRs");
        assert_ne!(f.4 & (1 << 19), 0, "direct timers");
        assert_eq!(c[5].1, 288);
        assert!(msr_list().all(hv_msr));
    }
}
