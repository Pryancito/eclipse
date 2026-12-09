//! `/sys/devices/system/cpu/cpufreq/policyN/` and the `cpuN/cpufreq` link to
//! it: the `cpufreq` core's files for an active-mode driver (`intel_pstate`
//! with HWP, `amd-pstate-epp`), with Linux's names, modes and formats.
//!
//! One policy per CPU, as both drivers make them, so `affected_cpus` and
//! `related_cpus` name the CPU alone. A machine where no driver took a CPU
//! (a VM, a part without HWP/CPPC) has no `policyN` and no `cpuN/cpufreq`,
//! which is what Linux shows there too; `cpufreq/` itself is always present,
//! empty, as `cpufreq_core_init` makes it.

use super::*;
use kernel_hal::cpufreq::{
    epp_text, parse_epp, Governor, Policy, SetError, Setting, AVAILABLE_GOVERNORS,
    AVAILABLE_PREFERENCES,
};

/// One file of a policy directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Attr {
    AffectedCpus,
    BaseFrequency,
    CpuinfoMaxFreq,
    CpuinfoMinFreq,
    CpuinfoTransitionLatency,
    EppAvailable,
    Epp,
    RelatedCpus,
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
    (Attr::BaseFrequency, "base_frequency"),
    (Attr::CpuinfoMaxFreq, "cpuinfo_max_freq"),
    (Attr::CpuinfoMinFreq, "cpuinfo_min_freq"),
    (Attr::CpuinfoTransitionLatency, "cpuinfo_transition_latency"),
    (
        Attr::EppAvailable,
        "energy_performance_available_preferences",
    ),
    (Attr::Epp, "energy_performance_preference"),
    (Attr::RelatedCpus, "related_cpus"),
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
    /// Whether the driver has this file: `base_frequency` is
    /// `intel_pstate`'s own (`hwp_cpufreq_attrs`), and both preference files
    /// exist only where the request carries a preference.
    fn present(self, driver: &str, p: &Policy) -> bool {
        match self {
            Attr::BaseFrequency => driver == "intel_pstate",
            Attr::Epp | Attr::EppAvailable => p.has_epp,
            _ => true,
        }
    }

    /// `0644` for what `cpufreq_freq_attr_rw` / `intel_pstate` make
    /// writable, `0444` for the rest.
    fn mode(self) -> u32 {
        match self {
            Attr::Epp
            | Attr::ScalingGovernor
            | Attr::ScalingMaxFreq
            | Attr::ScalingMinFreq
            | Attr::ScalingSetspeed => 0o644,
            _ => 0o444,
        }
    }
}

/// What a file reads, given the policy, the driver's name and the measured
/// frequency of the CPU's last tick.
pub(super) fn attr_text(
    attr: Attr,
    cpu: usize,
    p: &Policy,
    driver: &str,
    cur_khz: Option<u32>,
) -> String {
    match attr {
        Attr::AffectedCpus | Attr::RelatedCpus => format!("{}\n", cpu),
        Attr::BaseFrequency => format!("{}\n", p.base_khz()),
        Attr::CpuinfoMaxFreq => format!("{}\n", p.cpuinfo_max_khz()),
        Attr::CpuinfoMinFreq => format!("{}\n", p.cpuinfo_min_khz()),
        // Active-mode drivers leave it unset.
        Attr::CpuinfoTransitionLatency => "0\n".into(),
        Attr::EppAvailable => format!("{}\n", AVAILABLE_PREFERENCES),
        Attr::Epp => format!("{}\n", epp_text(p.shown_epp())),
        Attr::ScalingAvailableGovernors => format!("{}\n", AVAILABLE_GOVERNORS),
        // `show_scaling_cur_freq`: `arch_freq_get_on_cpu` first; with no
        // sample yet, the bottom of the range the policy allows.
        Attr::ScalingCurFreq => format!("{}\n", cur_khz.unwrap_or(p.eff_min_khz())),
        Attr::ScalingDriver => format!("{}\n", driver),
        Attr::ScalingGovernor => format!("{}\n", p.governor.name()),
        Attr::ScalingMaxFreq => format!("{}\n", p.max_khz),
        Attr::ScalingMinFreq => format!("{}\n", p.eff_min_khz()),
        // Only the `userspace` governor has a speed to set.
        Attr::ScalingSetspeed => "<unsupported>\n".into(),
    }
}

