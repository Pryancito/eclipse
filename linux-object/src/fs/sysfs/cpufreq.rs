//! `/sys/devices/system/cpu/cpufreq/` (`policyN/`, `boost`), the `cpuN/cpufreq`
//! link, and the drivers' own directories `/sys/devices/system/cpu/intel_pstate/`
//! and `amd_pstate/`: the `cpufreq` core's files for `intel_pstate`,
//! `intel_cpufreq`, `amd-pstate-epp`, `amd-pstate` and `acpi-cpufreq`, with
//! Linux's names, modes and formats.
//!
//! One policy per CPU, as all of these drivers make them on x86, so
//! `affected_cpus` and `related_cpus` name the CPU alone. A machine where no
//! driver took a CPU (a VM, a part without HWP/CPPC/EIST, `status=off`) has
//! no `policyN` and no `cpuN/cpufreq`, which is what Linux shows there too;
//! `cpufreq/` itself is always present, as `cpufreq_core_init` makes it.

use super::*;
use kernel_hal::cpufreq::{
    epp_text, parse_epp, Driver, Family, Global, GlobalSetting, Governor, Policy, SetError,
    Setting, Status, AVAILABLE_PREFERENCES,
};

/// One file of a policy directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Attr {
    AffectedCpus,
    AmdHighestPerf,
    AmdHwPrefcore,
    AmdLowestNonlinearFreq,
    AmdMaxFreq,
    AmdPrefcoreRanking,
    BaseFrequency,
    Boost,
    CpuinfoCurFreq,
    CpuinfoMaxFreq,
    CpuinfoMinFreq,
    CpuinfoTransitionLatency,
    EppAvailable,
    Epp,
    FreqdomainCpus,
    RelatedCpus,
    ScalingAvailableFrequencies,
    ScalingAvailableGovernors,
    ScalingCurFreq,
    ScalingDriver,
    ScalingGovernor,
    ScalingMaxFreq,
    ScalingMinFreq,
    ScalingSetspeed,
}

/// Every file, in the order `ls` lists them, and its name.
const ATTRS: &[(Attr, &str)] = &[
    (Attr::AffectedCpus, "affected_cpus"),
    (Attr::AmdHighestPerf, "amd_pstate_highest_perf"),
    (Attr::AmdHwPrefcore, "amd_pstate_hw_prefcore"),
    (
        Attr::AmdLowestNonlinearFreq,
        "amd_pstate_lowest_nonlinear_freq",
    ),
    (Attr::AmdMaxFreq, "amd_pstate_max_freq"),
    (Attr::AmdPrefcoreRanking, "amd_pstate_prefcore_ranking"),
    (Attr::BaseFrequency, "base_frequency"),
    (Attr::Boost, "boost"),
    (Attr::CpuinfoCurFreq, "cpuinfo_cur_freq"),
    (Attr::CpuinfoMaxFreq, "cpuinfo_max_freq"),
    (Attr::CpuinfoMinFreq, "cpuinfo_min_freq"),
    (Attr::CpuinfoTransitionLatency, "cpuinfo_transition_latency"),
    (
        Attr::EppAvailable,
        "energy_performance_available_preferences",
    ),
    (Attr::Epp, "energy_performance_preference"),
    (Attr::FreqdomainCpus, "freqdomain_cpus"),
    (Attr::RelatedCpus, "related_cpus"),
    (
        Attr::ScalingAvailableFrequencies,
        "scaling_available_frequencies",
    ),
    (
        Attr::ScalingAvailableGovernors,
        "scaling_available_governors",
    ),
    (Attr::ScalingCurFreq, "scaling_cur_freq"),
    (Attr::ScalingDriver, "scaling_driver"),
    (Attr::ScalingGovernor, "scaling_governor"),
    (Attr::ScalingMaxFreq, "scaling_max_freq"),
    (Attr::ScalingMinFreq, "scaling_min_freq"),
    (Attr::ScalingSetspeed, "scaling_setspeed"),
];

