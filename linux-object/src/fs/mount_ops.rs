//! Linux mount(2) / umount2(2) helpers.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use zcore_drivers::wire::IpAddress;

use lazy_static::lazy_static;
use lock::Mutex;
use rcore_fs::vfs::{FileSystem, FileType, INode};
use rcore_fs_mountfs::MNode;

use crate::error::{LxError, LxResult};
use crate::process::{LinuxProcess, ProcessExt};

use super::block_mount::MountBackend;
use super::btrfs_mount::open_btrfs;
use super::eclipsefs_mount::open_eclipsefs;
use super::flagged_fs::{wrap_fs, wrap_fs_at};
use super::nfs::source::{NfsOptions, NfsSource};
use crate::net::dns::{self, DnsFamily};

use super::mnt_ns::{self, MountNamespace};
use super::mount_state::{
    self, build_options_string, flags_read_only, MNT_DETACH, MNT_FORCE, MS_BIND, MS_MOVE,
    MS_PROPAGATION, MS_REC, MS_REMOUNT,
};
use super::propagation;
use super::MountEntry;

/// The mount table, the kernel's or one a test built.
type Table = Mutex<Vec<MountEntry>>;

lazy_static! {
    static ref VFS_ROOT: Mutex<Option<Arc<MNode>>> = Mutex::new(None);
}

/// Remember the VFS root after `create_root_fs`.
pub(crate) fn set_vfs_root(root: Arc<MNode>) {
    *VFS_ROOT.lock() = Some(root);
}

/// The VFS root remembered by `set_vfs_root`, if any.
pub(crate) fn vfs_root() -> Option<Arc<MNode>> {
    VFS_ROOT.lock().clone()
}