/// What a write asks of the policy, or the errno Linux answers.
pub(super) fn parse_write(attr: Attr, text: &str, p: &Policy) -> Result<Setting> {
    let t = text.trim();
    match attr {
        Attr::ScalingGovernor => Governor::parse(t)
            .map(Setting::Governor)
            .ok_or(FsError::InvalidParam),
        Attr::ScalingMinFreq => t
            .parse::<u32>()
            .map(Setting::MinKhz)
            .map_err(|_| FsError::InvalidParam),
        Attr::ScalingMaxFreq => t
            .parse::<u32>()
            .map(Setting::MaxKhz)
            .map_err(|_| FsError::InvalidParam),
        Attr::Epp => parse_epp(t, p.epp_default)
            .map(Setting::Epp)
            .ok_or(FsError::InvalidParam),
        // `store_scaling_setspeed` without a `userspace` governor.
        Attr::ScalingSetspeed => Err(FsError::InvalidParam),
        _ => Err(FsError::NotPermitted),
    }
}

fn set_error(e: SetError) -> FsError {
    match e {
        SetError::Busy => FsError::Busy,
        SetError::NotSupported => FsError::OpNotSupported,
    }
}

fn file_metadata(mode: u32, size: usize) -> Metadata {
    let mut m = dir_metadata(0);
    m.type_ = FileType::File;
    m.mode = mode as _;
    m.size = size;
    m
}

/// `/sys/devices/system/cpu/cpufreq`.
pub(super) struct CpufreqDirINode;

fn policy_cpus() -> Vec<usize> {
    (0..kernel_hal::cpu::cpu_count() as usize)
        .filter(|&c| kernel_hal::cpu::cpufreq_policy(c).is_some())
        .collect()
}

impl INode for CpufreqDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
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
        let names: Vec<String> = policy_cpus()
            .iter()
            .map(|c| format!("policy{}", c))
            .collect();
        nth_entry(id, &names)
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
        let driver = kernel_hal::cpu::cpufreq_driver().unwrap_or("");
        ATTRS
            .iter()
            .filter(|(a, _)| a.present(driver, &p))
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
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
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

/// One file of `policyN/`, read fresh on every read.
struct PolicyAttrINode {
    cpu: usize,
    attr: Attr,
}

impl PolicyAttrINode {
    fn text(&self) -> Result<String> {
        let p = kernel_hal::cpu::cpufreq_policy(self.cpu).ok_or(FsError::NoDevice)?;
        let driver = kernel_hal::cpu::cpufreq_driver().unwrap_or("");
        Ok(attr_text(
            self.attr,
            self.cpu,
            &p,
            driver,
            kernel_hal::cpu::cpufreq_cur_khz(self.cpu),
        ))
    }
}

