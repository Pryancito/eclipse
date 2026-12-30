//! What Landlock writes down about what it refused (`security/landlock/log.c`
//! and `audit.c`): an `AUDIT_LANDLOCK_ACCESS` record for each denial a layer
//! wants logged, and an `AUDIT_LANDLOCK_DOMAIN` record the first time a
//! domain shows in the log, then another when it is gone.

use super::*;
use crate::net::audit::{self, Origin, AUDIT_LANDLOCK_ACCESS, AUDIT_LANDLOCK_DOMAIN};
use core::fmt::Write;

/// Who put a layer on (`struct landlock_details`).
#[derive(Debug, Clone, Default)]
pub struct Details {
    pub pid: u64,
    pub uid: u32,
    pub exe: String,
    pub comm: String,
}

impl Details {
    /// The calling thread's.
    pub fn of_current() -> Details {
        use crate::process::ProcessExt;
        let Some(thread) = kernel_hal::thread::get_current_thread()
            .and_then(|t| t.downcast::<zircon_object::task::Thread>().ok())
        else {
            return Details::default();
        };
        let proc = thread.proc();
        let Some(linux) = proc.try_linux() else {
            return Details::default();
        };
        Details {
            pid: proc.id(),
            uid: linux.credentials().ruid,
            exe: linux.execute_path(),
            comm: crate::fs::thread_comm(proc, &thread),
        }
    }
}

