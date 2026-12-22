//! The tmpfs the kernel installs itself, the two questions `openat2` asks
//! about an inode it reached, and which fd the close path calls a DRM one.

use super::*;
use rcore_fs_mountfs::MountFS;
use rcore_fs_ramfs::RamFS;

/// A root to mount on, with nothing in it. The filesystem is kept alive by
/// the node, so only the node is handed back.
fn a_root() -> Arc<MNode> {
    MountFS::new(RamFS::new()).mountpoint_root_inode()
}

#[test]
fn the_kernel_installs_its_tmpfs_on_the_last_component_alone() {
    // PulseAudio `--system` chowns `/var/run/pulse` before dropping
    // privileges, and on a read-only live root that is `EROFS` and the
    // daemon exits in 150 ms. The directories above the last one are made
    // but not mounted on: a tmpfs on `/var` would hide the whole root.
    let root = a_root();
    mount_ramfs_at(&root, "var/run/mut-probe/", "/var/run/mut-probe");
    let var = root.find(true, "var").expect("made on the way");
    let run = var.find(true, "run").expect("made on the way");
    let leaf = run.find(true, "mut-probe").expect("made on the way");
    // A lookup of a mount point answers with the mounted filesystem's own
    // root, so what says a mount is there is the mount it belongs to.
    assert_ne!(
        leaf.mount_id(),
        root.mount_id(),
        "the tmpfs the daemon needs"
    );
    assert_eq!(
        var.mount_id(),
        root.mount_id(),
        "a tmpfs here hides the root"
    );
    assert_eq!(run.mount_id(), root.mount_id());
}

#[test]
fn an_inode_outside_the_mount_tree_is_on_no_mount() {
    // `RESOLVE_NO_XDEV` compares these numbers, and every filesystem here
    // reports `dev` 0: a node that came from no mount answering with a
    // mount's number would make the two sides of a walk look alike.
    let plain = RamFS::new().root_inode();
    assert_eq!(mount_id_of(&plain), 0);
    let root = a_root();
    let through: Arc<dyn INode> = root.clone();
    assert_eq!(mount_id_of(&through), root.mount_id());
}

#[test]
fn each_kind_of_magic_link_is_one() {
    // `RESOLVE_NO_MAGICLINKS` refuses a link that leads to an object rather
    // than to the path its text spells, and `/proc/<pid>/root` is as magic
    // as `/proc/<pid>/fd/N`: asking for both at once refuses neither.
    let root_link = proc_self::ProcessLink::new(1, proc_self::Held::Root, "/");
    assert!(is_magic_link(&root_link));
    let exe = proc_self::ProcessLink::new(1, proc_self::Held::Program, "/bin/sh");
    assert!(is_magic_link(&exe));
    let plain = RamFS::new().root_inode();
    assert!(!is_magic_link(&*plain), "an ordinary directory is no link");
}

#[test]
fn only_a_file_of_the_drm_directory_itself_is_a_drm_fd() {
    // Every removal of a DRM fd is narrated to the console, and the labwc
    // bring-up was read off those lines: a path that merely CARRIES
    // `/dev/dri` somewhere inside it (a file of a chroot, or a log named
    // after the directory) is another process's business, and naming it a
    // DRM fd puts a close nobody did into the record the bug was read from.
    let node = || RamFS::new().root_inode();
    let dri = File::new(
        node(),
        crate::fs::OpenFlags::RDWR,
        String::from("/dev/dri/card0"),
    ) as Arc<dyn FileLike>;
    assert_eq!(drm_fd_desc(&dri).as_deref(), Some("/dev/dri/card0"));
    let elsewhere = File::new(
        node(),
        crate::fs::OpenFlags::RDWR,
        String::from("/var/log/dev/dri.log"),
    ) as Arc<dyn FileLike>;
    assert_eq!(drm_fd_desc(&elsewhere), None);
}