impl Attr {
    /// Whether the driver has this file. `base_frequency` and the
    /// preference files are `intel_pstate`'s `hwp_cpufreq_attrs` (HWP only)
    /// and `amd-pstate-epp`'s; the `amd_pstate_*` files are `amd-pstate`'s;
    /// `boost` is the core's, for a driver with `set_boost`; the frequency
    /// table, `cpuinfo_cur_freq` (`->get`) and `freqdomain_cpus` are
    /// `acpi-cpufreq`'s.
    fn present(self, p: &Policy, g: &Global) -> bool {
        let d = p.driver;
        match self {
            Attr::AmdHighestPerf
            | Attr::AmdHwPrefcore
            | Attr::AmdLowestNonlinearFreq
            | Attr::AmdMaxFreq
            | Attr::AmdPrefcoreRanking => d.is_amd(),
            Attr::BaseFrequency => d.is_intel() && g.hwp,
            Attr::Boost => g.boost_supported && !d.is_intel(),
            Attr::Epp | Attr::EppAvailable => {
                p.has_epp
                    && matches!(
                        d,
                        Driver::IntelPstate | Driver::IntelCpufreq | Driver::AmdPstateEpp
                    )
            }
            Attr::CpuinfoCurFreq | Attr::FreqdomainCpus | Attr::ScalingAvailableFrequencies => {
                d == Driver::AcpiCpufreq
            }
            _ => true,
        }
    }

    /// `0644` for what is writable, `0400` for `cpuinfo_cur_freq`
    /// (`cpufreq_freq_attr_ro_perm`, root only), `0444` for the rest.
    fn mode(self) -> u32 {
        match self {
            Attr::Boost
            | Attr::Epp
            | Attr::ScalingGovernor
            | Attr::ScalingMaxFreq
            | Attr::ScalingMinFreq
            | Attr::ScalingSetspeed => 0o644,
            Attr::CpuinfoCurFreq => 0o400,
            _ => 0o444,
        }
    }
}

/// What the machine looks like to one read: the measured frequency of the
/// CPU's last tick, the table frequency last asked of it, and whether the
/// CPUs' highest performance differs (AMD preferred cores).
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Now {
    pub cur_khz: Option<u32>,
    pub table_khz: Option<u32>,
    pub hw_prefcore: bool,
}

fn enabled(b: bool) -> &'static str {
    if b {
        "enabled\n"
    } else {
        "disabled\n"
    }
}