/// What was refused, and the fields its record carries.
pub enum Request<'a> {
    /// A file system access, to the node at `path` (`dev`, `ino`), with
    /// the request of a refused `ioctl`.
    Fs {
        path: &'a str,
        node: Option<(u64, u64)>,
    },
    /// A refused device `ioctl` (`LSM_AUDIT_DATA_IOCTL_OP`).
    Ioctl {
        path: &'a str,
        node: Option<(u64, u64)>,
        cmd: u32,
    },
    /// A mount, unmount or pivot (`fs.change_topology`), of the path where
    /// it is (`path=`), or of the root of the mount that goes (`name=`).
    Topology(Option<Topo<'a>>),
    /// A network access, with its address fields already written.
    Net(&'a str),
    /// A trace of the process `opid`, named `ocomm`.
    Ptrace {
        opid: u64,
        ocomm: String,
    },
    /// A signal to the process `opid`.
    Signal {
        opid: u64,
        ocomm: String,
    },
    /// A connection or a send to the abstract unix socket `name`.
    AbstractUnix {
        name: &'a [u8],
    },
    NsCreate {
        ns_type: u64,
        ns_id: u64,
    },
    NsEnter {
        ns_type: u64,
        ns_id: u64,
    },
    Capability(u32),
}

const FS_NAMES: [&str; 17] = [
    "execute",
    "write_file",
    "read_file",
    "read_dir",
    "remove_dir",
    "remove_file",
    "make_char",
    "make_dir",
    "make_reg",
    "make_sock",
    "make_fifo",
    "make_block",
    "make_sym",
    "refer",
    "truncate",
    "ioctl_dev",
    "resolve_unix",
];
const NET_NAMES: [&str; 4] = ["bind_tcp", "connect_tcp", "bind_udp", "connect_send_udp"];

/// `log_blockers`: the names of the bits of `missing`, behind their
/// category.
fn blockers(out: &mut String, prefix: &str, names: &[&str], missing: u32) {
    let mut first = true;
    for (bit, name) in names.iter().enumerate() {
        if missing & (1 << bit) != 0 {
            let _ = write!(out, "{}{}{}", if first { "" } else { "," }, prefix, name);
            first = false;
        }
    }
    if first {
        let _ = write!(out, "{}unknown", prefix);
    }
}

/// Ids for namespaces that were refused before they could be made: the
/// record names the one they would have had.
pub fn new_ns_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1 << 20);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// `landlock_log_denial`: a denial by layer `layer` of `subject`'s domain,
/// `quiet` when a quiet rule or flag covers it. `missing` is what that
/// layer refused, for the requests that carry bits.
fn denied_with(subject: &Subject, layer: usize, quiet: bool, missing: u32, req: Request) {
    if quiet || !log_wanted(subject, layer) {
        return;
    }
    let Some(l) = subject.domain.as_ref().and_then(|d| d.layers.get(layer)) else {
        return;
    };
    l.denials.fetch_add(1, Ordering::Relaxed);
    if !audit::enabled() {
        return;
    }
    let mut body = alloc::format!("domain={:x} blockers=", l.id);
    match &req {
        Request::Fs { .. } | Request::Ioctl { .. } => {
            blockers(&mut body, "fs.", &FS_NAMES, missing)
        }
        Request::Topology(_) => body.push_str("fs.change_topology"),
        Request::Net(_) => blockers(&mut body, "net.", &NET_NAMES, missing),
        Request::Ptrace { .. } => body.push_str("ptrace"),
        Request::Signal { .. } => body.push_str("scope.signal"),
        Request::AbstractUnix { .. } => body.push_str("scope.abstract_unix_socket"),
        Request::NsCreate { .. } => body.push_str("namespace.use namespace_op=create"),
        Request::NsEnter { .. } => body.push_str("namespace.use namespace_op=enter"),
        Request::Capability(_) => body.push_str("capability.use"),
    }
    // `audit_log_lsm_data`.
    match &req {
        Request::Fs { path, node } => {
            let _ = write!(body, " path={}", audit::untrusted(path.as_bytes()));
            if let Some((dev, ino)) = node {
                let _ = write!(body, " dev=\"{}:{}\" ino={}", dev >> 8, dev & 0xff, ino);
            }
        }
        Request::Ioctl { path, node, cmd } => {
            let _ = write!(body, " path={}", audit::untrusted(path.as_bytes()));
            if let Some((dev, ino)) = node {
                let _ = write!(body, " dev=\"{}:{}\" ino={}", dev >> 8, dev & 0xff, ino);
            }
            let _ = write!(body, " ioctlcmd={:#x}", *cmd);
        }
        Request::Topology(Some(t)) => {
            let key = if t.dentry { "name" } else { "path" };
            let _ = write!(body, " {}={}", key, audit::untrusted(t.path.as_bytes()));
            if let Some((dev, ino)) = t.node {
                let _ = write!(body, " dev=\"{}:{}\" ino={}", dev >> 8, dev & 0xff, ino);
            }
        }
        Request::Topology(None) => {}
        Request::Net(fields) => body.push_str(fields),
        Request::Ptrace { opid, ocomm } | Request::Signal { opid, ocomm } => {
            let _ = write!(
                body,
                " opid={} ocomm={}",
                opid,
                audit::untrusted(ocomm.as_bytes())
            );
        }
        Request::AbstractUnix { name } => {
            let _ = write!(body, " path={}", audit::hex(name));
        }
        Request::NsCreate { ns_type, ns_id } | Request::NsEnter { ns_type, ns_id } => {
            let _ = write!(
                body,
                " namespace_type={:#x} namespace_id={}",
                ns_type, ns_id
            );
        }
        Request::Capability(cap) => {
            let _ = write!(body, " capability={} ", cap);
        }
    }
    audit::log(AUDIT_LANDLOCK_ACCESS, &body, Origin::Current);
    // `log_domain`: the first time the domain shows.
    if !l.recorded.swap(true, Ordering::AcqRel) {
        let d = &l.details;
        let body = alloc::format!(
            "domain={:x} status=allocated mode=enforcing pid={} uid={} exe={} comm={}",
            l.id,
            d.pid,
            d.uid,
            audit::untrusted(d.exe.as_bytes()),
            audit::untrusted(d.comm.as_bytes()),
        );
        audit::log(AUDIT_LANDLOCK_DOMAIN, &body, Origin::Current);
    }
}

/// A denial of a request with no access bits (scopes, permissions).
pub fn denied(subject: &Subject, layer: usize, quiet: bool, req: Request) {
    denied_with(subject, layer, quiet, 0, req)
}

/// `get_denied_layer`: the youngest layer still refusing part of
/// `access`, and that part.
fn denied_layer(masks: &LayerMasks, access: u32) -> Option<(usize, u32)> {
    (0..MAX_LAYERS)
        .rev()
        .find(|i| masks.access[*i] & access != 0)
        .map(|i| (i, masks.access[i] & access))
        .or_else(|| masks.youngest_denying().map(|i| (i, masks.access[i])))
}

