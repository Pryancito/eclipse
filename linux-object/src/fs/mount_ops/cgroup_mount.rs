//! `mount(2)` of `cgroup2` and of a named `cgroup` v1 hierarchy
//! (`cgroup_get_tree`, `cgroup1_get_tree`).
//!
//! Both need `CAP_SYS_ADMIN` over the user namespace that owns the
//! mounter's cgroup namespace, and are rooted at that namespace's root. A
//! mount on the kernel's own `/proc`, `/sys` or `/dev` trees stays the line
//! it always was: those paths do not walk through mounts.

use super::*;
use crate::cgroup::{self, ns};
use crate::fs::cgroupfs::CgroupFs;
use crate::process::CAP_SYS_ADMIN;

/// The controllers a v1 mount may name.
const V1_CONTROLLERS: [&str; 14] = [
    "cpuset",
    "cpu",
    "cpuacct",
    "io",
    "blkio",
    "memory",
    "devices",
    "freezer",
    "net_cls",
    "perf_event",
    "net_prio",
    "hugetlb",
    "pids",
    "rdma",
];

/// The options of a v1 mount (`cgroup1_parse_param`): its name and its
/// controllers, `EINVAL` for one nobody knows.
fn parse_v1(data: &str) -> LxResult<(Option<&str>, Vec<&str>)> {
    let mut name = None;
    let mut subsys = Vec::new();
    for opt in data.split(',').filter(|o| !o.is_empty()) {
        if let Some(n) = opt.strip_prefix("name=") {
            if n.is_empty() || n.len() > 64 {
                return Err(LxError::EINVAL);
            }
            name = Some(n);
        } else if V1_CONTROLLERS.contains(&opt) || opt == "all" {
            subsys.push(opt);
        } else if !matches!(
            opt,
            "none" | "noprefix" | "clone_children" | "xattr" | "cpuset_v2_mode" | "rw" | "ro"
        ) && !opt.starts_with("release_agent=")
        {
            return Err(LxError::EINVAL);
        }
    }
    Ok((name, subsys))
}

/// A `cgroup2` or `cgroup` mount at `target`, or `None` for any other type
/// (and for a target the kernel keeps a tree of its own at).
pub(super) fn mount(
    ns: &MountNamespace,
    proc: &LinuxProcess,
    source: Option<&str>,
    target: &str,
    fstype: &str,
    flags: usize,
    data: &str,
) -> Option<LxResult<()>> {
    let v2 = fstype.eq_ignore_ascii_case("cgroup2");
    if !v2 && !fstype.eq_ignore_ascii_case("cgroup") {
        return None;
    }
    if ns.is_initial() && super::super::virtual_fs_top(target).is_some() {
        return None;
    }
    Some(mount_cgroup(
        ns,
        proc,
        source.unwrap_or("none"),
        target,
        v2,
        flags,
        data,
    ))
}

fn mount_cgroup(
    ns: &MountNamespace,
    proc: &LinuxProcess,
    source: &str,
    target: &str,
    v2: bool,
    flags: usize,
    data: &str,
) -> LxResult<()> {
    let v1 = if v2 { None } else { Some(parse_v1(data)?) };
    let cg_ns = ns::current_inum();
    if !proc
        .credentials()
        .ns_capable(&ns::owner_of(cg_ns), CAP_SYS_ADMIN)
    {
        return Err(LxError::EPERM);
    }
    let initial_cg_ns = cg_ns == crate::process::CGROUP_INIT_INUM;
    let fs = match v1 {
        None => CgroupFs::new_v2(ns::current_root()),
        Some((name, subsys)) => {
            if !subsys.is_empty() {
                // A controller the default hierarchy uses is busy there
                // (`rebind_subsystems`); none is offered to v1 otherwise.
                let used = cgroup::root().st.lock().subtree_control;
                let busy = subsys.iter().any(|s| {
                    *s == "all" || cgroup::Controllers::by_name(s).is_some_and(|c| used.contains(c))
                });
                return Err(if busy {
                    LxError::EBUSY
                } else {
                    LxError::ENODEV
                });
            }
            let name = name.ok_or(LxError::EINVAL)?;
            // A new hierarchy only from the initial cgroup namespace.
            CgroupFs::new_v1(name, initial_cg_ns).map_err(LxError::from)?
        }
    };
    let node = resolve_in(ns, target)?;
    // `do_add_mount`: the same superblock again on the same place.
    let fstype = if v2 { "cgroup2" } else { "cgroup" };
    if ns
        .table()
        .lock()
        .iter()
        .rev()
        .find(|m| m.target == target)
        .is_some_and(|m| m.fstype == fstype && v2)
    {
        return Err(LxError::EBUSY);
    }
    // `apply_cgroup_root_flags`: what a mount from the initial namespace
    // says goes for the whole hierarchy.
    if v2 && initial_cg_ns {
        cgroup::set_nsdelegate(data.split(',').any(|o| o == "nsdelegate"));
    }
    let root_path = if v2 {
        ns::current_root().path()
    } else {
        String::from("/")
    };
    let data: String = data
        .split(',')
        .filter(|o| !o.is_empty() && *o != "nsdelegate")
        .collect::<Vec<_>>()
        .join(",");
    let opts = build_options_string(flags, &data);
    let (fs, state) = prepare_fs(fs, flags, &data);
    node.mount(fs).map_err(LxError::from)?;
    let mut entry = super::super::new_mount_entry(source, target, fstype, &opts, Some(state));
    entry.root = root_path;
    super::super::record_mount(&mut ns.table().lock(), entry);
    super::super::dcache::invalidate();
    Ok(())
}

/// Whether the cgroup mount at `target` has files open.
pub(super) fn busy_at(ns: &MountNamespace, target: &str) -> bool {
    if !crate::fs::cgroupfs::any_mounted() {
        return false;
    }
    resolve_in(ns, target).is_ok_and(|node| {
        let inode: Arc<dyn INode> = node;
        crate::fs::cgroupfs::busy_at(&inode)
    })
}

/// The cgroup mount an `umount` is taking off: marked detached when the
/// `umount` is over if its root is no longer where it was.
pub(super) struct Detaching<'a> {
    ns: &'a MountNamespace,
    target: &'a str,
    fs: Option<Arc<CgroupFs>>,
}

impl<'a> Detaching<'a> {
    pub(super) fn at(ns: &'a MountNamespace, target: &'a str) -> Self {
        let fs = if crate::fs::cgroupfs::any_mounted() {
            resolve_in(ns, target).ok().and_then(|node| {
                let inode: Arc<dyn INode> = node;
                crate::fs::cgroupfs::mount_of(&inode)
            })
        } else {
            None
        };
        Detaching { ns, target, fs }
    }
}

impl Drop for Detaching<'_> {
    fn drop(&mut self) {
        let Some(fs) = self.fs.take() else {
            return;
        };
        let still = resolve_in(self.ns, self.target).ok().and_then(|node| {
            let inode: Arc<dyn INode> = node;
            crate::fs::cgroupfs::mount_of(&inode)
        });
        if !still.is_some_and(|s| Arc::ptr_eq(&s, &fs)) {
            fs.mark_detached();
        }
    }
}
