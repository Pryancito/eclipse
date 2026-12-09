//! `/sys/devices/system/cpu/cpuidle/` and `cpuN/cpuidle/stateK/`: the
//! `cpuidle` core's files (`drivers/cpuidle/sysfs.c`), with Linux's names,
//! modes and formats.
//!
//! Where no driver registered (`cpuidle.off=1`, `idle=poll`, `idle=halt`, or
//! an architecture without one yet) neither directory exists, as in Linux,
//! where `cpuidle_init` fails before it makes them.

use super::*;
use kernel_hal::cpuidle::{self, Governor, AVAILABLE_GOVERNORS};

/// A file of `cpuidle/`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GlobalAttr {
    AvailableGovernors,
    CurrentDriver,
    CurrentGovernor,
    CurrentGovernorRo,
}

const GLOBAL_ATTRS: &[(GlobalAttr, &str)] = &[
    (GlobalAttr::AvailableGovernors, "available_governors"),
    (GlobalAttr::CurrentDriver, "current_driver"),
    (GlobalAttr::CurrentGovernor, "current_governor"),
    (GlobalAttr::CurrentGovernorRo, "current_governor_ro"),
];

impl GlobalAttr {
    fn mode(self) -> u32 {
        if self == GlobalAttr::CurrentGovernor {
            0o644
        } else {
            0o444
        }
    }
}

pub(super) fn global_text(a: GlobalAttr, driver: Option<&str>, gov: Governor) -> String {
    match a {
        GlobalAttr::AvailableGovernors => format!("{}\n", AVAILABLE_GOVERNORS),
        GlobalAttr::CurrentDriver => format!("{}\n", driver.unwrap_or("none")),
        GlobalAttr::CurrentGovernor | GlobalAttr::CurrentGovernorRo => {
            format!("{}\n", gov.name())
        }
    }
}

/// A file of `stateK/`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StateAttr {
    Above,
    Below,
    DefaultStatus,
    Desc,
    Disable,
    Latency,
    Name,
    Power,
    Rejected,
    Residency,
    Time,
    Usage,
}

const STATE_ATTRS: &[(StateAttr, &str)] = &[
    (StateAttr::Above, "above"),
    (StateAttr::Below, "below"),
    (StateAttr::DefaultStatus, "default_status"),
    (StateAttr::Desc, "desc"),
    (StateAttr::Disable, "disable"),
    (StateAttr::Latency, "latency"),
    (StateAttr::Name, "name"),
    (StateAttr::Power, "power"),
    (StateAttr::Rejected, "rejected"),
    (StateAttr::Residency, "residency"),
    (StateAttr::Time, "time"),
    (StateAttr::Usage, "usage"),
];

impl StateAttr {
    fn mode(self) -> u32 {
        if self == StateAttr::Disable {
            0o644
        } else {
            0o444
        }
    }
}

/// What a `stateK/` file reads (`show_state_*`): times in microseconds.
pub(super) fn state_text(a: StateAttr, s: &cpuidle::State, u: &cpuidle::Usage) -> String {
    match a {
        StateAttr::Above => format!("{}\n", u.above),
        StateAttr::Below => format!("{}\n", u.below),
        StateAttr::DefaultStatus => {
            if s.flags & cpuidle::flag::OFF != 0 {
                "disabled\n".into()
            } else {
                "enabled\n".into()
            }
        }
        StateAttr::Desc => format!("{}\n", s.desc),
        StateAttr::Disable => format!("{}\n", u.disable as u8),
        StateAttr::Latency => format!("{}\n", s.exit_latency_ns / 1000),
        StateAttr::Name => format!("{}\n", s.name),
        StateAttr::Power => "0\n".into(),
        StateAttr::Rejected => format!("{}\n", u.rejected),
        StateAttr::Residency => format!("{}\n", s.target_residency_ns / 1000),
        StateAttr::Time => format!("{}\n", u.time_ns / 1000),
        StateAttr::Usage => format!("{}\n", u.usage),
    }
}

/// `store_state_disable`: `kstrtouint` then nonzero is "disable".
pub(super) fn parse_disable(text: &str) -> Result<bool> {
    let t = text.trim();
    let v = if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u32::from_str_radix(h, 16)
    } else {
        t.parse::<u32>()
    };
    v.map(|v| v != 0).map_err(|_| FsError::InvalidParam)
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

fn file_metadata(ino: usize, mode: u32) -> Metadata {
    let mut m = dir_metadata(ino);
    m.type_ = FileType::File;
    m.mode = mode as _;
    // A sysfs attribute's size is a page, whatever it holds.
    m.size = 4096;
    m
}

