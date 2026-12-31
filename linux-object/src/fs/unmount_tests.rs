//! What `umount` and `mount --move` do to the table, on tables built here:
//! the live one is cleared by every test that makes a process.

use super::*;
use alloc::vec::Vec;

fn table(mounts: &[(&str, &str)]) -> Vec<MountEntry> {
    let mut t = Vec::new();
    for (source, target) in mounts {
        record_mount(&mut t, new_mount_entry(source, target, "tmpfs", "rw", None));
    }
    t
}

fn targets(t: &[MountEntry]) -> Vec<&str> {
    t.iter().map(|m| m.target.as_str()).collect()
}

#[test]
fn an_umount_takes_the_top_one_and_leaves_the_one_under_it() {
    // Linux 6.18: a bind of `/dev` over a bind of `/tmp` on one directory,
    // and one `umount` uncovered `/tmp`'s. Here init's `mount -t tmpfs tmpfs
    // /tmp` is a line over the kernel's own mount.
    let mut t = table(&[("rootfs", "/"), ("kernel", "/tmp"), ("init", "/tmp")]);
    t[2].backed = false;
    let plan = unmount_in(&t, "/tmp/", false).unwrap();
    assert_eq!(plan.ids, [t[2].id]);
    assert!(!plan.backed, "a line only: there is no tree to touch");
    t.retain(|m| !plan.ids.contains(&m.id));
    let plan = unmount_in(&t, "/tmp", false).unwrap();
    assert_eq!(plan.ids, [t[1].id]);
    assert!(plan.backed);
}

#[test]
fn an_umount_of_a_mount_with_others_on_it_is_ebusy_unless_lazy() {
    // Linux 6.18: `umount` of a bind with a bind under it was `EBUSY`, and
    // `umount -l` took both lines.
    let t = table(&[
        ("rootfs", "/"),
        ("a", "/a"),
        ("b", "/a/b"),
        ("c", "/a/b/c"),
        ("ab", "/ab"),
    ]);
    assert_eq!(unmount_in(&t, "/a", false).err(), Some(LxError::EBUSY));
    let mut ids = unmount_in(&t, "/a", true).unwrap().ids;
    ids.sort_unstable();
    assert_eq!(
        ids,
        [t[1].id, t[2].id, t[3].id],
        "every one under it, however deep, and not /ab"
    );
    assert_eq!(unmount_in(&t, "/a/b/c", false).unwrap().ids, [t[3].id]);
}

#[test]
fn an_umount_of_the_root_is_ebusy_and_of_no_mount_einval() {
    let t = table(&[("rootfs", "/"), ("a", "/a")]);
    assert_eq!(unmount_in(&t, "/", true).err(), Some(LxError::EBUSY));
    assert_eq!(unmount_in(&t, "/a/x", false).err(), Some(LxError::EINVAL));
    assert_eq!(unmount_in(&[], "/", false).err(), Some(LxError::EBUSY));
}

#[test]
fn a_moved_mount_takes_the_ones_under_it_along() {
    // Linux 6.18: a bind of `/dev` under a bind of `/tmp` came along when the
    // bind of `/tmp` was moved, and hung from it at its new place.
    let mut t = table(&[
        ("rootfs", "/"),
        ("b", "/run/b"),
        ("d", "/run/b/d"),
        ("e", "/run/b/d/e"),
        ("c", "/run/c"),
    ]);
    let (b, d, c) = (t[1].id, t[2].id, t[4].id);
    move_entry(&mut t, "/run/b", "/run/c/x/").unwrap();
    assert_eq!(
        targets(&t),
        ["/", "/run/c/x", "/run/c/x/d", "/run/c/x/d/e", "/run/c"]
    );
    assert_eq!((t[1].parent, t[2].parent, t[3].parent), (c, b, d));
}

#[test]
fn a_move_leaves_what_hangs_from_the_mount_it_covered() {
    // The top one at `/a` covers `/a/b`, which is on the one under it, so it
    // stays where it is.
    let mut t = table(&[("rootfs", "/"), ("low", "/a"), ("b", "/a/b"), ("top", "/a")]);
    move_entry(&mut t, "/a", "/m").unwrap();
    assert_eq!(targets(&t), ["/", "/a", "/a/b", "/m"]);
}

#[test]
fn a_stack_on_the_root_gives_up_its_top_one_alone() {
    // `pivot_root(".", ".")` leaves the old root stacked on `/`, and that top
    // one can go; `/` with a single mount on it is every process's root and
    // Linux answers `EBUSY` ([`unmount_in`] itself refuses it outright).
    let t = table(&[("rootfs", "/"), ("a", "/a"), ("old", "/")]);
    let plan = unmount_in_stacked(&t, "/", false).unwrap();
    assert_eq!(
        plan.ids,
        [t[2].id],
        "the top one at the point, not the first"
    );
    let one = table(&[("rootfs", "/"), ("a", "/a")]);
    assert_eq!(
        unmount_in_stacked(&one, "/", false).err(),
        Some(LxError::EBUSY),
        "a root with nothing stacked on it stays"
    );
    assert_eq!(
        unmount_in_stacked(&[], "/", true).err(),
        Some(LxError::EBUSY)
    );
    let alone = table(&[("rootfs", "/")]);
    assert_eq!(
        unmount_in_stacked(&alone, "/", true).err(),
        Some(LxError::EBUSY),
        "nothing hangs off it, and it is still the root"
    );
}

