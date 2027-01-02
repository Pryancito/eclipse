//! Decoded inode items, as the trees have them now.
//!
//! Every call starts from its inode: a path walk reads the directory's at
//! each name, an attribute lookup reads the file's first, a write reads and
//! rewrites it several times. Each was a walk down the tree, a copy of the
//! item and a decode. One file out of a `tar` took 78 of them.
//!
//! Kept exact, never by age: every change of a subvolume's tree goes through
//! the few calls of [`CowFs`](super::CowFs) that forget the inode first
//! ([`InodeCache::forget`]), and all of them take `&mut self`, so no reader
//! can put back what it read before the change. In a debug build, which
//! is what the tests run, every answer is compared with the tree's.

use alloc::boxed::Box;

use crate::cowfmt::InodeItem;
use crate::journal::Spin;

/// Inodes kept, one to a slot: some 90 KiB a mount.
const SLOTS: usize = 512;

#[derive(Clone)]
struct Slot {
    sv: u64,
    ino: u64,
    item: InodeItem,
    /// The inode is known to have no extended attribute. Two are asked for
    /// at nearly every step (the ACL and the capabilities) and hardly any
    /// file has one.
    bare: bool,
}

pub(super) struct InodeCache(Box<[Spin<Option<Slot>>]>);

impl InodeCache {
    pub(super) fn new() -> Self {
        Self((0..SLOTS).map(|_| Spin::new(None)).collect())
    }

    #[inline]
    fn index(sv: u64, ino: u64) -> usize {
        (ino ^ sv.wrapping_mul(0x9e37_79b9)) as usize % SLOTS
    }

    /// `f` on the slot of `ino`, if it holds it.
    #[inline]
    fn with<R>(&self, sv: u64, ino: u64, f: impl FnOnce(&mut Slot) -> R) -> Option<R> {
        self.0[Self::index(sv, ino)]
            .with(|s| s.as_mut().filter(|s| s.ino == ino && s.sv == sv).map(f))
    }

    pub(super) fn get(&self, sv: u64, ino: u64) -> Option<InodeItem> {
        self.with(sv, ino, |s| s.item.clone())
    }

    /// Keep what the tree holds for `ino`.
    pub(super) fn keep(&self, sv: u64, ino: u64, item: &InodeItem) {
        let slot = Slot {
            sv,
            ino,
            item: item.clone(),
            bare: self.is_bare(sv, ino),
        };
        self.0[Self::index(sv, ino)].with(|s| *s = Some(slot));
    }

    pub(super) fn is_bare(&self, sv: u64, ino: u64) -> bool {
        self.with(sv, ino, |s| s.bare).unwrap_or(false)
    }

    /// `ino` has no extended attribute.
    pub(super) fn keep_bare(&self, sv: u64, ino: u64) {
        self.with(sv, ino, |s| s.bare = true);
    }

    /// `ino`'s items are about to change.
    pub(super) fn forget(&mut self, sv: u64, ino: u64) {
        let i = Self::index(sv, ino);
        self.0[i].with(|s| {
            if s.as_ref().is_some_and(|s| s.ino == ino && s.sv == sv) {
                *s = None;
            }
        });
    }