fn dir_status() -> Result<PollStatus> {
    Ok(PollStatus {
        read: true,
        write: false,
        error: false,
        hangup: false,
    })
}

/// Whether `/sys/devices/system/cpu/cpuidle` exists.
pub(super) fn present() -> bool {
    cpuidle::driver().is_some()
}

/// `/sys/devices/system/cpu/cpuidle`.
pub(super) struct CpuidleDirINode;

impl INode for CpuidleDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn poll(&self) -> Result<PollStatus> {
        dir_status()
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::CPUIDLE))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(SysFS)
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(CpuidleDirINode)),
            ".." => Ok(Arc::new(SysDevicesSystemCpuDirINode)),
            _ => GLOBAL_ATTRS
                .iter()
                .find(|(_, n)| *n == name)
                .map(|(a, _)| Arc::new(GlobalAttrINode { attr: *a }) as Arc<dyn INode>)
                .ok_or(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        let names: Vec<&str> = GLOBAL_ATTRS.iter().map(|(_, n)| *n).collect();
        nth_entry(id, &names)
    }
}

struct GlobalAttrINode {
    attr: GlobalAttr,
}

impl INode for GlobalAttrINode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        let text = global_text(
            self.attr,
            cpuidle::driver().map(|d| d.name),
            cpuidle::governor(),
        );
        read_text(&text, offset, buf)
    }
    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize> {
        if self.attr != GlobalAttr::CurrentGovernor {
            return Err(FsError::NotPermitted);
        }
        let text = core::str::from_utf8(buf).map_err(|_| FsError::InvalidParam)?;
        let g = Governor::parse(text).ok_or(FsError::InvalidParam)?;
        cpuidle::set_governor(g);
        Ok(buf.len())
    }
    /// `O_TRUNC` on a sysfs attribute is accepted and does nothing
    /// (`kernfs_iop_setattr` ignores the size), so `echo x > file` works.
    fn resize(&self, _len: usize) -> Result<()> {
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
        let idx = GLOBAL_ATTRS
            .iter()
            .position(|(a, _)| *a == self.attr)
            .unwrap_or(0);
        Ok(file_metadata(ino::CPUIDLE + 1 + idx, self.attr.mode()))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(SysFS)
    }
}

/// `cpuN/cpuidle`, where CPU `cpu` registered a device.
pub(super) fn cpu_dir(cpu: usize) -> Option<Arc<dyn INode>> {
    if !cpuidle::cpu_registered(cpu) {
        return None;
    }
    Some(Arc::new(CpuIdleDirINode { cpu }))
}

struct CpuIdleDirINode {
    cpu: usize,
}

impl INode for CpuIdleDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn poll(&self) -> Result<PollStatus> {
        dir_status()
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::CPUIDLE_CPU + self.cpu))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(SysFS)
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(CpuIdleDirINode { cpu: self.cpu })),
            ".." => Ok(Arc::new(SysCpuNDirINode { cpu: self.cpu })),
            _ => {
                let n = cpuidle::driver().map_or(0, |d| d.states.len());
                let state = name
                    .strip_prefix("state")
                    .and_then(|k| k.parse::<usize>().ok())
                    .filter(|&k| k < n)
                    .ok_or(FsError::EntryNotFound)?;
                Ok(Arc::new(StateDirINode {
                    cpu: self.cpu,
                    state,
                }))
            }
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        let n = cpuidle::driver().map_or(0, |d| d.states.len());
        let names: Vec<String> = (0..n).map(|k| format!("state{}", k)).collect();
        nth_entry(id, &names)
    }
}

struct StateDirINode {
    cpu: usize,
    state: usize,
}

impl INode for StateDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn poll(&self) -> Result<PollStatus> {
        dir_status()
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(
            ino::CPUIDLE_STATE + (self.cpu * cpuidle::STATE_MAX + self.state) * 16,
        ))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(SysFS)
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(StateDirINode {
                cpu: self.cpu,
                state: self.state,
            })),
            ".." => Ok(Arc::new(CpuIdleDirINode { cpu: self.cpu })),
            _ => STATE_ATTRS
                .iter()
                .find(|(_, n)| *n == name)
                .map(|(a, _)| {
                    Arc::new(StateAttrINode {
                        cpu: self.cpu,
                        state: self.state,
                        attr: *a,
                    }) as Arc<dyn INode>
                })
                .ok_or(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        let names: Vec<&str> = STATE_ATTRS.iter().map(|(_, n)| *n).collect();
        nth_entry(id, &names)
    }
}

struct StateAttrINode {
    cpu: usize,
    state: usize,
    attr: StateAttr,
}