#[test]
fn a_lock_is_read_off_the_top_mount_at_the_point() {
    // Init mounts over the kernel's own, so the mount a path leads to is the
    // top one there: a lock read off the one underneath refuses a `umount`
    // that Linux allows, and missing one allows a `umount` that hands a
    // less privileged namespace what its parent locked.
    let t = table(&[("rootfs", "/"), ("kernel", "/a"), ("init", "/a")]);
    t[1].state.lock();
    assert!(!top_locked(&t, "/a"), "the one underneath is not the one");
    t[2].state.lock();
    assert!(top_locked(&t, "/a"));
    assert!(!top_locked(&t, "/b"));
}

#[test]
fn a_lock_below_a_path_is_under_it_and_not_at_it_nor_beside_it() {
    // `MS_REC` off: what the move may not take along is a locked mount
    // *under* the path. The mount at the path itself is the one being moved,
    // and `/ab` is a different directory whose name merely starts the same.
    let t = table(&[("rootfs", "/"), ("a", "/a"), ("b", "/a/b"), ("ab", "/ab")]);
    t[1].state.lock();
    assert!(!has_locked_below(&t, "/a"), "the mount at the path itself");
    t[3].state.lock();
    assert!(!has_locked_below(&t, "/a"), "/ab is not under /a");
    t[2].state.lock();
    assert!(has_locked_below(&t, "/a"));
    assert!(has_locked_below(&t, "/"), "everything is under the root");
    // The root is the one case where the path is a prefix of itself: the
    // mount AT `/` is the one being moved, not one under it.
    let r = table(&[("rootfs", "/")]);
    r[0].state.lock();
    assert!(!has_locked_below(&r, "/"));
}

#[test]
fn a_remount_bind_may_say_rw_over_a_volume_opened_read_only() {
    // `do_reconfigure_mnt`: a `remount,bind` changes the mount's own flags,
    // which Linux allows over a filesystem opened read-only -- the write is
    // still refused by the filesystem. Without the exemption, bubblewrap's
    // `--ro-bind` followed by a `remount,bind,ro` got `EROFS` and the sandbox
    // never started.
    let mut t = table(&[("rootfs", "/"), ("img", "/a")]);
    t[1].state.set_opened_read_only();
    assert_eq!(
        remount_entry(&mut t, "/a", 0, "rw").err(),
        Some(LxError::EROFS),
        "rw over a volume that refuses every write"
    );
    assert!(remount_entry(&mut t, "/a", mount_state::MS_BIND, "rw").is_ok());
    assert!(
        remount_entry(&mut t, "/a", 0, "ro").is_ok(),
        "ro is no change"
    );
}

#[test]
fn a_move_onto_the_root_does_not_double_its_slash() {
    // The only target that keeps a trailing slash once normalized is `/`
    // itself, so a mount moved there used to name what hung under it
    // `//d`, a path no lookup and no `/proc/mounts` reader ever matches.
    let mut t = table(&[("rootfs", "/old"), ("b", "/run/b"), ("d", "/run/b/d")]);
    move_entry(&mut t, "/run/b", "/").unwrap();
    assert_eq!(targets(&t), ["/old", "/", "/d"]);
}

#[test]
fn every_recorded_mount_counts_as_a_change() {
    // `ns->event`: a reader polling `/proc/<pid>/mountinfo` wakes when this
    // moves, so a mount that does not count it is a change the reader never
    // hears about.
    let before = mount_events();
    let mut t = Vec::new();
    record_mount(&mut t, new_mount_entry("tmpfs", "/t", "tmpfs", "rw", None));
    assert!(mount_events() > before, "{} -> {}", before, mount_events());
}

/// A second root dressed in a test binary replaces the `/` line while
/// another test has three mounts stacked at one directory: the bottom one
/// hangs from the new `/`, the others from the one under each, and a lazy
/// unmount of what is above them takes all three. The bottom one was hung
/// from the top one, and the three made a ring.
#[test]
fn a_stack_whose_parent_went_is_rehung_without_a_ring() {
    let mut t = table(&[("rootfs", "/"), ("a", "/s/e"), ("b", "/s/e"), ("c", "/s/e")]);
    let old_root = t[0].id;
    let (a, b, c) = (t[1].id, t[2].id, t[3].id);
    assert_eq!((t[1].parent, t[2].parent, t[3].parent), (old_root, a, b));
    t.retain(|m| m.id != old_root);
    record_mount(&mut t, new_mount_entry("rootfs", "/", "rootfs", "rw", None));
    let new_root = t.last().unwrap().id;
    rehang(&mut t, &[old_root]);
    let parent = |id| t.iter().find(|m| m.id == id).unwrap().parent;
    assert_eq!(parent(a), new_root, "the bottom of the stack");
    assert_eq!((parent(b), parent(c)), (a, b), "the stack itself");
    let mut gone = descendants(&t, new_root);
    gone.sort_unstable();
    assert_eq!(gone, [a, b, c]);
}