    /// A subvolume went, or the device is to be read afresh.
    pub(super) fn clear(&mut self) {
        for s in self.0.iter() {
            s.with(|s| *s = None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cow::CowFs;
    use crate::cowfmt::split;
    use crate::format::FileKind;
    use crate::testdisk::formatted;

    fn fresh() -> CowFs {
        CowFs::mount(formatted(32), false).unwrap()
    }

    fn file(fs: &mut CowFs, dir: u64, name: &str) -> u64 {
        fs.create(dir, name, FileKind::Regular, 0o644, 0).unwrap()
    }

    fn item(size: u64) -> InodeItem {
        let mut i = InodeItem::new(FileKind::Regular, 0o644, (1, 0), 1);
        i.size = size;
        i
    }

    #[test]
    fn two_inodes_of_one_slot_are_never_taken_for_each_other() {
        let mut c = InodeCache::new();
        let (a, b) = (300, 300 + SLOTS as u64);
        assert_eq!(InodeCache::index(5, a), InodeCache::index(5, b));
        c.keep(5, a, &item(1));
        assert_eq!(c.get(5, b), None);
        // Forgetting the one that is not there leaves the one that is.
        c.forget(5, b);
        assert_eq!(c.get(5, a), Some(item(1)));
        c.keep_bare(5, b);
        assert!(!c.is_bare(5, a) && !c.is_bare(5, b));
        // The same number in a snapshot is another file.
        assert_eq!(c.get(6, a), None);
        c.keep(5, b, &item(2));
        assert_eq!((c.get(5, a), c.get(5, b)), (None, Some(item(2))));
        c.clear();
        assert_eq!(c.get(5, b), None);
    }

    #[test]
    fn a_rewritten_inode_keeps_that_it_has_no_attribute() {
        let mut c = InodeCache::new();
        c.keep(5, 300, &item(1));
        c.keep_bare(5, 300);
        c.keep(5, 300, &item(2));
        assert!(c.is_bare(5, 300));
        // Another inode in the same slot does not inherit it.
        c.keep(5, 300 + SLOTS as u64, &item(3));
        assert!(!c.is_bare(5, 300 + SLOTS as u64));
        c.forget(5, 300 + SLOTS as u64);
        assert_eq!(c.get(5, 300 + SLOTS as u64), None);
    }

    /// What the cache is for: after a first look the inode is at hand, a
    /// write leaves the new one there, and an attribute added is seen.
    #[test]
    fn calls_leave_the_inode_at_hand_as_the_tree_has_it() {
        let mut fs = fresh();
        let root = fs.root_ino();
        let f = file(&mut fs, root, "a");
        let (sv, ino) = split(f);
        fs.inodes.clear();
        fs.stat_shared(f).unwrap().unwrap();
        assert_eq!(fs.inodes.get(sv, ino).unwrap().size, 0);
        fs.write(f, 0, b"hello").unwrap();
        assert_eq!(fs.inodes.get(sv, ino).unwrap().size, 5);

        assert_eq!(fs.get_xattr_shared(f, "user.a").unwrap(), Some(None));
        assert!(fs.inodes.is_bare(sv, ino));
        fs.set_xattr(f, "user.b", b"v", 0).unwrap();
        assert!(!fs.inodes.is_bare(sv, ino));
        // It has one: asking for another does not make it bare.
        assert_eq!(fs.get_xattr_shared(f, "user.a").unwrap(), Some(None));
        assert!(!fs.inodes.is_bare(sv, ino));
        let b = fs.get_xattr_shared(f, "user.b").unwrap();
        assert_eq!(b, Some(Some(b"v".to_vec())));

        fs.unlink(root, "a").unwrap();
        assert_eq!(fs.inodes.get(sv, ino), None);
    }

    /// A deleted subvolume takes its inodes with it: its handles must not
    /// answer from what was kept.
    #[test]
    fn a_deleted_subvolume_leaves_nothing_behind() {
        let mut fs = fresh();
        let root = fs.root_ino();
        let top = fs.create_subvolume(root, "sv").unwrap();
        let f = file(&mut fs, top, "a");
        fs.stat(f).unwrap();
        let (sv, ino) = split(f);
        assert!(fs.inodes.get(sv, ino).is_some());
        fs.delete_subvolume(root, "sv").unwrap();
        assert_eq!(fs.inodes.get(sv, ino), None);
        assert!(fs.stat(f).is_err());
    }

    #[test]
    fn dropping_the_caches_drops_the_inodes() {
        let mut fs = fresh();
        let root = fs.root_ino();
        let (sv, ino) = split(root);
        fs.stat(root).unwrap();
        assert!(fs.inodes.get(sv, ino).is_some());
        fs.drop_caches();
        assert_eq!(fs.inodes.get(sv, ino), None);
    }
}