impl INode for StateAttrINode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        let d = cpuidle::driver().ok_or(FsError::NoDevice)?;
        let s = d.states.get(self.state).ok_or(FsError::NoDevice)?;
        let u = cpuidle::usage(self.cpu, self.state).ok_or(FsError::NoDevice)?;
        read_text(&state_text(self.attr, s, &u), offset, buf)
    }
    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize> {
        if self.attr != StateAttr::Disable {
            return Err(FsError::NotPermitted);
        }
        let text = core::str::from_utf8(buf).map_err(|_| FsError::InvalidParam)?;
        let off = parse_disable(text)?;
        if !cpuidle::set_disable(self.cpu, self.state, off) {
            return Err(FsError::NoDevice);
        }
        Ok(buf.len())
    }
    /// `O_TRUNC` on a sysfs attribute is accepted and does nothing
    /// (`kernfs_iop_setattr` ignores the size), so `echo x > file` works.
    fn resize(&self, _len: usize) -> Result<()> {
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
        let idx = STATE_ATTRS
            .iter()
            .position(|(a, _)| *a == self.attr)
            .unwrap_or(0);
        let dir = self.cpu * cpuidle::STATE_MAX + self.state;
        Ok(file_metadata(
            ino::CPUIDLE_STATE + dir * 16 + 1 + idx,
            self.attr.mode(),
        ))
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

    fn c6() -> cpuidle::State {
        cpuidle::State {
            name: "C6",
            desc: "MWAIT 0x20",
            entry: cpuidle::Entry::Mwait { hint: 0x20 },
            flags: cpuidle::flag::TLB_FLUSHED,
            exit_latency_ns: 220_000,
            target_residency_ns: 600_000,
        }
    }

    #[test]
    fn state_files_read_like_linux() {
        let u = cpuidle::Usage {
            usage: 42,
            time_ns: 1_234_567,
            above: 3,
            below: 4,
            rejected: 0,
            disable: false,
        };
        let s = c6();
        let r = |a| state_text(a, &s, &u);
        assert_eq!(r(StateAttr::Name), "C6\n");
        assert_eq!(r(StateAttr::Desc), "MWAIT 0x20\n");
        assert_eq!(r(StateAttr::Latency), "220\n");
        assert_eq!(r(StateAttr::Residency), "600\n");
        assert_eq!(r(StateAttr::Usage), "42\n");
        assert_eq!(r(StateAttr::Time), "1234\n");
        assert_eq!(r(StateAttr::Above), "3\n");
        assert_eq!(r(StateAttr::Below), "4\n");
        assert_eq!(r(StateAttr::Disable), "0\n");
        assert_eq!(r(StateAttr::Power), "0\n");
        assert_eq!(r(StateAttr::DefaultStatus), "enabled\n");
        let mut off = s;
        off.flags |= cpuidle::flag::OFF;
        assert_eq!(state_text(StateAttr::DefaultStatus, &off, &u), "disabled\n");
    }

    #[test]
    fn global_files_read_like_linux() {
        assert_eq!(
            global_text(GlobalAttr::AvailableGovernors, None, Governor::Menu),
            "menu teo\n"
        );
        assert_eq!(
            global_text(
                GlobalAttr::CurrentDriver,
                Some("intel_idle"),
                Governor::Menu
            ),
            "intel_idle\n"
        );
        assert_eq!(
            global_text(GlobalAttr::CurrentDriver, None, Governor::Menu),
            "none\n"
        );
        assert_eq!(
            global_text(GlobalAttr::CurrentGovernorRo, None, Governor::Teo),
            "teo\n"
        );
    }

    #[test]
    fn disable_parses_like_kstrtouint() {
        assert_eq!(parse_disable("1\n"), Ok(true));
        assert_eq!(parse_disable("0"), Ok(false));
        assert_eq!(parse_disable("0x10"), Ok(true));
        assert_eq!(parse_disable("yes"), Err(FsError::InvalidParam));
    }

    #[test]
    fn listings_are_sorted_and_modes_match_linux() {
        for list in [
            STATE_ATTRS.iter().map(|(_, n)| *n).collect::<Vec<_>>(),
            GLOBAL_ATTRS.iter().map(|(_, n)| *n).collect::<Vec<_>>(),
        ] {
            let mut sorted = list.clone();
            sorted.sort();
            assert_eq!(list, sorted);
        }
        for (a, n) in STATE_ATTRS {
            assert_eq!(
                a.mode(),
                if *n == "disable" { 0o644 } else { 0o444 },
                "{}",
                n
            );
        }
        for (a, n) in GLOBAL_ATTRS {
            assert_eq!(
                a.mode(),
                if *n == "current_governor" {
                    0o644
                } else {
                    0o444
                },
                "{}",
                n
            );
        }
    }
}
