//! Mount namespaces: the tables a copy and a `pivot_root` leave.

use super::super::{mountinfo, new_mount_entry, pivot_table, pivoted_path, record_mount};
use super::*;
use alloc::string::String;

fn table(points: &[&str]) -> Vec<MountEntry> {
    let mut t = Vec::new();
    for p in points {
        record_mount(&mut t, new_mount_entry("src", p, "tmpfs", "rw", None));
    }
    t
}

fn points(t: &[MountEntry]) -> Vec<&str> {
    t.iter().map(|m| m.target.as_str()).collect()
}

#[test]
fn a_copied_table_has_new_numbers_hung_the_same_way_and_states_of_its_own() {
    let old = table(&["/", "/proc", "/proc/sys"]);
    let new = copy_table(&old, &[]);
    assert_eq!(points(&new), points(&old));
    for (o, n) in old.iter().zip(&new) {
        assert_ne!(o.id, n.id, "a copy is a new mount");
        assert!(
            !Arc::ptr_eq(&o.state, &n.state),
            "a remount would reach both"
        );
    }
    assert_eq!(new[0].parent, mountinfo::ROOT_PARENT);
    assert_eq!(new[1].parent, new[0].id);
    assert_eq!(new[2].parent, new[1].id);
}

#[test]
fn a_copied_mount_keeps_the_state_its_copy_was_wrapped_with() {
    let old = table(&["/", "/a"]);
    let wrapped = Arc::new(old[1].state.duplicate());
    let new = copy_table(&old, &[(old[1].state.clone(), wrapped.clone())]);
    assert!(Arc::ptr_eq(&new[1].state, &wrapped));
}

#[test]
fn the_first_pivot_names_the_tmpfs_root_and_puts_the_machine_under_oldroot() {
    // `/` and the kernel's `/tmp`, bubblewrap's tmpfs on it and its
    // `newroot` bind.
    let mut t = table(&["/", "/proc", "/tmp", "/tmp", "/tmp/newroot"]);
    pivot_table(&mut t, "/tmp", "/oldroot");
    assert_eq!(
        points(&t),
        ["/", "/newroot", "/oldroot", "/oldroot/proc", "/oldroot/tmp"]
    );
    assert_eq!(t[0].parent, mountinfo::ROOT_PARENT);
    assert_eq!(t[1].parent, t[0].id);
    assert_eq!(t[2].parent, t[0].id, "the old root hangs on the new one");
}

#[test]
fn pivot_root_dot_dot_stacks_the_old_root_on_top_of_the_new_one() {
    let mut t = table(&["/", "/proc", "/newroot", "/newroot/usr"]);
    pivot_table(&mut t, "/newroot", "");
    assert_eq!(points(&t), ["/", "/usr", "/", "/proc"]);
    // The last line at `/` is the old root: what `umount2(".")` takes.
    assert_eq!(t[2].parent, t[0].id);
    assert_eq!(t[3].parent, t[2].id);
}

#[test]
fn a_working_directory_is_named_from_the_new_root() {
    assert_eq!(pivoted_path("/tmp", "/tmp", "/oldroot"), "/");
    assert_eq!(
        pivoted_path("/tmp/newroot/x", "/tmp", "/oldroot"),
        "/newroot/x"
    );
    assert_eq!(pivoted_path("/home", "/tmp", "/oldroot"), "/oldroot/home");
    assert_eq!(pivoted_path("/", "/tmp", "/oldroot"), "/oldroot");
    assert_eq!(pivoted_path("/tmpx", "/tmp", "/oldroot"), "/oldroot/tmpx");
    assert_eq!(pivoted_path("/etc", "/newroot", ""), String::from("/etc"));
}