/// What a file reads.
pub(super) fn attr_text(attr: Attr, cpu: usize, p: &Policy, now: Now) -> String {
    let amd = p.driver.is_amd();
    match attr {
        Attr::AffectedCpus | Attr::RelatedCpus | Attr::FreqdomainCpus => format!("{}\n", cpu),
        Attr::AmdHighestPerf | Attr::AmdPrefcoreRanking => format!("{}\n", p.caps.highest),
        Attr::AmdHwPrefcore => enabled(now.hw_prefcore).into(),
        Attr::AmdLowestNonlinearFreq => format!("{}\n", p.scale.perf_to_khz(p.nonlinear)),
        Attr::AmdMaxFreq => format!("{}\n", p.scale.perf_to_khz(p.caps.highest)),
        Attr::BaseFrequency => format!("{}\n", p.base_khz()),
        Attr::Boost => format!("{}\n", p.boost as u8),
        // `get_cur_freq_on_cpu`: the table frequency the control MSR holds.
        Attr::CpuinfoCurFreq => {
            format!("{}\n", now.table_khz.or(now.cur_khz).unwrap_or(p.min_khz()))
        }
        Attr::CpuinfoMaxFreq => format!("{}\n", p.cpuinfo_max_khz()),
        Attr::CpuinfoMinFreq => format!("{}\n", p.cpuinfo_min_khz()),
        Attr::CpuinfoTransitionLatency => format!("{}\n", p.transition_latency_ns()),
        Attr::EppAvailable => format!("{}\n", AVAILABLE_PREFERENCES),
        Attr::Epp => format!("{}\n", epp_text(p.shown_epp(), amd)),
        // `show_available_freqs`: each followed by a space.
        Attr::ScalingAvailableFrequencies => {
            let mut s = String::new();
            for st in p.table {
                s += &format!("{} ", st.khz);
            }
            s + "\n"
        }
        Attr::ScalingAvailableGovernors => format!("{}\n", p.driver.available_governors()),
        // `show_scaling_cur_freq`: `arch_freq_get_on_cpu` first; with no
        // sample yet, the bottom of the range the policy allows.
        Attr::ScalingCurFreq => format!("{}\n", now.cur_khz.unwrap_or(p.min_khz())),
        Attr::ScalingDriver => format!("{}\n", p.driver.name()),
        Attr::ScalingGovernor => format!("{}\n", p.governor.name()),
        Attr::ScalingMaxFreq => format!("{}\n", p.max_khz()),
        Attr::ScalingMinFreq => format!("{}\n", p.min_khz()),
        // Only the `userspace` governor has a speed to show.
        Attr::ScalingSetspeed => match p.governor {
            Governor::Userspace => format!("{}\n", p.setspeed_khz),
            _ => "<unsupported>\n".into(),
        },
    }
}

/// What a write asks of the policy, or the errno Linux answers.
pub(super) fn parse_write(attr: Attr, text: &str, p: &Policy) -> Result<Setting> {
    let t = text.trim();
    let num = || t.parse::<u32>().map_err(|_| FsError::InvalidParam);
    match attr {
        Attr::ScalingGovernor => Governor::parse(t, p.driver)
            .map(Setting::Governor)
            .ok_or(FsError::InvalidParam),
        Attr::ScalingMinFreq => num().map(Setting::MinKhz),
        Attr::ScalingMaxFreq => num().map(Setting::MaxKhz),
        Attr::ScalingSetspeed => num().map(Setting::Setspeed),
        Attr::Epp => parse_epp(t, p.epp_default, p.driver.is_amd())
            .map(Setting::Epp)
            .ok_or(FsError::InvalidParam),
        // `store_local_boost`: 0 or 1.
        Attr::Boost => match t {
            "0" => Ok(Setting::Boost(false)),
            "1" => Ok(Setting::Boost(true)),
            _ => Err(FsError::InvalidParam),
        },
        _ => Err(FsError::NotPermitted),
    }
}

fn set_error(e: SetError) -> FsError {
    match e {
        SetError::Busy => FsError::Busy,
        SetError::NotSupported => FsError::OpNotSupported,
        SetError::Invalid => FsError::InvalidParam,
        SetError::Perm => FsError::NotPermitted,
        SetError::Again => FsError::Again,
    }
}

fn file_metadata(ino: usize, mode: u32) -> Metadata {
    let mut m = dir_metadata(ino);
    m.type_ = FileType::File;
    m.mode = mode as _;
    // A sysfs attribute's size is a page, whatever it holds.
    m.size = 4096;
    m
}

fn read_text(content: &str, offset: usize, buf: &mut [u8]) -> Result<usize> {
    let bytes = content.as_bytes();
    if offset >= bytes.len() {
        return Ok(0);
    }
    let len = (bytes.len() - offset).min(buf.len());
    buf[..len].copy_from_slice(&bytes[offset..offset + len]);
    Ok(len)
}

fn dir_poll() -> Result<PollStatus> {
    Ok(PollStatus {
        read: true,
        write: false,
        error: false,
        hangup: false,
    })
}

// ── cpufreq/ ─────────────────────────────────────────────────────────────────

/// `/sys/devices/system/cpu/cpufreq`.
pub(super) struct CpufreqDirINode;

