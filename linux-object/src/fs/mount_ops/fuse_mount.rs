//! `mount -t fuse`: a filesystem whose server is the program holding the
//! `/dev/fuse` file named by `fd=`.

use super::*;
use crate::fs::fuse::{conn::Conn, dev::FuseDevFile, node::FuseFs};

/// What `fuse_parse_param` takes.
struct Opts {
    fd: Option<usize>,
    rootmode: Option<u32>,
    user_id: Option<u32>,
    group_id: Option<u32>,
    default_permissions: bool,
    allow_other: bool,
    max_read: u32,
}

fn parse(data: &str) -> LxResult<Opts> {
    let mut o = Opts {
        fd: None,
        rootmode: None,
        user_id: None,
        group_id: None,
        default_permissions: false,
        allow_other: false,
        max_read: u32::MAX,
    };
    for opt in data.split(',').filter(|o| !o.is_empty()) {
        let (k, v) = opt.split_once('=').unwrap_or((opt, ""));
        let num = || v.parse::<u32>().map_err(|_| LxError::EINVAL);
        match k {
            "fd" => o.fd = Some(num()? as usize),
            "rootmode" => {
                o.rootmode = Some(u32::from_str_radix(v, 8).map_err(|_| LxError::EINVAL)?)
            }
            "user_id" => o.user_id = Some(num()?),
            "group_id" => o.group_id = Some(num()?),
            "default_permissions" => o.default_permissions = true,
            "allow_other" => o.allow_other = true,
            "max_read" => o.max_read = num()?,
            "blksize" => {
                num()?;
            }
            "source" | "subtype" => {}
            _ => return Err(LxError::EINVAL),
        }
    }
    Ok(o)
}

/// `Some` when `fstype` is FUSE's, with how the mount went.
pub(super) fn mount(
    ns: &MountNamespace,
    proc: &LinuxProcess,
    source: Option<&str>,
    target: &str,
    fstype: &str,
    flags: usize,
    data: &str,
) -> Option<LxResult<()>> {
    let subtype = match fstype {
        "fuse" => None,
        t => Some(t.strip_prefix("fuse.")?),
    };
    Some(mount_fuse(
        ns,
        proc,
        source.unwrap_or(""),
        target,
        fstype,
        subtype,
        flags,
        data,
    ))
}

/// `mount -t fusectl` at a directory of a filesystem (the kernel's
/// `/sys/fs/fuse/connections` already is the tree, and stays a line).
pub(super) fn mount_ctl(
    ns: &MountNamespace,
    source: Option<&str>,
    target: &str,
    fstype: &str,
    flags: usize,
    data: &str,
) -> Option<LxResult<()>> {
    if !fstype.eq_ignore_ascii_case("fusectl") || super::super::virtual_fs_top(target).is_some() {
        return None;
    }
    Some((|| {
        let node = resolve_in(ns, target)?;
        let opts = build_options_string(flags, data);
        let fs: Arc<dyn FileSystem> = crate::fs::fuse::ctl::fs();
        let (wrapped, state) = prepare_fs(fs, flags, data);
        node.mount(wrapped).map_err(LxError::from)?;
        let entry = super::super::new_mount_entry(
            source.unwrap_or("fusectl"),
            target,
            "fusectl",
            &opts,
            Some(state),
        );
        super::super::record_mount(&mut ns.table().lock(), entry);
        super::super::dcache::invalidate();
        Ok(())
    })())
}

#[allow(clippy::too_many_arguments)]
fn mount_fuse(
    ns: &MountNamespace,
    proc: &LinuxProcess,
    source: &str,
    target: &str,
    fstype: &str,
    subtype: Option<&str>,
    flags: usize,
    data: &str,
) -> LxResult<()> {
    let o = parse(data)?;
    let (Some(fd), Some(rootmode), Some(user_id), Some(group_id)) =
        (o.fd, o.rootmode, o.user_id, o.group_id)
    else {
        return Err(LxError::EINVAL);
    };
    let file = proc.get_file_like(crate::fs::FileDesc::from(fd))?;
    let dev = file
        .downcast_arc::<FuseDevFile>()
        .map_err(|_| LxError::EINVAL)?;
    let fs = match dev.conn() {
        // `sget_fc` with the file's connection: the same filesystem again.
        Some(conn) => conn.fs.lock().upgrade().ok_or(LxError::EINVAL)?,
        None => {
            if rootmode & 0o170000 != 0o040000 && rootmode & 0o170000 != 0o100000 {
                return Err(LxError::EINVAL);
            }
            let conn = Conn::new(
                user_id,
                group_id,
                o.allow_other,
                o.default_permissions,
                o.max_read,
            );
            let fs = FuseFs::new(conn.clone(), rootmode, subtype.map(String::from));
            conn.send_init();
            // After `INIT` is queued: a watch the file had is not woken by
            // the mount (see `FuseDevFile::readiness_seq`).
            if !dev.attach_new(&conn) {
                return Err(LxError::EINVAL);
            }
            fs
        }
    };
    let node = resolve_in(ns, target)?;
    let opts = build_options_string(flags, data);
    let (wrapped, state) = prepare_fs(fs, flags, data);
    node.mount(wrapped).map_err(LxError::from)?;
    let entry = super::super::new_mount_entry(source, target, fstype, &opts, Some(state));
    super::super::record_mount(&mut ns.table().lock(), entry);
    super::super::dcache::invalidate();
    Ok(())
}
