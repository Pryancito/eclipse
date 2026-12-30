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

fn layer(proc: &LinuxProcess, path: &str) -> LxResult<Arc<dyn INode>> {
    proc.lookup_inode(path)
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
    let node = resolve_in(ns, target)?;
    let lowers = opts
        .lowers
        .iter()
        .map(|p| layer(proc, p))
        .collect::<LxResult<Vec<_>>>()?;
    let upper = opts.upper.as_deref().map(|p| layer(proc, p)).transpose()?;
    let work = match &upper {
        Some(_) => opts.work.as_deref().map(|p| layer(proc, p)).transpose()?,
        None => None,
    };
    if upper.is_some() && work.is_none() {
        return Err(LxError::EINVAL);
    }
    let creds = proc.credentials();
    let owner = (creds.fsuid as usize, creds.fsgid as usize);
    let writable = upper.is_some();
    let fs = OvlFs::new(
        Layers {
            upper,
            work,
            lowers,
        },
        &opts,
        owner,
    )
    .map_err(|e| match e {
        LayerError::NotDir => LxError::ENOTDIR,
        LayerError::Invalid => LxError::EINVAL,
    })?;
    // `ovl_fill_super`: no upper layer, no changes.
    let flags = match writable {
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