fn policy_cpus() -> Vec<usize> {
    (0..kernel_hal::cpu::cpu_count() as usize)
        .filter(|&c| kernel_hal::cpu::cpufreq_policy(c).is_some())
        .collect()
}

/// `cpufreq/boost` exists while a driver that can switch boost is registered.
fn has_global_boost() -> bool {
    kernel_hal::cpu::cpufreq_global()
        .is_some_and(|g| g.boost_supported && g.driver().is_some_and(|d| !d.is_intel()))
}

impl CpufreqDirINode {
    fn names(&self) -> Vec<String> {
        let mut names = Vec::new();
        if has_global_boost() {
            names.push(String::from("boost"));
        }
        names.extend(policy_cpus().iter().map(|c| format!("policy{}", c)));
        if schedutil_in_use() {
            names.push(String::from("schedutil"));
        }
        names
    }
}

impl INode for CpufreqDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn poll(&self) -> Result<PollStatus> {
        dir_poll()
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::CPUFREQ))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(SysFS)
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(CpufreqDirINode)),
            ".." => Ok(Arc::new(SysDevicesSystemCpuDirINode)),
            "boost" if has_global_boost() => Ok(Arc::new(GlobalAttrINode { attr: GAttr::Boost })),
            "schedutil" if schedutil_in_use() => Ok(Arc::new(SchedutilDirINode)),
            _ => {
                let cpu = name
                    .strip_prefix("policy")
                    .and_then(|n| n.parse::<usize>().ok())
                    .ok_or(FsError::EntryNotFound)?;
                if policy_cpus().contains(&cpu) {
                    Ok(Arc::new(PolicyDirINode { cpu }))
                } else {
                    Err(FsError::EntryNotFound)
                }
            }
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &self.names())
    }
}

// ── cpufreq/schedutil/ ───────────────────────────────────────────────────────

/// The governor's tunables directory exists while a policy runs it
/// (`sugov_init` makes it for the first, `sugov_exit` drops it after the
/// last); x86 has no per-policy governor, so it sits in `cpufreq/`.
fn schedutil_in_use() -> bool {
    policy_cpus().iter().any(|&c| {
        kernel_hal::cpu::cpufreq_policy(c).is_some_and(|p| p.governor == Governor::Schedutil)
    })
}

/// `cpufreq/schedutil/`.
struct SchedutilDirINode;

impl INode for SchedutilDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn poll(&self) -> Result<PollStatus> {
        dir_poll()
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::SCHEDUTIL))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(SysFS)
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SchedutilDirINode)),
            ".." => Ok(Arc::new(CpufreqDirINode)),
            "rate_limit_us" => Ok(Arc::new(RateLimitINode)),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &[String::from("rate_limit_us")])
    }
}

/// `rate_limit_us` as `rate_limit_us_store` takes it: `kstrtouint`, so a
/// trailing newline is fine and anything else is `-EINVAL`.
pub(super) fn parse_rate_limit(text: &str) -> Result<u32> {
    let t = text.strip_suffix('\n').unwrap_or(text);
    t.parse::<u32>().map_err(|_| FsError::InvalidParam)
}

/// `cpufreq/schedutil/rate_limit_us` (0644).
struct RateLimitINode;

impl INode for RateLimitINode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        read_text(
            &format!("{}\n", kernel_hal::schedutil::rate_limit_us()),
            offset,
            buf,
        )
    }

    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize> {
        let text = core::str::from_utf8(buf).map_err(|_| FsError::InvalidParam)?;
        kernel_hal::schedutil::set_rate_limit_us(parse_rate_limit(text)?);
        Ok(buf.len())
    }

    /// `>` in a shell opens with `O_TRUNC`; kernfs takes and drops it.
    fn resize(&self, _len: usize) -> Result<()> {
        Ok(())
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: true,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(file_metadata(ino::SCHEDUTIL, 0o644))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(SysFS)
    }
}

