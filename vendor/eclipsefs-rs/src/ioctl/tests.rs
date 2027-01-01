//! The ioctls, xattrs and `lseek` on RAM disks, through a [`Caller`] that
//! plays the process: its credentials, its open files and the devices it
//! names. Arguments are laid out byte for byte as Linux and btrfs-progs lay
//! them out, and every answer is checked: the bytes that go back, the errno
//! and what the filesystem holds after. The kernel's own tests
//! (`linux-object`'s `eclipsefs_ioctl/tests.rs`) check the same through the
//! syscall layer.

use super::*;
use crate::mkfs;
use crate::testdisk::{clock, formatted, opts, Ram, MIB};
use alloc::format;
use core::cell::RefCell;

/// Every capability.
const ALL_CAPS: u64 = !0;

/// One call the module made back into the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Note {
    Flush(u64, u64, u64),
    Reload(u64, u64, u64),
    DirChanged(u64),
    AllDirsChanged,
    DropCached(Vec<u64>),
    Pause,
}

/// The process and mount side of an ioctl.
struct Proc {
    fs: RefCell<EclipseFS>,
    caps: u64,
    euid: u32,
    read_only: bool,
    this: Open,
    /// Descriptor `i` is `files[i]`.
    files: Vec<Open>,
    devices: Vec<(String, Arc<dyn BlockDevice>)>,
    notes: RefCell<Vec<Note>>,
}

impl Caller for Proc {
    fn with<R>(&self, f: impl FnOnce(&mut EclipseFS) -> R) -> R {
        f(&mut self.fs.borrow_mut())
    }
    fn capable(&self, cap: u32) -> bool {
        self.caps & (1 << cap) != 0
    }
    fn euid(&self) -> u32 {
        self.euid
    }
    fn read_only(&self) -> bool {
        self.read_only
    }
    fn this(&self) -> Open {
        self.this
    }
    fn file(&self, fd: i32) -> Result<Open, Errno> {
        usize::try_from(fd)
            .ok()
            .and_then(|i| self.files.get(i).copied())
            .ok_or(EBADF)
    }
    fn flush(&self, ino: u64, off: u64, len: u64) {
        self.notes.borrow_mut().push(Note::Flush(ino, off, len));
    }
    fn reload(&self, ino: u64, off: u64, len: u64) {
        self.notes.borrow_mut().push(Note::Reload(ino, off, len));
    }
    fn dir_changed(&self, ino: u64) {
        self.notes.borrow_mut().push(Note::DirChanged(ino));
    }
    fn pause(&self) {
        self.notes.borrow_mut().push(Note::Pause);
    }
    fn all_dirs_changed(&self) {
        self.notes.borrow_mut().push(Note::AllDirsChanged);
    }
    fn drop_cached(&self, inos: &[u64]) {
        self.notes
            .borrow_mut()
            .push(Note::DropCached(inos.to_vec()));
    }
    fn device(&self, path: &str) -> Result<Arc<dyn BlockDevice>, Errno> {
        self.devices
            .iter()
            .find(|(p, _)| p == path)
            .map(|(_, d)| d.clone())
            .ok_or(ENOENT)
    }
}

/// A caller that does not override the optional hooks: their defaults.
struct Bare(RefCell<EclipseFS>);

impl Caller for Bare {
    fn with<R>(&self, f: impl FnOnce(&mut EclipseFS) -> R) -> R {
        f(&mut self.0.borrow_mut())
    }
    fn capable(&self, _: u32) -> bool {
        true
    }
    fn euid(&self) -> u32 {
        0
    }
    fn read_only(&self) -> bool {
        false
    }
    fn this(&self) -> Open {
        rw(None)
    }
    fn file(&self, _: i32) -> Result<Open, Errno> {
        Err(EBADF)
    }
}

fn rw(ino: Option<u64>) -> Open {
    Open {
        ino,
        readable: true,
        writable: true,
        append: false,
    }
}

fn ro(ino: Option<u64>) -> Open {
    Open {
        writable: false,
        ..rw(ino)
    }
}

impl Proc {
    fn on(fs: EclipseFS) -> Self {
        Self {
            fs: RefCell::new(fs),
            caps: ALL_CAPS,
            euid: 0,
            read_only: false,
            this: rw(None),
            files: Vec::new(),
            devices: Vec::new(),
            notes: RefCell::new(Vec::new()),
        }
    }

    /// The same process as user `euid` with no capabilities.
    fn user(mut self, euid: u32) -> Self {
        self.euid = euid;
        self.caps = 0;
        self
    }

    fn fs(&self) -> core::cell::RefMut<'_, EclipseFS> {
        self.fs.borrow_mut()
    }

    fn root(&self) -> u64 {
        self.fs().root_ino()
    }

    /// Open `o` and return its descriptor.
    fn open(&mut self, o: Open) -> u64 {
        self.files.push(o);
        (self.files.len() - 1) as u64
    }

    /// The ioctl on `ino`, as if opened as `this`.
    fn call(&mut self, ino: u64, this: Open, cmd: u32, buf: &mut [u8]) -> Result<usize, Errno> {
        self.this = this;
        ioctl(self, ino, cmd, buf)
    }

    /// The ioctl on `ino` opened for reading and writing.
    fn rw_call(&mut self, ino: u64, cmd: u32, buf: &mut [u8]) -> Result<usize, Errno> {
        self.call(ino, rw(Some(ino)), cmd, buf)
    }

    fn file(&self, name: &str, data: &[u8]) -> u64 {
        let root = self.root();
        let mut fs = self.fs();
        let f = fs.create(root, name, FileKind::Regular, 0o644, 0).unwrap();
        if !data.is_empty() {
            assert_eq!(fs.write(f, 0, data).unwrap(), data.len());
        }
        f
    }

    fn dir(&self, parent: u64, name: &str, mode: u32) -> u64 {
        self.fs()
            .create(parent, name, FileKind::Dir, mode, 0)
            .unwrap()
    }

    fn read_all(&self, ino: u64) -> Vec<u8> {
        let mut fs = self.fs();
        let mut buf = vec![0u8; fs.stat(ino).unwrap().size as usize];
        assert_eq!(fs.read(ino, 0, &mut buf).unwrap(), buf.len());
        buf
    }

    fn chown(&self, ino: u64, uid: u32, mode: u32) {
        self.fs()
            .set_attr(ino, Some(mode), Some(uid), None, None, None)
            .unwrap();
    }

    fn notes(&self) -> Vec<Note> {
        core::mem::take(&mut *self.notes.borrow_mut())
    }

    fn subvol(&self, name: &str) -> SubvolInfoLite {
        let s = self
            .fs()
            .list_subvolumes()
            .unwrap()
            .into_iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("no subvolume {}", name));
        SubvolInfoLite {
            id: s.id,
            read_only: s.read_only,
            snapshot_of: s.snapshot_of,
        }
    }

    fn has_subvol(&self, name: &str) -> bool {
        self.fs()
            .list_subvolumes()
            .unwrap()
            .iter()
            .any(|s| s.name == name)
    }
}

struct SubvolInfoLite {
    id: u64,
    read_only: bool,
    snapshot_of: u64,
}

/// Nonces for encrypted inodes: the same sequence on every run.
fn random(b: &mut [u8]) {
    static NEXT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);
    for x in b {
        let n = NEXT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        *x = (n.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as u8;
    }
}

fn mounted(mib: usize) -> (Arc<Ram>, Proc) {
    let d = formatted(mib);
    let mut fs = EclipseFS::mount(d.clone(), false).unwrap();
    fs.set_clock(clock);
    fs.set_random(random);
    (d, Proc::on(fs))
}

fn proc(mib: usize) -> Proc {
    mounted(mib).1
}

