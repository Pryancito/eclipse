//! Mount propagation: shared, slave, private and unbindable mounts
//! (`fs/pnode.c`).
//!
//! Every mount starts private. `MS_SHARED` puts it in a peer group of its
//! own; a copy of it, by `unshare(CLONE_NEWNS)`, `clone(CLONE_NEWNS)` or a
//! bind, is in the same group (its peer). A mount or an unmount made on a
//! shared mount is made on each of its peers too, at the same place, in
//! whatever namespace the peer is in. `MS_SLAVE` takes a shared mount out of
//! its group and makes it receive from it: what is mounted on the group
//! reaches it, and what is mounted on it reaches nobody. `MS_PRIVATE` cuts
//! both ways, and `MS_UNBINDABLE` is private and cannot be bound either.
//!
//! A peer group is a number kept in each member's [`MountState`]
//! (`shared`, and `master` for a slave of one), and a group's members are
//! found by looking through the tables of the namespaces alive
//! ([`mnt_ns::all`]). Nothing here runs while no mount is shared: a mount
//! on a private one asks only whether it is.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use super::mnt_ns::{self, MountNamespace};
use super::mount_state::{MountState, MS_PRIVATE, MS_REC, MS_SHARED, MS_SLAVE, MS_UNBINDABLE};
use super::{mount_ops, path_is_under, MountEntry};
use crate::error::{LxError, LxResult};

/// The next peer group number (`mnt_alloc_group_id`); 0 is none.
static NEXT_GROUP: AtomicU32 = AtomicU32::new(1);

fn new_group() -> u32 {
    NEXT_GROUP.fetch_add(1, Ordering::Relaxed)
}

/// The top entry of the mount `path` is on: the longest mount point that
/// holds it, the last one made there.
pub(super) fn containing<'a>(table: &'a [MountEntry], path: &str) -> Option<&'a MountEntry> {
    table
        .iter()
        .filter(|m| path_is_under(path, &m.target))
        .max_by_key(|m| m.target.len())
}

/// The state of the mount `path` is on in `ns`, if it is shared: what a new
/// mount at `path` would propagate from. Read before the mount is made.
pub(super) fn shared_parent(ns: &MountNamespace, path: &str) -> Option<Arc<MountState>> {
    let table = ns.table().lock();
    containing(&table, path)
        .filter(|m| m.state.shared() != 0)
        .map(|m| m.state.clone())
}

/// Whether the mount `path` is on in `ns` may not be bound.
pub(super) fn unbindable_at(ns: &MountNamespace, path: &str) -> bool {
    containing(&ns.table().lock(), path).is_some_and(|m| m.state.is_unbindable())
}

/// `do_change_type`: make the mount at `target` (and with `MS_REC` every
/// mount under it) shared, slave, private or unbindable. `flags` holds one
/// of the four.
///
/// A path with no mount at it is let be, as this kernel always did: init
/// and sandboxes ask it of paths the kernel keeps without a line.
pub(super) fn change_type(ns: &MountNamespace, target: &str, flags: usize) -> LxResult<()> {
    let kind = flags & (MS_SHARED | MS_SLAVE | MS_PRIVATE | MS_UNBINDABLE);
    // `flags_to_propagation_type`: exactly one of them.
    if kind.count_ones() != 1 {
        return Err(LxError::EINVAL);
    }
    let states: Vec<Arc<MountState>> = {
        let table = ns.table().lock();
        let top = table.iter().rev().find(|m| m.target == target);
        let Some(top) = top else {
            return Ok(());
        };
        let mut states = Vec::new();
        states.push(top.state.clone());
        if flags & MS_REC != 0 {
            for m in table.iter() {
                if m.target != target && path_is_under(&m.target, target) {
                    states.push(m.state.clone());
                }
            }
        }
        states
    };
    for state in states {
        match kind {
            MS_SHARED => {
                if state.shared() == 0 {
                    state.set_propagation(new_group(), state.master(), false);
                }
            }
            MS_SLAVE => make_slave(&state),
            MS_PRIVATE => leave_group(&state, false),
            _ => leave_group(&state, true),
        }
    }
    super::mount_event();
    Ok(())
}

/// Every mount, in every namespace, whose state `pick` takes.
fn members(pick: impl Fn(&MountState) -> bool) -> Vec<(Arc<MountNamespace>, MountEntry)> {
    let mut out = Vec::new();
    for ns in mnt_ns::all() {
        let found: Vec<MountEntry> = ns
            .table()
            .lock()
            .iter()
            .filter(|m| pick(&m.state))
            .cloned()
            .collect();
        out.extend(found.into_iter().map(|m| (ns.clone(), m)));
    }
    out
}

/// `do_make_slave`: a shared mount receives from the group it leaves, when
/// that group keeps a member; the last member keeps its own master.
fn make_slave(state: &Arc<MountState>) {
    let group = state.shared();
    if group == 0 {
        // A slave stays one; a private mount has nothing to receive from.
        return;
    }
    let others = !members(|s| s.shared() == group && !core::ptr::eq(s, &**state)).is_empty();
    let master = if others { group } else { state.master() };
    state.set_propagation(0, master, false);
    if !others {
        hand_slaves_over(group, master);
    }
}