/// The `cpuN/cpufreq` link, where CPU `cpu` has a policy.
pub(super) fn cpu_link(cpu: usize) -> Option<Arc<dyn INode>> {
    kernel_hal::cpu::cpufreq_policy(cpu)?;
    Some(Arc::new(Pseudo::new(
        &format!("../cpufreq/policy{}", cpu),
        FileType::SymLink,
    )))
}

/// `policyN/`.
struct PolicyDirINode {
    cpu: usize,
}

impl PolicyDirINode {
    fn names(&self) -> Vec<&'static str> {
        let Some(p) = kernel_hal::cpu::cpufreq_policy(self.cpu) else {
            return Vec::new();
        };
        let Some(g) = kernel_hal::cpu::cpufreq_global() else {
            return Vec::new();
        };
        ATTRS
            .iter()
            .filter(|(a, _)| a.present(&p, &g))
            .map(|(_, n)| *n)
            .collect()
    }
}

impl INode for PolicyDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn poll(&self) -> Result<PollStatus> {
        dir_poll()
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::CPUFREQ_POLICY + self.cpu))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(SysFS)
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(PolicyDirINode { cpu: self.cpu })),
            ".." => Ok(Arc::new(CpufreqDirINode)),
            _ => {
                if !self.names().contains(&name) {
                    return Err(FsError::EntryNotFound);
                }
                let attr = ATTRS
                    .iter()
                    .find(|(_, n)| *n == name)
                    .map(|(a, _)| *a)
                    .ok_or(FsError::EntryNotFound)?;
                Ok(Arc::new(PolicyAttrINode {
                    cpu: self.cpu,
                    attr,
                }))
            }
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &self.names())
    }
}

/// Whether the CPUs' highest performance differs: AMD's preferred cores
/// (`amd_pstate_hw_prefcore`).
fn hw_prefcore() -> bool {
    let mut seen = None;
    for c in policy_cpus() {
        let Some(p) = kernel_hal::cpu::cpufreq_policy(c) else {
            continue;
        };
        match seen {
            None => seen = Some(p.caps.highest),
            Some(h) if h != p.caps.highest => return true,
            _ => {}
        }
    }
    false
}

/// One file of `policyN/`, read fresh on every read.
struct PolicyAttrINode {
    cpu: usize,
    attr: Attr,
}

impl PolicyAttrINode {
    fn text(&self) -> Result<String> {
        let p = kernel_hal::cpu::cpufreq_policy(self.cpu).ok_or(FsError::NoDevice)?;
        let now = Now {
            cur_khz: kernel_hal::cpu::cpufreq_cur_khz(self.cpu),
            table_khz: kernel_hal::cpu::cpufreq_table_cur_khz(self.cpu),
            hw_prefcore: self.attr == Attr::AmdHwPrefcore && hw_prefcore(),
        };
        Ok(attr_text(self.attr, self.cpu, &p, now))
    }
}

impl INode for PolicyAttrINode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        read_text(&self.text()?, offset, buf)
    }

    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize> {
        if self.attr.mode() & 0o200 == 0 {
            return Err(FsError::NotPermitted);
        }
        let text = core::str::from_utf8(buf).map_err(|_| FsError::InvalidParam)?;
        let p = kernel_hal::cpu::cpufreq_policy(self.cpu).ok_or(FsError::NoDevice)?;
        let setting = parse_write(self.attr, text, &p)?;
        kernel_hal::cpu::cpufreq_update(self.cpu, setting).map_err(set_error)?;
        Ok(buf.len())
    }

    /// `>` in a shell opens with `O_TRUNC`; kernfs takes and drops it.
    fn resize(&self, _len: usize) -> Result<()> {
        if self.attr.mode() & 0o200 == 0 {
            return Err(FsError::NotPermitted);
        }
        Ok(())
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: self.attr.mode() & 0o200 != 0,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(file_metadata(0, self.attr.mode()))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(SysFS)
    }
}