/// A volume on `n` RAM devices of `mib` MiB each, registered with the
/// process as `/dev/ramN`.
fn volume(n: usize, mib: usize, data: Profile, meta: Profile) -> (Vec<Arc<Ram>>, Proc) {
    let disks: Vec<Arc<Ram>> = (0..n).map(|_| Ram::new(mib * MIB)).collect();
    let devs: Vec<Arc<dyn BlockDevice>> = disks
        .iter()
        .map(|d| d.clone() as Arc<dyn BlockDevice>)
        .collect();
    mkfs::format_devices(&devs, &opts(), data, meta).unwrap();
    let mut fs = EclipseFS::mount_devices(devs.clone(), false).unwrap();
    fs.set_clock(clock);
    let mut p = Proc::on(fs);
    p.devices = devs
        .into_iter()
        .enumerate()
        .map(|(i, d)| (format!("/dev/ram{}", i), d))
        .collect();
    (disks, p)
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

/// `struct btrfs_ioctl_vol_args`: an fd and a name.
fn vol_args(fd: u64, name: &[u8]) -> Vec<u8> {
    let mut b = vec![0u8; 4096];
    put64(&mut b, 0, fd);
    b[8..8 + name.len()].copy_from_slice(name);
    b
}

/// `struct btrfs_ioctl_vol_args_v2`.
fn vol_args_v2(fd: u64, flags: u64, name: &[u8]) -> Vec<u8> {
    let mut b = vec![0u8; 4096];
    put64(&mut b, 0, fd);
    put64(&mut b, 16, flags);
    b[56..56 + name.len()].copy_from_slice(name);
    b
}

/// `struct fiemap` with room for `room` extents.
fn fiemap_args(start: u64, len: u64, flags: u32, room: usize) -> Vec<u8> {
    let mut b = vec![0u8; FIEMAP_HEADER + room * FIEMAP_EXTENT];
    put64(&mut b, 0, start);
    put64(&mut b, 8, len);
    put32(&mut b, 16, flags);
    put32(&mut b, 24, room as u32);
    // What the kernel left there must not survive as `fm_mapped_extents`.
    put32(&mut b, 20, 0xdead);
    b
}

/// The `(logical, length, flags)` of each extent `fiemap` returned.
fn extents(b: &[u8]) -> Vec<(u64, u64, u32)> {
    (0..get32(b, 20) as usize)
        .map(|i| {
            let e = &b[FIEMAP_HEADER + i * FIEMAP_EXTENT..];
            (get64(e, 0), get64(e, 16), get32(e, 40))
        })
        .collect()
}

const BS: u64 = BLOCK;

// -- numbers and helpers ---------------------------------------------------

#[test]
fn the_gates_agree_with_the_dispatcher() {
    let mut p = proc(16);
    let root = p.root();
    // Every number the gate lets in is answered by `ioctl` (never ENOTTY),
    // and nothing else is: ENOTTY so the caller asks the inode instead.
    let known = [
        FS_IOC_GETFLAGS,
        FS_IOC_SETFLAGS,
        FS_IOC32_GETFLAGS,
        FS_IOC32_SETFLAGS,
        FICLONE,
        FICLONERANGE,
        FIDEDUPERANGE,
        FS_IOC_FIEMAP,
        BTRFS_IOC_SNAP_CREATE,
        BTRFS_IOC_DEFRAG,
        BTRFS_IOC_RESIZE,
        BTRFS_IOC_DEFRAG_RANGE,
        BTRFS_IOC_SYNC,
        BTRFS_IOC_ADD_DEV,
        BTRFS_IOC_RM_DEV,
        BTRFS_IOC_SUBVOL_CREATE,
        BTRFS_IOC_SNAP_DESTROY,
        BTRFS_IOC_INO_LOOKUP,
        BTRFS_IOC_DEFAULT_SUBVOL,
        BTRFS_IOC_WAIT_SYNC,
        BTRFS_IOC_SNAP_CREATE_V2,
        BTRFS_IOC_START_SYNC,
        BTRFS_IOC_SUBVOL_CREATE_V2,
        BTRFS_IOC_SUBVOL_GETFLAGS,
        BTRFS_IOC_SUBVOL_SETFLAGS,
        BTRFS_IOC_SCRUB,
        BTRFS_IOC_SCRUB_CANCEL,
        BTRFS_IOC_SCRUB_PROGRESS,
        BTRFS_IOC_DEV_INFO,
        BTRFS_IOC_FS_INFO,
        BTRFS_IOC_BALANCE_V2,
        BTRFS_IOC_BALANCE_CTL,
        BTRFS_IOC_BALANCE_PROGRESS,
        BTRFS_IOC_SEND,
        BTRFS_IOC_QUOTA_CTL,
        BTRFS_IOC_QGROUP_LIMIT,
        BTRFS_IOC_QUOTA_RESCAN,
        BTRFS_IOC_QUOTA_RESCAN_STATUS,
        BTRFS_IOC_QUOTA_RESCAN_WAIT,
        BTRFS_IOC_DEV_REPLACE,
        BTRFS_IOC_GET_FEATURES,
        BTRFS_IOC_RM_DEV_V2,
        BTRFS_IOC_GET_SUBVOL_INFO,
        BTRFS_IOC_SNAP_DESTROY_V2,
        EFS_IOC_RECEIVE,
        EFS_IOC_SET_TIER,
        EFS_IOC_GET_TIER,
        EFS_IOC_TIER_MIGRATE,
        FS_IOC_SET_ENCRYPTION_POLICY,
        FS_IOC_GET_ENCRYPTION_POLICY,
        FS_IOC_GET_ENCRYPTION_POLICY_EX,
        FS_IOC_ADD_ENCRYPTION_KEY,
        FS_IOC_REMOVE_ENCRYPTION_KEY,
        FS_IOC_REMOVE_ENCRYPTION_KEY_ALL_USERS,
        FS_IOC_GET_ENCRYPTION_KEY_STATUS,
        FS_IOC_GET_ENCRYPTION_NONCE,
    ];
    for cmd in known {
        assert!(is_fs_ioctl(cmd), "{:#x}", cmd);
    }
    for cmd in [0, 0x5401 /* TCGETS */, 0x8000_94ff, FS_IOC_FIEMAP + 1] {
        assert!(!is_fs_ioctl(cmd), "{:#x}", cmd);
        let mut b = vec![0u8; 4096];
        assert_eq!(p.rw_call(root, cmd, &mut b), Err(ENOTTY), "{:#x}", cmd);
    }
    // The three the VFS knows (EOPNOTSUPP, not EINVAL, where unsupported).
    for cmd in [FICLONE, FICLONERANGE, FIDEDUPERANGE] {
        assert!(is_vfs_clone_ioctl(cmd), "{:#x}", cmd);
    }
    assert!(!is_vfs_clone_ioctl(FS_IOC_FIEMAP));
}

#[test]
fn only_the_changing_ioctls_are_written_down_for_a_takeover() {
    for cmd in [
        FS_IOC_SETFLAGS,
        FICLONE,
        BTRFS_IOC_SNAP_CREATE_V2,
        BTRFS_IOC_DEFAULT_SUBVOL,
        BTRFS_IOC_DEV_REPLACE,
        EFS_IOC_TIER_MIGRATE,
        FS_IOC_SET_ENCRYPTION_POLICY,
    ] {
        assert!(changes_volume(cmd), "{:#x}", cmd);
    }
    for cmd in [
        FS_IOC_GETFLAGS,
        FS_IOC_FIEMAP,
        BTRFS_IOC_FS_INFO,
        BTRFS_IOC_SCRUB,
        BTRFS_IOC_SYNC,
        // Keys live in memory only.
        FS_IOC_ADD_ENCRYPTION_KEY,
        FS_IOC_REMOVE_ENCRYPTION_KEY,
    ] {
        assert!(!changes_volume(cmd), "{:#x}", cmd);
    }
}

#[test]
fn the_argument_size_and_direction_come_from_the_number() {
    assert_eq!(arg_size(FS_IOC_GETFLAGS), 8);
    assert_eq!(arg_size(FICLONERANGE), 32);
    assert_eq!(arg_size(BTRFS_IOC_FS_INFO), 1024);
    assert_eq!(arg_size(BTRFS_IOC_DEV_REPLACE), 2600);
    assert_eq!(arg_size(BTRFS_IOC_SYNC), 0);
    assert!(returns_data(FS_IOC_GETFLAGS));
    assert!(returns_data(FIDEDUPERANGE));
    assert!(!returns_data(FS_IOC_SETFLAGS));
    // Numbered `_IOW` by accident of history (`_IOR` on the wire) but only
    // read: nothing goes back.
    assert!(!returns_data(FICLONE));
    assert!(!returns_data(FS_IOC_SET_ENCRYPTION_POLICY));
}

#[test]
fn every_crate_error_has_its_errno() {
    let table = [
        (Error::Io, EIO),
        (Error::BadSuperblock, EINVAL),
        (Error::Corrupt("x"), EIO),
        (Error::Unsupported("x"), EOPNOTSUPP),
        (Error::NotFound, ENOENT),
        (Error::Exists, EEXIST),
        (Error::NotDir, ENOTDIR),
        (Error::IsDir, EISDIR),
        (Error::NotEmpty, ENOTEMPTY),
        (Error::NoSpace, ENOSPC),
        (Error::Invalid, EINVAL),
        (Error::NoKey, ENOKEY),
        (Error::CrossDevice, EXDEV),
        (Error::ReadOnly, EROFS),
    ];
    for (e, n) in table {
        assert_eq!(errno_of(e), n, "{:?}", e);
    }
    // An immutable or append-only file refuses with EPERM, as on Linux.
    assert_eq!(errno_of(crate::NOT_PERMITTED), EPERM);
}

#[test]
fn strings_in_argument_structs_need_their_terminator() {
    let mut b = vec![b'a'; 16];
    // No NUL in the field: btrfs answers ENAMETOOLONG.
    assert_eq!(cstr(&b, 0, 16), Err(ENAMETOOLONG));
    b[3] = 0;
    assert_eq!(cstr(&b, 0, 16), Ok("aaa"));
    assert_eq!(cstr(&b, 3, 4), Ok(""));
    b[1] = 0xff;
    assert_eq!(cstr(&b, 0, 16), Err(EINVAL));

    let mut out = vec![0xeeu8; 8];
    // A name that fills the field leaves no room for the NUL.
    assert_eq!(put_cstr(&mut out, 0, 4, "abcd"), Err(ENAMETOOLONG));
    assert_eq!(out, vec![0xee; 8]);
    put_cstr(&mut out, 2, 4, "abc").unwrap();
    assert_eq!(out, b"\xee\xeeabc\0\xee\xee");

    for (name, want) in [
        (&b"sv\0"[..], Ok("sv")),
        (b"\0", Err(EINVAL)),
        (b".\0", Err(EINVAL)),
        (b"..\0", Err(EINVAL)),
        (b"a/b\0", Err(EINVAL)),
        (b"...\0", Ok("...")),
    ] {
        let mut b = vec![0u8; 8];
        b[..name.len()].copy_from_slice(name);
        assert_eq!(subvol_name(&b, 0, 8), want, "{:?}", name);
    }
}

#[test]
fn sizes_read_as_the_kernels_memparse() {
    assert_eq!(memparse("4096"), Some(4096));
    assert_eq!(memparse("1k"), Some(1 << 10));
    assert_eq!(memparse("3M"), Some(3 << 20));
    assert_eq!(memparse("2g"), Some(2 << 30));
    assert_eq!(memparse("1T"), Some(1 << 40));
    assert_eq!(memparse("1p"), Some(1 << 50));
    assert_eq!(memparse("1e"), Some(1 << 60));
    // Zero, overflow, a bad suffix, no digits, two suffixes.
    for bad in [
        "0",
        "0k",
        "16e",
        "1x",
        "",
        "k",
        "1kb",
        "-1",
        "99999999999999999999",
    ] {
        assert_eq!(memparse(bad), None, "{:?}", bad);
    }
}

#[test]
fn balance_targets_are_btrfs_block_group_bits() {
    let table = [
        (0, Profile::Single),
        (BTRFS_AVAIL_ALLOC_BIT_SINGLE, Profile::Single),
        (BTRFS_BLOCK_GROUP_DUP, Profile::Dup),
        (BTRFS_BLOCK_GROUP_RAID0, Profile::Raid0),
        (BTRFS_BLOCK_GROUP_RAID1, Profile::Raid1),
        (BTRFS_BLOCK_GROUP_RAID10, Profile::Raid10),
        (BTRFS_BLOCK_GROUP_RAID1C3, Profile::Raid1c3),
        (BTRFS_BLOCK_GROUP_RAID1C4, Profile::Raid1c4),
        (BTRFS_BLOCK_GROUP_RAID5, Profile::Raid5),
        (BTRFS_BLOCK_GROUP_RAID6, Profile::Raid6),
    ];
    for (bits, want) in table {
        assert_eq!(profile(bits), Ok(want), "{:#x}", bits);
    }
    assert_eq!(
        profile(BTRFS_BLOCK_GROUP_RAID1 | BTRFS_BLOCK_GROUP_DUP),
        Err(EINVAL)
    );
}

// -- file flags --------------------------------------------------------------

#[test]
fn chattr_and_lsattr_go_through_flags_and_their_permissions() {
    let mut p = proc(16);
    let f = p.file("f", b"x");
    let mut b = [0u8; 8];
    p.rw_call(f, FS_IOC_GETFLAGS, &mut b).unwrap();
    assert_eq!(get32(&b, 0), 0);

    // The 32-bit numbers are the same call.
    put32(&mut b, 0, FS_APPEND_FL);
    p.rw_call(f, FS_IOC32_SETFLAGS, &mut b).unwrap();
    let mut out = [0xffu8; 8];
    p.rw_call(f, FS_IOC32_GETFLAGS, &mut out).unwrap();
    assert_eq!(get32(&out, 0), FS_APPEND_FL);
    // Append-only refuses an overwrite (EPERM in the kernel).
    assert_eq!(p.fs().write(f, 0, b"y"), Err(crate::cow::NOT_PERMITTED));

    put32(&mut b, 0, 0);
    p.rw_call(f, FS_IOC_SETFLAGS, &mut b).unwrap();
    // A stranger may not change flags at all; the owner may change others,
    // but immutable and append need CAP_LINUX_IMMUTABLE.
    p.chown(f, 1000, 0o644);
    put32(&mut b, 0, FS_APPEND_FL);
    p.rw_call(f, FS_IOC_SETFLAGS, &mut b).unwrap();
    let mut user = p.user(1001);
    put32(&mut b, 0, 0);
    assert_eq!(user.rw_call(f, FS_IOC_SETFLAGS, &mut b), Err(EPERM));
    user.euid = 1000;
    assert_eq!(user.rw_call(f, FS_IOC_SETFLAGS, &mut b), Err(EPERM));
    user.caps = 1 << CAP_LINUX_IMMUTABLE;
    user.rw_call(f, FS_IOC_SETFLAGS, &mut b).unwrap();
    user.rw_call(f, FS_IOC_GETFLAGS, &mut out).unwrap();
    assert_eq!(get32(&out, 0), 0);
    // CAP_FOWNER stands in for the owner.
    user.euid = 1001;
    user.caps = (1 << CAP_FOWNER) | (1 << CAP_LINUX_IMMUTABLE);
    put32(&mut b, 0, FS_IMMUTABLE_FL);
    user.rw_call(f, FS_IOC_SETFLAGS, &mut b).unwrap();
    assert_eq!(user.fs().truncate(f, 0), Err(crate::cow::NOT_PERMITTED));

    // Its attributes are as frozen as its bytes.
    let set = XattrRequest::Set {
        name: "user.a",
        value: b"v",
        flags: 0,
    };
    assert_eq!(xattr(&mut user.fs(), f, set, false, 0, true), Err(EPERM));
    user.read_only = true;
    put32(&mut b, 0, 0);
    assert_eq!(user.rw_call(f, FS_IOC_SETFLAGS, &mut b), Err(EROFS));
    // Reading them is fine on a read-only mount.
    user.rw_call(f, FS_IOC_GETFLAGS, &mut out).unwrap();
    assert_eq!(get32(&out, 0), FS_IMMUTABLE_FL);
    assert_eq!(user.rw_call(9999, FS_IOC_GETFLAGS, &mut out), Err(ENOENT));
}

// -- reflinks ----------------------------------------------------------------

#[test]
fn ficlone_shares_the_whole_file_and_tells_the_page_cache() {
    let mut p = proc(32);
    let data = pattern(5 * BS as usize + 100, 1);
    let src = p.file("src", &data);
    let dst = p.file("dst", b"old contents");
    p.fs().sync().unwrap();
    let used = p.fs().fsinfo().bytes_used;
    let fd = p.open(ro(Some(src)));
    let mut b = vec![0u8; 4];
    put32(&mut b, 0, fd as u32);
    p.rw_call(dst, FICLONE, &mut b).unwrap();
    assert_eq!(p.read_all(dst), data);
    p.fs().sync().unwrap();
    // The blocks are shared, not copied: at most metadata grows.
    assert!(p.fs().fsinfo().bytes_used < used + 2 * BS * 4);
    let len = data.len() as u64;
    assert_eq!(
        p.notes(),
        [Note::Flush(src, 0, len), Note::Reload(dst, 0, len)]
    );
}

/// A reflink of a big file lets go of the filesystem between pieces, so
/// that reads of the source are not held up behind all of it (generic/733):
/// the result is the same as one reflink, the tail to the end of the file
/// included. A range that ends past the source still fails whole.
#[test]
fn a_big_reflink_goes_in_pieces_with_a_pause_between() {
    let mut p = proc(96);
    let len = 2 * CLONE_PIECE as usize + 3 * BS as usize + 100;
    let data = pattern(len, 7);
    let src = p.file("src", &data);
    let dst = p.file("dst", b"");
    let fd = p.open(ro(Some(src)));
    let mut b = vec![0u8; 4];
    put32(&mut b, 0, fd as u32);
    p.notes();
    p.rw_call(dst, FICLONE, &mut b).unwrap();
    assert!(p.read_all(dst) == data, "the pieces put it together wrong");
    assert_eq!(
        p.notes(),
        [
            Note::Flush(src, 0, len as u64),
            Note::Pause,
            Note::Pause,
            Note::Reload(dst, 0, len as u64)
        ]
    );
    // Past the end of the source: refused, and nothing of it done.
    let other = p.file("other", b"");
    let mut r = vec![0u8; 32];
    put64(&mut r, 0, fd);
    put64(&mut r, 8, 0);
    put64(&mut r, 16, 3 * CLONE_PIECE);
    put64(&mut r, 24, 0);
    assert!(p.rw_call(other, FICLONERANGE, &mut r).is_err());
    assert!(p.read_all(other).is_empty());
    assert!(!p.notes().contains(&Note::Pause));
}

#[test]
fn ficlonerange_clones_a_range_into_the_middle() {
    let mut p = proc(32);
    let src = p.file("src", &pattern(8 * BS as usize, 3));
    let dst = p.file("dst", &vec![0x11; 8 * BS as usize]);
    let fd = p.open(rw(Some(src)));
    let mut b = vec![0u8; 32];
    put64(&mut b, 0, fd);
    put64(&mut b, 8, 2 * BS);
    put64(&mut b, 16, 3 * BS);
    put64(&mut b, 24, 4 * BS);
    p.rw_call(dst, FICLONERANGE, &mut b).unwrap();
    let got = p.read_all(dst);
    let want_mid = &pattern(8 * BS as usize, 3)[2 * BS as usize..5 * BS as usize];
    assert_eq!(&got[4 * BS as usize..7 * BS as usize], want_mid);
    assert!(got[..4 * BS as usize].iter().all(|&x| x == 0x11));
    assert!(got[7 * BS as usize..].iter().all(|&x| x == 0x11));
    assert_eq!(
        p.notes(),
        [
            Note::Flush(src, 2 * BS, 3 * BS),
            Note::Reload(dst, 4 * BS, 3 * BS)
        ]
    );

    // Within one file, overlapping ranges are refused; disjoint ones work.
    let me = p.open(rw(Some(dst)));
    put64(&mut b, 0, me);
    put64(&mut b, 8, 0);
    put64(&mut b, 16, 2 * BS);
    put64(&mut b, 24, BS);
    assert_eq!(p.rw_call(dst, FICLONERANGE, &mut b), Err(EINVAL));
    put64(&mut b, 24, 6 * BS);
    p.rw_call(dst, FICLONERANGE, &mut b).unwrap();
    let after = p.read_all(dst);
    assert_eq!(
        after[6 * BS as usize..8 * BS as usize],
        got[..2 * BS as usize]
    );
    // A length of 0 means "to the end of the source", which overlaps here.
    put64(&mut b, 16, 0);
    put64(&mut b, 24, BS);
    assert_eq!(p.rw_call(dst, FICLONERANGE, &mut b), Err(EINVAL));
}

#[test]
fn a_reflink_needs_open_files_of_the_right_kind_on_this_filesystem() {
    let mut p = proc(32);
    let src = p.file("src", &pattern(BS as usize, 5));
    let dst = p.file("dst", b"");
    let dir = p.dir(p.root(), "d", 0o755);
    let root = p.root();
    let link = p.fs().symlink(root, "l", b"src").unwrap();
    let readable = p.open(ro(Some(src)));
    let write_only = p.open(Open {
        readable: false,
        ..rw(Some(src))
    });
    let foreign = p.open(rw(None));
    let to_dir = p.open(ro(Some(dir)));
    let to_link = p.open(ro(Some(link)));
    let clone = |p: &mut Proc, this: Open, fd: u64, onto: u64| {
        let mut b = vec![0u8; 4];
        put32(&mut b, 0, fd as u32);
        p.call(onto, this, FICLONE, &mut b)
    };
    // The destination open for writing, not appending; the source readable.
    assert_eq!(clone(&mut p, ro(Some(dst)), readable, dst), Err(EBADF));
    let append = Open {
        append: true,
        ..rw(Some(dst))
    };
    assert_eq!(clone(&mut p, append, readable, dst), Err(EBADF));
    assert_eq!(clone(&mut p, rw(Some(dst)), write_only, dst), Err(EBADF));
    assert_eq!(clone(&mut p, rw(Some(dst)), 99, dst), Err(EBADF));
    // Another filesystem's file: EXDEV, so `cp --reflink=auto` copies.
    assert_eq!(clone(&mut p, rw(Some(dst)), foreign, dst), Err(EXDEV));
    // Directories and other kinds.
    assert_eq!(clone(&mut p, rw(Some(dst)), to_dir, dst), Err(EISDIR));
    assert_eq!(clone(&mut p, rw(Some(dst)), to_link, dst), Err(EINVAL));
    assert_eq!(clone(&mut p, rw(Some(dir)), readable, dir), Err(EISDIR));
    p.read_only = true;
    assert_eq!(clone(&mut p, rw(Some(dst)), readable, dst), Err(EROFS));
    p.read_only = false;
    assert!(p.notes().is_empty(), "nothing flushed for a refused clone");
    assert_eq!(p.read_all(dst), b"");
}

#[test]
fn copy_file_range_reflinks_only_aligned_ranges_on_this_filesystem() {
    let mut p = proc(32);
    let data = pattern(3 * BS as usize + 500, 7);
    let src = p.file("src", &data);
    let dst = p.file("dst", b"");
    let s = ro(Some(src));
    p.this = rw(Some(dst));
    // Whole blocks of a longer request stop short of the source's end only
    // where it is not the end.
    assert_eq!(copy_reflink(&p, &s, 0, dst, 0, 2 * BS + 10), Some(2 * BS));
    assert_eq!(
        p.notes(),
        [Note::Flush(src, 0, 2 * BS), Note::Reload(dst, 0, 2 * BS)]
    );
    // Up to the end of the source, the partial last block goes too.
    assert_eq!(
        copy_reflink(&p, &s, 2 * BS, dst, 2 * BS, u64::MAX),
        Some(BS + 500)
    );
    assert_eq!(p.read_all(dst), data);

    // What a reflink cannot do is left to the caller's copy.
    let foreign = rw(None);
    assert_eq!(copy_reflink(&p, &foreign, 0, dst, 0, BS), None);
    assert_eq!(copy_reflink(&p, &s, 0, dst, 0, 0), None);
    assert_eq!(copy_reflink(&p, &s, 1, dst, 0, BS), None);
    assert_eq!(copy_reflink(&p, &s, 0, dst, 1, BS), None);
    assert_eq!(copy_reflink(&p, &s, 4 * BS, dst, 0, BS), None);
    // Less than a block, not at the end of the source.
    assert_eq!(copy_reflink(&p, &s, 0, dst, 0, 100), None);
    // Onto itself, overlapping.
    p.this = rw(Some(src));
    assert_eq!(copy_reflink(&p, &s, 0, src, BS, 2 * BS), None);
    let dir = p.dir(p.root(), "d", 0o755);
    p.this = rw(Some(dst));
    assert_eq!(copy_reflink(&p, &ro(Some(dir)), 0, dst, 0, BS), None);
    assert_eq!(copy_reflink(&p, &s, 0, dir, 0, BS), None);
    p.this.append = true;
    assert_eq!(copy_reflink(&p, &s, 0, dst, 0, BS), None);
    p.this.append = false;
    p.read_only = true;
    assert_eq!(copy_reflink(&p, &s, 0, dst, 0, BS), None);
    p.read_only = false;
    // A failure in the filesystem is a copy too: past the largest size.
    assert_eq!(copy_reflink(&p, &s, 0, dst, u64::MAX - BS + 1, BS), None);
    assert_eq!(p.read_all(dst), data);
}

#[test]
fn fideduperange_answers_per_destination() {
    let mut p = proc(32);
    let same = pattern(2 * BS as usize, 9);
    let src = p.file("src", &same);
    let twin = p.file("twin", &same);
    let other = p.file("other", &pattern(2 * BS as usize, 10));
    let theirs = p.file("theirs", &same);
    p.chown(theirs, 1000, 0o644);
    let fds = [
        p.open(rw(Some(twin))),
        p.open(rw(Some(other))),
        77,
        p.open(rw(None)),
        // Not open for writing, not the caller's, and the caller not admin:
        // EPERM for this one only (checked as user 1001 below).
        p.open(ro(Some(theirs))),
    ];
    let args = |n: usize| {
        let mut b = vec![0u8; 24 + 32 * n];
        put64(&mut b, 0, 0);
        put64(&mut b, 8, 2 * BS);
        b[16..18].copy_from_slice(&(n as u16).to_le_bytes());
        for (i, fd) in fds.iter().take(n).enumerate() {
            put64(&mut b, 24 + 32 * i, *fd);
            put64(&mut b, 24 + 32 * i + 16, 0xdead);
        }
        b
    };
    let status = |b: &[u8], i: usize| {
        (
            get32(b, 24 + 32 * i + 24) as i32,
            get64(b, 24 + 32 * i + 16),
        )
    };
    let mut b = args(4);
    p.call(src, ro(Some(src)), FIDEDUPERANGE, &mut b).unwrap();
    assert_eq!(status(&b, 0), (FILE_DEDUPE_RANGE_SAME, 2 * BS));
    assert_eq!(status(&b, 1), (FILE_DEDUPE_RANGE_DIFFERS, 0));
    assert_eq!(status(&b, 2), (-EBADF, 0));
    assert_eq!(status(&b, 3), (-EXDEV, 0));
    assert!(p.notes().contains(&Note::Reload(twin, 0, 2 * BS)));

    let mut user = p.user(1001);
    let mut b = args(5);
    user.call(src, ro(Some(src)), FIDEDUPERANGE, &mut b)
        .unwrap();
    assert_eq!(status(&b, 4), (-EPERM, 0));
    // A file of the caller's own needs no write access.
    user.euid = 1000;
    let mut b = args(5);
    user.call(src, ro(Some(src)), FIDEDUPERANGE, &mut b)
        .unwrap();
    assert_eq!(status(&b, 4), (FILE_DEDUPE_RANGE_SAME, 2 * BS));

    // The whole call fails on bad arguments or a source not readable.
    let mut p = user;
    p.caps = ALL_CAPS;
    let mut b = args(1);
    b[18] = 1;
    assert_eq!(
        p.call(src, ro(Some(src)), FIDEDUPERANGE, &mut b),
        Err(EINVAL)
    );
    let mut b = args(1);
    b[20] = 1;
    assert_eq!(
        p.call(src, ro(Some(src)), FIDEDUPERANGE, &mut b),
        Err(EINVAL)
    );
    let mut b = args(2);
    b.truncate(24 + 32);
    assert_eq!(
        p.call(src, ro(Some(src)), FIDEDUPERANGE, &mut b),
        Err(EINVAL)
    );
    let mut b = args(1);
    put32(&mut b, 24 + 28, 1);
    assert_eq!(
        p.call(src, ro(Some(src)), FIDEDUPERANGE, &mut b),
        Err(EINVAL)
    );
    let mut b = args(1);
    let wo = Open {
        readable: false,
        ..rw(Some(src))
    };
    assert_eq!(p.call(src, wo, FIDEDUPERANGE, &mut b), Err(EBADF));
    let dir = p.root();
    let mut b = args(1);
    assert_eq!(
        p.call(dir, ro(Some(dir)), FIDEDUPERANGE, &mut b),
        Err(EISDIR)
    );
    p.read_only = true;
    let mut b = args(1);
    assert_eq!(
        p.call(src, ro(Some(src)), FIDEDUPERANGE, &mut b),
        Err(EROFS)
    );
}

// -- fiemap and seek ---------------------------------------------------------

#[test]
fn fiemap_maps_the_data_or_counts_it() {
    let mut p = proc(32);
    let f = p.file("f", b"");
    p.fs().write(f, 0, &pattern(2 * BS as usize, 1)).unwrap();
    p.fs().write(f, 8 * BS, &pattern(BS as usize, 2)).unwrap();
    // FIEMAP_FLAG_SYNC commits first, so the extents have their places.
    let mut b = fiemap_args(0, u64::MAX, FIEMAP_FLAG_SYNC, 8);
    assert_eq!(p.rw_call(f, FS_IOC_FIEMAP, &mut b), Ok(0));
    let ext = extents(&b);
    assert_eq!(ext.len(), 2, "{:?}", ext);
    assert_eq!((ext[0].0, ext[0].1), (0, 2 * BS));
    assert_eq!((ext[1].0, ext[1].1), (8 * BS, BS));
    assert_ne!(ext[1].2 & 1, 0, "FIEMAP_EXTENT_LAST on the last one");
    assert!(p.notes().contains(&Note::Flush(f, 0, 9 * BS)));

    // No room: only the count goes back.
    let mut b = fiemap_args(0, u64::MAX, 0, 0);
    p.rw_call(f, FS_IOC_FIEMAP, &mut b).unwrap();
    assert_eq!(get32(&b, 20), 2);
    // Room for one: one.
    let mut b = fiemap_args(0, u64::MAX, 0, 1);
    p.rw_call(f, FS_IOC_FIEMAP, &mut b).unwrap();
    assert_eq!(extents(&b).len(), 1);
    // A range past the first extent.
    let mut b = fiemap_args(4 * BS, u64::MAX, 0, 8);
    p.rw_call(f, FS_IOC_FIEMAP, &mut b).unwrap();
    assert_eq!(
        extents(&b).iter().map(|e| e.0).collect::<Vec<_>>(),
        [8 * BS]
    );
    // A directory has nothing to map.
    let root = p.root();
    let mut b = fiemap_args(0, u64::MAX, 0, 8);
    p.rw_call(root, FS_IOC_FIEMAP, &mut b).unwrap();
    assert_eq!(get32(&b, 20), 0);
}

#[test]
fn fiemap_refuses_unknown_flags_and_an_empty_range() {
    let mut p = proc(16);
    let f = p.file("f", b"data");
    // EBADR, with the flags it did not understand written back.
    let mut b = fiemap_args(0, u64::MAX, FIEMAP_FLAG_SYNC | 0x40, 4);
    assert_eq!(p.rw_call(f, FS_IOC_FIEMAP, &mut b), Err(EBADR));
    assert_eq!(get32(&b, 16), 0x40);
    assert_eq!(get32(&b, 20), 0);
    let mut b = fiemap_args(0, 0, 0, 4);
    assert_eq!(p.rw_call(f, FS_IOC_FIEMAP, &mut b), Err(EINVAL));
    // A file that is not there.
    let mut b = fiemap_args(0, u64::MAX, 0, 4);
    assert_eq!(p.rw_call(9999, FS_IOC_FIEMAP, &mut b), Err(ENOENT));
    assert!(p.notes().is_empty());
}

#[test]
fn seek_data_and_seek_hole_follow_the_extents() {
    let p = proc(32);
    let f = p.file("f", b"");
    p.fs().write(f, 4 * BS, &pattern(BS as usize, 1)).unwrap();
    p.fs().truncate(f, 10 * BS).unwrap();
    let mut fs = p.fs();
    assert_eq!(seek(&mut fs, f, SEEK_DATA, 0), Ok(4 * BS));
    assert_eq!(
        seek(&mut fs, f, SEEK_DATA, 4 * BS as i64 + 7),
        Ok(4 * BS + 7)
    );
    assert_eq!(seek(&mut fs, f, SEEK_HOLE, 0), Ok(0));
    assert_eq!(seek(&mut fs, f, SEEK_HOLE, 4 * BS as i64), Ok(5 * BS));
    // No data after the last extent; the end is a hole.
    assert_eq!(seek(&mut fs, f, SEEK_DATA, 6 * BS as i64), Err(ENXIO));
    assert_eq!(seek(&mut fs, f, SEEK_HOLE, 6 * BS as i64), Ok(6 * BS));
    // At or past the end, or negative.
    assert_eq!(seek(&mut fs, f, SEEK_HOLE, 10 * BS as i64), Err(ENXIO));
    assert_eq!(seek(&mut fs, f, SEEK_DATA, -1), Err(ENXIO));
    let root = fs.root_ino();
    assert_eq!(seek(&mut fs, root, SEEK_DATA, 0), Err(EISDIR));
    let l = fs.symlink(root, "l", b"f").unwrap();
    assert_eq!(seek(&mut fs, l, SEEK_DATA, 0), Err(EINVAL));
    assert_eq!(seek(&mut fs, 9999, SEEK_DATA, 0), Err(ENOENT));
}

// -- subvolumes --------------------------------------------------------------

#[test]
fn subvolumes_are_made_snapshotted_and_deleted() {
    let mut p = proc(32);
    let root = p.root();
    let mut b = vol_args(0, b"one");
    p.rw_call(root, BTRFS_IOC_SUBVOL_CREATE, &mut b).unwrap();
    let mut b = vol_args_v2(0, BTRFS_SUBVOL_QGROUP_INHERIT, b"two");
    p.rw_call(root, BTRFS_IOC_SUBVOL_CREATE_V2, &mut b).unwrap();
    assert_eq!(p.notes(), [Note::DirChanged(root), Note::DirChanged(root)]);
    assert!(p.has_subvol("one") && p.has_subvol("two"));
    let one = p.subvol("one").id;
    let one_root = p.fs().lookup(root, "one").unwrap();
    assert_eq!(split(one_root), (one, FIRST_INO));
    let f = p
        .fs()
        .create(one_root, "f", FileKind::Regular, 0o644, 0)
        .unwrap();
    p.fs().write(f, 0, b"in one").unwrap();

    // Snapshots of `one`: writable with v1, read-only with v2's flag.
    let fd = p.open(ro(Some(one_root)));
    let mut b = vol_args(fd, b"snap");
    p.rw_call(root, BTRFS_IOC_SNAP_CREATE, &mut b).unwrap();
    let mut b = vol_args_v2(fd, BTRFS_SUBVOL_RDONLY, b"frozen");
    p.rw_call(root, BTRFS_IOC_SNAP_CREATE_V2, &mut b).unwrap();
    let (snap, frozen) = (p.subvol("snap"), p.subvol("frozen"));
    assert_eq!((snap.snapshot_of, snap.read_only), (one, false));
    assert_eq!((frozen.snapshot_of, frozen.read_only), (one, true));
    let frozen_root = p.fs().lookup(root, "frozen").unwrap();
    let mut info = vec![0u8; 0x1f8];
    p.rw_call(frozen_root, BTRFS_IOC_GET_SUBVOL_INFO, &mut info)
        .unwrap();
    assert_eq!(get64(&info, 288), BTRFS_SUBVOL_RDONLY);
    let ff = p.fs().lookup(frozen_root, "f").unwrap();
    assert_eq!(p.read_all(ff), b"in one");
    assert_eq!(p.fs().write(ff, 0, b"x"), Err(Error::ReadOnly));

    // Deleting needs CAP_SYS_ADMIN, then removes the name.
    let mut b = vol_args(0, b"snap");
    let mut user = p.user(0);
    assert_eq!(
        user.rw_call(root, BTRFS_IOC_SNAP_DESTROY, &mut b),
        Err(EPERM)
    );
    let mut p = user;
    p.caps = ALL_CAPS;
    p.rw_call(root, BTRFS_IOC_SNAP_DESTROY, &mut b).unwrap();
    let mut b = vol_args_v2(0, 0, b"two");
    p.rw_call(root, BTRFS_IOC_SNAP_DESTROY_V2, &mut b).unwrap();
    assert!(!p.has_subvol("snap") && !p.has_subvol("two"));
    assert_eq!(p.fs().lookup(root, "snap"), Err(Error::NotFound));
    let mut b = vol_args(0, b"snap");
    assert_eq!(p.rw_call(root, BTRFS_IOC_SNAP_DESTROY, &mut b), Err(ENOENT));
    // By id is not supported.
    let mut b = vol_args_v2(0, BTRFS_SUBVOL_SPEC_BY_ID, b"one");
    assert_eq!(
        p.rw_call(root, BTRFS_IOC_SNAP_DESTROY_V2, &mut b),
        Err(EOPNOTSUPP)
    );
    assert!(p.has_subvol("one"));
}

#[test]
fn subvolume_arguments_and_permissions_are_checked_in_btrfs_order() {
    let mut p = proc(32);
    let root = p.root();
    // Flags v2 does not know.
    let mut b = vol_args_v2(0, 1 << 7, b"x");
    assert_eq!(
        p.rw_call(root, BTRFS_IOC_SUBVOL_CREATE_V2, &mut b),
        Err(EOPNOTSUPP)
    );
    let mut b = vol_args_v2(0, 1 << 7, b"x");
    assert_eq!(
        p.rw_call(root, BTRFS_IOC_SNAP_CREATE_V2, &mut b),
        Err(EOPNOTSUPP)
    );
    // Names that are not one component, or have no terminator.
    for name in [&b"."[..], b"..", b"a/b", b""] {
        let mut b = vol_args(0, name);
        assert_eq!(
            p.rw_call(root, BTRFS_IOC_SUBVOL_CREATE, &mut b),
            Err(EINVAL)
        );
    }
    let mut b = vol_args(0, &[b'n'; 4088]);
    assert_eq!(
        p.rw_call(root, BTRFS_IOC_SUBVOL_CREATE, &mut b),
        Err(ENAMETOOLONG)
    );
    let mut b = vol_args(0, b"\xff\xfe");
    assert_eq!(
        p.rw_call(root, BTRFS_IOC_SUBVOL_CREATE, &mut b),
        Err(EINVAL)
    );
    // The name is judged before the mount: EINVAL, not EROFS.
    p.read_only = true;
    let mut b = vol_args(0, b"..");
    assert_eq!(
        p.rw_call(root, BTRFS_IOC_SUBVOL_CREATE, &mut b),
        Err(EINVAL)
    );
    let mut b = vol_args(0, b"ok");
    assert_eq!(p.rw_call(root, BTRFS_IOC_SUBVOL_CREATE, &mut b), Err(EROFS));
    p.read_only = false;

    // The directory: a directory, with write and search permission.
    let f = p.file("f", b"");
    let mut b = vol_args(0, b"sv");
    assert_eq!(p.rw_call(f, BTRFS_IOC_SUBVOL_CREATE, &mut b), Err(ENOTDIR));
    let mine = p.dir(root, "mine", 0o700);
    let open = p.dir(root, "open", 0o777);
    let shut = p.dir(root, "shut", 0o755);
    let half = p.dir(root, "half", 0o500);
    for d in [mine, half] {
        p.chown(d, 1000, if d == mine { 0o700 } else { 0o500 });
    }
    let mut user = p.user(1000);
    let mut b = vol_args(0, b"sv");
    user.rw_call(mine, BTRFS_IOC_SUBVOL_CREATE, &mut b).unwrap();
    user.rw_call(open, BTRFS_IOC_SUBVOL_CREATE, &mut b).unwrap();
    assert_eq!(
        user.rw_call(shut, BTRFS_IOC_SUBVOL_CREATE, &mut b),
        Err(EACCES)
    );
    assert_eq!(
        user.rw_call(half, BTRFS_IOC_SUBVOL_CREATE, &mut b),
        Err(EACCES)
    );
    assert_eq!(
        user.rw_call(mine, BTRFS_IOC_SUBVOL_CREATE, &mut b),
        Err(EEXIST)
    );

    // Snapshots: the source fd must exist and be on this filesystem.
    let mut b = vol_args(42, b"s");
    assert_eq!(
        user.rw_call(mine, BTRFS_IOC_SNAP_CREATE, &mut b),
        Err(EBADF)
    );
    let foreign = user.open(ro(None));
    let mut b = vol_args(foreign, b"s");
    assert_eq!(
        user.rw_call(mine, BTRFS_IOC_SNAP_CREATE, &mut b),
        Err(EXDEV)
    );
    let src = user.open(ro(Some(root)));
    let mut b = vol_args(src, b"s");
    assert_eq!(
        user.rw_call(shut, BTRFS_IOC_SNAP_CREATE, &mut b),
        Err(EACCES)
    );
    user.read_only = true;
    assert_eq!(
        user.rw_call(mine, BTRFS_IOC_SNAP_CREATE, &mut b),
        Err(EROFS)
    );
    user.read_only = false;
    user.rw_call(mine, BTRFS_IOC_SNAP_CREATE, &mut b).unwrap();
    // Deleting on a read-only mount.
    user.caps = ALL_CAPS;
    user.read_only = true;
    let mut b = vol_args(0, b"sv");
    assert_eq!(
        user.rw_call(mine, BTRFS_IOC_SNAP_DESTROY, &mut b),
        Err(EROFS)
    );
}

#[test]
fn subvolume_flags_default_and_info() {
    let mut p = proc(32);
    let root = p.root();
    let mut b = vol_args(0, b"sv");
    p.rw_call(root, BTRFS_IOC_SUBVOL_CREATE, &mut b).unwrap();
    let sv_root = p.fs().lookup(root, "sv").unwrap();
    let sv = split(sv_root).0;
    let d = p.dir(sv_root, "d", 0o755);
    let e = p.dir(d, "e", 0o755);

    let mut f = [0xffu8; 8];
    p.rw_call(sv_root, BTRFS_IOC_SUBVOL_GETFLAGS, &mut f)
        .unwrap();
    assert_eq!(get64(&f, 0), 0);
    // The top-level subvolume is never read-only.
    p.rw_call(root, BTRFS_IOC_SUBVOL_GETFLAGS, &mut f).unwrap();
    assert_eq!(get64(&f, 0), 0);
    // Only on a subvolume's root directory.
    assert_eq!(p.rw_call(d, BTRFS_IOC_SUBVOL_GETFLAGS, &mut f), Err(EINVAL));

    put64(&mut f, 0, BTRFS_SUBVOL_RDONLY);
    p.rw_call(sv_root, BTRFS_IOC_SUBVOL_SETFLAGS, &mut f)
        .unwrap();
    assert!(p.subvol("sv").read_only);
    let mut g = [0u8; 8];
    p.rw_call(sv_root, BTRFS_IOC_SUBVOL_GETFLAGS, &mut g)
        .unwrap();
    assert_eq!(get64(&g, 0), BTRFS_SUBVOL_RDONLY);
    put64(&mut f, 0, 1);
    assert_eq!(
        p.rw_call(sv_root, BTRFS_IOC_SUBVOL_SETFLAGS, &mut f),
        Err(EOPNOTSUPP)
    );
    put64(&mut f, 0, 0);
    assert_eq!(p.rw_call(d, BTRFS_IOC_SUBVOL_SETFLAGS, &mut f), Err(EINVAL));
    let mut user = p.user(1000);
    assert_eq!(
        user.rw_call(sv_root, BTRFS_IOC_SUBVOL_SETFLAGS, &mut f),
        Err(EPERM)
    );
    let mut p = user;
    p.caps = ALL_CAPS;
    p.read_only = true;
    assert_eq!(
        p.rw_call(sv_root, BTRFS_IOC_SUBVOL_SETFLAGS, &mut f),
        Err(EROFS)
    );
    p.read_only = false;
    p.rw_call(sv_root, BTRFS_IOC_SUBVOL_SETFLAGS, &mut f)
        .unwrap();
    assert!(!p.subvol("sv").read_only);

    // GET_SUBVOL_INFO from any file in it.
    let mut info = vec![0xeeu8; 0x1f8];
    p.rw_call(e, BTRFS_IOC_GET_SUBVOL_INFO, &mut info).unwrap();
    assert_eq!(get64(&info, 0), sv);
    assert_eq!(cstr(&info, 8, 256), Ok("sv"));
    assert_eq!(get64(&info, 264), FS_TREE);
    assert_eq!(get64(&info, 272), split(root).1);
    assert_eq!(get64(&info, 280), p.fs().generation());
    assert_eq!(get64(&info, 288), 0);
    assert_ne!(info[296..312], [0; 16], "a subvolume has a uuid");
    assert_eq!(info[312..328], [0; 16], "and no parent");
    assert_eq!(get64(&info, 392), clock().0);
    assert_eq!(info[404..], vec![0; 0x1f8 - 404]);
    // The top level has no directory above it.
    p.rw_call(root, BTRFS_IOC_GET_SUBVOL_INFO, &mut info)
        .unwrap();
    assert_eq!((get64(&info, 0), get64(&info, 272)), (FS_TREE, 0));

    // INO_LOOKUP: the path of a directory inside its subvolume.
    let mut l = vec![0u8; 4096];
    put64(&mut l, 8, split(e).1);
    p.rw_call(e, BTRFS_IOC_INO_LOOKUP, &mut l).unwrap();
    assert_eq!((get64(&l, 0), cstr(&l, 16, 4080)), (sv, Ok("d/e/")));
    // Explicit tree, and the subvolume root itself (an empty path), which
    // anyone may ask.
    let mut l = vec![0u8; 4096];
    put64(&mut l, 0, sv);
    put64(&mut l, 8, FIRST_INO);
    let mut user = p.user(1000);
    user.rw_call(root, BTRFS_IOC_INO_LOOKUP, &mut l).unwrap();
    assert_eq!((get64(&l, 0), cstr(&l, 16, 4080)), (sv, Ok("")));
    put64(&mut l, 8, split(d).1);
    assert_eq!(user.rw_call(root, BTRFS_IOC_INO_LOOKUP, &mut l), Err(EPERM));
    let mut p = user;
    p.caps = ALL_CAPS;
    put64(&mut l, 8, 4242);
    assert_eq!(p.rw_call(root, BTRFS_IOC_INO_LOOKUP, &mut l), Err(ENOENT));

    // DEFAULT_SUBVOL: admin only; 0 is the top level.
    let mut a = [0u8; 8];
    put64(&mut a, 0, sv);
    let mut user = p.user(0);
    assert_eq!(
        user.rw_call(root, BTRFS_IOC_DEFAULT_SUBVOL, &mut a),
        Err(EPERM)
    );
    let mut p = user;
    p.caps = ALL_CAPS;
    p.rw_call(root, BTRFS_IOC_DEFAULT_SUBVOL, &mut a).unwrap();
    put64(&mut a, 0, 0);
    p.rw_call(root, BTRFS_IOC_DEFAULT_SUBVOL, &mut a).unwrap();
    put64(&mut a, 0, 999);
    assert_eq!(
        p.rw_call(root, BTRFS_IOC_DEFAULT_SUBVOL, &mut a),
        Err(ENOENT)
    );
    p.read_only = true;
    assert_eq!(
        p.rw_call(root, BTRFS_IOC_DEFAULT_SUBVOL, &mut a),
        Err(EROFS)
    );
}

#[test]
fn a_subvolume_named_past_the_info_field_does_not_fit() {
    let mut p = proc(32);
    let root = p.root();
    let name = "n".repeat(255);
    let mut b = vol_args(0, name.as_bytes());
    p.rw_call(root, BTRFS_IOC_SUBVOL_CREATE, &mut b).unwrap();
    let sv_root = p.fs().lookup(root, &name).unwrap();
    let mut info = vec![0u8; 0x1f8];
    p.rw_call(sv_root, BTRFS_IOC_GET_SUBVOL_INFO, &mut info)
        .unwrap();
    assert_eq!(cstr(&info, 8, 256), Ok(name.as_str()));
    // A subvolume that is gone.
    assert_eq!(
        p.rw_call(handle(77, FIRST_INO), BTRFS_IOC_GET_SUBVOL_INFO, &mut info),
        Err(ENOENT)
    );
}

// -- whole filesystem --------------------------------------------------------

#[test]
fn sync_fs_info_dev_info_and_features() {
    let mut p = proc(32);
    let root = p.root();
    let f = p.file("f", b"dirty");
    let before = p.fs().generation();
    p.rw_call(root, BTRFS_IOC_SYNC, &mut []).unwrap();
    let synced = p.fs().generation();
    assert!(synced > before);
    p.fs().write(f, 0, b"again").unwrap();
    p.rw_call(root, BTRFS_IOC_WAIT_SYNC, &mut [0; 8]).unwrap();
    p.fs().write(f, 0, b"third").unwrap();
    let mut g = [0u8; 8];
    p.rw_call(root, BTRFS_IOC_START_SYNC, &mut g).unwrap();
    assert_eq!(get64(&g, 0), p.fs().generation());
    assert!(get64(&g, 0) > synced);

    let uuid = p.fs().uuid();
    let mut info = vec![0xeeu8; 1024];
    put64(&mut info, 48, !0);
    p.rw_call(root, BTRFS_IOC_FS_INFO, &mut info).unwrap();
    assert_eq!((get64(&info, 0), get64(&info, 8)), (1, 1));
    assert_eq!(info[16..32], uuid);
    assert_eq!(
        (get32(&info, 32), get32(&info, 36), get32(&info, 40)),
        (4096, 4096, 4096)
    );
    let all = BTRFS_FS_INFO_FLAG_CSUM_INFO
        | BTRFS_FS_INFO_FLAG_GENERATION
        | BTRFS_FS_INFO_FLAG_METADATA_UUID;
    assert_eq!(get64(&info, 48), all);
    assert_eq!((get16(&info, 44), get16(&info, 46)), (0, 4));
    assert_eq!(get64(&info, 56), p.fs().generation());
    assert_eq!(info[64..80], uuid);
    assert!(info[80..].iter().all(|&b| b == 0));
    // Without the flags none of the optional fields.
    let mut info = vec![0xeeu8; 1024];
    put64(&mut info, 48, 0);
    p.rw_call(root, BTRFS_IOC_FS_INFO, &mut info).unwrap();
    assert!(info[44..].iter().all(|&b| b == 0));

    let me = p.fs().devices()[0];
    let mut dev = vec![0xeeu8; 4096];
    put64(&mut dev, 0, 1);
    p.rw_call(root, BTRFS_IOC_DEV_INFO, &mut dev).unwrap();
    assert_eq!(get64(&dev, 0), 1);
    assert_eq!(get64(&dev, 24), me.allocated_bytes);
    assert_eq!(get64(&dev, 32), me.size_bytes);
    assert_eq!(dev[40..56], uuid);
    put64(&mut dev, 0, 2);
    assert_eq!(p.rw_call(root, BTRFS_IOC_DEV_INFO, &mut dev), Err(ENODEV));

    let mut feat = [0xeeu8; 24];
    p.rw_call(root, BTRFS_IOC_GET_FEATURES, &mut feat).unwrap();
    assert_eq!(feat, [0; 24]);
}

#[test]
fn scrub_runs_on_the_first_device_and_needs_cap_sys_admin() {
    let (disk, mut p) = mounted(32);
    let root = p.root();
    let f = p.file("f", &pattern(4 * BS as usize, 1));
    p.fs().sync().unwrap();
    let mut b = vec![0xeeu8; 1024];
    put64(&mut b, 0, 1);
    p.rw_call(root, BTRFS_IOC_SCRUB, &mut b).unwrap();
    assert_eq!(get64(&b, 32), 4);
    assert!(get64(&b, 40) > 0);
    assert_eq!(get64(&b, 48), 4 * BS);
    assert_eq!(get64(&b, 56), get64(&b, 40) * BS);
    assert_eq!((get64(&b, 72), get64(&b, 80), get64(&b, 120)), (0, 0, 0));

    // Rot in the file's data is counted.
    let phys = p.fs().fiemap(f, 0, BS).unwrap()[0].physical;
    disk.poke(phys as usize + 9, 0x40);
    p.fs().drop_caches();
    put64(&mut b, 0, 1);
    p.rw_call(root, BTRFS_IOC_SCRUB, &mut b).unwrap();
    assert_eq!((get64(&b, 72), get64(&b, 120)), (1, 1));

    put64(&mut b, 0, 2);
    assert_eq!(p.rw_call(root, BTRFS_IOC_SCRUB, &mut b), Err(ENODEV));
    let mut user = p.user(0);
    put64(&mut b, 0, 1);
    assert_eq!(user.rw_call(root, BTRFS_IOC_SCRUB, &mut b), Err(EPERM));
    // Nothing runs in the background to cancel or ask about.
    assert_eq!(
        user.rw_call(root, BTRFS_IOC_SCRUB_CANCEL, &mut []),
        Err(ENOTCONN)
    );
    assert_eq!(
        user.rw_call(root, BTRFS_IOC_SCRUB_PROGRESS, &mut b),
        Err(ENOTCONN)
    );
}

#[test]
fn quotas_are_switched_rescanned_and_limited() {
    let mut p = proc(32);
    let root = p.root();
    let mut q = vec![0u8; 16];
    put64(&mut q, 0, 1);
    put64(&mut q, 8, 0xdead);
    p.rw_call(root, BTRFS_IOC_QUOTA_CTL, &mut q).unwrap();
    assert_eq!(get64(&q, 8), 0);
    let mut r = vec![0u8; 64];
    p.rw_call(root, BTRFS_IOC_QUOTA_RESCAN, &mut r).unwrap();
    put64(&mut r, 0, 1);
    assert_eq!(p.rw_call(root, BTRFS_IOC_QUOTA_RESCAN, &mut r), Err(EINVAL));
    let mut s = vec![0xeeu8; 64];
    p.rw_call(root, BTRFS_IOC_QUOTA_RESCAN_STATUS, &mut s)
        .unwrap();
    assert_eq!(s, vec![0; 64], "no rescan is running");
    p.rw_call(root, BTRFS_IOC_QUOTA_RESCAN_WAIT, &mut [])
        .unwrap();

    // A limit on this subvolume (id 0), then writes past it fail.
    let mut l = vec![0u8; 48];
    put64(&mut l, 8, BTRFS_QGROUP_LIMIT_MAX_RFER);
    put64(&mut l, 16, 64 * 1024);
    p.rw_call(root, BTRFS_IOC_QGROUP_LIMIT, &mut l).unwrap();
    let f = p.file("f", b"");
    assert_eq!(
        p.fs().write(f, 0, &vec![1; 256 * 1024]),
        Err(Error::NoSpace)
    );
    // No flags: nothing changes. u64::MAX lifts it.
    put64(&mut l, 8, 0);
    p.rw_call(root, BTRFS_IOC_QGROUP_LIMIT, &mut l).unwrap();
    assert_eq!(
        p.fs().write(f, 0, &vec![1; 256 * 1024]),
        Err(Error::NoSpace)
    );
    put64(&mut l, 0, FS_TREE);
    put64(&mut l, 8, BTRFS_QGROUP_LIMIT_MAX_RFER);
    put64(&mut l, 16, u64::MAX);
    p.rw_call(root, BTRFS_IOC_QGROUP_LIMIT, &mut l).unwrap();
    assert_eq!(p.fs().write(f, 0, &vec![1; 256 * 1024]), Ok(256 * 1024));
    // Higher-level qgroups and other limits are not supported.
    put64(&mut l, 0, 1 << 48 | 5);
    assert_eq!(
        p.rw_call(root, BTRFS_IOC_QGROUP_LIMIT, &mut l),
        Err(EOPNOTSUPP)
    );
    put64(&mut l, 0, 0);
    put64(&mut l, 8, 1 << 1);
    assert_eq!(
        p.rw_call(root, BTRFS_IOC_QGROUP_LIMIT, &mut l),
        Err(EOPNOTSUPP)
    );

    put64(&mut q, 0, 2);
    p.rw_call(root, BTRFS_IOC_QUOTA_CTL, &mut q).unwrap();
    put64(&mut q, 0, 3);
    assert_eq!(p.rw_call(root, BTRFS_IOC_QUOTA_CTL, &mut q), Err(EINVAL));
    // ENABLE_SIMPLE_QUOTA is an enable.
    put64(&mut q, 0, 4);
    p.rw_call(root, BTRFS_IOC_QUOTA_CTL, &mut q).unwrap();

    let mut user = p.user(0);
    for (cmd, len) in [
        (BTRFS_IOC_QUOTA_CTL, 16),
        (BTRFS_IOC_QUOTA_RESCAN, 64),
        (BTRFS_IOC_QUOTA_RESCAN_STATUS, 64),
        (BTRFS_IOC_QGROUP_LIMIT, 48),
    ] {
        let mut b = vec![0u8; len];
        assert_eq!(user.rw_call(root, cmd, &mut b), Err(EPERM), "{:#x}", cmd);
    }
    let mut p = user;
    p.caps = ALL_CAPS;
    p.read_only = true;
    for (cmd, len) in [
        (BTRFS_IOC_QUOTA_CTL, 16),
        (BTRFS_IOC_QUOTA_RESCAN, 64),
        (BTRFS_IOC_QGROUP_LIMIT, 48),
    ] {
        let mut b = vec![0u8; len];
        assert_eq!(p.rw_call(root, cmd, &mut b), Err(EROFS), "{:#x}", cmd);
    }
}

// -- defrag and resize -------------------------------------------------------

/// A file written a block at a time in an order that leaves its extents
/// scattered.
fn fragmented(p: &Proc, name: &str, blocks: u64) -> u64 {
    let f = p.file(name, b"");
    let other = p.file(&format!("{}-other", name), b"");
    for i in 0..blocks {
        p.fs()
            .write(f, i * BS, &pattern(BS as usize, i as u8))
            .unwrap();
        p.fs()
            .write(other, i * BS, &[i as u8; BS as usize])
            .unwrap();
        p.fs().sync().unwrap();
    }
    f
}

#[test]
fn defrag_makes_a_file_one_extent_and_keeps_its_bytes() {
    let mut p = proc(32);
    let f = fragmented(&p, "f", 6);
    let before = p.read_all(f);
    assert!(p.fs().fiemap(f, 0, u64::MAX).unwrap().len() > 1);
    p.rw_call(f, BTRFS_IOC_DEFRAG, &mut []).unwrap();
    p.fs().sync().unwrap();
    assert_eq!(p.fs().fiemap(f, 0, u64::MAX).unwrap().len(), 1);
    assert_eq!(p.read_all(f), before);
    assert_eq!(p.notes(), [Note::Flush(f, 0, 6 * BS)]);
}

#[test]
fn defrag_range_honours_its_range_compression_and_sync() {
    let mut p = proc(32);
    let f = fragmented(&p, "f", 8);
    let before = p.read_all(f);
    let gen = p.fs().generation();
    let mut r = vec![0u8; 48];
    put64(&mut r, 0, 0);
    put64(&mut r, 8, 0);
    put64(
        &mut r,
        16,
        BTRFS_DEFRAG_RANGE_COMPRESS | BTRFS_DEFRAG_RANGE_START_IO,
    );
    put32(&mut r, 28, 3);
    p.rw_call(f, BTRFS_IOC_DEFRAG_RANGE, &mut r).unwrap();
    // START_IO committed it.
    assert!(p.fs().generation() > gen);
    let size = p.fs().compsize(f).unwrap();
    assert!(size.disk_bytes < size.uncompressed_bytes, "{:?}", size);
    assert_eq!(p.read_all(f), before);
    for (algo, n) in [(0, "default"), (1, "zlib"), (2, "lz4")] {
        let g = fragmented(&p, n, 3);
        put32(&mut r, 28, algo);
        p.rw_call(g, BTRFS_IOC_DEFRAG_RANGE, &mut r).unwrap();
        assert_eq!(p.fs().fiemap(g, 0, u64::MAX).unwrap().len(), 1, "{}", n);
    }
    put32(&mut r, 28, 4);
    assert_eq!(p.rw_call(f, BTRFS_IOC_DEFRAG_RANGE, &mut r), Err(EINVAL));
    put64(&mut r, 16, 1 << 2);
    assert_eq!(
        p.rw_call(f, BTRFS_IOC_DEFRAG_RANGE, &mut r),
        Err(EOPNOTSUPP)
    );

    // A range: only the blocks in it move.
    let g = fragmented(&p, "g", 8);
    let mut r = vec![0u8; 48];
    put64(&mut r, 0, 4 * BS);
    put64(&mut r, 8, 4 * BS);
    p.rw_call(g, BTRFS_IOC_DEFRAG_RANGE, &mut r).unwrap();
    p.fs().sync().unwrap();
    let map = p.fs().fiemap(g, 0, u64::MAX).unwrap();
    assert_eq!(
        map.iter().filter(|m| m.logical >= 4 * BS).count(),
        1,
        "{:?}",
        map
    );
    assert!(
        map.iter().filter(|m| m.logical < 4 * BS).count() > 1,
        "{:?}",
        map
    );
}

#[test]
fn defrag_refuses_strangers_and_other_kinds() {
    let mut p = proc(32);
    let root = p.root();
    let f = p.file("f", &pattern(BS as usize, 1));
    p.chown(f, 1000, 0o644);
    let l = p.fs().symlink(root, "l", b"f").unwrap();
    assert_eq!(p.rw_call(l, BTRFS_IOC_DEFRAG, &mut []), Err(EINVAL));
    // A directory: nothing to do, but only for CAP_SYS_ADMIN.
    p.rw_call(root, BTRFS_IOC_DEFRAG, &mut []).unwrap();
    let mut user = p.user(1001);
    assert_eq!(user.rw_call(root, BTRFS_IOC_DEFRAG, &mut []), Err(EPERM));
    // A file open for writing is enough; else the owner's.
    user.rw_call(f, BTRFS_IOC_DEFRAG, &mut []).unwrap();
    assert_eq!(
        user.call(f, ro(Some(f)), BTRFS_IOC_DEFRAG, &mut []),
        Err(EPERM)
    );
    user.euid = 1000;
    user.call(f, ro(Some(f)), BTRFS_IOC_DEFRAG, &mut [])
        .unwrap();
    user.read_only = true;
    assert_eq!(user.rw_call(f, BTRFS_IOC_DEFRAG, &mut []), Err(EROFS));
    user.read_only = false;
    assert_eq!(user.rw_call(9999, BTRFS_IOC_DEFRAG, &mut []), Err(ENOENT));
}

fn resize(p: &mut Proc, arg: &str) -> Result<usize, Errno> {
    let root = p.root();
    let mut b = vol_args(0, arg.as_bytes());
    p.rw_call(root, BTRFS_IOC_RESIZE, &mut b)
}

#[test]
fn resize_reads_btrfs_progs_sizes() {
    // A filesystem smaller than its device, so it can grow.
    let d = formatted(32);
    let mut fs = EclipseFS::mount(d.clone(), false).unwrap();
    fs.set_clock(clock);
    let mut p = Proc::on(fs);
    d.resize(64 * MIB);
    let size = |p: &Proc| p.fs().fsinfo().total_bytes;
    let data = pattern(8 * MIB, 5);
    let f = p.file("f", &data);
    p.fs().sync().unwrap();
    let start = size(&p);
    resize(&mut p, "+8m").unwrap();
    assert_eq!(size(&p), start + 8 * MIB as u64);
    resize(&mut p, "1:-4m").unwrap();
    assert_eq!(size(&p), start + 4 * MIB as u64);
    resize(&mut p, "40m").unwrap();
    assert_eq!(size(&p), 40 * MIB as u64);
    resize(&mut p, "max").unwrap();
    assert_eq!(size(&p), 64 * MIB as u64);
    // In `btrfs_ioctl_resize`'s order.
    assert_eq!(resize(&mut p, "0:1m"), Err(EINVAL));
    assert_eq!(resize(&mut p, "x:1m"), Err(EINVAL));
    assert_eq!(resize(&mut p, "7:big"), Err(ENODEV));
    assert_eq!(resize(&mut p, "big"), Err(EINVAL));
    assert_eq!(resize(&mut p, "0"), Err(EINVAL));
    assert_eq!(resize(&mut p, "-1g"), Err(EINVAL));
    assert_eq!(resize(&mut p, "+18446744073709551615"), Err(ERANGE));
    assert_eq!(resize(&mut p, "65m"), Err(EFBIG));
    assert_eq!(resize(&mut p, "+1m"), Err(EFBIG));
    // Too small for what it holds; then down to what it holds.
    assert_eq!(resize(&mut p, "2m"), Err(ENOSPC));
    assert_eq!(size(&p), 64 * MIB as u64);
    resize(&mut p, "16m").unwrap();
    assert_eq!(size(&p), 16 * MIB as u64);
    assert_eq!(p.read_all(f), data);
    let mut b = vol_args(0, &[b'1'; 4088]);
    let root = p.root();
    assert_eq!(p.rw_call(root, BTRFS_IOC_RESIZE, &mut b), Err(ENAMETOOLONG));
    p.read_only = true;
    assert_eq!(resize(&mut p, "max"), Err(EROFS));
    let mut user = p.user(0);
    assert_eq!(resize(&mut user, "max"), Err(EPERM));
}

// -- devices -----------------------------------------------------------------

fn dev_args(cmd: u32, name: &str) -> Vec<u8> {
    let at = if cmd == BTRFS_IOC_RM_DEV_V2 { 56 } else { 8 };
    let mut b = vec![0u8; 4096];
    b[at..at + name.len()].copy_from_slice(name.as_bytes());
    b
}

#[test]
fn devices_are_added_and_removed_by_path_or_id() {
    let (_, mut p) = volume(1, 64, Profile::Single, Profile::Dup);
    let root = p.root();
    let data = pattern(64 * 1024, 4);
    let f = p.file("f", &data);
    let spare: Vec<Arc<Ram>> = (0..3).map(|_| Ram::new(64 * MIB)).collect();
    for (i, d) in spare.iter().enumerate() {
        p.devices.push((format!("/dev/new{}", i), d.clone()));
    }
    let ids = |p: &Proc| -> Vec<u32> { p.fs().devices().iter().map(|d| d.devid).collect() };
    for i in 0..3 {
        let mut b = dev_args(BTRFS_IOC_ADD_DEV, &format!("/dev/new{}", i));
        p.rw_call(root, BTRFS_IOC_ADD_DEV, &mut b).unwrap();
    }
    assert_eq!(ids(&p), [1, 2, 3, 4]);
    // A member of this very volume, and a path no device has.
    let mut b = dev_args(BTRFS_IOC_ADD_DEV, "/dev/new0");
    assert_eq!(p.rw_call(root, BTRFS_IOC_ADD_DEV, &mut b), Err(EEXIST));
    let mut b = dev_args(BTRFS_IOC_ADD_DEV, "/dev/none");
    assert_eq!(p.rw_call(root, BTRFS_IOC_ADD_DEV, &mut b), Err(ENOENT));

    // Removed by path (v1), by id in v2's name field, and by v2's devid.
    let mut b = dev_args(BTRFS_IOC_RM_DEV, "/dev/new0");
    p.rw_call(root, BTRFS_IOC_RM_DEV, &mut b).unwrap();
    assert_eq!(ids(&p), [1, 3, 4]);
    let mut b = dev_args(BTRFS_IOC_RM_DEV_V2, "3");
    p.rw_call(root, BTRFS_IOC_RM_DEV_V2, &mut b).unwrap();
    let mut b = vec![0u8; 4096];
    put64(&mut b, 16, BTRFS_DEVICE_SPEC_BY_ID);
    put64(&mut b, 56, 4);
    p.rw_call(root, BTRFS_IOC_RM_DEV_V2, &mut b).unwrap();
    assert_eq!(ids(&p), [1]);
    assert_eq!(p.read_all(f), data);
    // "missing" when none is; a device of another filesystem; a path that
    // is not a device of anything.
    let mut b = dev_args(BTRFS_IOC_RM_DEV, "missing");
    assert_eq!(p.rw_call(root, BTRFS_IOC_RM_DEV, &mut b), Err(EINVAL));
    let stranger = Ram::new(16 * MIB);
    let mut other = opts();
    other.fsid = [8; 16];
    mkfs::format(&*stranger, &other).unwrap();
    p.devices.push((String::from("/dev/other"), stranger));
    let mut b = dev_args(BTRFS_IOC_RM_DEV, "/dev/other");
    assert_eq!(p.rw_call(root, BTRFS_IOC_RM_DEV, &mut b), Err(EINVAL));
    p.devices.push((String::from("/dev/blank"), Ram::new(MIB)));
    let mut b = dev_args(BTRFS_IOC_RM_DEV, "/dev/blank");
    assert_eq!(p.rw_call(root, BTRFS_IOC_RM_DEV, &mut b), Err(EINVAL));
    let mut b = dev_args(BTRFS_IOC_RM_DEV, "9");
    assert_eq!(p.rw_call(root, BTRFS_IOC_RM_DEV, &mut b), Err(ENOENT));

    let mut user = p.user(0);
    for cmd in [BTRFS_IOC_ADD_DEV, BTRFS_IOC_RM_DEV, BTRFS_IOC_RM_DEV_V2] {
        let mut b = dev_args(cmd, "/dev/new0");
        assert_eq!(user.rw_call(root, cmd, &mut b), Err(EPERM), "{:#x}", cmd);
    }
    let mut p = user;
    p.caps = ALL_CAPS;
    p.read_only = true;
    for cmd in [BTRFS_IOC_ADD_DEV, BTRFS_IOC_RM_DEV, BTRFS_IOC_RM_DEV_V2] {
        let mut b = dev_args(cmd, "/dev/new0");
        assert_eq!(p.rw_call(root, cmd, &mut b), Err(EROFS), "{:#x}", cmd);
    }
}

#[test]
fn a_caller_that_names_no_devices_cannot_add_one() {
    let (_, p) = mounted(16);
    let b = Bare(p.fs);
    let root = b.0.borrow().root_ino();
    let mut a = dev_args(BTRFS_IOC_ADD_DEV, "/dev/sdb");
    assert_eq!(ioctl(&b, root, BTRFS_IOC_ADD_DEV, &mut a), Err(EOPNOTSUPP));
    // The hooks it leaves out do nothing, and the rest still works.
    let f =
        b.0.borrow_mut()
            .create(root, "f", FileKind::Regular, 0o644, 0)
            .unwrap();
    b.0.borrow_mut()
        .write(f, 0, &pattern(BS as usize, 1))
        .unwrap();
    assert_eq!(copy_reflink(&b, &ro(Some(f)), 0, f, BS, BS), Some(BS));
    let mut k = [0u8; FSCRYPT_ADD_KEY_ARG + 64];
    put32(&mut k, 0, FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER);
    put32(&mut k, 40, 64);
    k[FSCRYPT_ADD_KEY_ARG..].fill(3);
    ioctl(&b, root, FS_IOC_ADD_ENCRYPTION_KEY, &mut k).unwrap();
    k[FSCRYPT_KEY_SPEC..].fill(0);
    ioctl(
        &b,
        root,
        FS_IOC_REMOVE_ENCRYPTION_KEY,
        &mut k[..FSCRYPT_KEY_SPEC + 24],
    )
    .unwrap();
    let mut v = vol_args(0, b"sv");
    ioctl(&b, root, BTRFS_IOC_SUBVOL_CREATE, &mut v).unwrap();
    assert!(b.0.borrow_mut().lookup(root, "sv").is_ok());
}

#[test]
fn a_device_is_replaced_and_replace_reports_no_background_work() {
    let (_, mut p) = volume(2, 64, Profile::Raid1, Profile::Raid1);
    let root = p.root();
    let data = pattern(128 * 1024, 6);
    let f = p.file("f", &data);
    p.fs().sync().unwrap();
    p.devices
        .push((String::from("/dev/new"), Ram::new(64 * MIB)));
    p.devices
        .push((String::from("/dev/new2"), Ram::new(64 * MIB)));
    // START by source path.
    let mut b = vec![0xeeu8; 2600];
    put64(&mut b, 0, 0);
    put64(&mut b, 16, 0);
    b[32..32 + 10].copy_from_slice(b"/dev/ram1\0");
    b[1057..1057 + 9].copy_from_slice(b"/dev/new\0");
    p.rw_call(root, BTRFS_IOC_DEV_REPLACE, &mut b).unwrap();
    assert_eq!(get64(&b, 8), 0);
    // START by source devid.
    let mut b = vec![0u8; 2600];
    put64(&mut b, 16, 1);
    b[1057..1057 + 10].copy_from_slice(b"/dev/new2\0");
    p.rw_call(root, BTRFS_IOC_DEV_REPLACE, &mut b).unwrap();
    let devs = p.fs().devices();
    assert_eq!(devs.len(), 2);
    p.fs().drop_caches();
    assert_eq!(p.read_all(f), data);
    assert!(p.fs().check().is_ok());

    // STATUS: never started; CANCEL: not started.
    let mut b = vec![0xeeu8; 2600];
    put64(&mut b, 0, 1);
    p.rw_call(root, BTRFS_IOC_DEV_REPLACE, &mut b).unwrap();
    assert_eq!(get64(&b, 8), 0);
    assert!(b[16..64].iter().all(|&x| x == 0));
    put64(&mut b, 0, 2);
    p.rw_call(root, BTRFS_IOC_DEV_REPLACE, &mut b).unwrap();
    assert_eq!(get64(&b, 8), 1);
    put64(&mut b, 0, 3);
    assert_eq!(p.rw_call(root, BTRFS_IOC_DEV_REPLACE, &mut b), Err(EINVAL));
    // A target nobody has.
    let mut b = vec![0u8; 2600];
    put64(&mut b, 16, 1);
    b[1057..1057 + 6].copy_from_slice(b"/dev/x");
    assert_eq!(p.rw_call(root, BTRFS_IOC_DEV_REPLACE, &mut b), Err(ENOENT));
    p.read_only = true;
    put64(&mut b, 0, 0);
    assert_eq!(p.rw_call(root, BTRFS_IOC_DEV_REPLACE, &mut b), Err(EROFS));
    let mut user = p.user(0);
    put64(&mut b, 0, 1);
    assert_eq!(
        user.rw_call(root, BTRFS_IOC_DEV_REPLACE, &mut b),
        Err(EPERM)
    );
}

#[test]
fn missing_names_the_device_a_degraded_mount_lacks() {
    let disks: Vec<Arc<Ram>> = (0..3).map(|_| Ram::new(64 * MIB)).collect();
    let devs: Vec<Arc<dyn BlockDevice>> = disks
        .iter()
        .map(|d| d.clone() as Arc<dyn BlockDevice>)
        .collect();
    mkfs::format_devices(&devs, &opts(), Profile::Raid1, Profile::Raid1).unwrap();
    let mut fs = EclipseFS::mount_degraded(devs[..2].to_vec(), false).unwrap();
    fs.set_clock(clock);
    let mut p = Proc::on(fs);
    let root = p.root();
    // It is not present: no DEV_INFO, no scrub.
    let mut i = vec![0u8; 4096];
    put64(&mut i, 0, 3);
    assert_eq!(p.rw_call(root, BTRFS_IOC_DEV_INFO, &mut i), Err(ENODEV));
    let mut s = vec![0u8; 1024];
    put64(&mut s, 0, 3);
    assert_eq!(p.rw_call(root, BTRFS_IOC_SCRUB, &mut s), Err(ENODEV));
    // A missing device has no size to resize to.
    assert_eq!(p.fs().device_bytes(3), None);
    assert_eq!(p.fs().device_bytes(2), Some(64 * MIB as u64));
    let mut b = dev_args(BTRFS_IOC_RM_DEV, "missing");
    p.rw_call(root, BTRFS_IOC_RM_DEV, &mut b).unwrap();
    assert_eq!(
        p.fs().devices().iter().map(|d| d.devid).collect::<Vec<_>>(),
        [1, 2]
    );
}

#[test]
fn scrub_from_a_later_device_reports_nothing_more() {
    let (_, mut p) = volume(2, 64, Profile::Raid1, Profile::Raid1);
    let root = p.root();
    p.file("f", &pattern(2 * BS as usize, 1));
    p.fs().sync().unwrap();
    let mut b = vec![0xeeu8; 1024];
    put64(&mut b, 0, 2);
    p.rw_call(root, BTRFS_IOC_SCRUB, &mut b).unwrap();
    assert!(b[32..152].iter().all(|&x| x == 0));
    assert!(b[152..].iter().all(|&x| x == 0xee));
    let mut i = vec![0xeeu8; 1024];
    put64(&mut i, 48, 0);
    p.rw_call(root, BTRFS_IOC_FS_INFO, &mut i).unwrap();
    assert_eq!((get64(&i, 0), get64(&i, 8)), (2, 2));
}

fn balance_args(flags: u64, data: Option<u64>, meta: Option<u64>) -> Vec<u8> {
    let mut b = vec![0u8; 1024];
    put64(&mut b, 0, flags);
    for (at, target) in [(16, data), (152, meta)] {
        if let Some(bits) = target {
            put64(&mut b, at + 56, bits);
            put64(&mut b, at + 64, BTRFS_BALANCE_ARGS_CONVERT);
        }
    }
    b
}

#[test]
fn balance_converts_profiles_and_guards_metadata_redundancy() {
    let (_, mut p) = volume(2, 64, Profile::Single, Profile::Raid1);
    let root = p.root();
    let data = pattern(256 * 1024, 8);
    let f = p.file("f", &data);
    p.fs().sync().unwrap();
    let mut b = balance_args(BTRFS_BALANCE_DATA, Some(BTRFS_BLOCK_GROUP_RAID1), None);
    p.rw_call(root, BTRFS_IOC_BALANCE_V2, &mut b).unwrap();
    assert_eq!(p.fs().profiles(), (Profile::Raid1, Profile::Raid1));
    let done = get64(&b, 424);
    assert!(done > 0);
    assert_eq!((get64(&b, 432), get64(&b, 440)), (done, done));
    // A convert given for metadata but not asked for is left alone.
    let mut b = balance_args(BTRFS_BALANCE_DATA, None, Some(0));
    p.rw_call(root, BTRFS_IOC_BALANCE_V2, &mut b).unwrap();
    assert_eq!(p.fs().profiles().1, Profile::Raid1);
    // Metadata down to no redundancy needs FORCE.
    let mut b = balance_args(BTRFS_BALANCE_METADATA, None, Some(0));
    assert_eq!(p.rw_call(root, BTRFS_IOC_BALANCE_V2, &mut b), Err(EINVAL));
    let mut b = balance_args(BTRFS_BALANCE_METADATA | BTRFS_BALANCE_FORCE, None, Some(0));
    p.rw_call(root, BTRFS_IOC_BALANCE_V2, &mut b).unwrap();
    assert_eq!(p.fs().profiles().1, Profile::Single);
    // No type flags: every type, so data's convert applies too.
    let mut b = balance_args(0, Some(0), Some(BTRFS_BLOCK_GROUP_DUP));
    p.rw_call(root, BTRFS_IOC_BALANCE_V2, &mut b).unwrap();
    assert_eq!(p.fs().profiles(), (Profile::Single, Profile::Dup));
    assert_eq!(p.read_all(f), data);
    // A combination of bits, a profile with too few devices, RESUME.
    let mut b = balance_args(
        0,
        Some(BTRFS_BLOCK_GROUP_RAID1 | BTRFS_BLOCK_GROUP_DUP),
        None,
    );
    assert_eq!(p.rw_call(root, BTRFS_IOC_BALANCE_V2, &mut b), Err(EINVAL));
    // Three copies on two devices: EINVAL as on btrfs, and nothing moves.
    let mut b = balance_args(BTRFS_BALANCE_DATA, Some(BTRFS_BLOCK_GROUP_RAID1C3), None);
    assert_eq!(p.rw_call(root, BTRFS_IOC_BALANCE_V2, &mut b), Err(EINVAL));
    assert_eq!(p.fs().profiles(), (Profile::Single, Profile::Dup));
    let mut b = balance_args(BTRFS_BALANCE_RESUME, None, None);
    assert_eq!(p.rw_call(root, BTRFS_IOC_BALANCE_V2, &mut b), Err(ENOTCONN));
    assert_eq!(
        p.rw_call(root, BTRFS_IOC_BALANCE_CTL, &mut [0; 4]),
        Err(ENOTCONN)
    );
    assert_eq!(
        p.rw_call(root, BTRFS_IOC_BALANCE_PROGRESS, &mut b),
        Err(ENOTCONN)
    );
    p.read_only = true;
    assert_eq!(p.rw_call(root, BTRFS_IOC_BALANCE_V2, &mut b), Err(EROFS));
    let mut user = p.user(0);
    assert_eq!(user.rw_call(root, BTRFS_IOC_BALANCE_V2, &mut b), Err(EPERM));
}

#[test]
fn tiers_are_set_read_and_migrated() {
    let (_, mut p) = volume(2, 64, Profile::Single, Profile::Raid1);
    let root = p.root();
    let data = pattern(256 * 1024, 2);
    let f = p.file("f", &data);
    p.fs().sync().unwrap();
    let mut t = vec![0u8; 32];
    let tier_of = |p: &mut Proc, devid: u64| {
        let mut t = vec![0u8; 32];
        put64(&mut t, 0, devid);
        put64(&mut t, 8, 0xdead);
        p.rw_call(root, EFS_IOC_GET_TIER, &mut t)
            .map(|_| get64(&t, 8))
    };
    assert_eq!(tier_of(&mut p, 1), Ok(Tier::Any.id() as u64));
    put64(&mut t, 0, 1);
    put64(&mut t, 8, Tier::Fast.id() as u64);
    p.rw_call(root, EFS_IOC_SET_TIER, &mut t).unwrap();
    put64(&mut t, 0, 2);
    put64(&mut t, 8, Tier::Slow.id() as u64);
    p.rw_call(root, EFS_IOC_SET_TIER, &mut t).unwrap();
    assert_eq!(tier_of(&mut p, 1), Ok(Tier::Fast.id() as u64));
    assert_eq!(tier_of(&mut p, 2), Ok(Tier::Slow.id() as u64));
    assert_eq!(tier_of(&mut p, 3), Err(ENODEV));

    let mut m = vec![0u8; 32];
    put64(&mut m, 0, EFS_TIER_MIGRATE_ALL);
    put64(&mut m, 8, 0xdead);
    p.rw_call(root, EFS_IOC_TIER_MIGRATE, &mut m).unwrap();
    let moved = get64(&m, 8);
    assert!(moved > 0);
    assert_eq!(p.read_all(f), data);
    // Nothing left to move.
    p.rw_call(root, EFS_IOC_TIER_MIGRATE, &mut m).unwrap();
    assert_eq!(get64(&m, 8), 0);

    for (devid, tier) in [(1u64 << 32, 1u64), (1, 256), (1, 9)] {
        put64(&mut t, 0, devid);
        put64(&mut t, 8, tier);
        assert_eq!(p.rw_call(root, EFS_IOC_SET_TIER, &mut t), Err(EINVAL));
    }
    put64(&mut t, 0, 7);
    put64(&mut t, 8, 0);
    assert_eq!(p.rw_call(root, EFS_IOC_SET_TIER, &mut t), Err(ENOENT));
    let mut user = p.user(0);
    for cmd in [EFS_IOC_SET_TIER, EFS_IOC_TIER_MIGRATE] {
        let mut b = vec![0u8; 32];
        assert_eq!(user.rw_call(root, cmd, &mut b), Err(EPERM), "{:#x}", cmd);
    }
    // Anyone may ask.
    assert_eq!(tier_of(&mut user, 2), Ok(Tier::Slow.id() as u64));
    let mut p = user;
    p.caps = ALL_CAPS;
    p.read_only = true;
    for cmd in [EFS_IOC_SET_TIER, EFS_IOC_TIER_MIGRATE] {
        let mut b = vec![0u8; 32];
        assert_eq!(p.rw_call(root, cmd, &mut b), Err(EROFS), "{:#x}", cmd);
    }
}

#[test]
fn send_and_receive_are_the_kernels_to_do() {
    let mut p = proc(16);
    let root = p.root();
    let mut b = vec![0u8; 72];
    assert_eq!(p.rw_call(root, BTRFS_IOC_SEND, &mut b), Err(EOPNOTSUPP));
    assert_eq!(p.rw_call(root, EFS_IOC_RECEIVE, &mut b), Err(EOPNOTSUPP));
}

// -- fscrypt -----------------------------------------------------------------

fn policy_v2(key_id: &[u8; 16]) -> Vec<u8> {
    let mut b = vec![0u8; FSCRYPT_POLICY_V2_SIZE];
    b[0] = FSCRYPT_POLICY_V2;
    // FSCRYPT_MODE_AES_256_XTS, FSCRYPT_MODE_AES_256_CTS,
    // FSCRYPT_POLICY_FLAGS_PAD_32.
    b[1] = 1;
    b[2] = 4;
    b[3] = 3;
    b[8..24].copy_from_slice(key_id);
    b
}

fn add_key_args(raw: &[u8]) -> Vec<u8> {
    let mut b = vec![0u8; FSCRYPT_ADD_KEY_ARG + raw.len()];
    put32(&mut b, 0, FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER);
    put32(&mut b, 40, raw.len() as u32);
    b[FSCRYPT_ADD_KEY_ARG..].copy_from_slice(raw);
    b
}

/// A `struct fscrypt_remove_key_arg` (or the head of a key status arg).
fn key_spec(id: &[u8; 16], len: usize) -> Vec<u8> {
    let mut b = vec![0u8; len];
    put32(&mut b, 0, FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER);
    b[8..24].copy_from_slice(id);
    b
}

fn key_status(p: &mut Proc, at: u64, id: &[u8; 16]) -> (u32, u32, u32) {
    let mut s = key_spec(id, 128);
    s[64..].fill(0xee);
    p.rw_call(at, FS_IOC_GET_ENCRYPTION_KEY_STATUS, &mut s)
        .unwrap();
    assert!(s[76..].iter().all(|&b| b == 0));
    (get32(&s, 64), get32(&s, 68), get32(&s, 72))
}

#[test]
fn an_encrypted_directory_locks_and_unlocks_like_fscrypt() {
    let mut p = proc(32);
    let root = p.root();
    let dir = p.dir(root, "secret", 0o755);

    let mut k = add_key_args(&[0x42; 64]);
    p.rw_call(root, FS_IOC_ADD_ENCRYPTION_KEY, &mut k).unwrap();
    let id: [u8; 16] = k[8..24].try_into().unwrap();
    assert_ne!(id, [0; 16]);
    assert!(k[24..FSCRYPT_KEY_SPEC].iter().all(|&b| b == 0));
    assert_eq!(p.notes(), [Note::AllDirsChanged]);
    assert_eq!(
        key_status(&mut p, root, &id),
        (
            FSCRYPT_KEY_STATUS_PRESENT,
            FSCRYPT_KEY_STATUS_FLAG_ADDED_BY_SELF,
            1
        )
    );

    // Not encrypted yet: no policy, no nonce.
    let mut g = vec![0u8; 8 + FSCRYPT_POLICY_V2_SIZE];
    assert_eq!(
        p.rw_call(dir, FS_IOC_GET_ENCRYPTION_POLICY_EX, &mut g),
        Err(ENODATA)
    );
    assert_eq!(
        p.rw_call(dir, FS_IOC_GET_ENCRYPTION_POLICY, &mut g),
        Err(ENODATA)
    );
    let mut n = [0u8; 16];
    assert_eq!(
        p.rw_call(dir, FS_IOC_GET_ENCRYPTION_NONCE, &mut n),
        Err(ENODATA)
    );

    let mut pol = policy_v2(&id);
    p.rw_call(dir, FS_IOC_SET_ENCRYPTION_POLICY, &mut pol)
        .unwrap();
    p.rw_call(dir, FS_IOC_GET_ENCRYPTION_POLICY_EX, &mut g)
        .unwrap();
    assert_eq!(get64(&g, 0), FSCRYPT_POLICY_V2_SIZE as u64);
    assert_eq!(g[8..], policy_v2(&id)[..]);
    // The v1 call cannot describe a v2 policy; a short buffer overflows.
    assert_eq!(
        p.rw_call(dir, FS_IOC_GET_ENCRYPTION_POLICY, &mut g),
        Err(EINVAL)
    );
    let mut short = vec![0u8; 8 + FSCRYPT_POLICY_V2_SIZE - 1];
    assert_eq!(
        p.rw_call(dir, FS_IOC_GET_ENCRYPTION_POLICY_EX, &mut short),
        Err(EOVERFLOW)
    );
    p.rw_call(dir, FS_IOC_GET_ENCRYPTION_NONCE, &mut n).unwrap();
    assert_ne!(n, [0; 16]);

    let f = p
        .fs()
        .create(dir, "plain-name", FileKind::Regular, 0o644, 0)
        .unwrap();
    p.fs().write(f, 0, b"hidden").unwrap();
    p.fs().sync().unwrap();

    // Removing the key locks it: the names are gone from view.
    let mut r = key_spec(&id, FSCRYPT_KEY_SPEC + 24);
    // `removal_status_flags` is output: what was there does not matter.
    put32(&mut r, FSCRYPT_KEY_SPEC, 0xdead);
    p.notes();
    p.rw_call(root, FS_IOC_REMOVE_ENCRYPTION_KEY, &mut r)
        .unwrap();
    assert_eq!(get32(&r, FSCRYPT_KEY_SPEC), 0);
    let notes = p.notes();
    assert!(
        matches!(notes.first(), Some(Note::DropCached(_))),
        "{:?}",
        notes
    );
    assert_eq!(notes.last(), Some(&Note::AllDirsChanged));
    assert_eq!(
        key_status(&mut p, root, &id),
        (FSCRYPT_KEY_STATUS_ABSENT, 0, 0)
    );
    p.fs().drop_caches();
    assert_eq!(p.fs().lookup(dir, "plain-name"), Err(Error::NotFound));
    let mut r = key_spec(&id, FSCRYPT_KEY_SPEC + 24);
    assert_eq!(
        p.rw_call(root, FS_IOC_REMOVE_ENCRYPTION_KEY, &mut r),
        Err(ENOKEY)
    );

    // Adding it back unlocks it.
    let mut k = add_key_args(&[0x42; 64]);
    p.rw_call(root, FS_IOC_ADD_ENCRYPTION_KEY, &mut k).unwrap();
    let f = p.fs().lookup(dir, "plain-name").unwrap();
    assert_eq!(p.read_all(f), b"hidden");
    // ALL_USERS is the admin's.
    let mut r = key_spec(&id, FSCRYPT_KEY_SPEC + 24);
    let mut user = p.user(0);
    assert_eq!(
        user.rw_call(root, FS_IOC_REMOVE_ENCRYPTION_KEY_ALL_USERS, &mut r),
        Err(EACCES)
    );
    let mut p = user;
    p.caps = ALL_CAPS;
    p.rw_call(root, FS_IOC_REMOVE_ENCRYPTION_KEY_ALL_USERS, &mut r)
        .unwrap();
    assert_eq!(key_status(&mut p, root, &id).0, FSCRYPT_KEY_STATUS_ABSENT);
}

#[test]
fn a_key_removed_under_an_open_file_is_incompletely_removed() {
    let mut p = proc(32);
    let root = p.root();
    let dir = p.dir(root, "secret", 0o755);
    let mut k = add_key_args(&[7; 64]);
    p.rw_call(root, FS_IOC_ADD_ENCRYPTION_KEY, &mut k).unwrap();
    let id: [u8; 16] = k[8..24].try_into().unwrap();
    let mut pol = policy_v2(&id);
    p.rw_call(dir, FS_IOC_SET_ENCRYPTION_POLICY, &mut pol)
        .unwrap();
    let f = p
        .fs()
        .create(dir, "f", FileKind::Regular, 0o644, 0)
        .unwrap();
    p.fs().write(f, 0, b"open").unwrap();
    p.fs().sync().unwrap();
    let open = Arc::new(core::sync::atomic::AtomicBool::new(true));
    let o = open.clone();
    p.fs().set_open_check(Some(Arc::new(move |ino| {
        ino == f && o.load(core::sync::atomic::Ordering::SeqCst)
    })));
    let mut r = key_spec(&id, FSCRYPT_KEY_SPEC + 24);
    p.rw_call(root, FS_IOC_REMOVE_ENCRYPTION_KEY, &mut r)
        .unwrap();
    assert_eq!(
        get32(&r, FSCRYPT_KEY_SPEC),
        FSCRYPT_KEY_REMOVAL_STATUS_FLAG_FILES_BUSY
    );
    assert!(p.fs().release_closed_keys(), "the open file still holds it");
    // The secret is gone: no flags and no users, only the state.
    assert_eq!(
        key_status(&mut p, root, &id),
        (FSCRYPT_KEY_STATUS_INCOMPLETELY_REMOVED, 0, 0)
    );
    // Once the file closes, the status check lets go of it first.
    open.store(false, core::sync::atomic::Ordering::SeqCst);
    p.notes();
    assert_eq!(key_status(&mut p, root, &id).0, FSCRYPT_KEY_STATUS_ABSENT);
    assert_eq!(p.notes(), [Note::DropCached(vec![f])]);
}

#[test]
fn fscrypt_ioctls_refuse_what_linux_refuses() {
    let mut p = proc(32);
    let root = p.root();
    let dir = p.dir(root, "d", 0o755);
    let id = [9u8; 16];
    // Policies: v1, short, reserved bytes, modes the filesystem lacks.
    let mut v1 = policy_v2(&id);
    v1[0] = 0;
    assert_eq!(
        p.rw_call(dir, FS_IOC_SET_ENCRYPTION_POLICY, &mut v1),
        Err(EINVAL)
    );
    let mut short = policy_v2(&id);
    short.truncate(FSCRYPT_POLICY_V2_SIZE - 1);
    assert_eq!(
        p.rw_call(dir, FS_IOC_SET_ENCRYPTION_POLICY, &mut short),
        Err(EINVAL)
    );
    let mut reserved = policy_v2(&id);
    reserved[5] = 1;
    assert_eq!(
        p.rw_call(dir, FS_IOC_SET_ENCRYPTION_POLICY, &mut reserved),
        Err(EINVAL)
    );
    let mut mode = policy_v2(&id);
    mode[1] = 9;
    assert_eq!(
        p.rw_call(dir, FS_IOC_SET_ENCRYPTION_POLICY, &mut mode),
        Err(EINVAL)
    );
    // Not the owner: EACCES, as fscrypt answers it.
    p.chown(dir, 1000, 0o755);
    let mut user = p.user(1001);
    let mut pol = policy_v2(&id);
    assert_eq!(
        user.rw_call(dir, FS_IOC_SET_ENCRYPTION_POLICY, &mut pol),
        Err(EACCES)
    );
    user.euid = 1000;
    user.read_only = true;
    assert_eq!(
        user.rw_call(dir, FS_IOC_SET_ENCRYPTION_POLICY, &mut pol),
        Err(EROFS)
    );
    let mut p = user;
    p.read_only = false;
    p.caps = ALL_CAPS;

    // Adding a key: only raw keys named by identifier, nothing reserved.
    let good = add_key_args(&[1; 64]);
    let mut bad: Vec<(usize, Vec<u8>)> = Vec::new();
    let mut b = good.clone();
    put32(&mut b, 0, 1);
    bad.push((0, b));
    let mut b = good.clone();
    put32(&mut b, 4, 1);
    bad.push((4, b));
    let mut b = good.clone();
    put32(&mut b, 44, 1);
    bad.push((44, b));
    let mut b = good.clone();
    b[60] = 1;
    bad.push((60, b));
    let mut b = good.clone();
    put32(&mut b, 40, 65);
    bad.push((40, b));
    let mut b = good.clone();
    b.truncate(FSCRYPT_ADD_KEY_ARG + 10);
    bad.push((1, b));
    let mut b = good.clone();
    b.truncate(FSCRYPT_ADD_KEY_ARG - 1);
    bad.push((2, b));
    for (what, mut b) in bad {
        assert_eq!(
            p.rw_call(root, FS_IOC_ADD_ENCRYPTION_KEY, &mut b),
            Err(EINVAL),
            "{}",
            what
        );
    }
    // A key the cipher cannot take.
    let mut b = add_key_args(&[1; 8]);
    assert_eq!(
        p.rw_call(root, FS_IOC_ADD_ENCRYPTION_KEY, &mut b),
        Err(EINVAL)
    );

    // Removing and asking: a v1 descriptor, or reserved bytes set.
    let mut r = key_spec(&id, FSCRYPT_KEY_SPEC + 24);
    put32(&mut r, 0, 1);
    assert_eq!(
        p.rw_call(root, FS_IOC_REMOVE_ENCRYPTION_KEY, &mut r),
        Err(EINVAL)
    );
    let mut r = key_spec(&id, FSCRYPT_KEY_SPEC + 24);
    put32(&mut r, 4, 1);
    assert_eq!(
        p.rw_call(root, FS_IOC_REMOVE_ENCRYPTION_KEY, &mut r),
        Err(EINVAL)
    );
    let mut r = key_spec(&id, FSCRYPT_KEY_SPEC + 24);
    r[FSCRYPT_KEY_SPEC + 8] = 1;
    assert_eq!(
        p.rw_call(root, FS_IOC_REMOVE_ENCRYPTION_KEY, &mut r),
        Err(EINVAL)
    );
    let mut s = key_spec(&id, 128);
    put32(&mut s, 0, 1);
    assert_eq!(
        p.rw_call(root, FS_IOC_GET_ENCRYPTION_KEY_STATUS, &mut s),
        Err(EINVAL)
    );
    // A key never added is absent.
    assert_eq!(
        key_status(&mut p, root, &id),
        (FSCRYPT_KEY_STATUS_ABSENT, 0, 0)
    );
    // A nonce of a file that is not there.
    let mut n = [0u8; 16];
    assert_eq!(
        p.rw_call(9999, FS_IOC_GET_ENCRYPTION_NONCE, &mut n),
        Err(ENODATA)
    );
    let mut g = vec![0u8; 8 + FSCRYPT_POLICY_V2_SIZE];
    assert_eq!(
        p.rw_call(9999, FS_IOC_GET_ENCRYPTION_POLICY_EX, &mut g),
        Err(ENOENT)
    );
}

// -- extended attributes -----------------------------------------------------

#[test]
fn xattrs_round_trip_and_missing_ones_are_enodata() {
    let p = proc(16);
    let f = p.file("f", b"");
    let mut fs = p.fs();
    let x = |fs: &mut EclipseFS, req| xattr(fs, f, req, false, 0, true);
    assert_eq!(x(&mut fs, XattrRequest::Get("user.a")), Err(ENODATA));
    assert_eq!(
        x(
            &mut fs,
            XattrRequest::Set {
                name: "user.a",
                value: b"1",
                flags: 0
            }
        ),
        Ok(XattrReply::Done)
    );
    x(
        &mut fs,
        XattrRequest::Set {
            name: "trusted.t",
            value: b"2",
            flags: 0,
        },
    )
    .unwrap();
    assert_eq!(
        x(&mut fs, XattrRequest::Get("user.a")),
        Ok(XattrReply::Value(b"1".to_vec()))
    );
    assert_eq!(
        x(&mut fs, XattrRequest::List),
        Ok(XattrReply::Names(b"trusted.t\0user.a\0".to_vec()))
    );
    // Without CAP_SYS_ADMIN, trusted.* is out of sight and out of reach.
    assert_eq!(
        xattr(&mut fs, f, XattrRequest::List, false, 0, false),
        Ok(XattrReply::Names(b"user.a\0".to_vec()))
    );
    assert_eq!(
        xattr(&mut fs, f, XattrRequest::Get("trusted.t"), false, 0, false),
        Err(EPERM)
    );
    assert_eq!(
        x(&mut fs, XattrRequest::Remove("user.a")),
        Ok(XattrReply::Done)
    );
    assert_eq!(x(&mut fs, XattrRequest::Remove("user.a")), Err(ENODATA));
    // XATTR_CREATE on an existing one, XATTR_REPLACE on a missing one.
    assert_eq!(
        x(
            &mut fs,
            XattrRequest::Set {
                name: "trusted.t",
                value: b"3",
                flags: 1
            }
        ),
        Err(EEXIST)
    );
    assert_eq!(
        x(
            &mut fs,
            XattrRequest::Set {
                name: "user.none",
                value: b"3",
                flags: 2
            }
        ),
        Err(ENODATA)
    );
    assert_eq!(x(&mut fs, XattrRequest::Get("user.a")), Err(ENODATA));
    assert_eq!(
        xattr(&mut fs, 9999, XattrRequest::List, false, 0, true),
        Err(ENOENT)
    );
}

#[test]
fn xattr_changes_need_the_owner_a_writable_mount_and_a_plain_file() {
    let p = proc(16);
    let f = p.file("f", b"");
    p.chown(f, 1000, 0o644);
    let root = p.root();
    let l = p.fs().symlink(root, "l", b"f").unwrap();
    let mut fs = p.fs();
    let set = |name| XattrRequest::Set {
        name,
        value: b"v",
        flags: 0,
    };
    assert!(set("user.a").changes() && XattrRequest::Remove("user.a").changes());
    assert!(!XattrRequest::Get("user.a").changes() && !XattrRequest::List.changes());
    assert_eq!(
        xattr(&mut fs, f, set("user.a"), true, 1000, false),
        Err(EROFS)
    );
    assert_eq!(
        xattr(&mut fs, f, XattrRequest::Remove("user.a"), true, 0, true),
        Err(EROFS)
    );
    assert_eq!(
        xattr(&mut fs, f, set("user.a"), false, 1001, false),
        Err(EPERM)
    );
    xattr(&mut fs, f, set("user.a"), false, 1000, false).unwrap();
    // Reading needs neither.
    assert_eq!(
        xattr(&mut fs, f, XattrRequest::Get("user.a"), true, 1001, false),
        Ok(XattrReply::Value(b"v".to_vec()))
    );
    // user.* only on regular files and directories, even for the admin;
    // other namespaces are fine on a symlink.
    assert_eq!(xattr(&mut fs, l, set("user.a"), false, 0, true), Err(EPERM));
    xattr(&mut fs, l, set("security.a"), false, 0, true).unwrap();
    assert_eq!(
        xattr(&mut fs, 9999, set("user.a"), false, 0, true),
        Err(ENOENT)
    );
}

#[test]
fn the_btrfs_compression_property_is_the_files_compression() {
    let p = proc(16);
    let f = p.file("f", b"");
    let mut fs = p.fs();
    let get = XattrRequest::Get(COMPRESSION_XATTR);
    let set = |value: &'static [u8]| XattrRequest::Set {
        name: COMPRESSION_XATTR,
        value,
        flags: 0,
    };
    assert_eq!(xattr(&mut fs, f, get, false, 0, true), Err(ENODATA));
    for (value, name) in [(&b"zstd"[..], "zstd"), (b"lz4", "lz4"), (b"zlib", "zlib")] {
        xattr(&mut fs, f, set(value), false, 0, true).unwrap();
        assert_eq!(
            xattr(&mut fs, f, get, false, 0, true),
            Ok(XattrReply::Value(name.as_bytes().to_vec()))
        );
    }
    for off in [&b""[..], b"no", b"none"] {
        xattr(&mut fs, f, set(b"zstd"), false, 0, true).unwrap();
        xattr(&mut fs, f, set(off), false, 0, true).unwrap();
        assert_eq!(fs.compression(f), Ok(None), "{:?}", off);
    }
    xattr(&mut fs, f, set(b"zstd"), false, 0, true).unwrap();
    xattr(
        &mut fs,
        f,
        XattrRequest::Remove(COMPRESSION_XATTR),
        false,
        0,
        true,
    )
    .unwrap();
    assert_eq!(fs.compression(f), Ok(None));
    assert_eq!(xattr(&mut fs, f, set(b"lzo2"), false, 0, true), Err(EINVAL));
    assert_eq!(xattr(&mut fs, f, set(b"\xff"), false, 0, true), Err(EINVAL));
    assert_eq!(xattr(&mut fs, 9999, get, false, 0, true), Err(ENOENT));
    assert_eq!(
        xattr(
            &mut fs,
            9999,
            XattrRequest::Remove(COMPRESSION_XATTR),
            false,
            0,
            true
        ),
        Err(ENOENT)
    );
    assert_eq!(
        fs.compression(f),
        Ok(None),
        "a refused value changes nothing"
    );
}