/// `MS_PRIVATE` (`unbindable`: `MS_UNBINDABLE`): out of its group and off
/// its master.
fn leave_group(state: &Arc<MountState>, unbindable: bool) {
    let group = state.shared();
    let master = state.master();
    state.set_propagation(0, 0, unbindable);
    if group != 0 && members(|s| s.shared() == group).is_empty() {
        hand_slaves_over(group, master);
    }
}

/// A group whose last member left: its slaves receive from what it received
/// from (`transfer_propagation`).
fn hand_slaves_over(group: u32, master: u32) {
    for (_, m) in members(|s| s.master() == group) {
        m.state
            .set_propagation(m.state.shared(), master, m.state.is_unbindable());
    }
}

/// Where a mount at `path` on `from` (an entry) goes on `to`, a peer or a
/// slave of it: the same directory of the same filesystem, found from `to`'s
/// mount point. `None` when `to` does not show that directory (a bind of
/// another part of the filesystem).
fn place_on(from: &MountEntry, path: &str, to: &MountEntry) -> Option<String> {
    let inside = match from.target.as_str() {
        "/" => path,
        t => &path[t.len()..],
    };
    let in_fs = join(&from.root, inside);
    if !path_is_under(&in_fs, &to.root) {
        return None;
    }
    let rest = match to.root.as_str() {
        "/" => in_fs.as_str(),
        r => &in_fs[r.len()..],
    };
    Some(mount_ops::normalize_target(&join(&to.target, rest)))
}

fn join(a: &str, b: &str) -> String {
    mount_ops::normalize_target(&alloc::format!("{}/{}", a, b))
}

/// Where a change at `path` on the shared mount `parent` reaches: each peer
/// of it (`as_slave` false) and each slave of its group, and on from a
/// slave that is shared to its own group's slaves. The parent is left out.
fn receivers(
    parent: &Arc<MountState>,
    new: Option<&Arc<MountState>>,
) -> Vec<(Arc<MountNamespace>, MountEntry, bool)> {
    let mut out: Vec<(Arc<MountNamespace>, MountEntry, bool)> = Vec::new();
    let mut groups: Vec<u32> = Vec::new();
    groups.push(parent.shared());
    let mut i = 0;
    while i < groups.len() {
        let g = groups[i];
        i += 1;
        for (ns, m) in members(|s| s.shared() == g || s.master() == g) {
            if Arc::ptr_eq(&m.state, parent)
                || new.is_some_and(|n| Arc::ptr_eq(n, &m.state))
                || out.iter().any(|(_, o, _)| Arc::ptr_eq(&o.state, &m.state))
            {
                continue;
            }
            let as_slave = m.state.shared() != g;
            if as_slave && m.state.shared() != 0 && !groups.contains(&m.state.shared()) {
                groups.push(m.state.shared());
            }
            out.push((ns, m, as_slave));
        }
    }
    out
}

/// `propagate_mnt`: the mount just made at `target` in `ns`, on the shared
/// mount `parent`, made again on every peer and slave of it. The new mount
/// joins a peer group if it had none, and its copies are its peers where
/// they go on a peer and its slaves where they go on a slave.
pub(super) fn after_mount(ns: &MountNamespace, parent: &Arc<MountState>, target: &str) {
    let new = {
        let table = ns.table().lock();
        let Some(new) = table.iter().rev().find(|m| m.target == target).cloned() else {
            return;
        };
        new
    };
    propagate_tree(ns, parent, &new, &[]);
}

/// `do_move_mount`'s checks, before the mount at `source` of `ns` goes to
/// `target`: a mount on a shared one is not moved, and a tree with an
/// unbindable mount in it does not go onto a shared one (both `EINVAL`).
/// The shared mount it goes onto, which it is then propagated from.
pub(super) fn before_move(
    ns: &MountNamespace,
    source: &str,
    target: &str,
) -> LxResult<Option<Arc<MountState>>> {
    let table = ns.table().lock();
    let Some(top) = table.iter().rev().find(|m| m.target == source) else {
        return Ok(None);
    };
    if table
        .iter()
        .find(|m| m.id == top.parent)
        .is_some_and(|p| p.state.shared() != 0)
    {
        return Err(LxError::EINVAL);
    }
    let dest = containing(&table, target)
        .filter(|m| m.state.shared() != 0)
        .map(|m| m.state.clone());
    if dest.is_some() {
        let below = super::descendants(&table, top.id);
        let unbindable = top.state.is_unbindable()
            || table
                .iter()
                .any(|m| below.contains(&m.id) && m.state.is_unbindable());
        if unbindable {
            return Err(LxError::EINVAL);
        }
    }
    Ok(dest)
}