// ── intel_pstate/, amd_pstate/ and cpufreq/boost ────────────────────────────

/// One machine-wide file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GAttr {
    /// `cpufreq/boost`.
    Boost,
    // intel_pstate/
    HwpDynamicBoost,
    MaxPerfPct,
    MinPerfPct,
    NoTurbo,
    NumPstates,
    Status,
    TurboPct,
    // amd_pstate/
    Prefcore,
}

/// `intel_pstate/`'s files in `ls` order.
const INTEL_ATTRS: &[(GAttr, &str)] = &[
    (GAttr::HwpDynamicBoost, "hwp_dynamic_boost"),
    (GAttr::MaxPerfPct, "max_perf_pct"),
    (GAttr::MinPerfPct, "min_perf_pct"),
    (GAttr::NoTurbo, "no_turbo"),
    (GAttr::NumPstates, "num_pstates"),
    (GAttr::Status, "status"),
    (GAttr::TurboPct, "turbo_pct"),
];

/// `amd_pstate/`'s.
const AMD_ATTRS: &[(GAttr, &str)] = &[(GAttr::Prefcore, "prefcore"), (GAttr::Status, "status")];

impl GAttr {
    /// `hwp_dynamic_boost` only with HWP in active mode
    /// (`intel_pstate_sysfs_expose_hwp_dynamic_boost`); `turbo_pct` and
    /// `num_pstates` not on a hybrid part.
    fn present(self, g: &Global) -> bool {
        match self {
            GAttr::HwpDynamicBoost => g.hwp && g.status == Status::Active,
            GAttr::NumPstates | GAttr::TurboPct => !g.hybrid,
            _ => true,
        }
    }

    fn mode(self) -> u32 {
        match self {
            GAttr::NumPstates | GAttr::TurboPct | GAttr::Prefcore => 0o444,
            _ => 0o644,
        }
    }
}

/// What a global file reads; `Err` is the errno (`-EAGAIN` for the files
/// that need a registered driver).
pub(super) fn global_text(attr: GAttr, g: &Global) -> Result<String> {
    let off = g.status == Status::Off;
    Ok(match attr {
        GAttr::Boost => format!("{}\n", g.boost as u8),
        GAttr::HwpDynamicBoost => format!("{}\n", g.hwp_boost as u8),
        GAttr::MaxPerfPct => format!("{}\n", g.max_pct),
        GAttr::MinPerfPct => format!("{}\n", g.min_pct),
        GAttr::NoTurbo if off => return Err(FsError::Again),
        GAttr::NoTurbo => format!("{}\n", g.no_turbo as u8),
        GAttr::NumPstates | GAttr::TurboPct if off => return Err(FsError::Again),
        GAttr::NumPstates => format!("{}\n", g.num_pstates()),
        GAttr::TurboPct => format!("{}\n", g.turbo_pct()),
        GAttr::Status => format!("{}\n", g.status.text(g.family)),
        // `amd_pstate_prefcore` defaults to on.
        GAttr::Prefcore => enabled(true).into(),
    })
}

/// What a write to a global file asks for.
pub(super) fn parse_global(attr: GAttr, text: &str, g: &Global) -> Result<GlobalSetting> {
    // `sscanf(buf, "%u")`.
    let num = || {
        text.trim()
            .parse::<u32>()
            .map_err(|_| FsError::InvalidParam)
    };
    match attr {
        GAttr::Status => Status::parse(text, g.family)
            .map(GlobalSetting::Status)
            .ok_or(FsError::InvalidParam),
        GAttr::NoTurbo => num().map(GlobalSetting::NoTurbo),
        GAttr::MaxPerfPct => num().map(GlobalSetting::MaxPct),
        GAttr::MinPerfPct => num().map(GlobalSetting::MinPct),
        GAttr::HwpDynamicBoost => num().map(GlobalSetting::HwpBoost),
        // `store_boost`: `%d` in 0..=1.
        GAttr::Boost => match text.trim() {
            "0" => Ok(GlobalSetting::Boost(false)),
            "1" => Ok(GlobalSetting::Boost(true)),
            _ => Err(FsError::InvalidParam),
        },
        GAttr::NumPstates | GAttr::TurboPct | GAttr::Prefcore => Err(FsError::NotPermitted),
    }
}