#[test]
fn a_v03_image_lists_no_xattrs() {
    let d = Ram::new(16 * MIB);
    mkfs::format_v3(&*d, &opts()).unwrap();
    let mut fs = EclipseFS::mount(d, false).unwrap();
    let root = fs.root_ino();
    assert_eq!(
        xattr(&mut fs, root, XattrRequest::List, false, 0, true),
        Ok(XattrReply::Names(Vec::new()))
    );
}

#[test]
fn an_image_that_never_became_a_volume_reports_one_device() {
    let d = Ram::new(16 * MIB);
    mkfs::format_v3(&*d, &opts()).unwrap();
    let fs = EclipseFS::mount(d, false).unwrap();
    assert!(fs.devices().is_empty());
    let mut p = Proc::on(fs);
    let root = p.root();
    let st = p.fs().fsinfo();
    let mut info = vec![0u8; 1024];
    p.rw_call(root, BTRFS_IOC_FS_INFO, &mut info).unwrap();
    assert_eq!((get64(&info, 0), get64(&info, 8)), (1, 1));
    let mut dev = vec![0u8; 4096];
    put64(&mut dev, 0, 1);
    p.rw_call(root, BTRFS_IOC_DEV_INFO, &mut dev).unwrap();
    assert_eq!(get64(&dev, 24), st.bytes_used);
    assert_eq!(get64(&dev, 32), st.total_bytes);
}
