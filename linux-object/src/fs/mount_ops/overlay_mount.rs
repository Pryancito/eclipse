//! `mount(2)` of an `overlay` (`ovl_get_tree`, `ovl_fill_super`).
//!
//! The layers are looked up as the mounter names them, relative to its
//! working directory, links followed. Without an upper layer the overlay is
//! read-only, as Linux makes it.

use super::*;
use crate::fs::overlayfs::{self, LayerError, Layers, OvlFs};

/// An `overlay` mount at `target`, or `None` for any other type.
pub(super) fn mount(
    ns: &MountNamespace,
    proc: &LinuxProcess,
    source: Option<&str>,
    target: &str,
    fstype: &str,
    flags: usize,
    data: &str,
) -> Option<LxResult<()>> {
    if !fstype.eq_ignore_ascii_case("overlay") {
        return None;
    }
    Some(mount_overlay(
        ns,
        proc,
        source.unwrap_or("overlay"),
        target,
        flags,
        data,
    ))
}

/// The layer `path` names, as `ovl_mount_dir` and `clone_private_mount`
/// take it: a layer of a mount in another namespace (reached through a
/// descriptor of another process's tree), one with a locked mount below
/// it, which the overlay would uncover, or an unbindable one is `EINVAL`.
fn layer(ns: &MountNamespace, proc: &LinuxProcess, path: &str) -> LxResult<Arc<dyn INode>> {
    let (inode, walked) = proc.lookup_inode_walked(crate::fs::FileDesc::CWD, path, true)?;
    if let (Some(node), Some(root)) = (
        (&*inode as &dyn core::any::Any).downcast_ref::<MNode>(),
        ns.root(),
    ) {
        if !Arc::ptr_eq(&node.vfs().top(), &root.vfs().top()) {
            // A tree `open_tree(OPEN_TREE_CLONE)` copied may be a layer,
            // but not for a caller in another user namespace.
            match crate::fs::mount_fd::tree_of(node).map(|t| t.user_ns()) {
                Some(owner) if Arc::ptr_eq(&owner, &proc.credentials().user_ns) => {}
                Some(_) => return Err(LxError::EPERM),
                None => return Err(LxError::EINVAL),
            }
        }
    }
    if super::super::has_locked_below(&ns.table().lock(), &walked.path()) {
        return Err(LxError::EINVAL);
    }
    // `clone_private_mount`: an unbindable mount is no layer either.
    if propagation::unbindable_at(ns, &walked.path()) {
        return Err(LxError::EINVAL);
    }
    Ok(inode)
}

fn mount_overlay(
    ns: &MountNamespace,
    proc: &LinuxProcess,
    source: &str,
    target: &str,
    flags: usize,
    data: &str,
) -> LxResult<()> {
    let opts = overlayfs::parse(data).ok_or(LxError::EINVAL)?;
    // Layers are judged in the mounter's own namespace, not the target's:
    // a filesystem context's mount is built in an anonymous one.
    let caller_ns = proc.mnt_ns();
    let node = resolve_in(ns, target)?;
    let lowers = opts
        .lowers
        .iter()
        .map(|p| layer(&caller_ns, proc, p))
        .collect::<LxResult<Vec<_>>>()?;
    // Data-only layers are never merged in (see `OvlOptions::data`), but
    // they must be directories that exist.
    let mut data_layers = Vec::new();
    for p in &opts.data {
        let d = layer(&caller_ns, proc, p)?;
        if d.metadata()?.type_ != rcore_fs::vfs::FileType::Dir {
            return Err(LxError::ENOTDIR);
        }
        data_layers.push(d);
    }
    let upper = opts
        .upper
        .as_deref()
        .map(|p| layer(&caller_ns, proc, p))
        .transpose()?;
    let work = match &upper {
        Some(_) => opts
            .work
            .as_deref()
            .map(|p| layer(&caller_ns, proc, p))
            .transpose()?,
        None => None,
    };
    if upper.is_some() && work.is_none() {
        return Err(LxError::EINVAL);
    }
    if opts.index {
        crate::fs::idmap::check_index_layers(&lowers)?;
    }
    // `ovl_check_layer` on a pseudo filesystem (procfs, sysfs): never an
    // upper or data layer, and a lower one only in a legacy overlay, one
    // with no data layers and no metacopy.
    let pseudo = |i: &Arc<dyn INode>| {
        matches!(
            i.fs().info().ftype,
            rcore_fs::vfs::PROC_SUPER_MAGIC | rcore_fs::vfs::SYSFS_MAGIC
        )
    };
    let legacy = opts.data.is_empty() && !opts.metacopy;
    if upper
        .iter()
        .chain(work.iter())
        .chain(data_layers.iter())
        .any(pseudo)
        || (!legacy && lowers.iter().any(pseudo))
    {
        return Err(LxError::EINVAL);
    }
    let creds = proc.credentials();
    let owner = (creds.fsuid as usize, creds.fsgid as usize);
    let fs = OvlFs::new(
        Layers {
            upper,
            work,
            lowers,
            data: data_layers,
        },
        &opts,
        owner,
    )
    .map_err(|e| match e {
        LayerError::NotDir => LxError::ENOTDIR,
        LayerError::Invalid => LxError::EINVAL,
        LayerError::Stale => LxError::ESTALE,
        LayerError::Busy => LxError::EBUSY,
        LayerError::Loop => LxError::ELOOP,
    })?;
    // `xattr_permission` for the mounter, who writes the overlay's
    // `user.overlay.*` marks: a sticky directory of somebody else takes
    // them only with CAP_FOWNER over its owner.
    fs.set_may_mknod(match opts.creds_caps {
        Some(caps) => caps & (1 << crate::process::CAP_MKNOD) != 0,
        None => proc.capable(crate::process::CAP_MKNOD),
    });
    let fowner = proc.capable(crate::process::CAP_FOWNER);
    let (fsuid, user_ns) = (creds.fsuid, creds.user_ns.clone());
    fs.set_mark_guard(alloc::boxed::Box::new(
        move |m: &rcore_fs::vfs::Metadata| {
            m.mode & 0o1000 == 0
                || m.uid as u32 == fsuid
                || (fowner
                    && user_ns
                        .up(crate::process::IdKind::Uid, m.uid as u32)
                        .is_some())
        },
    ));
    // `ovl_fill_super`: no upper layer (or no work directory), no changes.
    let flags = match fs.writable() {
        true => flags,
        false => flags | super::super::mount_state::MS_RDONLY,
    };
    let opts_line = build_options_string(flags, data);
    let (fs, state) = prepare_fs(fs, flags, data);
    node.mount(fs).map_err(LxError::from)?;
    super::super::record_mount(
        &mut ns.table().lock(),
        super::super::new_mount_entry(source, target, "overlay", &opts_line, Some(state)),
    );
    super::super::dcache::invalidate();
    Ok(())
}