/// `attach_recursive_mnt` of a moved tree, whose top is now at `target` of
/// `ns` on the shared mount `parent`: every mount of it becomes shared, and
/// the tree is copied onto each peer and slave of `parent`.
pub(super) fn after_move(ns: &MountNamespace, parent: &Arc<MountState>, target: &str) {
    let (top, below) = {
        let table = ns.table().lock();
        let Some(top) = table.iter().rev().find(|m| m.target == target).cloned() else {
            return;
        };
        let ids = super::descendants(&table, top.id);
        // Each after the one it hangs from.
        let below: Vec<MountEntry> = ids
            .iter()
            .filter_map(|id| table.iter().find(|m| m.id == *id).cloned())
            .collect();
        (top, below)
    };
    for m in below.iter() {
        if m.state.shared() == 0 {
            m.state
                .set_propagation(new_group(), m.state.master(), false);
        }
    }
    propagate_tree(ns, parent, &top, &below);
}

/// `top` (and the tree `below` it, each after its parent) just put on the
/// shared mount `parent` of `ns`, copied onto each peer and slave of
/// `parent` that shows the place.
fn propagate_tree(
    ns: &MountNamespace,
    parent: &Arc<MountState>,
    top: &MountEntry,
    below: &[MountEntry],
) {
    let parent_entry = {
        let table = ns.table().lock();
        let Some(p) = table
            .iter()
            .find(|m| Arc::ptr_eq(&m.state, parent))
            .cloned()
        else {
            return;
        };
        p
    };
    if top.state.shared() == 0 {
        top.state
            .set_propagation(new_group(), top.state.master(), false);
    }
    let tree: Vec<&MountEntry> = core::iter::once(top).chain(below.iter()).collect();
    // The slaves that are shared each take one group for the copies of
    // each mount of the tree.
    let mut slave_groups: Vec<(u32, usize, u32)> = Vec::new();
    let mut group_for =
        |g: u32, id: usize| match slave_groups.iter().find(|(f, i, _)| *f == g && *i == id) {
            Some((_, _, copy)) => *copy,
            None => {
                let copy = new_group();
                slave_groups.push((g, id, copy));
                copy
            }
        };
    let skip = |s: &Arc<MountState>| tree.iter().any(|m| Arc::ptr_eq(&m.state, s));
    for (to_ns, to, as_slave) in receivers(parent, Some(&top.state)) {
        if skip(&to.state) {
            continue;
        }
        let Some(at) = place_on(&parent_entry, &top.target, &to) else {
            continue;
        };
        // The copies made so far, by the id of what each copies.
        let mut copies: Vec<(usize, MountEntry)> = Vec::new();
        for m in tree.iter() {
            let (onto, place) = if m.id == top.id {
                (to.clone(), at.clone())
            } else {
                let Some((_, up)) = copies.iter().find(|(id, _)| *id == m.parent) else {
                    continue;
                };
                let Some(src_up) = tree.iter().find(|t| t.id == m.parent) else {
                    continue;
                };
                let rest = &m.target[src_up.target.trim_end_matches('/').len()..];
                (up.clone(), join(&up.target, rest))
            };
            let (shared, master) = if as_slave {
                let shared = match to.state.shared() {
                    0 => 0,
                    g => group_for(g, m.id),
                };
                (shared, m.state.shared())
            } else {
                (m.state.shared(), m.state.master())
            };
            match mount_ops::mount_copy_on(ns, m, &to_ns, &onto, &place, shared, master) {
                Ok(copy) => copies.push((m.id, copy)),
                Err(e) => warn!("propagation: mount of {} at {}: {:?}", m.target, place, e),
            }
        }
    }
    super::dcache::invalidate();
}

/// The entry `umount` of `target` in `ns` will take, and the shared mount it
/// is on: read before it goes. `None` when that mount is not shared.
pub(super) fn before_umount(ns: &MountNamespace, target: &str) -> Option<(MountEntry, MountEntry)> {
    let table = ns.table().lock();
    let top = table.iter().rev().find(|m| m.target == target)?;
    let parent = table.iter().find(|m| m.id == top.parent)?;
    (parent.state.shared() != 0).then(|| (top.clone(), parent.clone()))
}

/// `propagate_umount`: what was unmounted at `target` on the shared mount
/// `parent` goes from each peer and slave too, where the mount there is the
/// top one on it and has none on it (a busy one stays).
pub(super) fn after_umount(gone: &MountEntry, parent: &MountEntry) {
    for (to_ns, to, _) in receivers(&parent.state, None) {
        let Some(at) = place_on(parent, &gone.target, &to) else {
            continue;
        };
        // The one hung from `to` there, covered or not, with none on it.
        let doomed = {
            let table = to_ns.table().lock();
            table
                .iter()
                .rev()
                .find(|m| m.target == at && m.parent == to.id && m.fstype == gone.fstype)
                .filter(|m| !table.iter().any(|c| c.parent == m.id))
                .cloned()
        };
        if let Some(doomed) = doomed {
            if let Err(e) = mount_ops::detach_entry(&to_ns, &doomed) {
                warn!("propagation: umount at {}: {:?}", at, e);
            }
        }
    }
    super::dcache::invalidate();
}