impl INode for PolicyAttrINode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        let content = self.text()?;
        let bytes = content.as_bytes();
        if offset >= bytes.len() {
            return Ok(0);
        }
        let len = (bytes.len() - offset).min(buf.len());
        buf[..len].copy_from_slice(&bytes[offset..offset + len]);
        Ok(len)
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

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: self.attr.mode() & 0o200 != 0,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        // A sysfs attribute's size is a page, whatever it holds.
        Ok(file_metadata(self.attr.mode(), 4096))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(SysFS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernel_hal::cpu_power::PerfCaps;
    use kernel_hal::cpufreq::PerfScale;

    fn policy() -> Policy {
        Policy::new(
            PerfCaps {
                highest: 50,
                base: 36,
                lowest: 8,
            },
            PerfScale {
                khz_per_unit: 100_000,
            },
            false,
            0x80,
            true,
        )
    }

    fn read(a: Attr, cur: Option<u32>) -> String {
        attr_text(a, 3, &policy(), "intel_pstate", cur)
    }

    #[test]
    fn the_files_read_like_intel_pstates() {
        assert_eq!(read(Attr::AffectedCpus, None), "3\n");
        assert_eq!(read(Attr::RelatedCpus, None), "3\n");
        assert_eq!(read(Attr::CpuinfoMaxFreq, None), "5000000\n");
        assert_eq!(read(Attr::CpuinfoMinFreq, None), "800000\n");
        assert_eq!(read(Attr::BaseFrequency, None), "3600000\n");
        assert_eq!(read(Attr::ScalingMaxFreq, None), "5000000\n");
        assert_eq!(read(Attr::ScalingMinFreq, None), "800000\n");
        assert_eq!(read(Attr::ScalingGovernor, None), "powersave\n");
        assert_eq!(read(Attr::ScalingDriver, None), "intel_pstate\n");
        assert_eq!(
            read(Attr::ScalingAvailableGovernors, None),
            "performance powersave\n"
        );
        assert_eq!(read(Attr::Epp, None), "balance_performance\n");
        assert_eq!(
            read(Attr::EppAvailable, None),
            "default performance balance_performance balance_power power\n"
        );
        assert_eq!(read(Attr::ScalingSetspeed, None), "<unsupported>\n");
        assert_eq!(read(Attr::ScalingCurFreq, Some(4_312_000)), "4312000\n");
        assert_eq!(read(Attr::ScalingCurFreq, None), "800000\n");
    }

    #[test]
    fn the_listing_is_sorted_and_per_driver() {
        let names: Vec<&str> = ATTRS.iter().map(|(_, n)| *n).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted, "ls order");
        let p = policy();
        assert!(Attr::BaseFrequency.present("intel_pstate", &p));
        assert!(!Attr::BaseFrequency.present("amd-pstate-epp", &p));
        let mut no_epp = p;
        no_epp.has_epp = false;
        assert!(!Attr::Epp.present("intel_pstate", &no_epp));
        assert!(!Attr::EppAvailable.present("intel_pstate", &no_epp));
    }

    #[test]
    fn writes_parse_like_the_store_functions() {
        let p = policy();
        assert_eq!(
            parse_write(Attr::ScalingGovernor, "performance\n", &p),
            Ok(Setting::Governor(Governor::Performance))
        );
        assert_eq!(
            parse_write(Attr::ScalingGovernor, "schedutil", &p),
            Err(FsError::InvalidParam)
        );
        assert_eq!(
            parse_write(Attr::ScalingMaxFreq, "3000000\n", &p),
            Ok(Setting::MaxKhz(3_000_000))
        );
        assert_eq!(
            parse_write(Attr::ScalingMinFreq, "3GHz", &p),
            Err(FsError::InvalidParam)
        );
        assert_eq!(
            parse_write(Attr::Epp, "default", &p),
            Ok(Setting::Epp(0x80))
        );
        assert_eq!(
            parse_write(Attr::Epp, "power\n", &p),
            Ok(Setting::Epp(0xff))
        );
        assert_eq!(
            parse_write(Attr::ScalingSetspeed, "1000000", &p),
            Err(FsError::InvalidParam)
        );
        assert_eq!(
            parse_write(Attr::CpuinfoMaxFreq, "1", &p),
            Err(FsError::NotPermitted)
        );
    }

    #[test]
    fn modes_match_linux() {
        for (a, n) in ATTRS {
            let rw = matches!(
                *n,
                "energy_performance_preference"
                    | "scaling_governor"
                    | "scaling_max_freq"
                    | "scaling_min_freq"
                    | "scaling_setspeed"
            );
            assert_eq!(a.mode(), if rw { 0o644 } else { 0o444 }, "{}", n);
        }
    }

    #[test]
    fn errors_map_to_linuxs_errno() {
        assert_eq!(set_error(SetError::Busy), FsError::Busy);
        assert_eq!(set_error(SetError::NotSupported), FsError::OpNotSupported);
    }
}