/// `is_denial_quieted`: a quiet rule on the way silences a denial only
/// when the denying layer keeps quiet about every access it refused.
fn object_quiet(
    subject: &Subject,
    layer: usize,
    flag: bool,
    missing: u32,
    mask: impl Fn(&super::Masks) -> u32,
) -> bool {
    flag && subject
        .domain
        .as_ref()
        .and_then(|d| d.layers.get(layer))
        .is_some_and(|l| mask(&l.quiet) & missing == missing)
}

/// A refused `TRUNCATE` or `IOCTL_DEV` of an open file, by the layer that
/// refused it at the open (`hook_file_truncate`, `hook_file_ioctl`).
pub fn denied_optional(
    subject: &Subject,
    layer: usize,
    flag: bool,
    access: u32,
    path: &str,
    node: Option<(u64, u64)>,
    ioctl: Option<u32>,
) {
    let quiet = object_quiet(subject, layer, flag, access, |q| q.fs);
    let path = if path.is_empty() { "/" } else { path };
    let req = match ioctl {
        Some(cmd) => Request::Ioctl { path, node, cmd },
        None => Request::Fs { path, node },
    };
    denied_with(subject, layer, quiet, access, req);
}

/// A refused file system access.
pub fn denied_fs(
    subject: &Subject,
    masks: &LayerMasks,
    access: u32,
    path: &str,
    node: Option<(u64, u64)>,
) {
    let Some((layer, missing)) = denied_layer(masks, access) else {
        return;
    };
    let path = if path.is_empty() { "/" } else { path };
    let quiet = object_quiet(subject, layer, masks.quiet[layer], missing, |q| q.fs);
    denied_with(subject, layer, quiet, missing, Request::Fs { path, node });
}

/// A refused mount-topology change, by the youngest layer handling the
/// file system.
pub fn denied_topology(subject: &Subject, at: Option<Topo<'_>>) {
    let Some(d) = subject.domain.as_ref() else {
        return;
    };
    let Some(layer) = d.handles(ANY_FS) else {
        return;
    };
    denied(subject, layer, false, Request::Topology(at));
}

/// Where a refused topology change is.
#[derive(Debug, Clone, Copy)]
pub struct Topo<'a> {
    /// The path, or the name of the mount's root.
    pub path: &'a str,
    /// Its device and inode number.
    pub node: Option<(u64, u64)>,
    /// A dentry (`name=`, `log_fs_change_topology_dentry`) and not a path.
    pub dentry: bool,
}

/// A network denial (`LANDLOCK_REQUEST_NET_ACCESS`), with its address
/// fields.
pub fn denied_net(subject: &Subject, masks: &LayerMasks, access: u32, fields: &str) {
    let Some((layer, missing)) = denied_layer(masks, access) else {
        return;
    };
    let quiet = object_quiet(subject, layer, masks.quiet[layer], missing, |q| q.net);
    denied_with(subject, layer, quiet, missing, Request::Net(fields));
}

/// A scope denial (signal, abstract unix socket, ptrace): Linux blames the
/// youngest layer of the domain.
pub fn denied_scope(subject: &Subject, req: Request) {
    let Some(d) = subject.domain.as_ref() else {
        return;
    };
    if d.layers.is_empty() {
        return;
    }
    // A scope's denial is the youngest layer's that has the scope
    // (`landlock_get_applicable_subject`'s `handle_layer`); ptrace's is the
    // youngest of all (`num_layers`).
    let bit = match req {
        Request::Signal { .. } => scope::SIGNAL,
        Request::AbstractUnix { .. } => scope::ABSTRACT_UNIX_SOCKET,
        _ => 0,
    };
    let layer = if bit == 0 {
        d.layers.len() - 1
    } else {
        match d.layers.iter().rposition(|l| l.handled.scope & bit != 0) {
            Some(i) => i,
            None => return,
        }
    };
    let quiet = d.layers[layer].quiet.scope & bit != 0;
    denied(subject, layer, quiet, req);
}

/// `landlock_log_free_domain`.
pub fn freed(layer: &Layer) {
    if !layer.recorded.load(Ordering::Acquire) || !audit::enabled() {
        return;
    }
    let body = alloc::format!(
        "domain={:x} status=deallocated denials={}",
        layer.id,
        layer.denials.load(Ordering::Relaxed)
    );
    audit::log(AUDIT_LANDLOCK_DOMAIN, &body, Origin::Kernel);
}
