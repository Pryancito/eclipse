//! Disks the kernel makes of other disks -- loop devices and mapped
//! devices -- stacked on one another: a stack that comes back to where it
//! started would send every request round it, each turn a deeper call,
//! until the kernel stack ran out. Each place that puts one disk on others
//! (`LOOP_SET_FD`, `LOOP_CHANGE_FD`, a table going live) asks first.

use alloc::vec::Vec;

use rcore_fs::vfs::FileType;

use super::devfs::BlockDev;

/// Held from a walk's answer until the disk it allowed is stacked: two
/// stackings checked at once (dm-0 onto dm-1 and dm-1 onto dm-0) would each
/// see the other's old, harmless table and both go live.
static STACKING: super::yielding::YieldingMutex<()> = super::yielding::YieldingMutex::new(());

/// Hold off every other stacking until the guard goes.
pub fn guard() -> super::yielding::MutexGuard<'static, ()> {
    STACKING.lock()
}

/// The most disks a walk looks at before it takes the stack for a ring:
/// more than there can be loop and mapped devices together.
const MAX_SEEN: usize = 4096;

/// Whether `top` is the disk numbered `start` or any disk under it, where
/// `lower` names the disks right under one. A walk that does not end is
/// taken as reaching it.
pub fn reaches(start: usize, top: usize, mut lower: impl FnMut(usize) -> Vec<usize>) -> bool {
    let mut todo = alloc::vec![start];
    let mut seen = 0;
    while let Some(r) = todo.pop() {
        if r == top {
            return true;
        }
        seen += 1;
        if seen > MAX_SEEN {
            return true;
        }
        todo.extend(lower(r));
    }
    false
}

/// The disks right under the disk numbered `rdev`: those its live table
/// maps onto, for a mapped device; its file, for a loop device on a disk.
pub fn lower_of(rdev: usize) -> Vec<usize> {
    if rdev == 0 {
        return Vec::new();
    }
    let Some(inode) = super::device_of_number(rdev) else {
        return Vec::new();
    };
    let Some(disk) = inode.as_any_ref().downcast_ref::<BlockDev>() else {
        return Vec::new();
    };
    if let Some(d) = disk.dm_device() {
        return d.lower_rdevs();
    }
    if let Some(l) = disk.loop_device() {
        return l.backing_disk().into_iter().collect();
    }
    Vec::new()
}

/// The device number of `inode` if it is a disk.
pub fn disk_number(inode: &alloc::sync::Arc<dyn rcore_fs::vfs::INode>) -> Option<usize> {
    let md = inode.metadata().ok()?;
    (md.type_ == FileType::BlockDevice && md.rdev != 0).then_some(md.rdev)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use alloc::vec;

    fn graph(edges: &[(usize, usize)]) -> BTreeMap<usize, Vec<usize>> {
        let mut g: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for &(a, b) in edges {
            g.entry(a).or_default().push(b);
        }
        g
    }

    #[test]
    fn a_disk_put_on_a_disk_stacked_on_it_closes_a_ring() {
        // dm-1 on dm-0, and dm-0 about to go live on dm-1.
        let g = graph(&[(1, 0)]);
        assert!(reaches(1, 0, |r| g.get(&r).cloned().unwrap_or_default()));
        // A loop device in between: dm-0 on loop0, loop0 on dm-1, dm-1 on dm-0.
        let g = graph(&[(7, 11), (11, 0)]);
        assert!(reaches(7, 0, |r| g.get(&r).cloned().unwrap_or_default()));
    }

    #[test]
    fn two_disks_on_one_disk_are_no_ring() {
        // dm-0 going live on dm-1 and dm-2, both on disk 9: a diamond.
        let g = graph(&[(1, 9), (2, 9)]);
        assert!(!reaches(1, 0, |r| g.get(&r).cloned().unwrap_or_default()));
        assert!(!reaches(2, 0, |r| g.get(&r).cloned().unwrap_or_default()));
    }

    #[test]
    fn a_walk_that_never_ends_is_taken_as_a_ring() {
        // A ring that does not pass through the new disk, met below it.
        let g = graph(&[(1, 2), (2, 1)]);
        assert!(reaches(1, 0, |r| g.get(&r).cloned().unwrap_or_default()));
        // No disk under the start: nothing to reach.
        assert!(!reaches(5, 0, |_| vec![]));
    }
}