/// The one spelling of a mount point, used both to resolve it and to name it
/// in `/proc/mounts`.
///
/// It used to trim a trailing slash and nothing else, which left two spellings
/// of the same path that this kernel then treated as different paths:
///
/// - `"//"` came out as the EMPTY string, not `"/"`, so
///   `mount --move // /somewhere` walked straight past the `source == "/"`
///   guard and moved the ROOT mount, which is the one move Linux refuses.
/// - `"///mnt"` came out unchanged, because it does not end in a slash.
///   `resolve_mnode` skips the empty components and finds the right node, so
///   the mount succeeds and `/proc/mounts` records `///mnt` -- and a later
///   `umount /mnt` normalises to `/mnt`, matches nothing, and leaves the line
///   behind after the filesystem is gone.
///
/// It also trimmed whitespace. A directory may be called `" "`, and Linux
/// mounts on the path it was given, so trimming silently mounted somewhere
/// else. Splitting on the separator and rebuilding is all three at once.
pub(crate) fn normalize_target(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for comp in path.split('/').filter(|s| !s.is_empty()) {
        out.push('/');
        out.push_str(comp);
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

/// The directory `target` shows: where a mount point is crossed, the root of
/// the top filesystem mounted there.
fn resolve_mnode(target: &str) -> LxResult<Arc<MNode>> {
    resolve_from(&vfs_root().ok_or(LxError::EINVAL)?, target)
}

/// [`resolve_mnode`] in the tree of the namespace `ns`.
pub(super) fn resolve_in(ns: &MountNamespace, target: &str) -> LxResult<Arc<MNode>> {
    resolve_from(&ns.root().ok_or(LxError::EINVAL)?, target)
}

/// [`resolve_mnode`] from the root it is given.
fn resolve_from(root: &Arc<MNode>, target: &str) -> LxResult<Arc<MNode>> {
    let mut cur = root.clone();
    for comp in normalize_target(target)
        .split('/')
        .filter(|s| !s.is_empty())
    {
        cur = cur.find(false, comp).map_err(LxError::from)?;
    }
    Ok(cur)
}

/// The directory the top filesystem mounted at `target` is mounted on, or
/// `None` where the kernel mounted none there.
///
/// [`resolve_from`] cannot answer it: a lookup crosses a mount point into
/// what is mounted on it, so what it lands on is the mounted root, which is
/// not a mount point itself. A bind, a move and an `umount` of anything the
/// kernel had really mounted were `EINVAL` because they asked that root. This
/// walks to the directory above, takes the last name without crossing, and
/// climbs the stack mounted there to the top.
fn mount_holder_from(root: &Arc<MNode>, target: &str) -> LxResult<Option<Arc<MNode>>> {
    let target = normalize_target(target);
    let (dir, name) = target.split_at(target.rfind('/').unwrap_or(0) + 1);
    if name.is_empty() {
        return Ok(None);
    }
    let parent = resolve_from(root, dir)?;
    let mut holder = parent.backing_find(name).map_err(LxError::from)?;
    if !holder.is_mountpoint() {
        return Ok(None);
    }
    while let Some(above) = holder.mounted_root().filter(|r| r.is_mountpoint()) {
        holder = above;
    }
    Ok(Some(holder))
}

/// The filesystem type a mount names, as this kernel spells it, or `ENODEV`
/// for one it does not have: `get_fs_type` in `do_new_mount`. The empty
/// string is such a type, a string that names nothing, and is ENODEV like
/// the rest; it used to be EINVAL here, which is Linux's answer to a NULL
/// type (`if (!fstype) return -EINVAL;`), a pointer `sys_mount` asks about.
pub(crate) fn parse_fstype(fstype: &str) -> LxResult<&'static str> {
    if fstype.eq_ignore_ascii_case("btrfs") {
        Ok("btrfs")
    } else if fstype.eq_ignore_ascii_case("eclipsefs") {
        Ok("eclipsefs")
    } else if fstype.eq_ignore_ascii_case("ext4") {
        Ok("ext4")
    } else if fstype.eq_ignore_ascii_case("vfat")
        || fstype.eq_ignore_ascii_case("fat")
        || fstype.eq_ignore_ascii_case("fat32")
        || fstype.eq_ignore_ascii_case("msdos")
        || fstype.eq_ignore_ascii_case("fat16")
    {
        Ok("vfat")
    } else if fstype.eq_ignore_ascii_case("nfs") || fstype.eq_ignore_ascii_case("nfs3") {
        // One name for both: `nfs3` is not a filesystem type Linux
        // registers, but it is what someone writes when they mean "v3 and
        // not v4", and this client speaks only v3 — so it is the same mount
        // and `/proc/mounts` says `nfs`, as Linux's does for a v3 mount.
        Ok("nfs")
    } else {
        Err(LxError::ENODEV)
    }
}

/// A filesystem open on a disk: one per disk, as Linux keeps one superblock
/// per device, so a second mount of the disk is the same filesystem seen
/// from another place and a file made through one is there through the other.
struct OpenedDisk {
    disk: String,
    fstype: String,
    read_only: bool,
    fs: alloc::sync::Weak<dyn FileSystem>,
    /// The mounts made of it by `mount(2)`. At the last one's unmount the
    /// disk counts as closed, even if something still holds the
    /// filesystem: a disk made afresh (`mkfs`) and mounted again is read
    /// anew, not shown as the one that was unmounted.
    mounts: usize,
}

lazy_static! {
    static ref OPENED_DISKS: Mutex<Vec<OpenedDisk>> = Mutex::new(Vec::new());
}

/// The filesystem of type `fstype` already open on `disk`, while some mount
/// still holds it. A read-only one is not handed to a read-write mount: that
/// one opens the disk afresh.
fn opened_on(disk: &str, fstype: &str, read_only: bool) -> Option<Arc<dyn FileSystem>> {
    let mut opened = OPENED_DISKS.lock();
    opened.retain(|o| o.fs.strong_count() > 0);
    let o = opened.iter_mut().find(|o| o.disk == disk)?;
    if o.fstype != fstype || (o.read_only && !read_only) {
        return None;
    }
    // One shut down (`FS_IOC_SHUTDOWN`) that something still holds takes
    // nothing more: the new mount reads the disk afresh. Nor does one whose
    // disk a mkfs or a btrfstune made another volume since.
    let fs = o.fs.upgrade().filter(|fs| !fs.is_shut_down())?;
    drop(opened);
    if !super::btrfs_mount::btrfs_still_on_disk(&fs) {
        return None;
    }
    let mut opened = OPENED_DISKS.lock();
    if let Some(o) = opened.iter_mut().find(|o| o.disk == disk) {
        o.mounts += 1;
    }
    Some(fs)
}

/// The filesystem some mount shows of `disk` (`user_get_super`), for
/// `quotactl`.
pub(crate) fn mounted_from(disk: &str) -> Option<Arc<dyn FileSystem>> {
    let opened = OPENED_DISKS.lock();
    let o = opened.iter().find(|o| o.disk == disk && o.mounts > 0)?;
    o.fs.upgrade()
}

/// Every filesystem mounted from a disk.
pub(crate) fn mounted_disks() -> Vec<Arc<dyn FileSystem>> {
    OPENED_DISKS
        .lock()
        .iter()
        .filter(|o| o.mounts > 0)
        .filter_map(|o| o.fs.upgrade())
        .collect()
}

/// Whether `a` and `b` are one filesystem, either wrapped for a mount.
fn same_fs(a: &Arc<dyn FileSystem>, b: &Arc<dyn FileSystem>) -> bool {
    let bare = |f: &Arc<dyn FileSystem>| {
        let inner = super::flagged_fs::inner_fs(f).unwrap_or_else(|| f.clone());
        Arc::as_ptr(&inner) as *const u8
    };
    bare(a) == bare(b)
}

/// A mount of each of `fss` went: a disk whose last mount it was is closed.
///
/// A filesystem no mount shows any more is shut down: whatever still holds
/// it (a cache, a process the unmount did not wait for) writes nothing to
/// the disk from then on, so a `mkfs` of the disk after the unmount is not
/// overwritten by the filesystem that was on it (generic/486, 643 after a
/// test killed mid-run).
fn forget_unmounted(fss: &[Arc<dyn FileSystem>]) {
    let mut gone = Vec::new();
    let mut opened = OPENED_DISKS.lock();
    for o in opened.iter_mut() {
        if let Some(fs) = o.fs.upgrade() {
            if fss.iter().any(|f| same_fs(f, &fs)) {
                o.mounts = o.mounts.saturating_sub(1);
                if o.mounts == 0 {
                    gone.push(fs);
                }
            }
        }
    }
    opened.retain(|o| o.mounts > 0 && o.fs.strong_count() > 0);
    drop(opened);
    for fs in gone {
        let _ = fs.shutdown(0);
    }
}

/// `fs` is mounted once more, by a bind or in a copied namespace: its disk
/// stays open until that mount goes too.
pub(crate) fn note_mounted_again(fs: &Arc<dyn FileSystem>) {
    for o in OPENED_DISKS.lock().iter_mut() {
        if o.fs.upgrade().is_some_and(|f| same_fs(fs, &f)) {
            o.mounts += 1;
        }
    }
}

/// Whether some mount holds the disk named `disk`: what `swapon` of the
/// disk refuses (`EBUSY`), as Linux's exclusive open of it would.
pub(crate) fn disk_is_mounted(disk: &str) -> bool {
    OPENED_DISKS
        .lock()
        .iter()
        .any(|o| o.disk == disk && o.mounts > 0 && o.fs.strong_count() > 0)
}

/// Whether an exclusive open of the block device `inode` (`O_EXCL`, as
/// mkfs, e2fsck and resize2fs make to learn whether a disk is in use) is
/// refused (`EBUSY`): a mount or swap holds the disk (`bd_prepare_to_claim`).
pub fn disk_held_exclusively(inode: &Arc<dyn INode>) -> bool {
    super::block_mount::disk_name_of(inode)
        .is_some_and(|d| disk_is_mounted(&d) || super::swap::is_swap_disk(&d))
}

fn note_opened(disk: String, fstype: &str, read_only: bool, fs: &Arc<dyn FileSystem>) {
    let mut opened = OPENED_DISKS.lock();
    opened.retain(|o| o.fs.strong_count() > 0 && o.disk != disk);
    opened.push(OpenedDisk {
        disk,
        fstype: String::from(fstype),
        read_only,
        fs: Arc::downgrade(fs),
        mounts: 1,
    });
}

/// `mount -o remount,rw` of a mount whose filesystem was opened read-only:
/// the filesystem is asked to take writes (`reconfigure_super`), and if it
/// can, the mount no longer counts as opened read-only. One that cannot
/// stays as it is, and the remount is then `EROFS`.
pub(super) fn reopen_writable(
    ns: &Arc<MountNamespace>,
    target: &str,
    flags: usize,
    data: &str,
) -> LxResult<()> {
    if flags & super::mount_state::MS_BIND != 0 || flags_read_only(flags, data) {
        return Ok(());
    }
    let target = normalize_target(target);
    let Some(state) = (ns.table().lock().iter().rev())
        .find(|m| m.target == target)
        .map(|m| m.state.clone())
    else {
        return Ok(());
    };
    if !state.is_opened_read_only() {
        return Ok(());
    }
    let root = ns.root().ok_or(LxError::EINVAL)?;
    let Some(fs) = mount_holder_from(&root, &target)?
        .and_then(|h| h.mounted_root())
        .map(|r| r.fs())
    else {
        return Ok(());
    };
    match fs.make_writable() {
        Ok(()) => {
            state.clear_opened_read_only();
            for o in OPENED_DISKS.lock().iter_mut() {
                let same = o.fs.upgrade().is_some_and(|f| same_fs(&f, &fs));
                if same {
                    o.read_only = false;
                }
            }
            Ok(())
        }
        Err(rcore_fs::vfs::FsError::NotSupported) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Open `backend` as a filesystem of type `fstype`. `data` is mount(2)'s
/// option string; only EclipseFS reads options of its own from it. `rdev`
/// is the block device's number, which ext4 takes as its `st_dev`.
pub(crate) fn open_filesystem(
    backend: MountBackend,
    fstype: &str,
    read_only: bool,
    data: &str,
    rdev: Option<usize>,
) -> LxResult<Arc<dyn FileSystem>> {
    match fstype {
        // Linux's btrfs has no DAX: `dax` is an option it does not know
        // (generic/470 then knows it cannot test MAP_SYNC on it).
        "btrfs" if data.split(',').any(is_dax) => Err(LxError::EINVAL),
        "btrfs" => open_btrfs(&backend, read_only).map_err(LxError::from),
        "eclipsefs" => open_eclipsefs(&backend, read_only, data).map_err(LxError::from),
        "ext4" if data.split(',').any(is_dax) => Err(LxError::EINVAL),
        "ext4" => super::ext4_mount::open_ext4(&backend, read_only, rdev).map_err(LxError::from),
        _ => Err(LxError::ENODEV),
    }
}

/// `dax` or `dax=...`, a mount option.
fn is_dax(option: &str) -> bool {
    option.trim().split('=').next() == Some("dax")
}

/// Pseudo-filesystems the Eclipse kernel already provides (procfs at `/proc`,
/// sysfs at `/sys`) or that need no backing block device and live on the
/// kernel's writable `/dev`, `/run`, `/tmp` trees. They are not separately
/// mountable through the block-device path, but they ARE already present, so an
/// attempt to mount one is treated as a successful no-op rather than ENODEV.
const VIRTUAL_FSTYPES: &[&str] = &[
    "proc",
    "sysfs",
    "devtmpfs",
    "devpts",
    "tmpfs",
    "ramfs",
    "cgroup",
    "cgroup2",
    "mqueue",
    "debugfs",
    "securityfs",
    "configfs",
    "tracefs",
    "fusectl",
    "hugetlbfs",
];

/// True for a [`VIRTUAL_FSTYPES`] pseudo-filesystem (case-insensitive).
pub(crate) fn is_virtual_fstype(fstype: &str) -> bool {
    VIRTUAL_FSTYPES
        .iter()
        .any(|t| fstype.eq_ignore_ascii_case(t))
}

/// Whether `fstype` is a filesystem type this kernel can mount
/// (`get_fs_type`), for `fsopen(2)`.
pub fn fstype_known(fstype: &str) -> bool {
    is_virtual_fstype(fstype)
        || parse_fstype(fstype).is_ok()
        || fstype.eq_ignore_ascii_case("overlay")
}

/// The types a mount makes a new, empty filesystem of in the initial
/// namespace too.
fn is_fresh_tmpfs(fstype: &str) -> bool {
    fstype.eq_ignore_ascii_case("tmpfs") || fstype.eq_ignore_ascii_case("ramfs")
}

/// Is there a tmpfs mounted at `target` already?
fn tmpfs_already_at(mounts: &[super::MountEntry], target: &str) -> bool {
    mounts
        .iter()
        .any(|m| m.target == target && is_fresh_tmpfs(&m.fstype))
}

pub(crate) fn prepare_fs(
    fs: Arc<dyn FileSystem>,
    flags: usize,
    data: &str,
) -> (Arc<dyn FileSystem>, Arc<mount_state::MountState>) {
    let state = Arc::new(mount_state::MountState::from_options(flags, data));
    // Every caller opened `fs` read-only exactly when these flags say so
    // (`open_filesystem` with `flags_read_only`, or a server that reported
    // its device read-only), and nothing reopens it: see
    // `MountState::is_opened_read_only`.
    if state.is_read_only() {
        state.set_opened_read_only();
    }
    // EclipseFS, btrfs and every served filesystem never move an access
    // time on a read, so their mounts are `noatime`: that is what they do.
    // It is also what a btrfs user picks anyway, since on a copy-on-write
    // filesystem every atime write is a metadata write per read.
    if !fs.updates_atime() {
        state.set_keeps_no_atime();
    }
    // `sb->s_user_ns`: a filesystem made from inside a user namespace
    // belongs to it.
    if let Some(p) = crate::cgroup::current_process() {
        if let Some(lp) = p.try_linux() {
            super::idmap::note_owner(&fs, &lp.credentials().user_ns);
        }
    }
    let wrapped = wrap_fs(fs, state.clone());
    (wrapped, state)
}

/// Mount a block device or loop image at `target`.
///
/// `source` is `None` when the caller passed no string at all, which a
/// remount ignores, a bind and a move refuse (`EINVAL`, as an empty one), a
/// pseudo-filesystem shows as `none` and a filesystem on a device refuses.
pub fn mount_fs(
    proc: &LinuxProcess,
    source: Option<&str>,
    target: &str,
    fstype: &str,
    flags: usize,
    data: &str,
) -> LxResult<()> {
    mount_fs_in(proc, mnt_ns::current(), source, target, fstype, flags, data)
}

/// [`mount_fs`] in the namespace `ns`.
fn mount_fs_in(
    proc: &LinuxProcess,
    ns: Arc<MountNamespace>,
    source: Option<&str>,
    target: &str,
    fstype: &str,
    flags: usize,
    data: &str,
) -> LxResult<()> {
    let target_norm = normalize_target(target);
    // A process in a user namespace other than the machine's mounts only
    // what Linux marks `FS_USERNS_MOUNT` and this kernel can make: a tmpfs
    // and a devpts. procfs, sysfs and mqueue also need the pid, network or
    // IPC namespace to be its user namespace's, and those are the machine's.
    let in_user_ns = !proc.credentials().user_ns.is_initial();

    if flags & MS_REMOUNT != 0 {
        return super::remount_flags(&target_norm, flags, data);
    }

    // `do_loopback`: what is bound has to be named. An empty name is refused
    // further in, as the root, which is not a mount to bind.
    if flags & MS_BIND != 0 {
        let source = source.ok_or(LxError::EINVAL)?;
        let root = ns.root().ok_or(LxError::EINVAL)?;
        let source = normalize_target(source);
        // `has_locked_children`: a bind of one mount alone would show what
        // a locked mount inside it covers.
        if flags & MS_REC == 0 && super::has_locked_below(&ns.table().lock(), &source) {
            return Err(LxError::EINVAL);
        }
        // `do_loopback`: `IS_MNT_UNBINDABLE(old)`.
        if propagation::unbindable_at(&ns, &source) {
            return Err(LxError::EINVAL);
        }
        // An nsfs file (`/proc/<pid>/ns/net` on `/run/netns/NAME`, what `ip
        // netns add` does) is reached only through `/proc`, which is not in
        // the tree: bound as the file it opens to, it holds its namespace
        // as long as it is mounted, and opening the target opens it.
        if let Some(state) = bind_nsfs(proc, &root, ns.table(), &source, &target_norm)? {
            state.unlock_mount();
            super::dcache::invalidate();
            return Ok(());
        }
        let parent = propagation::shared_parent(&ns, &target_norm);
        let state = bind_from(&root, ns.table(), &source, &target_norm)?;
        state.unlock_mount();
        if flags & MS_REC != 0 {
            bind_submounts(&root, ns.table(), &source, &target_norm)?;
        }
        if let Some(parent) = parent {
            propagation::after_mount(&ns, &parent, &target_norm);
        }
        super::dcache::invalidate();
        return Ok(());
    }

    // `do_change_type`. The target has been looked up.
    if flags & MS_PROPAGATION != 0 {
        return propagation::change_type(&ns, &target_norm, flags);
    }

    // `do_move_mount_old`.
    if flags & MS_MOVE != 0 {
        let source = source.ok_or(LxError::EINVAL)?;
        let root = ns.root().ok_or(LxError::EINVAL)?;
        if super::top_locked(&ns.table().lock(), &normalize_target(source)) {
            return Err(LxError::EINVAL);
        }
        let onto = match normalize_target(source) == target_norm {
            true => None,
            false => propagation::before_move(&ns, &normalize_target(source), &target_norm)?,
        };
        move_from(&root, ns.table(), source, &target_norm)?;
        if let Some(onto) = onto {
            propagation::after_move(&ns, &onto, &target_norm);
        }
        if ns.is_initial() {
            hunter::media::note_move(&normalize_target(source), &target_norm);
        }
        super::dcache::invalidate();
        return Ok(());
    }

    // What the new mount goes on, if that is shared: it is made on its
    // peers and slaves too (`propagate_mnt`).
    let parent = propagation::shared_parent(&ns, &target_norm);
    let propagate = |done: LxResult<()>| {
        if done.is_ok() {
            if let Some(parent) = &parent {
                propagation::after_mount(&ns, parent, &target_norm);
            }
        }
        done
    };

    if let Some(done) = cgroup_mount::mount(&ns, proc, source, &target_norm, fstype, flags, data) {
        return done;
    }
    if let Some(done) = fuse_mount::mount(&ns, proc, source, &target_norm, fstype, flags, data) {
        return done;
    }
    if let Some(done) = fuse_mount::mount_ctl(&ns, source, &target_norm, fstype, flags, data) {
        return done;
    }

    // A namespace of its own makes the pseudo-filesystems it is asked for:
    // there is no kernel tree under its paths to stand in for them.
    // procfs too, for one whose PID namespace belongs to its user
    // namespace (`proc_fill_super`: `ns_capable(pid_ns->user_ns, ...)`).
    let owns_pid_ns = || {
        proc.credentials()
            .ns_capable(proc.pid_ns().user_ns(), crate::process::CAP_SYS_ADMIN)
    };
    let userns_mountable = match fstype {
        "tmpfs" | "ramfs" | "devpts" | "overlay" => true,
        "proc" => owns_pid_ns(),
        _ => false,
    };
    if in_user_ns && !userns_mountable {
        return Err(LxError::EPERM);
    }
    if let Some(done) = overlay_mount::mount(&ns, proc, source, &target_norm, fstype, flags, data) {
        if done.is_ok() {
            super::dcache::invalidate();
        }
        return done;
    }
    if !ns.is_initial() && is_virtual_fstype(fstype) {
        propagate(mount_pseudo_in(
            &ns,
            proc,
            source.unwrap_or("none"),
            &target_norm,
            fstype,
            flags,
            data,
        ))?;
        super::dcache::invalidate();
        return Ok(());
    }

    // Pseudo-filesystems the kernel already provides (procfs at /proc, sysfs at
    // /sys, the writable dev/run/tmp trees). A real mount here is unnecessary
    // and would shadow the live procfs, so acknowledge the request as a
    // successful no-op — and record it in /proc/mounts — instead of failing
    // with ENODEV. This is what lets init's `mount -t proc proc /proc`
    // (and the other pseudo-fs mounts) succeed quietly rather than logging
    // "mounting proc on /proc failed: No such device".
    // A tmpfs anywhere else is a fresh one, as in Linux: xfstests mounts
    // one at its test and scratch directories, and a line in the table
    // with the directory underneath unchanged answered every `stat` there
    // with the root filesystem's device, and its files outlived the
    // `umount`. Only a place the kernel already keeps a tmpfs at (`/tmp`,
    // `/run`, `/dev/shm`...) is acknowledged as before, so init's own
    // mounts there hide nothing the kernel put in them.
    // (A target outside the namespace's tree -- a process whose root is
    // not the namespace's -- is still only recorded.)
    // A devpts with `newinstance` is one of its own, with its own `ptmx`,
    // wherever it goes (`/dev/pts` itself stays the kernel's).
    let new_devpts = fstype == "devpts" && super::pty::devpts::wants_new_instance(data);
    // A procfs anywhere but `/proc`, or one with options the machine's
    // `/proc` does not have, is a mount of its own too.
    let new_proc =
        fstype == "proc" && (target_norm != "/proc" || super::procfs::ViewOptions::wanted(data));
    // A sysfs anywhere but `/sys` is a mount of its own over the same
    // tree, so what is mounted inside it stays its own (gVisor's
    // LockedMountStopsOverlayOfSysfs puts a tmpfs on `<it>/kernel`).
    let new_sysfs = fstype == "sysfs" && target_norm != "/sys";
    // A hugetlbfs is always one of its own (its files are huge pages).
    let new_huge = fstype.eq_ignore_ascii_case("hugetlbfs");
    // tracefs is always at `/sys/kernel/tracing`; anywhere else (outside
    // the kernel's own trees) a mount shows it there too.
    let new_tracefs =
        fstype.eq_ignore_ascii_case("tracefs") && super::virtual_fs_top(&target_norm).is_none();
    if (is_fresh_tmpfs(fstype) && !tmpfs_already_at(&ns.table().lock(), &target_norm)
        || new_devpts
        || new_proc
        || new_sysfs
        || new_huge
        || new_tracefs)
        && resolve_in(&ns, &target_norm).is_ok()
    {
        propagate(mount_pseudo_in(
            &ns,
            proc,
            source.unwrap_or("none"),
            &target_norm,
            fstype,
            flags,
            data,
        ))?;
        super::dcache::invalidate();
        return Ok(());
    }
    if is_virtual_fstype(fstype) {
        let opts = build_options_string(flags, data);
        let source = source.unwrap_or("none");
        // With its state read from the call and not from the line, which
        // has no word for strictatime.
        let state = Arc::new(mount_state::MountState::from_options(flags, data));
        super::register_line_with(source, &target_norm, fstype, &opts, state);
        return Ok(());
    }

    let fstype = parse_fstype(fstype)?;
    let mount_node = resolve_in(&ns, &target_norm)?;
    let source = source.ok_or(LxError::EINVAL)?;
    // A filesystem served by a process is mounted by its helper, in the
    // initial namespace: see `mnt_ns`.
    if !ns.is_initial()
        && (is_network_fstype(fstype) || fstype == "vfat" || ask_helper(fstype, flags, data))
    {
        return Err(LxError::EPERM);
    }

    // A network filesystem leaves the block path here, before the source is
    // looked up as a file. This is Linux's `FS_REQUIRES_DEV`: a type that
    // has the flag gets `mount_bdev` and its source opened as a device, and
    // one that does not gets `mount_nodev` and its source handed over as an
    // uninterpreted string. `nfs` is the second kind — `192.168.1.10:/srv`
    // is not a path and `lookup_inode` on it is `ENOENT` — so the branch has
    // to come before the lookup and not after it.
    if is_network_fstype(fstype) {
        // Served by a process (`eclipse-nfs`), which the mount helper
        // starts: the kernel has no NFS client of its own. The strings are
        // read here first, so a device string or an option nobody knows is
        // `EINVAL` from the kernel, as it was when the kernel mounted it,
        // and not whatever the server says about it.
        NfsSource::parse(source)?;
        let read_only = nfs_options_for(flags, data)?.read_only;
        let flags = match read_only {
            true => flags | super::mount_state::MS_RDONLY,
            false => flags,
        };
        return ask_helper_for(source, &target_norm, fstype, flags, data);
    }

    // FAT is served by a process (`eclipse-fatfs`), which the mount helper
    // starts: the kernel has no FAT of its own.
    if fstype == "vfat" {
        proc.lookup_inode(source)?;
        let source = absolute_source(proc, source);
        // `ro` in the options is the flag, for the helper as for the
        // kernel's own types.
        let flags = match flags_read_only(flags, data) {
            true => flags | super::mount_state::MS_RDONLY,
            false => flags,
        };
        ask_helper_for(&source, &target_norm, fstype, flags, data)?;
        hunter::media::note_mount(&source, &target_norm, fstype);
        return Ok(());
    }

    let source_inode = proc.lookup_inode(source)?;
    // A disk a device-mapper table sits on is held by it: `EBUSY`, as
    // Linux's exclusive claim answers.
    if let Ok(m) = source_inode.metadata() {
        if m.type_ == FileType::BlockDevice && super::dm::claimed(m.rdev) {
            return Err(LxError::EBUSY);
        }
    }
    // btrfs and EclipseFS are served by a process (`eclipse-btrfs`,
    // `eclipse-eclipsefs`) too. ENODEV is the helper saying the kernel's
    // own code is the volume's: no helper, a volume its server does not
    // take (one of several devices, an EclipseFS v0.3) or one it cannot read,
    // which the kernel then refuses with its own errno.
    if ask_helper(fstype, flags, data) {
        let absolute = absolute_source(proc, source);
        match ask_helper_for(&absolute, &target_norm, fstype, flags, data) {
            Err(LxError::ENODEV) => {}
            Err(e) => return Err(e),
            Ok(()) => {
                hunter::media::note_mount(&absolute, &target_norm, fstype);
                return Ok(());
            }
        }
    }
    let read_only = flags_read_only(flags, data);
    // btrfs's own options are read before the volume is touched: a value
    // that means nothing is `EINVAL` (btrfs/220).
    let btrfs_opts = match fstype {
        "btrfs" => {
            let mut o = super::btrfs_opts::BtrfsOpts::default();
            let rest = o.apply(data, read_only)?;
            Some((o, rest))
        }
        _ => None,
    };
    // A read-write mount of a write-protected disk is EACCES (the open of
    // the disk for writing fails), and mount(8) answers it by mounting
    // read-only: "device write-protected, mounting read-only".
    if !read_only && super::block_mount::is_read_only_disk(&source_inode) {
        return Err(LxError::EACCES);
    }
    let disk = super::block_mount::disk_name_of(&source_inode);
    // A disk that is swap is held by it, as by an exclusive open.
    if disk.as_deref().is_some_and(super::swap::is_swap_disk) {
        return Err(LxError::EBUSY);
    }
    let fs = match disk
        .as_deref()
        .and_then(|d| opened_on(d, fstype, read_only))
    {
        Some(fs) => fs,
        None => {
            let rdev = super::block_mount::rdev_of(&source_inode);
            let backend = MountBackend::from_inode(source_inode).map_err(|_| LxError::ENOTBLK)?;
            let fs = open_filesystem(backend, fstype, read_only, data, rdev)?;
            if let Some((o, _)) = &btrfs_opts {
                super::btrfs_opts::apply_space_cache(&fs, o)?;
            }
            if let Some(d) = disk {
                note_opened(d, fstype, read_only, &fs);
            }
            fs
        }
    };
    let fs = if fstype == "btrfs" {
        super::btrfs_subvol_mount::subvol_view(fs, data)?
    } else {
        fs
    };
    if fstype == "ext4" {
        super::ext4_mount::apply_mount_options(&fs, data)?;
    }
    let opts = match &btrfs_opts {
        Some((o, rest)) => {
            build_options_string(flags, &super::btrfs_opts::line_words(&fs, o, rest))
        }
        None => build_options_string(flags, data),
    };
    let (fs, state) = prepare_fs(fs, flags, data);
    mount_node.mount(fs).map_err(LxError::from)?;
    super::record_mount(
        &mut ns.table().lock(),
        super::new_mount_entry(source, &target_norm, fstype, &opts, Some(state)),
    );
    propagate(Ok(()))?;
    super::dcache::invalidate();
    // A filesystem on a device, mounted after boot: a USB stick, a card, an
    // external disk, a loop image. hunter queues it for an antivirus scan
    // (and, under `media-lock on`, keeps its programs from running until the
    // scan is clean). The boot mounts from fstab do not come through here.
    hunter::media::note_mount(source, &target_norm, fstype);
    Ok(())
}

/// Whether a mount of `fstype` (as [`parse_fstype`] spells it) with these
/// flags and options goes to the mount helper first, to be served by a
/// process. FAT always does: the kernel has none ([`mount_fs`]).
///
/// NFS always does too: the kernel has no NFS client, and a served mount
/// keeps `nosuid`, `noexec` and `nodev` ([`ask_helper_for`]).
///
/// btrfs and EclipseFS do on every boot but one that says `ufs=kernel`,
/// and when nothing is asked that their servers' mounts were not measured
/// with: `nosuid`, `noexec`, `nodev`, or an option the server does not
/// read (`subvol=`, `compress=`, ...). Those stay with the kernel's own
/// code, which reads them.
fn ask_helper(fstype: &str, flags: usize, data: &str) -> bool {
    let cmdline = kernel_hal::boot::cmdline();
    served_by_default(
        fstype,
        flags,
        data,
        kernel_hal::cmdline::value(&cmdline, "ufs"),
    )
}

/// [`ask_helper`], with the boot's `ufs=` word given.
pub(super) fn served_by_default(fstype: &str, flags: usize, data: &str, ufs: Option<&str>) -> bool {
    if fstype == "nfs" {
        return true;
    }
    if ufs == Some("kernel") {
        return false;
    }
    if mount_state::flags_nosuid(flags, data)
        || mount_state::flags_noexec(flags, data)
        || mount_state::flags_nodev(flags, data)
    {
        return false;
    }
    match fstype {
        "btrfs" | "eclipsefs" | "ext4" => data
            .split(',')
            .map(str::trim)
            .all(|o| SERVED_OPTIONS.contains(&o) || o.starts_with("x-")),
        _ => false,
    }
}

/// The options a served btrfs or EclipseFS mount honours or that change
/// nothing for it: what `ro` and `rw` say is in the flags its server is
/// given, and the times are its server's.
const SERVED_OPTIONS: &[&str] = &[
    "",
    "defaults",
    "rw",
    "ro",
    "suid",
    "exec",
    "dev",
    "auto",
    "noauto",
    "nofail",
    "user",
    "nouser",
    "users",
    "async",
    "atime",
    "noatime",
    "relatime",
    "norelatime",
    "strictatime",
    "nodiratime",
    "diratime",
    "lazytime",
    "silent",
    "loud",
    "_netdev",
];

/// `source` as a path from the root: the mount helper is another process,
/// and its working directory is not the caller's.
fn absolute_source(proc: &LinuxProcess, source: &str) -> String {
    source_from(source, || proc.current_working_directory())
}

/// [`absolute_source`] with the working directory handed in, as
/// [`served_by_default`] is the half of [`ask_helper`] a test can ask.
///
/// `cwd` is a closure and not a string because
/// [`LinuxProcess::current_working_directory`] walks the tree to name the
/// directory, and an absolute source needs no name for it at all.
pub(super) fn source_from(source: &str, cwd: impl FnOnce() -> String) -> String {
    if source.starts_with('/') {
        return normalize_target(source);
    }
    normalize_target(&alloc::format!(
        "{}/{}",
        cwd().trim_end_matches('/'),
        source
    ))
}

/// The flags of the `mount(2)`s the helper is making, by target: what
/// [`mount_served`] gives the mount its server makes there.
static ASKED: Mutex<Vec<(String, usize)>> = Mutex::new(Vec::new());

/// The flags of `mount(2)` a served mount keeps, besides `MS_RDONLY`,
/// which its server is told.
const KEPT_FLAGS: usize = mount_state::MS_NOSUID | mount_state::MS_NODEV | mount_state::MS_NOEXEC;

/// Have the mount helper make this mount, with its server: see
/// [`super::served::helper::ask`]. The server makes it from its own
/// process, through [`mount_served`], and that mount keeps the
/// `nosuid`, `nodev` and `noexec` asked for here.
fn ask_helper_for(
    source: &str,
    target: &str,
    fstype: &str,
    flags: usize,
    data: &str,
) -> LxResult<()> {
    let kept = flags & KEPT_FLAGS;
    if kept != 0 {
        ASKED.lock().push((String::from(target), kept));
    }
    let done = super::served::helper::ask(source, target, fstype, flags, data);
    if kept != 0 {
        let mut asked = ASKED.lock();
        if let Some(i) = asked.iter().position(|(at, _)| at == target) {
            asked.remove(i);
        }
    }
    done
}

/// The flags a `mount(2)` asked for at `target` that a served mount there
/// keeps: see [`ask_helper_for`].
fn asked_at(target: &str) -> usize {
    ASKED
        .lock()
        .iter()
        .find(|(at, _)| at == target)
        .map_or(0, |(_, flags)| *flags)
}

/// Mount at `target` a filesystem that a process serves
/// ([`served`](super::served)) and return where it was mounted.
/// `source` and `fstype` are what its line of the mount table says.
///
/// The process is inside the call that brings it here, so nothing on the
/// way may ask the filesystem a question: its root is known without one.
pub(crate) fn mount_served(
    target: &str,
    source: &str,
    fstype: &str,
    fs: Arc<dyn FileSystem>,
    read_only: bool,
) -> LxResult<String> {
    let target_norm = normalize_target(target);
    let mount_node = resolve_mnode(&target_norm)?;
    let read_only = if read_only { mount_state::MS_RDONLY } else { 0 };
    let flags = read_only | asked_at(&target_norm);
    let (fs, state) = prepare_fs(fs, flags, "");
    mount_node.mount(fs).map_err(LxError::from)?;
    // `served` is the word that tells this mount's line from one of the
    // kernel's own filesystem of the same type.
    let opts = build_options_string(flags, "served");
    super::register_mount(source, &target_norm, fstype, &opts, Some(state));
    super::dcache::invalidate();
    // A filesystem on a device, as much as one the kernel reads itself:
    // hunter queues it for the same scan.
    hunter::media::note_mount(source, &target_norm, fstype);
    Ok(target_norm)
}

/// Whether `fstype`, as [`parse_fstype`] spells it, is mounted over the
/// network rather than from a block device.
///
/// A function and not an `==` inside [`mount_fs`] so the two cannot drift:
/// what routes a mount to the network path is the *output* of
/// `parse_fstype`, and a branch written against the input (`nfs3`, say)
/// would send `mount -t nfs3` down the block path to have its `host:/export`
/// looked up as a file. That is a silent `ENOENT` on a mount that should
/// have worked, and it is the kind of mismatch only a test that reads both
/// ends catches.
pub(crate) fn is_network_fstype(fstype: &str) -> bool {
    fstype == "nfs"
}

/// The NFS options a `mount(2)` asked for, with the flags folded in.
///
/// `MS_RDONLY` and `ro` in the option string are one request made two ways,
/// and the flagged-fs wrapper would refuse the writes either way. Telling
/// the *session* too is what keeps a write from being sent to the server and
/// refused there instead of refused here -- and what keeps a read-only mount
/// from needing the server's cooperation to be read-only.
fn nfs_options_for(flags: usize, data: &str) -> LxResult<NfsOptions> {
    let mut opts = NfsOptions::parse(data)?;
    if flags_read_only(flags, data) {
        opts.read_only = true;
    }
    Ok(opts)
}

/// The hostname a network mount names and cannot resolve by itself, or
/// `None` when there is nothing to resolve.
///
/// This exists because of where the two halves of the work can run.
/// `mount_fs` is synchronous and is called from places that have no
/// executor, while a DNS query is `async` — it waits for a reply, and the
/// synchronous version of that wait used to spin a CPU at 100%. So the
/// kernel does what Linux's userspace does: resolve the name outside the
/// mount and hand the mount an address, which is what `addr=` is for.
///
/// `None` covers every case the mount can finish on its own — not an NFS
/// mount, `addr=` already given, an address literal, a name in `/etc/hosts`
/// — so the syscall layer awaits a resolver only when there is genuinely no
/// other way, and a mount against a literal works on a machine that has no
/// resolver at all.
///
/// A device string or option string this cannot parse is `None` as well. It
/// is not this function's business to report it: `mount_fs` parses the same
/// strings and refuses them with the right errno, and a second opinion here
/// would only be a second place for the two to disagree.
pub fn nfs_host_to_resolve(fstype: &str, source: Option<&str>, data: &str) -> Option<String> {
    if parse_fstype(fstype).ok() != Some("nfs") {
        return None;
    }
    let parsed = NfsSource::parse(source?).ok()?;
    if NfsOptions::parse(data).ok()?.addr.is_some() {
        return None;
    }
    // The literal before `/etc/hosts`, and both before the VFS root is
    // asked for: a literal needs no files at all, so a mount against one
    // works whether or not there is a root to read `/etc/hosts` from. With
    // no root there is nothing local left to try, and the name goes back as
    // one to resolve -- the syscall layer needs the same root and reports
    // its absence there, rather than this quietly saying "nothing to do"
    // and leaving the mount to fail further in.
    if dns::parse_literal(&parsed.host).is_some() {
        return None;
    }
    if let Some(root) = super::dns_vfs_root() {
        if dns::resolve_local(&root, &parsed.host, DnsFamily::Unspec).is_some() {
            return None;
        }
    }
    Some(parsed.host)
}

/// The option string a mount should be given: `data` with `addr=<ip>` added
/// when the server has to be resolved, or `None` when `data` already says
/// everything.
///
/// The one place the resolving happens, shared by the two callers that mount
/// from an option string -- `mount(2)` and `/etc/fstab` -- so the two cannot
/// disagree about when a name is looked up. `async` only because of the
/// lookup: see [`nfs_host_to_resolve`], which answers `None` for every case
/// that needs no network, and that is every case but one.
pub async fn with_resolved_addr(
    fstype: &str,
    source: Option<&str>,
    data: &str,
) -> LxResult<Option<String>> {
    let Some(host) = nfs_host_to_resolve(fstype, source, data) else {
        return Ok(None);
    };
    let root = super::dns_vfs_root().ok_or(LxError::ENOENT)?;
    let addrs = dns::resolve(&root, &host, DnsFamily::Unspec).await?;
    Ok(Some(with_addr_option(data, first_address(&addrs)?)))
}

/// The address a resolver's answer names, or `ENOENT`.
///
/// A function because an empty answer is a real shape: `dns::resolve` can
/// succeed and return nothing — a reply that carried no address of the
/// family asked for, a `/etc/hosts` line with a name and no address. The
/// reading to avoid is treating "resolved to nothing" as resolved, because
/// what the mount then dials is whatever an empty list defaults to, and
/// `0.0.0.0` is a connection attempt to the local host rather than a
/// mount that says the name could not be found.
fn first_address(addrs: &[IpAddress]) -> LxResult<IpAddress> {
    addrs.first().copied().ok_or(LxError::ENOENT)
}

/// `data` with `addr=<ip>` added, which is how a resolved address reaches
/// [`mount_fs`].
///
/// Appended rather than inserted, and nothing already in the string is
/// removed: an `addr=` the caller wrote is theirs, and the parse takes the
/// last occurrence of a repeated option, so appending would override it. So
/// the one caller asks [`nfs_host_to_resolve`] first, which says `None` when
/// `addr=` is already there.
pub fn with_addr_option(data: &str, addr: IpAddress) -> String {
    if data.is_empty() {
        format!("addr={addr}")
    } else {
        format!("{data},addr={addr}")
    }
}

/// `mount --bind source target`, on the tree under `root` and the table
/// `table`. A mount on a mount point goes on top of what is there, which is
/// where [`resolve_from`] lands: the stack is how Linux takes it, not `EBUSY`.
///
/// The source is any directory, as Linux binds one: at a mount point the
/// root of the top filesystem there, anywhere else the directory itself.
/// Only a whole mount was bound before, and a plain directory was `EINVAL`.
/// Either way the bind shows what that filesystem has from there down and
/// nothing mounted inside it, which only `MS_REC` would bring.
///
/// The bind takes its flags and its options from the mount the source is
/// on, not from the call (`do_loopback` is handed no flags, and `clone_mnt`
/// copies the old mount's): a bind of a directory in a `nosuid,nodev,noexec`
/// mount is all three, and one of a read-only mount is read-only. They came
/// from the call before, so a bind of a directory in `/tmp` lost its
/// `nosuid` and `nodev`. Linux ignores the flags and the option string of a
/// plain bind, and makes a bind read-only with a remount after it.
fn bind_from(
    root: &Arc<MNode>,
    table: &Table,
    source: &str,
    target: &str,
) -> LxResult<Arc<mount_state::MountState>> {
    bind_between(root, table, source, root, table, target)
}

/// [`bind_from`] of `source` of the tree under `src_root`, whose lines are
/// `src_table`, at `target` of the tree under `root` with the table `table`:
/// `open_tree(OPEN_TREE_CLONE)` copies into a namespace of its own.
fn bind_between(
    src_root: &Arc<MNode>,
    src_table: &Table,
    source: &str,
    root: &Arc<MNode>,
    table: &Table,
    target: &str,
) -> LxResult<Arc<mount_state::MountState>> {
    let mount_node = resolve_from(root, target)?;
    let source_node = resolve_from(src_root, source)?;
    // A directory on a directory, or a file that is not one on another
    // (`/dev/null` bound on a file of a sandbox's `/dev`): `mount` refuses a
    // mix with ENOTDIR, as `graft_tree` does.
    if (source_node.metadata()?.type_ == FileType::Dir)
        != (mount_node.metadata()?.type_ == FileType::Dir)
    {
        return Err(LxError::ENOTDIR);
    }
    // The filesystem under it is the source's, so the line names the device
    // and type of the mount the source is on, not the path it was reached by
    // and "none", and the directory of it the bind shows: Linux copies
    // `mnt_devname`, keeps the superblock and roots the mount at the dentry.
    // Asked before anything is mounted, and with the table let go again: a
    // mount takes the tree first and the table after it.
    let origin = super::origin_in(&src_table.lock(), source);
    let (origin, fstype, fs_root, opts) = origin.unwrap_or_else(|| {
        (
            String::from(source),
            String::from("none"),
            String::from("/"),
            String::from("rw"),
        )
    });
    // Its own copy: a remount of the bind changes the bind, not its source.
    let state = Arc::new(mount_state::MountState::from_options(0, &opts));
    // `clone_mnt` copies the access-time flags with the rest. Not through
    // the line, which has no word for strictatime; and what the filesystem
    // cannot do is copied too, so a remount of the bind cannot make it say
    // otherwise.
    if let Some(from) = super::mount_at(
        source,
        src_table
            .lock()
            .iter()
            .map(|m| (m.target.as_str(), m.state.clone())),
    ) {
        state.take_atime_from(&from);
        state.take_locks_from(&from);
        // `clone_mnt`: a bind of a shared mount is its peer, and one of a
        // slave a slave of the same master.
        state.set_propagation(from.shared(), from.master(), false);
    }
    let fs = wrap_fs_at(
        source_node.backing_fs(),
        source_node.backing_inode(),
        state.clone(),
    );
    let backing = source_node.backing_fs();
    mount_node.mount(fs).map_err(LxError::from)?;
    note_mounted_again(&backing);
    let entry = MountEntry {
        root: fs_root,
        ..super::new_mount_entry(&origin, target, &fstype, &opts, Some(state.clone()))
    };
    super::record_mount(&mut table.lock(), entry);
    Ok(state)
}

/// [`bind_from`] for a source that is an nsfs file reached through `/proc`
/// (`Ok(None)` for any other): the file itself is what is mounted on the
/// target, a file too.
fn bind_nsfs(
    proc: &crate::process::LinuxProcess,
    root: &Arc<MNode>,
    table: &Table,
    source: &str,
    target: &str,
) -> LxResult<Option<Arc<mount_state::MountState>>> {
    if !source.starts_with("/proc/") {
        return Ok(None);
    }
    let Ok(inode) = proc.lookup_inode(source) else {
        return Ok(None);
    };
    if super::nsfs_target(&inode).is_none() {
        return Ok(None);
    }
    let mount_node = resolve_from(root, target)?;
    if mount_node.metadata()?.type_ == FileType::Dir {
        return Err(LxError::ENOTDIR);
    }
    let state = Arc::new(mount_state::MountState::from_options(0, "rw"));
    let fs = wrap_fs_at(inode.fs(), inode, state.clone());
    mount_node.mount(fs).map_err(LxError::from)?;
    let entry = MountEntry {
        root: String::from(source),
        ..super::new_mount_entry("nsfs", target, "nsfs", "rw", Some(state.clone()))
    };
    super::record_mount(&mut table.lock(), entry);
    Ok(Some(state))
}

/// `mount --move source target`, on the tree under `root` and the table
/// `table`.
fn move_from(root: &Arc<MNode>, table: &Table, source: &str, target: &str) -> LxResult<()> {
    let source_norm = normalize_target(source);
    let target_norm = normalize_target(target);
    if source_norm == "/" {
        return Err(LxError::EINVAL);
    }
    if source_norm == target_norm {
        return Ok(());
    }
    if target_norm.starts_with(&alloc::format!("{}/", source_norm)) {
        return Err(LxError::EINVAL);
    }
    resolve_from(root, &source_norm)?;
    let backed = super::top_backed(&table.lock(), &source_norm).ok_or(LxError::EINVAL)?;
    let target_node = resolve_from(root, &target_norm)?;
    // A line with nothing mounted under it moves as a line.
    if backed {
        let holder = mount_holder_from(root, &source_norm)?.ok_or(LxError::EINVAL)?;
        move_mount_between(&holder, &target_node)?;
    }
    super::move_entry(&mut table.lock(), &source_norm, &target_norm)
}

/// Move the filesystem mounted at `source_node`, with what is mounted inside
/// it, onto `target_node`, leaving it where it was if the destination refuses
/// it.
///
/// A move that fails has to leave the mount alone. Detaching first and finding
/// out afterwards left the filesystem mounted **nowhere** -- unreachable from
/// any path, with `/proc/mounts` still naming the old one, and the caller told
/// only that the move had failed. The checks in [`move_from`] make a refusal
/// rare, not impossible: `mount` also refuses a poisoned node and anything
/// that is not a directory.
fn move_mount_between(source_node: &Arc<MNode>, target_node: &Arc<MNode>) -> LxResult<()> {
    source_node.move_mount(target_node).map_err(LxError::from)
}

/// Unmount a filesystem mounted at `target`.
pub fn umount_fs(target: &str, flags: usize) -> LxResult<()> {
    // The word first, before anything is unmounted: an option this kernel does
    // not know must come back as EINVAL, which is how a program finds out --
    // `umount -l` succeeding while unmounting eagerly is worse than a refusal,
    // because the caller believes the mount was detached and it was not.
    mount_state::check_umount_flags(flags)?;
    let ns = mnt_ns::current();
    let root = ns.root().ok_or(LxError::EINVAL)?;
    // `propagate_mount_busy`: a cgroup mount with files open stays.
    if flags & MNT_DETACH == 0 && cgroup_mount::busy_at(&ns, &normalize_target(target)) {
        return Err(LxError::EBUSY);
    }
    let target_cg = normalize_target(target);
    let _detach = cgroup_mount::Detaching::at(&ns, &target_cg);
    // What goes, and the shared mount it is on: it goes from that one's
    // peers and slaves too (`propagate_umount`).
    let shared = propagation::before_umount(&ns, &target_cg);
    let propagate = || {
        if let Some((gone, parent)) = &shared {
            propagation::after_umount(gone, parent);
        }
    };
    if !ns.is_initial() {
        // The filesystems of a namespace's copies are still mounted where
        // they were copied from, and are synced there: a copy is taken off
        // its tree and nothing else (`umount_tree` drops a reference).
        detach_from(&root, ns.table(), target, flags)?;
        propagate();
        super::dcache::invalidate();
        return Ok(());
    }
    umount_from(&root, ns.table(), target, flags)?;
    propagate();
    // A path found through the filesystem that went is not one now.
    super::dcache::invalidate();
    super::served::unmounted(&normalize_target(target));
    hunter::media::note_umount(&normalize_target(target));
    Ok(())
}

/// `pivot_root(new_root, put_old)` for `proc`, both paths already looked
/// up and spelled from its root.
///
/// The mount at `new_root` becomes the root mount of the caller's namespace,
/// and the root mount it had is mounted at `put_old`, which is `new_root` or
/// under it: bubblewrap pivots twice, once into a tmpfs with the old root at
/// `oldroot`, and once with `pivot_root(".", ".")`, which stacks the old root
/// on the new one for an `umount2(".", MNT_DETACH)` to take off. The
/// caller's root, and its working directory where that was the old root,
/// become the new root (`chroot_fs_refs`, for the caller only: other
/// processes of the namespace keep theirs).
///
/// The initial namespace's root is the kernel's and is not pivoted: EINVAL,
/// as Linux answers on its initramfs `rootfs`. `unshare -m` first.
pub fn pivot_root(proc: &LinuxProcess, new_root: &str, put_old: &str) -> LxResult<()> {
    let ns = proc.mnt_ns();
    if ns.is_initial() {
        return Err(LxError::EINVAL);
    }
    let new_root = normalize_target(new_root);
    let put_old = normalize_target(put_old);
    // `new_mnt == root_mnt`: the new root is already the root.
    if new_root == "/" {
        return Err(LxError::EBUSY);
    }
    let rel = if put_old == new_root {
        String::new()
    } else {
        let rest = put_old
            .strip_prefix(new_root.as_str())
            .filter(|r| r.starts_with('/'))
            .ok_or(LxError::EINVAL)?;
        String::from(rest)
    };
    let root = ns.root().ok_or(LxError::EINVAL)?;
    // A locked mount cannot be made the root: the old root, with what it
    // covers, would come off it.
    if super::top_locked(&ns.table().lock(), &new_root) {
        return Err(LxError::EINVAL);
    }
    // `new_root` has to be a mount point (`!path_mounted(new)`: EINVAL).
    let holder = mount_holder_from(&root, &new_root)?.ok_or(LxError::EINVAL)?;
    let put_node = resolve_from(&root, &put_old)?;
    if put_node.metadata()?.type_ != FileType::Dir {
        return Err(LxError::ENOTDIR);
    }
    let old_top = root.vfs();
    let new_top = holder.detach_mounted().map_err(LxError::from)?;
    let new_root_node = new_top.mountpoint_root_inode();
    // Found again under the new root, which is where it is now.
    let put_node = match resolve_from(&new_root_node, &rel) {
        Ok(node) => node,
        Err(e) => {
            let _ = holder.attach(new_top);
            return Err(e);
        }
    };
    if let Err(e) = put_node.attach(old_top) {
        let _ = holder.attach(new_top);
        return Err(LxError::from(e));
    }
    ns.set_root(new_root_node.clone())?;
    super::pivot_table(&mut ns.table().lock(), &new_root, &rel);
    // The caller: its root, and its working directory if that was the old
    // root, are the new root; any other working directory keeps its
    // directory and is named from the new root.
    let new_root_inode = new_root_node.clone() as Arc<dyn INode>;
    let was_root = |inode: &Arc<dyn INode>| {
        (&**inode as &dyn core::any::Any)
            .downcast_ref::<MNode>()
            .is_some_and(|n| n.is_same_node(&root))
    };
    if was_root(&proc.root_inode()) {
        proc.set_root_inode(new_root_inode.clone());
    }
    if let Ok((dir, path)) = proc.working_directory() {
        if was_root(&dir) {
            proc.enter_directory(new_root_inode, "/");
        } else {
            proc.enter_directory(dir, &super::pivoted_path(&path, &new_root, &rel));
        }
    }
    super::dcache::invalidate();
    Ok(())
}

/// `umount2` of `target` in a namespace that is not the initial one: the
/// mount is taken off the tree, with what is mounted inside it, and nothing
/// is synced (see [`umount_fs`]).
///
/// The one place `/` can be unmounted from: where another mount is stacked
/// on the namespace's root, which is what `pivot_root(".", ".")` leaves, and
/// what bubblewrap takes off with `umount2(".", MNT_DETACH)`.
/// `EBUSY` when a running program's image was read from the mount at
/// `target`: on Linux its `mm->exe_file` holds the mount. `MNT_DETACH` takes
/// it off the tree anyway, as Linux does; nothing else here (open files, a
/// working directory) counts yet.
fn exe_busy(root: &Arc<MNode>, target: &str, flags: usize) -> LxResult<()> {
    if flags & MNT_DETACH != 0 {
        return Ok(());
    }
    let Ok(top) = resolve_from(root, target) else {
        return Ok(());
    };
    let mount = top.mount_id();
    let busy = crate::process::all_live_processes()
        .iter()
        .filter_map(|p| p.try_linux())
        .any(|lp| lp.exe_on_mount(mount));
    if busy {
        return Err(LxError::EBUSY);
    }
    Ok(())
}

/// The atime bits of a `mount(2)` flag word: one of them says the mode.
const MS_ATIME: usize =
    mount_state::MS_NOATIME | mount_state::MS_STRICTATIME | mount_state::MS_RELATIME;

/// `mount_setattr(2)` of the mount at `target` (and with `recursive` of every
/// mount under it): the flags in `clear` taken off and those in `set` put on,
/// as `mount(2)` bits (`clear` with any atime bit clears the atime mode, and
/// `set` then says the new one), and then the propagation type, if one is
/// asked (`MS_SHARED` and the rest, 0 for none).
///
/// `target` must be where a mount is (`EINVAL`), as `do_mount_setattr` asks
/// `path->dentry == path->mnt->mnt_root`. Nothing changes unless every mount
/// may take it: a flag the namespace was handed locked stays (`EPERM`).
pub fn mount_setattr(
    target: &str,
    set: usize,
    clear: usize,
    propagation: usize,
    recursive: bool,
) -> LxResult<()> {
    mount_setattr_in(
        &mnt_ns::current(),
        target,
        set,
        clear,
        propagation,
        recursive,
    )
}

/// [`mount_setattr`] of the mount at `target` of `ns`: a tree nowhere yet
/// is changed in the namespace of its own it has until then.
pub fn mount_setattr_in(
    ns: &Arc<MountNamespace>,
    target: &str,
    set: usize,
    clear: usize,
    propagation: usize,
    recursive: bool,
) -> LxResult<()> {
    let target = normalize_target(target);
    {
        let mut table = ns.table().lock();
        let top = table
            .iter()
            .rposition(|m| m.target == target)
            .ok_or(LxError::EINVAL)?;
        let mut picked = alloc::vec![top];
        if recursive {
            picked.extend(table.iter().enumerate().filter_map(|(i, m)| {
                (m.target != target && super::path_is_under(&m.target, &target)).then_some(i)
            }));
        }
        let new_flags = |m: &MountEntry| {
            let clear = match clear & MS_ATIME {
                0 => clear,
                _ => clear | MS_ATIME,
            };
            let mut flags = m.state.ms_flags() & !clear;
            if set & MS_ATIME != 0 || clear & MS_ATIME != 0 {
                flags &= !MS_ATIME;
            }
            flags | set
        };
        // `mount_setattr_prepare`: all or none.
        for &i in &picked {
            if !table[i].state.remount_permitted(new_flags(&table[i]), "") {
                return Err(LxError::EPERM);
            }
            // `mnt_hold_writers`: a mount with a file open for writing is
            // not made read-only.
            let state = &table[i].state;
            if new_flags(&table[i]) & mount_state::MS_RDONLY != 0
                && !state.is_read_only()
                && state.has_writers()
            {
                return Err(LxError::EBUSY);
            }
        }
        if set != 0 || clear != 0 {
            for &i in &picked {
                let flags = new_flags(&table[i]);
                let m = &mut table[i];
                // The filesystem's own words stay: only the mount's change.
                let own: Vec<&str> = m
                    .options
                    .split(',')
                    .filter(|w| !is_mount_flag_word(w))
                    .collect();
                let data = own.join(",");
                m.state.apply_options(flags, "");
                m.options = m.state.line(&build_options_string(flags, &data));
            }
            super::mount_event();
        }
    }
    if propagation != 0 {
        let rec = if recursive { MS_REC } else { 0 };
        propagation::change_type(ns, &target, propagation | rec)?;
    }
    super::dcache::invalidate();
    Ok(())
}

/// Whether `word` of a mount's line is one of the mount's own flags, which
/// `mount_setattr` rewrites, and not the filesystem's.
fn is_mount_flag_word(word: &str) -> bool {
    matches!(
        word,
        "rw" | "ro"
            | "nosuid"
            | "nodev"
            | "noexec"
            | "noatime"
            | "relatime"
            | "strictatime"
            | "nodiratime"
            | "nosymfollow"
    ) || word.is_empty()
}

/// A new mount of `fstype` made nowhere yet: what `fsmount(2)` hands back
/// once it is used as a directory (`openat(fsmfd, ...)`), before
/// `move_mount` puts it anywhere. It is made in a namespace of its own
/// that nobody else finds, as Linux makes it in an anonymous one, and taken
/// off it again; `None` where the mount is not one this can hold (a
/// filesystem served by a process, which only its helper mounts, or a line
/// of the table with nothing under it).
pub fn build_detached(
    proc: &LinuxProcess,
    source: Option<&str>,
    fstype: &str,
    flags: usize,
    data: &str,
) -> LxResult<Option<Arc<super::mount_fd::Built>>> {
    let anon = {
        let ns = mnt_ns::current();
        MountNamespace::anonymous(ns.user_ns().clone(), &ns)
    };
    mount_fs_in(proc, anon.clone(), source, "/", fstype, flags, data)?;
    let Some(base) = anon.root() else {
        return Ok(None);
    };
    let backed = anon
        .table()
        .lock()
        .iter()
        .any(|m| m.target == "/" && m.backed);
    if !backed {
        return Ok(None);
    }
    let mount = match base.detach_mounted() {
        Ok(mount) => mount,
        Err(_) => return Ok(None),
    };
    Ok(Some(super::mount_fd::Built::new(mount, anon)))
}

/// `open_tree(OPEN_TREE_CLONE)`: a copy of the mount at `path` (with
/// `recursive`, of every mount under it too) made nowhere, in a namespace
/// of its own, as `copy_tree` makes it in an anonymous one. `path` may be
/// in another tree nowhere yet ([`super::mount_fd::kept_path`]), which only
/// the namespace that made that one may copy from. The copy is private
/// (`CL_PRIVATE`): what is mounted later where it came from is not seen in
/// it.
pub fn clone_tree(path: &str, recursive: bool) -> LxResult<Arc<super::mount_fd::Built>> {
    let cur = mnt_ns::current();
    let (src_root, src_ns, source) = match super::mount_fd::in_tree(path) {
        Some((built, below)) => {
            if !built.made_in(&cur) || built.is_attached() {
                return Err(LxError::EINVAL);
            }
            (built.root_node(), built.ns.clone(), below)
        }
        // `__do_loopback`: `check_mnt(old)`, the mount is in the caller's
        // namespace.
        None if super::mount_fd::is_detached_path(path) => return Err(LxError::EINVAL),
        None => (
            cur.root().ok_or(LxError::EINVAL)?,
            cur.clone(),
            normalize_target(path),
        ),
    };
    if propagation::unbindable_at(&src_ns, &source) {
        return Err(LxError::EINVAL);
    }
    if !recursive && super::has_locked_below(&src_ns.table().lock(), &source) {
        return Err(LxError::EINVAL);
    }
    let anon = MountNamespace::anonymous(cur.user_ns().clone(), &cur);
    let root = anon.root().ok_or(LxError::EINVAL)?;
    let state = bind_between(&src_root, src_ns.table(), &source, &root, anon.table(), "/")?;
    state.unlock_mount();
    if recursive {
        // Under the copy, not under the empty root it is on.
        let top = super::mount_fd::top_of(root.clone());
        bind_submounts_between(&src_root, src_ns.table(), &source, &top, anon.table(), "/")?;
    }
    for m in anon.table().lock().iter() {
        m.state.set_propagation(0, 0, false);
    }
    let mount = root.detach_mounted().map_err(LxError::from)?;
    Ok(super::mount_fd::Built::new(mount, anon))
}

/// Put `built` ([`build_detached`], [`clone_tree`]) at `target`, as
/// `move_mount` does with a mount that is nowhere: the files opened in it
/// are in it still, and find their way up from where it now is. `target`
/// is in the caller's namespace, or in another tree nowhere yet the caller
/// made ([`super::mount_fd::kept_path`]), which then takes this one along
/// when it goes somewhere.
pub fn attach_detached(built: &super::mount_fd::Built, target: &str) -> LxResult<()> {
    let cur = mnt_ns::current();
    if !built.made_in(&cur) {
        return Err(LxError::EINVAL);
    }
    let (ns, root, target_norm) = match super::mount_fd::in_tree(target) {
        Some((onto, below)) => {
            if core::ptr::eq(onto.as_ref(), built) || !onto.made_in(&cur) || onto.is_attached() {
                return Err(LxError::EINVAL);
            }
            (onto.ns.clone(), onto.root_node(), normalize_target(&below))
        }
        None if super::mount_fd::is_detached_path(target) => return Err(LxError::EINVAL),
        None => (
            cur.clone(),
            cur.root().ok_or(LxError::EINVAL)?,
            normalize_target(target),
        ),
    };
    let node = resolve_from(&root, &target_norm)?;
    let parent = match ns.is_anonymous() {
        true => None,
        false => propagation::shared_parent(&ns, &target_norm),
    };
    let mount = built.take_mount().ok_or(LxError::EINVAL)?;
    if let Err(e) = node.attach(mount.clone()) {
        built.put_back(mount);
        return Err(e.into());
    }
    // Its lines go along, named from where it is now.
    let lines: Vec<MountEntry> = core::mem::take(&mut *built.ns.table().lock());
    {
        let mut table = ns.table().lock();
        for m in lines {
            let to = match (target_norm.as_str(), m.target.as_str()) {
                (to, "/") => String::from(to),
                ("/", below) => String::from(below),
                (to, below) => alloc::format!("{}{}", to, below),
            };
            super::record_mount(&mut table, MountEntry { target: to, ..m });
        }
    }
    if let Some(parent) = parent {
        propagation::after_mount(&ns, &parent, &target_norm);
    }
    let named = match super::mount_fd::in_tree(target) {
        Some(_) => String::from(target),
        None => target_norm,
    };
    super::mount_fd::note_attached(built.id, &named);
    super::mount_event();
    super::dcache::invalidate();
    Ok(())
}

/// The node the mount `entry` of `ns` is mounted on, found by the mounts
/// it hangs from and not by its path: a peer that another mount covers
/// (a bind of a directory on itself) is reached as well as the top one.
/// `None` for a line nothing is mounted under, or one whose parent this
/// cannot follow.
fn holder_of(root: &Arc<MNode>, table: &[MountEntry], entry: &MountEntry) -> Option<Arc<MNode>> {
    if !entry.backed {
        return None;
    }
    let Some(parent) = table.iter().find(|m| m.id == entry.parent) else {
        // Hung from nothing in the table: the path finds it.
        return mount_holder_from(root, &entry.target).ok().flatten();
    };
    let base = root_of(root, table, parent)?;
    if parent.target == entry.target {
        return Some(base);
    }
    let rest = entry
        .target
        .strip_prefix(parent.target.trim_end_matches('/'))?;
    let names: Vec<&str> = rest.split('/').filter(|n| !n.is_empty()).collect();
    let (last, dirs) = names.split_last()?;
    let mut node = base;
    for name in dirs {
        node = node.find(false, name).ok()?;
    }
    node.backing_find(last).ok()
}

/// The root of the mount `entry` (see [`holder_of`]).
fn root_of(root: &Arc<MNode>, table: &[MountEntry], entry: &MountEntry) -> Option<Arc<MNode>> {
    if !entry.backed {
        return None;
    }
    if !table.iter().any(|m| m.id == entry.parent) {
        // The namespace's own root, or a mount hung from nothing: by path.
        return resolve_from(root, &entry.target).ok();
    }
    holder_of(root, table, entry)?.mounted_root()
}

/// The directory `at` of the mount `onto` of `ns`, found from `onto`'s
/// root, or by its path where that root cannot be found.
fn node_in(ns: &MountNamespace, onto: &MountEntry, at: &str) -> LxResult<Arc<MNode>> {
    let root = ns.root().ok_or(LxError::EINVAL)?;
    let table = ns.table().lock().clone();
    let Some(mut node) = root_of(&root, &table, onto) else {
        return resolve_from(&root, at);
    };
    let rest = at
        .strip_prefix(onto.target.trim_end_matches('/'))
        .ok_or(LxError::EINVAL)?;
    for name in rest.split('/').filter(|n| !n.is_empty()) {
        node = node.find(false, name).map_err(LxError::from)?;
    }
    Ok(node)
}

/// A copy of the mount `new` of `from_ns` made at `at` on the mount `onto`
/// of `to_ns` by propagation: the same filesystem from the same root, with
/// flags of its own, in the peer group `shared` and a slave of `master`.
/// It hangs from `onto` even where another mount covers that one, and its
/// line goes right after `onto`'s, under the lines of what covers it.
pub(super) fn mount_copy_on(
    from_ns: &MountNamespace,
    new: &MountEntry,
    to_ns: &MountNamespace,
    onto: &MountEntry,
    at: &str,
    shared: u32,
    master: u32,
) -> LxResult<MountEntry> {
    let state = if new.backed {
        let from_root = from_ns.root().ok_or(LxError::EINVAL)?;
        let from_table = from_ns.table().lock().clone();
        let inner = match root_of(&from_root, &from_table, new) {
            Some(node) => node.vfs().inner_fs(),
            None => resolve_in(from_ns, &new.target)?.vfs().inner_fs(),
        };
        let (fs, state) = match super::flagged_fs::copy_with_own_state(&inner) {
            Some((copy, _, state)) => (copy, state),
            None => (inner, Arc::new(new.state.duplicate())),
        };
        node_in(to_ns, onto, at)?.mount(fs).map_err(LxError::from)?;
        state
    } else {
        Arc::new(new.state.duplicate())
    };
    state.set_propagation(shared, master, false);
    let entry = MountEntry {
        id: super::mountinfo::next_id(),
        parent: onto.id,
        target: String::from(at),
        state,
        ..new.clone()
    };
    super::mount_event();
    let mut table = to_ns.table().lock();
    let at_index = table
        .iter()
        .position(|m| m.id == onto.id)
        .map_or(table.len(), |i| i + 1);
    table.insert(at_index, entry.clone());
    Ok(entry)
}

/// The mount `entry` of `ns` taken off by propagation, found by what it
/// hangs from ([`holder_of`]) and not by its path.
pub(super) fn detach_entry(ns: &MountNamespace, entry: &MountEntry) -> LxResult<()> {
    if entry.backed {
        let root = ns.root().ok_or(LxError::EINVAL)?;
        let table = ns.table().lock().clone();
        match holder_of(&root, &table, entry) {
            Some(holder) => {
                holder.detach_mounted().map_err(LxError::from)?;
            }
            None => return detach_in(ns, &entry.target),
        }
    }
    super::mount_event();
    ns.table().lock().retain(|m| m.id != entry.id);
    Ok(())
}

/// The top mount at `at` in `ns` taken off, by propagation: its filesystem
/// went down where the unmount was asked.
pub(super) fn detach_in(ns: &MountNamespace, at: &str) -> LxResult<()> {
    let root = ns.root().ok_or(LxError::EINVAL)?;
    detach_from(&root, ns.table(), at, 0)
}

fn detach_from(root: &Arc<MNode>, table: &Table, target: &str, flags: usize) -> LxResult<()> {
    let target = normalize_target(target);
    // `can_umount`: a locked mount goes only with its parent.
    if super::top_locked(&table.lock(), &target) {
        return Err(LxError::EINVAL);
    }
    let plan = super::unmount_in_stacked(&table.lock(), &target, flags & MNT_DETACH != 0)?;
    exe_busy(root, &target, flags)?;
    if plan.backed {
        let holder = if target == "/" {
            stack_top_holder(root)
        } else {
            mount_holder_from(root, &target)?
        };
        if let Some(holder) = holder {
            holder.detach_mounted().map_err(LxError::from)?;
        }
    }
    super::mount_event();
    table.lock().retain(|m| !plan.ids.contains(&m.id));
    Ok(())
}

/// The node the top mount of the stack on `root` is mounted on, or `None`
/// when nothing is stacked there.
fn stack_top_holder(root: &Arc<MNode>) -> Option<Arc<MNode>> {
    if !root.is_mountpoint() {
        return None;
    }
    let mut holder = root.clone();
    while let Some(above) = holder.mounted_root().filter(|r| r.is_mountpoint()) {
        holder = above;
    }
    Some(holder)
}

/// A pseudo-filesystem mounted at `target` in the namespace `ns`, for real:
/// a fresh tmpfs, a procfs, a sysfs, the machine's `/dev/pts`. Those this
/// kernel has nothing to mount for (`mqueue`, `cgroup2`, ...) are a line, as
/// in the initial namespace.
///
/// `proc` is the mounter: a tmpfs root is its fs ids', a procfs is its PID
/// namespace's.
fn mount_pseudo_in(
    ns: &MountNamespace,
    proc: &LinuxProcess,
    source: &str,
    target: &str,
    fstype: &str,
    flags: usize,
    data: &str,
) -> LxResult<()> {
    let fstype = fstype.to_ascii_lowercase();
    let node = resolve_in(ns, target)?;
    let creds = proc.credentials();
    let owner = (creds.fsuid, creds.fsgid);
    let pid_ns = proc.pid_ns();
    let fs: Option<Arc<dyn FileSystem>> = match fstype.as_str() {
        "tmpfs" | "ramfs" => Some(tmpfs_for(owner, data)),
        // The PID namespace of whoever mounts it (`proc_get_tree`).
        // Each mount a superblock of its own: its device, and its options
        // (`hidepid=`, `subset=pid`), over the files of the PID namespace of
        // whoever mounts it (`proc_get_tree`).
        "proc" => {
            let opts = super::procfs::ViewOptions::parse(data).ok_or(LxError::EINVAL)?;
            let inner: Arc<dyn FileSystem> = if pid_ns.is_initial() {
                Arc::new(super::procfs::ProcFS::new())
            } else {
                Arc::new(super::procfs::ProcNsFS::new(pid_ns.clone()))
            };
            Some(Arc::new(super::procfs::ProcViewFS::new(inner, opts)))
        }
        "sysfs" => Some(Arc::new(super::sysfs::SysFS::new())),
        "hugetlbfs" => Some(super::hugetlbfs::HugeFs::new(
            &super::hugetlbfs::Options::parse(data)?,
            owner,
        )),
        "devpts" => Some(super::dev_pts_fs(data, owner)?),
        // The one tracefs (`trace_get_tree` gives every mount the same
        // superblock).
        "tracefs" => Some(super::tracefs::for_mount()),
        _ => None,
    };
    let opts = build_options_string(flags, data);
    let Some(fs) = fs else {
        let state = Arc::new(mount_state::MountState::from_options(flags, data));
        super::record_mount(
            &mut ns.table().lock(),
            MountEntry {
                backed: false,
                ..super::new_mount_entry(source, target, &fstype, &opts, Some(state))
            },
        );
        return Ok(());
    };
    let (fs, state) = prepare_fs(fs, flags, data);
    node.mount(fs).map_err(LxError::from)?;
    super::record_mount(
        &mut ns.table().lock(),
        super::new_mount_entry(source, target, &fstype, &opts, Some(state)),
    );
    Ok(())
}

/// A fresh tmpfs whose root is the mounter's, as `shmem_fill_super` makes
/// it: owned by its filesystem ids, mode `1777` unless `mode=` says
/// otherwise. bubblewrap, run by an ordinary user, builds its whole root in
/// one.
fn tmpfs_for(owner: (u32, u32), data: &str) -> Arc<dyn FileSystem> {
    let size = data
        .split(',')
        .find_map(|o| o.strip_prefix("size="))
        .and_then(tmpfs_size);
    let fs: Arc<dyn FileSystem> = match size {
        Some(bytes) => rcore_fs_ramfs::RamFS::new_limited(bytes),
        None => rcore_fs_ramfs::RamFS::new(),
    };
    let mode = data
        .split(',')
        .find_map(|o| o.strip_prefix("mode="))
        .and_then(|m| u16::from_str_radix(m, 8).ok())
        .map_or(0o1777, |m| m & 0o7777);
    let root = fs.root_inode();
    if let Ok(mut meta) = root.metadata() {
        meta.uid = owner.0 as usize;
        meta.gid = owner.1 as usize;
        meta.mode = mode;
        let _ = root.set_metadata(&meta);
    }
    fs
}

/// The bytes a tmpfs `size=` asks for, as `shmem_parse_one` reads it: a
/// number with an optional `k`, `m`, `g`, `t`, `p` or `e`, or a percentage
/// of RAM. `None` for no limit: `size=0`, or a value that is not one.
fn tmpfs_size(value: &str) -> Option<usize> {
    if let Some(pct) = value.strip_suffix('%') {
        let pct: usize = pct.parse().ok()?;
        let ram = rcore_fs_ramfs::bytes_cap().saturating_mul(2);
        return Some(ram / 100 * pct).filter(|&b| b > 0);
    }
    let (digits, shift) = match value.as_bytes().last()? {
        b'k' | b'K' => (&value[..value.len() - 1], 10),
        b'm' | b'M' => (&value[..value.len() - 1], 20),
        b'g' | b'G' => (&value[..value.len() - 1], 30),
        b't' | b'T' => (&value[..value.len() - 1], 40),
        b'p' | b'P' => (&value[..value.len() - 1], 50),
        b'e' | b'E' => (&value[..value.len() - 1], 60),
        _ => (value, 0),
    };
    let n: usize = digits.parse().ok()?;
    n.checked_shl(shift).filter(|&b| b >> shift == n && b > 0)
}

/// What `MS_REC` adds to a bind of `source` at `target`: every mount under
/// `source` again, at the same place under `target`, shallowest first so
/// each goes on the copy of the one it was on (`copy_tree`). A mount the
/// kernel only records (a line) is copied as a line.
fn bind_submounts(root: &Arc<MNode>, table: &Table, source: &str, target: &str) -> LxResult<()> {
    bind_submounts_between(root, table, source, root, table, target)
}

/// [`bind_submounts`] from one tree into another ([`bind_between`]).
fn bind_submounts_between(
    src_root: &Arc<MNode>,
    src_table: &Table,
    source: &str,
    root: &Arc<MNode>,
    table: &Table,
    target: &str,
) -> LxResult<()> {
    let same = core::ptr::eq(src_table, table);
    let mut below: Vec<String> = src_table
        .lock()
        .iter()
        .filter(|m| m.target != source && super::path_is_under(&m.target, source))
        .map(|m| m.target.clone())
        .collect();
    below.sort_by(|a, b| (a.matches('/').count(), a).cmp(&(b.matches('/').count(), b)));
    below.dedup();
    for at in below {
        let rest = match source {
            "/" => at.as_str(),
            _ => &at[source.len()..],
        };
        let to = normalize_target(&alloc::format!("{}{}", target.trim_end_matches('/'), rest));
        // A bind of `/` at `/newroot` has `/newroot` itself below `/`: what
        // is being made is not copied into itself.
        if same && super::path_is_under(&at, target) {
            continue;
        }
        // Every line at the place: the tree has a mount there if any of them
        // is one (init's `mount -t devtmpfs dev /dev` is a line over the
        // kernel's devfs), and the lines over it are copied as lines.
        let here: Vec<MountEntry> = src_table
            .lock()
            .iter()
            .filter(|m| m.target == at)
            .cloned()
            .collect();
        // `copy_tree` with `CL_COPY_UNBINDABLE` unset: an unbindable mount
        // and what is under it are left out.
        if here.iter().any(|m| m.state.is_unbindable()) {
            continue;
        }
        if here.iter().any(|m| m.backed) {
            // A place the copy has nothing at (a mount on a directory the
            // filesystem under the bind does not have) is left out, where
            // Linux's copy hangs on a dentry no path reaches.
            match bind_between(src_root, src_table, &at, root, table, &to) {
                Ok(_) => {}
                Err(LxError::ENOENT) | Err(LxError::ENOTDIR) => continue,
                Err(e) => return Err(e),
            }
        }
        for m in here.iter().filter(|m| !m.backed) {
            let state = Some(Arc::new(m.state.duplicate()));
            let entry = MountEntry {
                backed: false,
                ..super::new_mount_entry(&m.source, &to, &m.fstype, &m.options, state)
            };
            super::record_mount(&mut table.lock(), entry);
        }
    }
    Ok(())
}

/// `umount2` of `target` with `flags`, on the tree under `root` and the table
/// `table`.
///
/// `MNT_DETACH` takes whatever is mounted on it too. `MNT_FORCE` unmounts a
/// filesystem even when what it wrote cannot reach the device: without it
/// that is `EIO` and the mount stays, where Linux unmounts and loses the
/// writes. A disk that went away can still be taken down with `umount -f`.
fn umount_from(root: &Arc<MNode>, table: &Table, target: &str, flags: usize) -> LxResult<()> {
    let target = normalize_target(target);
    resolve_from(root, &target)?;
    let plan = super::unmount_in(&table.lock(), &target, flags & MNT_DETACH != 0)?;
    exe_busy(root, &target, flags)?;
    if plan.backed {
        // Whatever is mounted inside it goes with it, as a lazy unmount
        // takes it on Linux. What they wrote reaches the device first, and if
        // it cannot, nothing goes, not the mount and not its line, unless
        // `MNT_FORCE` asked for it to go anyway.
        if let Some(holder) = mount_holder_from(root, &target)? {
            // The stores made through `MAP_SHARED` mappings of its files
            // are in the page cache only: they go to the files before the
            // filesystem syncs, and its caches go with it.
            let fss: Vec<_> = (holder.mounted_root().map(|r| r.fs()))
                .into_iter()
                .chain(holder.mounted_inner_fs())
                .collect();
            // The path cache pins the inodes it found, and those are what
            // keeps a file's cache from going with the mount: drop it now,
            // not at its next use, or the filesystem (and the disk it
            // holds: a mapped device could not be removed) outlives the
            // umount until memory runs short.
            super::dcache::forget_where(&|_| true);
            // A write that the device refuses is lost, and the mount goes
            // all the same: Linux's `generic_shutdown_super` cannot fail, and
            // a disk that answers EIO (a dm-error or dm-flakey table, a disk
            // that died) must not keep its filesystem mounted for good
            // (generic/475, 484, 753).
            if let Err(e) = super::file::writeback::before_umount(&fss, false) {
                warn!("umount {}: writeback failed ({:?}), lost", target, e);
                super::file::writeback::before_umount(&fss, true)?;
            }
            let devs: Vec<usize> = fss
                .iter()
                .filter_map(|fs| fs.root_inode().metadata().ok().map(|m| m.dev))
                .collect();
            let gone = match flags & MNT_FORCE != 0 {
                true => holder.force_umount(),
                false => holder.umount(),
            };
            if let Err(e) = gone {
                warn!("umount {}: sync failed ({:?}), lost", target, e);
                holder.force_umount().map_err(LxError::from)?;
            }
            for dev in devs {
                super::inotify::registry::unmounted(dev);
            }
            super::file::writeback::forget_unmounted(&fss);
            // A lazy unmount leaves the filesystem to what holds it, and a
            // mount of the disk meanwhile finds it, as `sget` finds a live
            // superblock.
            if flags & MNT_DETACH == 0 {
                forget_unmounted(&fss);
            }
        }
    }
    super::mount_event();
    table.lock().retain(|m| !plan.ids.contains(&m.id));
    Ok(())
}

#[cfg(test)]
mod tests {
    //! The three pure decisions `mount(2)` and `umount2(2)` take before they
    //! touch the tree: what path was asked for, what filesystem was asked for,
    //! and whether this kernel already provides it. Everything past them needs
    //! a block device.

    use super::mount_state::MS_RDONLY;
    use super::{
        is_network_fstype, is_virtual_fstype, nfs_host_to_resolve, nfs_options_for,
        normalize_target, parse_fstype, with_addr_option,
    };
    use crate::error::LxError;
    use alloc::string::String;
    use zcore_drivers::wire::{IpAddress, Ipv4Address};

    #[test]
    fn a_disk_stays_open_until_its_last_mount_and_bind_go() {
        use alloc::sync::Arc;
        use rcore_fs::vfs::FileSystem;
        let fs: Arc<dyn FileSystem> = rcore_fs_ramfs::RamFS::new();
        super::note_opened(String::from("test-disk-9"), "btrfs", false, &fs);
        super::note_mounted_again(&fs);
        super::forget_unmounted(&[fs.clone()]);
        assert!(super::opened_on("test-disk-9", "btrfs", false).is_some());
        // opened_on counted a mount too: two to go.
        super::forget_unmounted(&[fs.clone()]);
        super::forget_unmounted(&[fs.clone()]);
        assert!(super::opened_on("test-disk-9", "btrfs", false).is_none());
    }

    /// mkfs, e2fsck and resize2fs open a disk with `O_EXCL` to learn
    /// whether it is in use: while a mount holds it the answer is `EBUSY`,
    /// or resize2fs resized a mounted volume offline under it (ext4/306).
    #[test]
    fn a_mounted_disk_is_held_against_exclusive_opens() {
        use crate::fs::devfs::BlockDev;
        use crate::fs::eclipsefs_mount::testdisk::RamDisk;
        use alloc::sync::Arc;
        use rcore_fs::vfs::{FileSystem, INode};
        let disk = Arc::new(RamDisk {
            bytes: lock::Mutex::new(alloc::vec![0u8; 4096]),
        });
        let node: Arc<dyn INode> = Arc::new(BlockDev::new(9, disk, String::from("sdx-excl")));
        assert!(!super::disk_held_exclusively(&node));
        let fs: Arc<dyn FileSystem> = rcore_fs_ramfs::RamFS::new();
        let name = crate::fs::block_mount::disk_name_of(&node).unwrap();
        super::note_opened(name, "ext4", false, &fs);
        assert!(super::disk_held_exclusively(&node));
        super::forget_unmounted(&[fs.clone()]);
        assert!(!super::disk_held_exclusively(&node));
    }

    #[test]
    fn a_path_spelled_with_extra_slashes_is_one_path() {
        assert_eq!(normalize_target("/mnt"), "/mnt");
        assert_eq!(normalize_target("/mnt/"), "/mnt");
        assert_eq!(normalize_target("/mnt//"), "/mnt");
        // The spelling that used to come through untouched, because it does
        // not END in a slash: mounted as `///mnt`, recorded in /proc/mounts as
        // `///mnt`, and never matched again by a `umount /mnt`.
        assert_eq!(normalize_target("///mnt"), "/mnt");
        assert_eq!(normalize_target("/a//b///c/"), "/a/b/c");
    }

    #[test]
    fn the_root_is_the_root_however_many_slashes_it_is_spelled_with() {
        assert_eq!(normalize_target("/"), "/");
        assert_eq!(normalize_target(""), "/");
        // `"//"` used to come out EMPTY, and the empty string is not `"/"`:
        // `mount --move // /elsewhere` walked past the guard that exists to
        // refuse moving the root mount.
        assert_eq!(normalize_target("//"), "/");
        assert_eq!(normalize_target("/////"), "/");
    }

    #[test]
    fn a_directory_whose_name_is_spaces_is_not_trimmed_away() {
        // A mount point may be called `" "`, and Linux mounts on the path it
        // was handed. Trimming mounted somewhere else and said nothing.
        assert_eq!(normalize_target("/ "), "/ ");
        assert_eq!(normalize_target("/a /b"), "/a /b");
        assert_eq!(normalize_target(" "), "/ ");
    }

    #[test]
    fn the_filesystem_names_userland_uses_all_reach_the_same_driver() {
        assert_eq!(parse_fstype("btrfs"), Ok("btrfs"));
        assert_eq!(parse_fstype("BTRFS"), Ok("btrfs"));
        assert_eq!(parse_fstype("eclipsefs"), Ok("eclipsefs"));
        assert_eq!(parse_fstype("EclipseFS"), Ok("eclipsefs"));
        // `mount -t vfat`, `-t msdos` and what a fstab or a udisks helper
        // writes: five spellings, one driver.
        for name in ["vfat", "fat", "fat32", "fat16", "msdos", "MSDOS", "FAT32"] {
            assert_eq!(parse_fstype(name), Ok("vfat"), "{}", name);
        }
    }

    #[test]
    fn a_filesystem_this_kernel_has_no_driver_for_is_told_apart_from_none_at_all() {
        // `mount` with no `-t` is not the same complaint as `-t ext4`, and a
        // program reading errno acts on the difference.
        // `get_fs_type("")` finds nothing: an empty type is ENODEV like any
        // other unknown one. EINVAL is for a NULL type, and that is the
        // syscall's to tell (`do_new_mount`: `if (!fstype) return -EINVAL;`).
        assert_eq!(parse_fstype(""), Err(LxError::ENODEV));
        assert_eq!(parse_fstype("ext4"), Ok("ext4"));
        assert_eq!(parse_fstype("xfs"), Err(LxError::ENODEV));
    }

    #[test]
    fn the_pseudo_filesystems_the_kernel_already_provides_are_recognised() {
        for name in ["proc", "sysfs", "devtmpfs", "devpts", "tmpfs", "cgroup2"] {
            assert!(is_virtual_fstype(name), "{}", name);
        }
        assert!(is_virtual_fstype("PROC"));
        assert!(!is_virtual_fstype("btrfs"));
        assert!(!is_virtual_fstype("vfat"));
        assert!(!is_virtual_fstype(""));
    }

    /// `nfs` is a type this kernel mounts now, and `nfs3` is the same
    /// mount: this client speaks only v3, and `nfs3` is what someone writes
    /// when they mean to say so.
    #[test]
    fn nfs_and_nfs3_are_one_type_and_are_spelled_nfs_in_the_table() {
        assert_eq!(parse_fstype("nfs"), Ok("nfs"));
        assert_eq!(parse_fstype("nfs3"), Ok("nfs"));
        assert_eq!(parse_fstype("NFS"), Ok("nfs"));
        // Still not this client's: v4 is a different protocol, not a
        // version of this one, and accepting the name would mount it with a
        // v3 client.
        assert_eq!(parse_fstype("nfs4"), Err(LxError::ENODEV));
    }

    /// A literal server needs no resolver, which is the whole reason the
    /// literal is checked before `/etc/hosts` and before the VFS root.
    #[test]
    fn an_address_literal_is_not_a_name_to_resolve() {
        assert_eq!(
            nfs_host_to_resolve("nfs", Some("192.168.1.10:/srv/media"), ""),
            None
        );
        assert_eq!(nfs_host_to_resolve("nfs", Some("[fe80::1]:/srv"), ""), None);
    }

    /// `addr=` means "do not resolve", so a name beside it is a name the
    /// caller has already resolved and does not want looked up again.
    #[test]
    fn an_addr_option_takes_the_place_of_resolving_the_name() {
        assert_eq!(
            nfs_host_to_resolve("nfs", Some("nas:/srv"), "addr=10.0.0.3"),
            None
        );
        assert_eq!(
            nfs_host_to_resolve("nfs", Some("nas:/srv"), ""),
            Some(String::from("nas")),
            "with no addr= and nothing local, the name goes back to be \
             resolved"
        );
    }

    /// Only an NFS mount has a server to resolve, and the question is asked
    /// of every mount.
    #[test]
    fn nothing_is_resolved_for_a_mount_that_is_not_nfs() {
        // The device string here is a perfectly good `host:/export`, which
        // is the point: a test that passed `/dev/sda1` would pass however
        // the type was checked, because the device string alone would stop
        // it. What has to be measured is that the **type** is what decides.
        assert_eq!(nfs_host_to_resolve("vfat", Some("nas:/srv"), ""), None);
        assert_eq!(nfs_host_to_resolve("btrfs", Some("nas:/srv"), ""), None);
        assert_eq!(nfs_host_to_resolve("tmpfs", Some("nas:/srv"), ""), None);
        assert_eq!(nfs_host_to_resolve("", Some("nas:/srv"), ""), None);
        assert_eq!(nfs_host_to_resolve("nfs", None, ""), None);
        assert_eq!(
            nfs_host_to_resolve("nfs3", Some("nas:/srv"), ""),
            Some(String::from("nas")),
            "the other spelling of the same type is resolved too"
        );
    }

    /// Every mount that needs no lookup is handed its options back
    /// untouched, and `with_resolved_addr` and `nfs_host_to_resolve` agree
    /// on which those are.
    ///
    /// The agreement is the thing worth measuring. `with_resolved_addr` is
    /// what both `mount(2)` and `/etc/fstab` call, and it `await`s only on
    /// the cases `nfs_host_to_resolve` picks out; if it awaited on a case
    /// that one calls settled, boot would make a DNS query for every `vfat`
    /// line in the fstab, before the network is necessarily up.
    #[test]
    fn a_mount_with_nothing_to_resolve_awaits_nothing_and_changes_nothing() {
        use async_std::task::block_on;
        for (fstype, source, data) in [
            ("vfat", Some("nas:/srv"), "rw"),
            ("btrfs", Some("nas:/srv"), "rw"),
            ("tmpfs", Some("nas:/srv"), ""),
            ("nfs", None, ""),
            ("nfs", Some("nas:/srv"), "addr=10.0.0.4"),
            ("nfs", Some("192.168.1.10:/srv"), ""),
        ] {
            assert_eq!(
                nfs_host_to_resolve(fstype, source, data),
                None,
                "{:?} {:?} {:?}: this case is meant to need no lookup",
                fstype,
                source,
                data
            );
            assert_eq!(
                block_on(super::with_resolved_addr(fstype, source, data)),
                Ok(None),
                "{:?} {:?} {:?}: nothing to resolve must be no new options, \
                 not options rebuilt the same",
                fstype,
                source,
                data
            );
        }
    }

    /// A resolver that succeeded and named nothing has not resolved the
    /// name.
    ///
    /// `dns::resolve` can do exactly that: a reply carrying no address of
    /// the family asked for, or an `/etc/hosts` line with a name and no
    /// address. Treating it as resolved hands the mount whatever an empty
    /// list falls back to, and every candidate for that is a connection to
    /// somewhere other than the server — `0.0.0.0` is the local host.
    #[test]
    fn a_resolver_that_names_nothing_has_not_resolved_the_name() {
        assert_eq!(super::first_address(&[]), Err(LxError::ENOENT));
        assert_eq!(
            super::first_address(&[IpAddress::v4(10, 0, 0, 4)]),
            Ok(IpAddress::v4(10, 0, 0, 4))
        );
        assert_eq!(
            super::first_address(&[IpAddress::v4(10, 0, 0, 4), IpAddress::v4(10, 0, 0, 5)]),
            Ok(IpAddress::v4(10, 0, 0, 4)),
            "the first the resolver named, as Linux takes it"
        );
    }

    /// What routes a mount to the network path and what `parse_fstype`
    /// answers have to be the same string, in both directions.
    #[test]
    fn every_spelling_of_nfs_reaches_the_network_path_and_nothing_else_does() {
        for name in ["nfs", "nfs3", "NFS"] {
            let parsed = parse_fstype(name).expect(name);
            assert!(is_network_fstype(parsed), "{} -> {}", name, parsed);
        }
        for name in ["btrfs", "eclipsefs", "vfat", "msdos"] {
            let parsed = parse_fstype(name).expect(name);
            assert!(!is_network_fstype(parsed), "{} -> {}", name, parsed);
        }
        // Not the *input* spelling: the branch reads what `parse_fstype`
        // produced, and `nfs3` is not that.
        assert!(!is_network_fstype("nfs3"));
    }

    /// A read-only mount is read-only in the session as well, so a write is
    /// refused here rather than sent to the server to be refused there.
    #[test]
    fn a_read_only_mount_is_read_only_for_the_session_too() {
        assert!(nfs_options_for(MS_RDONLY, "").unwrap().read_only);
        assert!(nfs_options_for(0, "ro").unwrap().read_only);
        assert!(!nfs_options_for(0, "").unwrap().read_only);
        assert!(!nfs_options_for(0, "rw").unwrap().read_only);
        // The option string is still parsed, and a bad value in it is still
        // a refused mount.
        assert_eq!(nfs_options_for(0, "rsize=0"), Err(LxError::EINVAL));
    }

    /// A device string this cannot parse is not reported here: `mount_fs`
    /// parses the same string and refuses it with the right errno, and a
    /// second opinion would only be a second place for the two to disagree.
    #[test]
    fn a_device_string_that_is_not_host_colon_export_is_left_to_mount_fs() {
        assert_eq!(nfs_host_to_resolve("nfs", Some("nas"), ""), None);
        assert_eq!(
            nfs_host_to_resolve("nfs", Some("nas:/srv"), "port=abc"),
            None
        );
    }

    /// The resolved address reaches `mount_fs` through the option string,
    /// which is also what puts it in `/proc/mounts` -- as Linux's NFS mounts
    /// show it.
    #[test]
    fn a_resolved_address_is_appended_to_the_options_it_was_asked_about() {
        let addr = IpAddress::Ipv4(Ipv4Address::new(10, 0, 0, 3));
        assert_eq!(with_addr_option("", addr), "addr=10.0.0.3");
        assert_eq!(
            with_addr_option("rw,vers=3", addr),
            "rw,vers=3,addr=10.0.0.3",
            "appended, and nothing already there is dropped"
        );
    }

    /// What a `mount(2)` asked of the helper is kept for the served mount
    /// only while the helper is being asked: with no helper the call is
    /// `ENODEV`, and nothing is left behind for a later mount there.
    #[test]
    fn the_flags_kept_for_a_served_mount_last_as_long_as_the_ask() {
        use super::mount_state::{MS_NOEXEC, MS_NOSUID};
        use super::{ask_helper_for, asked_at};
        let target = "/mnt/asked-flags-test";
        assert_eq!(
            ask_helper_for(
                "nas:/srv",
                target,
                "nfs",
                MS_NOSUID | MS_NOEXEC | MS_RDONLY,
                ""
            ),
            Err(LxError::ENODEV)
        );
        assert_eq!(asked_at(target), 0);
    }

    /// btrfs and EclipseFS are served by a process unless the boot keeps
    /// them for the kernel or the mount asks what their servers' mounts
    /// were not measured with. NFS always is: the kernel has no client.
    #[test]
    fn what_is_served_by_default_and_what_stays_with_the_kernel() {
        use super::served_by_default as served;
        for fstype in ["btrfs", "eclipsefs", "ext4"] {
            assert!(served(fstype, 0, "", None), "{}", fstype);
            assert!(
                served(fstype, MS_RDONLY, "defaults,noatime", None),
                "{}",
                fstype
            );
            assert!(served(fstype, 0, "", Some("server")), "{}", fstype);
            assert!(
                !served(fstype, 0, "", Some("kernel")),
                "{}: the way back",
                fstype
            );
            assert!(!served(fstype, 8, "", None), "{}: MS_NOEXEC", fstype);
            assert!(!served(fstype, 0, "rw,nosuid", None), "{}", fstype);
            assert!(!served(fstype, 0, "nodev", None), "{}", fstype);
        }
        // A block filesystem's options its server does not read stay with
        // the kernel; an NFS mount's are the server's own.
        assert!(!served("btrfs", 0, "subvol=@home", None));
        assert!(!served("btrfs", 0, "compress=zstd", None));
        assert!(!served("ext4", 0, "errors=remount-ro", None));
        // MIXED, which is how an fstab line really reads: one option the
        // server does not read is enough, however many it does. Every case
        // above is all-known or all-unknown, and those answer the same
        // whether the rule is "every option" or "any option".
        assert!(!served("btrfs", 0, "rw,compress=zstd", None));
        assert!(!served("btrfs", 0, "noatime,subvol=@home,nofail", None));
        assert!(!served("eclipsefs", 0, "x-gvfs-show,subvol=@", None));
        assert!(served("eclipsefs", 0, "rw,noatime,x-gvfs-show", None));
        assert!(served("eclipsefs", 0, "x-systemd.automount, noatime", None));
        assert!(served("nfs", 0, "vers=3,rsize=65536,addr=10.0.0.3", None));
        assert!(served("nfs", 0, "", Some("kernel")), "nfs: no way back");
        assert!(
            served("nfs", 8, "nosuid,nodev", None),
            "nfs: kept by the mount"
        );
        // FAT is the helper's whatever is asked (`mount_fs`), and nothing
        // else is.
        assert!(!served("vfat", 0, "", None));
        assert!(!served("tmpfs", 0, "", None));
    }

    /// The source a mount helper is given is a path from the ROOT: the
    /// helper is another process and the caller's working directory is not
    /// its own. An absolute source is only normalised, and must not cost a
    /// walk of the tree to name a directory nobody asked about.
    #[test]
    fn a_relative_source_is_taken_from_the_working_directory() {
        use super::source_from;
        let cwd = || alloc::string::String::from("/home/moebius");
        assert_eq!(source_from("disk.img", cwd), "/home/moebius/disk.img");
        assert_eq!(
            source_from("d/disk.img", cwd),
            "/home/moebius/d/disk.img",
            "a source with directories of its own is joined whole"
        );
        assert_eq!(
            source_from("disk.img", || alloc::string::String::from("/")),
            "/disk.img",
            "a root working directory does not double its slash"
        );
        assert_eq!(
            source_from("/dev/sda1", || panic!(
                "an absolute source must not ask where the caller is"
            )),
            "/dev/sda1"
        );
        assert_eq!(
            source_from("//dev///sda1", || panic!("nor this one")),
            "/dev/sda1"
        );
    }
}

#[cfg(test)]
mod move_tests {
    //! `mount --move`, on a tree built here rather than through `VFS_ROOT`:
    //! that root is process-wide and set once at boot, so a test that pointed
    //! it somewhere would point it for every other test in the binary.

    use super::move_mount_between;
    use alloc::sync::Arc;
    use rcore_fs::vfs::{FileSystem, FileType};
    use rcore_fs_mountfs::MountFS;
    use rcore_fs_ramfs::RamFS;

    #[test]
    fn a_move_that_the_destination_refuses_leaves_the_mount_where_it_was() {
        let vfs = MountFS::new(RamFS::new());
        let root = vfs.mountpoint_root_inode();
        let from = root.create("from", FileType::Dir, 0o755).unwrap();
        // A file is not a mount point and never can be, so this stands in for
        // every reason `mount` can refuse a destination.
        let onto = root.create("onto", FileType::File, 0o644).unwrap();

        from.mount(RamFS::new()).unwrap();
        assert!(from.is_mountpoint());

        assert!(move_mount_between(&from, &onto).is_err());
        assert!(
            from.is_mountpoint(),
            "a refused move left the filesystem mounted nowhere"
        );
        assert!(!onto.is_mountpoint());
    }

    #[test]
    fn a_move_the_destination_accepts_takes_the_mount_with_it() {
        let vfs = MountFS::new(RamFS::new());
        let root = vfs.mountpoint_root_inode();
        let from = root.create("from", FileType::Dir, 0o755).unwrap();
        let onto = root.create("onto", FileType::Dir, 0o755).unwrap();

        let inner = RamFS::new();
        from.mount(inner.clone()).unwrap();
        move_mount_between(&from, &onto).unwrap();
        assert!(!from.is_mountpoint());
        assert!(onto.is_mountpoint());
        assert!(Arc::ptr_eq(
            &onto.mounted_inner_fs().unwrap(),
            &(inner as Arc<dyn FileSystem>)
        ));
    }

    #[test]
    fn moving_something_that_is_not_a_mount_point_changes_nothing() {
        let vfs = MountFS::new(RamFS::new());
        let root = vfs.mountpoint_root_inode();
        let from = root.create("from", FileType::Dir, 0o755).unwrap();
        let onto = root.create("onto", FileType::Dir, 0o755).unwrap();
        assert!(move_mount_between(&from, &onto).is_err());
        assert!(!from.is_mountpoint());
        assert!(!onto.is_mountpoint());
    }
}

mod cgroup_mount;
mod fuse_mount;
#[cfg(test)]
mod mount_tree_tests;

#[cfg(test)]
mod opened_disk_tests;
mod overlay_mount;

#[cfg(test)]
mod tmpfs_size_tests {
    use super::*;

    /// `size=` as Linux reads it: suffixes are powers of 1024, `0` is no
    /// limit, and a word that is not a size is none.
    #[test]
    fn a_tmpfs_size_is_read_with_its_suffix() {
        assert_eq!(tmpfs_size("512m"), Some(512 << 20));
        assert_eq!(tmpfs_size("4096"), Some(4096));
        assert_eq!(tmpfs_size("2G"), Some(2 << 30));
        assert_eq!(tmpfs_size("16k"), Some(16 << 10));
        assert_eq!(tmpfs_size("0"), None);
        assert_eq!(tmpfs_size("lots"), None);
        assert_eq!(tmpfs_size("99999999999e"), None, "an overflow is no size");
    }

    /// A tmpfs made with `size=` reports that size to `statfs`.
    #[test]
    fn a_tmpfs_with_a_size_reports_it() {
        let fs = tmpfs_for((0, 0), "mode=755,size=64k");
        let info = fs.info();
        assert_eq!(info.blocks * info.bsize, 64 << 10);
        assert_eq!(fs.root_inode().metadata().unwrap().mode, 0o755);
    }
}