/// `/sys/devices/system/cpu/intel_pstate` or `amd_pstate`.
pub(super) struct PstateDirINode {
    family: Family,
}

/// The driver directory named `name`, where this machine has it: Linux
/// makes it when the driver family initialized, and keeps it while
/// `status` is `off`.
pub(super) fn pstate_dir(name: &str) -> Option<Arc<dyn INode>> {
    let g = kernel_hal::cpu::cpufreq_global()?;
    let family = match (name, g.family) {
        ("intel_pstate", Family::Intel) => Family::Intel,
        ("amd_pstate", Family::Amd) => Family::Amd,
        _ => return None,
    };
    Some(Arc::new(PstateDirINode { family }))
}

/// The name of this machine's driver directory, if it has one.
pub(super) fn pstate_dir_name() -> Option<&'static str> {
    match kernel_hal::cpu::cpufreq_global()?.family {
        Family::Intel => Some("intel_pstate"),
        Family::Amd => Some("amd_pstate"),
        Family::Acpi => None,
    }
}

impl PstateDirINode {
    fn attrs(&self) -> &'static [(GAttr, &'static str)] {
        match self.family {
            Family::Amd => AMD_ATTRS,
            _ => INTEL_ATTRS,
        }
    }

    fn names(&self) -> Vec<&'static str> {
        let Some(g) = kernel_hal::cpu::cpufreq_global() else {
            return Vec::new();
        };
        self.attrs()
            .iter()
            .filter(|(a, _)| a.present(&g))
            .map(|(_, n)| *n)
            .collect()
    }
}

impl INode for PstateDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn poll(&self) -> Result<PollStatus> {
        dir_poll()
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::PSTATE))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(SysFS)
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(PstateDirINode {
                family: self.family,
            })),
            ".." => Ok(Arc::new(SysDevicesSystemCpuDirINode)),
            _ => {
                if !self.names().contains(&name) {
                    return Err(FsError::EntryNotFound);
                }
                let attr = self
                    .attrs()
                    .iter()
                    .find(|(_, n)| *n == name)
                    .map(|(a, _)| *a)
                    .ok_or(FsError::EntryNotFound)?;
                Ok(Arc::new(GlobalAttrINode { attr }))
            }
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &self.names())
    }
}

/// One machine-wide file, read fresh on every read.
struct GlobalAttrINode {
    attr: GAttr,
}

impl INode for GlobalAttrINode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        let g = kernel_hal::cpu::cpufreq_global().ok_or(FsError::NoDevice)?;
        read_text(&global_text(self.attr, &g)?, offset, buf)
    }

    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize> {
        if self.attr.mode() & 0o200 == 0 {
            return Err(FsError::NotPermitted);
        }
        let text = core::str::from_utf8(buf).map_err(|_| FsError::InvalidParam)?;
        let g = kernel_hal::cpu::cpufreq_global().ok_or(FsError::NoDevice)?;
        let setting = parse_global(self.attr, text, &g)?;
        kernel_hal::cpu::cpufreq_update_global(setting).map_err(set_error)?;
        Ok(buf.len())
    }

    /// `>` in a shell opens with `O_TRUNC`; kernfs takes and drops it.
    fn resize(&self, _len: usize) -> Result<()> {
        if self.attr.mode() & 0o200 == 0 {
            return Err(FsError::NotPermitted);
        }
        Ok(())
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: self.attr.mode() & 0o200 != 0,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(file_metadata(0, self.attr.mode()))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(SysFS)
    }
}

#[cfg(test)]
mod tests;
